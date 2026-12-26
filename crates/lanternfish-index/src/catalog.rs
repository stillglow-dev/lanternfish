//! The content-addressed tree catalog (strategy §4.5, lever P2.5).
//!
//! Occurrences are not stored as a flat `(doc, ref, path)` list, which grows
//! with refs × paths. Instead:
//!
//! - **Tree nodes** are keyed by `(hash algo, git tree OID)`. A node holds
//!   its entries in git tree order: `(name, child)`, where the child is
//!   another node or an indexed doc (unique blob). Only content-searchable
//!   entries are kept ([`lanternfish_core::Verdict::Index`]); a tree with no
//!   indexed file anywhere below it is dropped, and so is every link to it.
//! - **A ref is a root node.** Refs that share a root tree share everything;
//!   a ref that changes one file adds only the nodes on that file's path.
//! - **The path index** is ref-independent: `dirs` maps `(parent dir, name)`
//!   to a dir id (the root dir is 0) and `files` maps `(dir, name)` to a
//!   path id. Path ids are ranks in bytewise order of the full path string,
//!   so `meta.paths[path]` is sorted.
//! - **Expansion** blob → `(ref, path)` runs upward from the doc: its parent
//!   entries, their nodes' placements `(ref, dir)`, and the file id of
//!   `(dir, name)`. Placements are memoized per node by [`Expander`], so the
//!   work is proportional to the occurrences produced, not to refs × paths.
//!
//! **Node contents do not depend on where a node is placed** (with no
//! content globs). The skip rules then read the path only to reject
//! non-UTF-8 paths, and a full path is valid UTF-8 exactly when every
//! component is. So a node is only ever built from a placement whose prefix
//! is valid, an entry with a non-UTF-8 name is never linked, and every
//! placement of a node expands to the same entries.
//!
//! **With content globs** (D42) a verdict depends on the full path: the
//! same git tree at `vendor/x` and at `src/x` holds different indexed
//! entries. Nodes are then keyed by placement: a domain-separated BLAKE3 of
//! `(algo, tree oid, dir path)` under the synthetic tag
//! ([`CatalogBuilder::set_placement_keyed`]). Refs that share a tree at the
//! same dir still share its node; the invariant holds per key again.
//! Readers never look a node up by key, so the layout is unchanged.
//!
//! Sections (all little-endian, layout in [`crate::format`]):
//!
//! ```text
//! CatNodeIndex  (n_nodes + 1) x u64   offsets (in entries) into CatEntries
//! CatEntries    n x { name u32, child u32 }  child: doc id, or node id | TREE_BIT
//! CatNodeKeys   n_nodes x { algo u8, oid [u8; 32] }  (sha1 oids zero-padded)
//! CatNames      n u32, (n + 1) x u32 offsets, bytes   entry names, UTF-8
//! CatDirs       n x { parent u32, name u32, dir u32 }   sorted by (parent, name)
//! CatFiles      n x { dir u32, name u32, path u32 }     sorted by (dir, name)
//! CatRefRoots   n_refs x u32   root node per ref (NO_NODE: nothing indexed)
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use anyhow::{Context, Result, bail, ensure};
use lanternfish_core::HashAlgo;
use roaring::RoaringBitmap;

use crate::format::{read_u32, read_u64};

/// "No node": the root of a ref with nothing indexed.
pub const NO_NODE: u32 = u32::MAX;
/// Tag bit on [`CatEntries`] children that are nodes, not docs.
pub const TREE_BIT: u32 = 1 << 31;
/// Bytes per entry.
pub const ENTRY_LEN: usize = 8;
/// Bytes per node key.
pub const KEY_LEN: usize = 33;
/// Bytes per dir or file record.
pub const TRIPLE_LEN: usize = 12;

/// Node key algorithm tags.
const ALGO_SYNTHETIC: u8 = 0;
const ALGO_SHA1: u8 = 1;
const ALGO_SHA256: u8 = 2;

/// Content address of a tree node: `(algo, oid)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeKey {
    /// 0 = synthetic (blake3 of the entries, for builds without git trees),
    /// 1 = SHA-1, 2 = SHA-256.
    pub algo: u8,
    /// Raw object id, zero-padded to 32 bytes.
    pub oid: [u8; 32],
}

impl NodeKey {
    /// The key of a git tree.
    pub fn git(algo: HashAlgo, hex: &str) -> Result<NodeKey> {
        ensure!(
            hex.len() == algo.hex_len() && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "bad {algo} tree id {hex:?}"
        );
        let mut oid = [0u8; 32];
        for (i, pair) in hex.as_bytes().chunks(2).enumerate() {
            let s = std::str::from_utf8(pair).context("tree id")?;
            oid[i] = u8::from_str_radix(s, 16).context("tree id")?;
        }
        Ok(NodeKey {
            algo: match algo {
                HashAlgo::Sha1 => ALGO_SHA1,
                HashAlgo::Sha256 => ALGO_SHA256,
            },
            oid,
        })
    }
}

#[derive(Debug, Clone)]
struct BuildNode {
    key: NodeKey,
    entries: Vec<(u32, u32)>,
}

/// Where the git walk of the current ref is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// This dir's node is being built from this listing.
    Build(u32),
    /// Already built (or not linkable): skip everything below.
    Skip,
}

#[derive(Debug)]
struct Cur {
    algo: HashAlgo,
    /// `(dir path, slot)` from the root down to the last listed dir.
    stack: Vec<(Vec<u8>, Slot)>,
}

/// Accumulates the catalog while the manifest is walked.
#[derive(Debug, Default)]
pub struct CatalogBuilder {
    nodes: Vec<BuildNode>,
    node_idx: HashMap<NodeKey, u32>,
    names: Vec<String>,
    name_idx: HashMap<String, u32>,
    /// Root node per ref index.
    roots: Vec<u32>,
    cur: Option<Cur>,
    /// Refs fed through [`CatalogBuilder::add_flat`]: (path, doc) in order.
    flat: BTreeMap<u32, Vec<(String, u32)>>,
    /// Key nodes by `(tree, dir path)`, not by tree alone.
    placement_keyed: bool,
}

fn split_path(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

impl CatalogBuilder {
    /// Key tree nodes by placement (required whenever the skip rules have
    /// content globs, whose verdicts depend on the full path). Before any
    /// ref is added.
    pub fn set_placement_keyed(&mut self, on: bool) {
        assert!(
            self.nodes.is_empty() && self.flat.is_empty(),
            "node keying set after nodes were added"
        );
        self.placement_keyed = on;
    }

    /// The key of git tree `oid` listed at dir `dir` (empty: the root).
    fn key_of(&self, algo: HashAlgo, oid: &str, dir: &[u8]) -> Result<NodeKey> {
        let k = NodeKey::git(algo, oid)?;
        if !self.placement_keyed {
            return Ok(k);
        }
        let mut h = blake3::Hasher::new_derive_key("lanternfish catalog placement node v1");
        h.update(&[k.algo]);
        h.update(&k.oid);
        h.update(&(dir.len() as u64).to_le_bytes());
        h.update(dir);
        Ok(NodeKey {
            algo: ALGO_SYNTHETIC,
            oid: *h.finalize().as_bytes(),
        })
    }

    fn name(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.name_idx.get(name) {
            return i;
        }
        let i = self.names.len() as u32;
        self.names.push(name.to_owned());
        self.name_idx.insert(name.to_owned(), i);
        i
    }

    fn new_node(&mut self, key: NodeKey) -> Result<u32> {
        let n = u32::try_from(self.nodes.len())
            .ok()
            .filter(|n| n & TREE_BIT == 0)
            .context("too many tree nodes")?;
        self.nodes.push(BuildNode {
            key,
            entries: Vec::new(),
        });
        self.node_idx.insert(key, n);
        Ok(n)
    }

    fn set_root(&mut self, ref_idx: u32, node: u32) -> Result<()> {
        let i = ref_idx as usize;
        if self.roots.len() <= i {
            self.roots.resize(i + 1, NO_NODE);
        }
        ensure!(
            self.roots[i] == NO_NODE && !self.flat.contains_key(&ref_idx),
            "ref {ref_idx} added twice"
        );
        self.roots[i] = node;
        Ok(())
    }

    /// Start the git listing of ref `ref_idx`, whose root tree is `root`.
    pub fn begin_ref(&mut self, ref_idx: u32, algo: HashAlgo, root: &str) -> Result<()> {
        let key = self.key_of(algo, root, b"")?;
        let (node, slot) = match self.node_idx.get(&key) {
            Some(&n) => (n, Slot::Skip),
            None => {
                let n = self.new_node(key)?;
                (n, Slot::Build(n))
            }
        };
        self.set_root(ref_idx, node)?;
        self.cur = Some(Cur {
            algo,
            stack: vec![(Vec::new(), slot)],
        });
        Ok(())
    }

    /// The slot of `path`'s parent dir, popping finished dirs.
    fn parent_slot(&mut self, path: &[u8]) -> Result<Slot> {
        let cur = self.cur.as_mut().context("tree entry outside a ref")?;
        let (parent, _) = split_path(path);
        while let Some((dir, slot)) = cur.stack.last() {
            if dir.as_slice() == parent {
                return Ok(*slot);
            }
            cur.stack.pop();
        }
        bail!(
            "tree entry {:?} listed outside its parent",
            String::from_utf8_lossy(path)
        )
    }

    /// A subtree of the current ref, listed before its contents.
    pub fn tree(&mut self, path: &[u8], oid: &str) -> Result<()> {
        let parent = self.parent_slot(path)?;
        let algo = self.cur.as_ref().context("no ref")?.algo;
        let (_, name) = split_path(path);
        let slot = match (parent, std::str::from_utf8(name)) {
            (Slot::Build(pn), Ok(name)) => {
                let key = self.key_of(algo, oid, path)?;
                let name = self.name(name);
                match self.node_idx.get(&key) {
                    Some(&c) => {
                        self.nodes[pn as usize].entries.push((name, c | TREE_BIT));
                        Slot::Skip
                    }
                    None => {
                        let c = self.new_node(key)?;
                        self.nodes[pn as usize].entries.push((name, c | TREE_BIT));
                        Slot::Build(c)
                    }
                }
            }
            // Below a non-UTF-8 name every path is invalid: nothing there
            // is indexed, and the subtree is built from a valid placement
            // if it has one.
            _ => Slot::Skip,
        };
        self.cur
            .as_mut()
            .context("no ref")?
            .stack
            .push((path.to_vec(), slot));
        Ok(())
    }

    /// A non-tree entry of the current ref; `doc` is set for indexed ones.
    pub fn entry(&mut self, path: &[u8], doc: Option<u32>) -> Result<()> {
        let parent = self.parent_slot(path)?;
        if let (Slot::Build(pn), Some(doc)) = (parent, doc) {
            ensure!(
                doc & TREE_BIT == 0,
                "doc id {doc} too large for the catalog"
            );
            let (_, name) = split_path(path);
            let name = std::str::from_utf8(name).context("indexed entry with a non-UTF-8 name")?;
            let name = self.name(name);
            self.nodes[pn as usize].entries.push((name, doc));
        }
        Ok(())
    }

    /// Record an indexed occurrence of a ref that has no git trees (tests and
    /// synthetic corpora): its trees are synthesized at finish, keyed by a
    /// hash of their entries.
    pub fn add_flat(&mut self, ref_idx: u32, path: &str, doc: u32) -> Result<()> {
        ensure!(
            self.roots
                .get(ref_idx as usize)
                .is_none_or(|&r| r == NO_NODE),
            "ref {ref_idx} has both git trees and flat occurrences"
        );
        ensure!(
            doc & TREE_BIT == 0,
            "doc id {doc} too large for the catalog"
        );
        self.flat
            .entry(ref_idx)
            .or_default()
            .push((path.to_owned(), doc));
        Ok(())
    }

    /// Synthesize the nodes of one flat ref; returns its root.
    fn synthesize(&mut self, occs: &[(String, u32)]) -> Result<u32> {
        // A dir tree in insertion order, then hashed bottom-up.
        #[derive(Default)]
        struct Dir {
            entries: Vec<(String, Child)>,
            index: HashMap<String, usize>,
        }
        enum Child {
            Doc(u32),
            Dir(Box<Dir>),
        }
        fn insert(d: &mut Dir, comps: &[&str], doc: u32) -> Result<()> {
            let (first, rest) = comps.split_first().context("empty path")?;
            if rest.is_empty() {
                ensure!(!d.index.contains_key(*first), "path listed twice");
                d.index.insert((*first).to_owned(), d.entries.len());
                d.entries.push(((*first).to_owned(), Child::Doc(doc)));
                return Ok(());
            }
            let at = match d.index.get(*first) {
                Some(&i) => i,
                None => {
                    d.index.insert((*first).to_owned(), d.entries.len());
                    d.entries
                        .push(((*first).to_owned(), Child::Dir(Box::default())));
                    d.entries.len() - 1
                }
            };
            match &mut d.entries[at].1 {
                Child::Dir(sub) => insert(sub, rest, doc),
                Child::Doc(_) => bail!("path is both a file and a dir"),
            }
        }
        fn emit(b: &mut CatalogBuilder, d: &Dir) -> Result<u32> {
            let mut entries = Vec::with_capacity(d.entries.len());
            let mut h = blake3::Hasher::new();
            for (name, child) in &d.entries {
                let c = match child {
                    Child::Doc(doc) => *doc,
                    Child::Dir(sub) => emit(b, sub)? | TREE_BIT,
                };
                let n = b.name(name);
                h.update(name.as_bytes());
                h.update(&[0]);
                // Synthetic keys hash the child's own key, so equal
                // subtrees share a node whatever their numbering.
                if c & TREE_BIT != 0 {
                    h.update(&b.nodes[(c & !TREE_BIT) as usize].key.oid);
                } else {
                    h.update(&u64::from(c).to_le_bytes());
                }
                h.update(&[u8::from(c & TREE_BIT != 0)]);
                entries.push((n, c));
            }
            let key = NodeKey {
                algo: ALGO_SYNTHETIC,
                oid: *h.finalize().as_bytes(),
            };
            if let Some(&n) = b.node_idx.get(&key) {
                return Ok(n);
            }
            let n = b.new_node(key)?;
            b.nodes[n as usize].entries = entries;
            Ok(n)
        }
        let mut root = Dir::default();
        for (path, doc) in occs {
            let comps: Vec<&str> = path.split('/').collect();
            ensure!(
                comps.iter().all(|c| !c.is_empty()),
                "bad occurrence path {path:?}"
            );
            insert(&mut root, &comps, *doc)?;
        }
        emit(self, &root)
    }

    /// Finalize: synthesize flat refs, drop empty trees, renumber in
    /// first-seen order, build the path index, the per-repo doc bitmaps and
    /// the counts. `ref_repo[r]` is ref r's repo index.
    pub fn finish(mut self, ref_repo: &[u32], n_repos: usize, n_docs: u32) -> Result<Catalog> {
        self.cur = None;
        let n_refs = ref_repo.len();
        ensure!(self.roots.len() <= n_refs, "root for an unknown ref");
        self.roots.resize(n_refs, NO_NODE);
        for (r, occs) in std::mem::take(&mut self.flat) {
            let root = self.synthesize(&occs)?;
            self.roots[r as usize] = root;
        }
        for n in &self.nodes {
            for &(_, c) in &n.entries {
                ensure!(c & TREE_BIT != 0 || c < n_docs, "entry for unknown doc {c}");
            }
        }

        // 1. Which nodes have an indexed file below them (iterative post-order).
        let n = self.nodes.len();
        let mut live = vec![false; n];
        let mut state = vec![0u8; n]; // 0 new, 1 open, 2 done
        for start in 0..n {
            if state[start] != 0 {
                continue;
            }
            let mut stack = vec![(start, 0usize)];
            state[start] = 1;
            while let Some((v, i)) = stack.pop() {
                let entries = &self.nodes[v].entries;
                if i < entries.len() {
                    stack.push((v, i + 1));
                    let c = entries[i].1;
                    if c & TREE_BIT == 0 {
                        live[v] = true;
                    } else {
                        let c = (c & !TREE_BIT) as usize;
                        match state[c] {
                            0 => {
                                state[c] = 1;
                                stack.push((c, 0));
                            }
                            1 => bail!("tree cycle at node {c}"),
                            _ => {}
                        }
                    }
                } else {
                    live[v] |= entries
                        .iter()
                        .any(|&(_, c)| c & TREE_BIT != 0 && live[(c & !TREE_BIT) as usize]);
                    state[v] = 2;
                }
            }
        }

        // 2. Renumber live nodes in first-seen order; re-intern names in the
        //    order the kept entries use them.
        let mut remap = vec![NO_NODE; n];
        let mut next = 0u32;
        for (i, l) in live.iter().enumerate() {
            if *l {
                remap[i] = next;
                next += 1;
            }
        }
        let mut names: Vec<String> = Vec::new();
        let mut name_remap = vec![u32::MAX; self.names.len()];
        let mut node_index = Vec::with_capacity(next as usize + 1);
        let mut entries: Vec<(u32, u32)> = Vec::new();
        let mut keys = Vec::with_capacity(next as usize);
        for (i, node) in self.nodes.iter().enumerate() {
            if !live[i] {
                continue;
            }
            node_index.push(entries.len() as u64);
            keys.push(node.key);
            for &(name, c) in &node.entries {
                let c = if c & TREE_BIT == 0 {
                    c
                } else {
                    let m = remap[(c & !TREE_BIT) as usize];
                    if m == NO_NODE {
                        continue;
                    }
                    m | TREE_BIT
                };
                let slot = &mut name_remap[name as usize];
                if *slot == u32::MAX {
                    *slot = names.len() as u32;
                    names.push(self.names[name as usize].clone());
                }
                entries.push((*slot, c));
            }
        }
        node_index.push(entries.len() as u64);
        let roots: Vec<u32> = self
            .roots
            .iter()
            .map(|&r| {
                if r == NO_NODE {
                    NO_NODE
                } else {
                    remap[r as usize]
                }
            })
            .collect();
        drop(self);

        let mut cat = Catalog {
            node_index,
            entries,
            keys,
            names,
            dirs: Vec::new(),
            files: Vec::new(),
            roots,
            paths: Vec::new(),
            repo_docs: vec![RoaringBitmap::new(); n_repos],
            occurrences: 0,
        };
        cat.build_path_index()?;
        cat.build_repo_docs(ref_repo)?;
        cat.occurrences = cat.count_occurrences()?;
        Ok(cat)
    }
}

/// A finalized catalog, ready to be written.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog {
    /// `n_nodes + 1` offsets into `entries`.
    pub node_index: Vec<u64>,
    /// `(name, child)` entries of every node.
    pub entries: Vec<(u32, u32)>,
    /// Node keys.
    pub keys: Vec<NodeKey>,
    /// Entry names.
    pub names: Vec<String>,
    /// `(parent dir, name, dir)`, sorted by `(parent, name)`.
    pub dirs: Vec<(u32, u32, u32)>,
    /// `(dir, name, path)`, sorted by `(dir, name)`.
    pub files: Vec<(u32, u32, u32)>,
    /// Root node per ref.
    pub roots: Vec<u32>,
    /// Full path strings, sorted (index = path id).
    pub paths: Vec<String>,
    /// Docs that occur per repo.
    pub repo_docs: Vec<RoaringBitmap>,
    /// Indexed occurrences (the expansion's size).
    pub occurrences: u64,
}

impl Catalog {
    fn node_entries(&self, node: u32) -> &[(u32, u32)] {
        let a = self.node_index[node as usize] as usize;
        let b = self.node_index[node as usize + 1] as usize;
        &self.entries[a..b]
    }

    /// Enumerate unique `(node, dir)` placements from the roots, naming dirs
    /// and files in first-seen order, then rank paths bytewise.
    fn build_path_index(&mut self) -> Result<()> {
        let mut dir_idx: HashMap<(u32, u32), u32> = HashMap::new();
        let mut dir_path: Vec<String> = vec![String::new()];
        let mut file_idx: HashMap<(u32, u32), u32> = HashMap::new();
        let mut file_path: Vec<String> = Vec::new();
        let mut seen: HashSet<(u32, u32)> = HashSet::new();
        let mut stack: Vec<(u32, u32)> = Vec::new();
        for &root in &self.roots {
            if root == NO_NODE || !seen.insert((root, 0)) {
                continue;
            }
            stack.push((root, 0));
            while let Some((node, dir)) = stack.pop() {
                // Reverse, so the stack visits entries in tree order.
                for &(name, c) in self.node_entries(node).iter().rev() {
                    if c & TREE_BIT != 0 {
                        let next = dir_path.len() as u32;
                        let d = *dir_idx.entry((dir, name)).or_insert_with(|| {
                            dir_path.push(format!(
                                "{}{}/",
                                dir_path[dir as usize], self.names[name as usize]
                            ));
                            next
                        });
                        if seen.insert((c & !TREE_BIT, d)) {
                            stack.push((c & !TREE_BIT, d));
                        }
                    } else {
                        let next = file_path.len() as u32;
                        file_idx.entry((dir, name)).or_insert_with(|| {
                            file_path.push(format!(
                                "{}{}",
                                dir_path[dir as usize], self.names[name as usize]
                            ));
                            next
                        });
                    }
                }
            }
        }
        let mut order: Vec<u32> = (0..file_path.len() as u32).collect();
        order.sort_by(|&a, &b| file_path[a as usize].cmp(&file_path[b as usize]));
        let mut rank = vec![0u32; order.len()];
        for (r, &f) in order.iter().enumerate() {
            rank[f as usize] = r as u32;
        }
        let mut file_path: Vec<Option<String>> = file_path.into_iter().map(Some).collect();
        self.paths = order
            .iter()
            .map(|&f| file_path[f as usize].take().unwrap_or_default())
            .collect();
        self.dirs = dir_idx.into_iter().map(|((p, n), d)| (p, n, d)).collect();
        self.dirs.sort_unstable();
        self.files = file_idx
            .into_iter()
            .map(|((d, n), f)| (d, n, rank[f as usize]))
            .collect();
        self.files.sort_unstable();
        Ok(())
    }

    /// Per repo, OR the docs of every node reachable from its refs (each
    /// node once per repo), so a node first built in another repo or ref
    /// still counts for this one.
    fn build_repo_docs(&mut self, ref_repo: &[u32]) -> Result<()> {
        let mut stamp = vec![u32::MAX; self.keys.len()];
        let mut by_repo: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (r, &root) in self.roots.iter().enumerate() {
            if root != NO_NODE {
                by_repo.entry(ref_repo[r]).or_default().push(root);
            }
        }
        for (repo, roots) in by_repo {
            let bm = self
                .repo_docs
                .get_mut(repo as usize)
                .context("ref of unknown repo")?;
            let mut stack = Vec::new();
            for root in roots {
                if stamp[root as usize] != repo {
                    stamp[root as usize] = repo;
                    stack.push(root);
                }
            }
            while let Some(node) = stack.pop() {
                let a = self.node_index[node as usize] as usize;
                let b = self.node_index[node as usize + 1] as usize;
                for &(_, c) in &self.entries[a..b] {
                    if c & TREE_BIT == 0 {
                        bm.insert(c);
                    } else {
                        let c = c & !TREE_BIT;
                        if stamp[c as usize] != repo {
                            stamp[c as usize] = repo;
                            stack.push(c);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Indexed files below each node, summed over the refs' roots.
    fn count_occurrences(&self) -> Result<u64> {
        let per_node = subtree_sums(self.keys.len(), |n| self.node_entries(n), |_| 1)?;
        Ok(self
            .roots
            .iter()
            .filter(|&&r| r != NO_NODE)
            .map(|&r| per_node[r as usize])
            .sum())
    }

    /// The section payloads, in [`crate::format`] order.
    pub fn encode(&self) -> CatalogSections {
        let mut s = CatalogSections::default();
        for &o in &self.node_index {
            s.node_index.extend_from_slice(&o.to_le_bytes());
        }
        s.entries.reserve(self.entries.len() * ENTRY_LEN);
        for &(name, c) in &self.entries {
            s.entries.extend_from_slice(&name.to_le_bytes());
            s.entries.extend_from_slice(&c.to_le_bytes());
        }
        for k in &self.keys {
            s.keys.push(k.algo);
            s.keys.extend_from_slice(&k.oid);
        }
        s.names
            .extend_from_slice(&(self.names.len() as u32).to_le_bytes());
        let mut off = 0u32;
        for n in &self.names {
            s.names.extend_from_slice(&off.to_le_bytes());
            off += n.len() as u32;
        }
        s.names.extend_from_slice(&off.to_le_bytes());
        for n in &self.names {
            s.names.extend_from_slice(n.as_bytes());
        }
        for (table, out) in [(&self.dirs, &mut s.dirs), (&self.files, &mut s.files)] {
            for &(a, b, c) in table {
                out.extend_from_slice(&a.to_le_bytes());
                out.extend_from_slice(&b.to_le_bytes());
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
        for &r in &self.roots {
            s.ref_roots.extend_from_slice(&r.to_le_bytes());
        }
        s
    }
}

/// Encoded catalog sections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogSections {
    /// [`crate::format::SectionKind::CatNodeIndex`].
    pub node_index: Vec<u8>,
    /// [`crate::format::SectionKind::CatEntries`].
    pub entries: Vec<u8>,
    /// [`crate::format::SectionKind::CatNodeKeys`].
    pub keys: Vec<u8>,
    /// [`crate::format::SectionKind::CatNames`].
    pub names: Vec<u8>,
    /// [`crate::format::SectionKind::CatDirs`].
    pub dirs: Vec<u8>,
    /// [`crate::format::SectionKind::CatFiles`].
    pub files: Vec<u8>,
    /// [`crate::format::SectionKind::CatRefRoots`].
    pub ref_roots: Vec<u8>,
}

/// Sum `leaf(doc)` over every indexed file below each node (post-order,
/// iterative). Returns one total per node.
fn subtree_sums<'a, E, L>(n_nodes: usize, entries: E, leaf: L) -> Result<Vec<u64>>
where
    E: Fn(u32) -> &'a [(u32, u32)],
    L: Fn(u32) -> u64,
{
    let mut sum = vec![0u64; n_nodes];
    let mut state = vec![0u8; n_nodes];
    for start in 0..n_nodes {
        if state[start] != 0 {
            continue;
        }
        state[start] = 1;
        let mut stack = vec![(start as u32, 0usize)];
        while let Some((v, i)) = stack.pop() {
            let es = entries(v);
            if i < es.len() {
                stack.push((v, i + 1));
                let c = es[i].1;
                if c & TREE_BIT != 0 {
                    let c = c & !TREE_BIT;
                    match state[c as usize] {
                        0 => {
                            state[c as usize] = 1;
                            stack.push((c, 0));
                        }
                        1 => bail!("tree cycle at node {c}"),
                        _ => {}
                    }
                }
            } else {
                let mut t = 0u64;
                for &(_, c) in es {
                    t += if c & TREE_BIT == 0 {
                        leaf(c)
                    } else {
                        sum[(c & !TREE_BIT) as usize]
                    };
                }
                sum[v as usize] = t;
                state[v as usize] = 2;
            }
        }
    }
    Ok(sum)
}

/// The catalog of an open index: sections read in place, plus the upward
/// links built on first use.
#[derive(Debug)]
pub struct CatalogView<'a> {
    node_index: &'a [u8],
    entries: &'a [u8],
    keys: &'a [u8],
    names_off: &'a [u8],
    names: &'a [u8],
    dirs: &'a [u8],
    files: &'a [u8],
    roots: &'a [u8],
    n_nodes: u32,
    n_names: u32,
    up: &'a Upward,
}

/// Upward links: who points at each doc and node, and which refs each node
/// roots. CSR arrays over `(node, name)` parent entries.
#[derive(Debug, Default)]
pub struct Upward {
    doc_at: Vec<u64>,
    doc_parents: Vec<(u32, u32)>,
    node_at: Vec<u64>,
    node_parents: Vec<(u32, u32)>,
    root_at: Vec<u32>,
    root_refs: Vec<u32>,
}

/// Byte ranges of the catalog sections in the index file.
#[derive(Debug, Clone)]
pub struct CatalogRanges {
    /// CatNodeIndex.
    pub node_index: Range<usize>,
    /// CatEntries.
    pub entries: Range<usize>,
    /// CatNodeKeys.
    pub keys: Range<usize>,
    /// CatNames.
    pub names: Range<usize>,
    /// CatDirs.
    pub dirs: Range<usize>,
    /// CatFiles.
    pub files: Range<usize>,
    /// CatRefRoots.
    pub ref_roots: Range<usize>,
}

impl CatalogRanges {
    /// Check the sections' shapes against each other and the counts the
    /// rest of the index gives; returns `(n_nodes, n_names)`.
    pub fn validate(&self, main: &[u8], n_refs: usize, n_paths: usize) -> Result<(u32, u32)> {
        let ni = &main[self.node_index.clone()];
        ensure!(ni.len() % 8 == 0 && ni.len() >= 8, "bad catalog node index");
        let n_nodes = u32::try_from(ni.len() / 8 - 1).context("node count")?;
        ensure!(n_nodes & TREE_BIT == 0, "too many catalog nodes");
        let entries = &main[self.entries.clone()];
        ensure!(entries.len() % ENTRY_LEN == 0, "bad catalog entries");
        ensure!(
            read_u64(ni, 0)? == 0
                && read_u64(ni, ni.len() - 8)? == (entries.len() / ENTRY_LEN) as u64,
            "catalog node index does not cover the entries"
        );
        ensure!(
            self.keys.len() == n_nodes as usize * KEY_LEN,
            "bad catalog node keys"
        );
        let names = &main[self.names.clone()];
        let n_names = read_u32(names, 0)?;
        let strings_at = 4 + (n_names as usize + 1) * 4;
        ensure!(names.len() >= strings_at, "bad catalog names");
        ensure!(
            read_u32(names, strings_at - 4)? as usize == names.len() - strings_at,
            "catalog names do not cover their bytes"
        );
        ensure!(
            self.dirs.len() % TRIPLE_LEN == 0 && self.files.len() % TRIPLE_LEN == 0,
            "bad catalog path index"
        );
        ensure!(
            self.files.len() / TRIPLE_LEN == n_paths,
            "catalog file count does not match the path table"
        );
        ensure!(
            self.ref_roots.len() == n_refs * 4,
            "catalog has a root per ref"
        );
        Ok((n_nodes, n_names))
    }
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

impl<'a> CatalogView<'a> {
    /// A view over validated sections.
    pub fn new(main: &'a [u8], r: &CatalogRanges, n_nodes: u32, up: &'a Upward) -> Result<Self> {
        let names = &main[r.names.clone()];
        let n_names = read_u32(names, 0)?;
        let strings_at = 4 + (n_names as usize + 1) * 4;
        Ok(CatalogView {
            node_index: &main[r.node_index.clone()],
            entries: &main[r.entries.clone()],
            keys: &main[r.keys.clone()],
            names_off: &names[4..strings_at],
            names: &names[strings_at..],
            dirs: &main[r.dirs.clone()],
            files: &main[r.files.clone()],
            roots: &main[r.ref_roots.clone()],
            n_nodes,
            n_names,
            up,
        })
    }

    /// Number of nodes.
    pub fn n_nodes(&self) -> u32 {
        self.n_nodes
    }

    /// Number of refs.
    pub fn n_refs(&self) -> u32 {
        (self.roots.len() / 4) as u32
    }

    /// Root node of a ref ([`NO_NODE`] if it has nothing indexed).
    pub fn root(&self, rf: u32) -> u32 {
        u32_at(self.roots, rf as usize * 4)
    }

    /// The key of a node.
    pub fn key(&self, node: u32) -> NodeKey {
        let at = node as usize * KEY_LEN;
        let mut oid = [0u8; 32];
        oid.copy_from_slice(&self.keys[at + 1..at + KEY_LEN]);
        NodeKey {
            algo: self.keys[at],
            oid,
        }
    }

    /// The entries of a node, as `(name, child)`.
    pub fn entries(&self, node: u32) -> Result<impl Iterator<Item = (u32, u32)> + 'a> {
        ensure!(node < self.n_nodes, "node {node} out of range");
        let a = read_u64(self.node_index, node as usize * 8)? as usize;
        let b = read_u64(self.node_index, node as usize * 8 + 8)? as usize;
        ensure!(
            a <= b && b * ENTRY_LEN <= self.entries.len(),
            "catalog node {node} entries out of range"
        );
        let e = &self.entries[a * ENTRY_LEN..b * ENTRY_LEN];
        Ok(e.chunks_exact(ENTRY_LEN)
            .map(|c| (u32_at(c, 0), u32_at(c, 4))))
    }

    /// An entry name.
    pub fn name(&self, name: u32) -> Result<&'a str> {
        ensure!(name < self.n_names, "name {name} out of range");
        let a = u32_at(self.names_off, name as usize * 4) as usize;
        let b = u32_at(self.names_off, name as usize * 4 + 4) as usize;
        let s = self.names.get(a..b).context("name out of range")?;
        std::str::from_utf8(s).context("catalog name is not UTF-8")
    }

    fn find(table: &[u8], a: u32, b: u32) -> Option<u32> {
        Self::find_in(table, 0..table.len() / TRIPLE_LEN, a, b)
    }

    fn find_in(table: &[u8], at: Range<usize>, a: u32, b: u32) -> Option<u32> {
        let (mut lo, mut hi) = (at.start, at.end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = mid * TRIPLE_LEN;
            let k = (u32_at(table, at), u32_at(table, at + 4));
            match k.cmp(&(a, b)) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(u32_at(table, at + 8)),
            }
        }
        None
    }

    /// The dir `name` inside `dir`.
    pub fn dir_child(&self, dir: u32, name: u32) -> Option<u32> {
        Self::find(self.dirs, dir, name)
    }

    /// The path id of file `name` inside `dir`.
    pub fn file(&self, dir: u32, name: u32) -> Option<u32> {
        Self::find(self.files, dir, name)
    }

    /// The part of the file table that holds the files of `dir`.
    pub(crate) fn files_of(&self, dir: u32) -> Range<usize> {
        // The first record at or past `(dir, 0)`.
        let first = |dir: u32| {
            let (mut lo, mut hi) = (0usize, self.files.len() / TRIPLE_LEN);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if u32_at(self.files, mid * TRIPLE_LEN) < dir {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo
        };
        first(dir)..first(dir.saturating_add(1))
    }

    /// [`CatalogView::file`] within `at` ([`CatalogView::files_of`]).
    pub(crate) fn file_in(&self, at: Range<usize>, dir: u32, name: u32) -> Option<u32> {
        Self::find_in(self.files, at, dir, name)
    }

    /// Upward links.
    pub fn upward(&self) -> &'a Upward {
        self.up
    }
}

impl Upward {
    /// Build the upward links of a catalog over `n_docs` docs.
    pub fn build(
        main: &[u8],
        r: &CatalogRanges,
        n_nodes: u32,
        n_docs: u32,
        n_refs: u32,
    ) -> Result<Upward> {
        let ni = &main[r.node_index.clone()];
        let entries = &main[r.entries.clone()];
        let roots = &main[r.ref_roots.clone()];
        let mut doc_deg = vec![0u64; n_docs as usize + 1];
        let mut node_deg = vec![0u64; n_nodes as usize + 1];
        let mut root_deg = vec![0u32; n_nodes as usize + 1];
        let n_entries = entries.len() / ENTRY_LEN;
        for i in 0..n_entries {
            let c = u32_at(entries, i * ENTRY_LEN + 4);
            if c & TREE_BIT == 0 {
                ensure!(c < n_docs, "catalog entry for unknown doc {c}");
                doc_deg[c as usize + 1] += 1;
            } else {
                let c = c & !TREE_BIT;
                ensure!(c < n_nodes, "catalog entry for unknown node {c}");
                node_deg[c as usize + 1] += 1;
            }
        }
        for rf in 0..n_refs {
            let root = u32_at(roots, rf as usize * 4);
            if root != NO_NODE {
                ensure!(root < n_nodes, "ref {rf} has an unknown root {root}");
                root_deg[root as usize + 1] += 1;
            }
        }
        for i in 1..doc_deg.len() {
            doc_deg[i] += doc_deg[i - 1];
        }
        for i in 1..node_deg.len() {
            node_deg[i] += node_deg[i - 1];
        }
        for i in 1..root_deg.len() {
            root_deg[i] += root_deg[i - 1];
        }
        let mut up = Upward {
            doc_parents: vec![(0, 0); *doc_deg.last().unwrap_or(&0) as usize],
            node_parents: vec![(0, 0); *node_deg.last().unwrap_or(&0) as usize],
            root_refs: vec![0; *root_deg.last().unwrap_or(&0) as usize],
            doc_at: doc_deg,
            node_at: node_deg,
            root_at: root_deg,
        };
        let mut doc_fill = up.doc_at.clone();
        let mut node_fill = up.node_at.clone();
        for p in 0..n_nodes {
            let a = read_u64(ni, p as usize * 8)? as usize;
            let b = read_u64(ni, p as usize * 8 + 8)? as usize;
            ensure!(a <= b && b <= n_entries, "catalog node {p} out of range");
            for i in a..b {
                let name = u32_at(entries, i * ENTRY_LEN);
                let c = u32_at(entries, i * ENTRY_LEN + 4);
                if c & TREE_BIT == 0 {
                    let at = &mut doc_fill[c as usize];
                    up.doc_parents[*at as usize] = (p, name);
                    *at += 1;
                } else {
                    let at = &mut node_fill[(c & !TREE_BIT) as usize];
                    up.node_parents[*at as usize] = (p, name);
                    *at += 1;
                }
            }
        }
        let mut root_fill = up.root_at.clone();
        for rf in 0..n_refs {
            let root = u32_at(roots, rf as usize * 4);
            if root != NO_NODE {
                let at = &mut root_fill[root as usize];
                up.root_refs[*at as usize] = rf;
                *at += 1;
            }
        }
        Ok(up)
    }

    /// Number of docs.
    pub(crate) fn n_docs(&self) -> u32 {
        (self.doc_at.len() - 1) as u32
    }

    pub(crate) fn doc_parents(&self, doc: u32) -> &[(u32, u32)] {
        let a = self.doc_at[doc as usize] as usize;
        let b = self.doc_at[doc as usize + 1] as usize;
        &self.doc_parents[a..b]
    }

    pub(crate) fn node_parents(&self, node: u32) -> &[(u32, u32)] {
        let a = self.node_at[node as usize] as usize;
        let b = self.node_at[node as usize + 1] as usize;
        &self.node_parents[a..b]
    }

    pub(crate) fn root_refs(&self, node: u32) -> &[u32] {
        let a = self.root_at[node as usize] as usize;
        let b = self.root_at[node as usize + 1] as usize;
        &self.root_refs[a..b]
    }
}

/// Expands docs to `(ref, path)` occurrences, memoizing each node's
/// placements `(ref, dir)`. Use one per query (or per batch of lookups).
#[derive(Debug)]
pub struct Expander<'a> {
    cat: CatalogView<'a>,
    memo: HashMap<u32, (usize, usize)>,
    arena: Vec<(u32, u32)>,
}

impl<'a> Expander<'a> {
    /// An expander over `cat`.
    pub fn new(cat: CatalogView<'a>) -> Self {
        Expander {
            cat,
            memo: HashMap::new(),
            arena: Vec::new(),
        }
    }

    /// Placements `(ref, dir)` of `node`, computed upward and memoized.
    fn placements(&mut self, node: u32) -> Result<(usize, usize)> {
        if let Some(&r) = self.memo.get(&node) {
            return Ok(r);
        }
        let up = self.cat.upward();
        let mut stack = vec![node];
        // Nodes waiting on their parents. One that is back on top while
        // still waiting is its own ancestor: a corrupt catalog.
        let mut waiting: HashSet<u32> = HashSet::new();
        while let Some(&v) = stack.last() {
            if self.memo.contains_key(&v) {
                stack.pop();
                continue;
            }
            let missing: Vec<u32> = up
                .node_parents(v)
                .iter()
                .map(|&(p, _)| p)
                .filter(|p| !self.memo.contains_key(p))
                .collect();
            if !missing.is_empty() {
                ensure!(waiting.insert(v), "tree cycle at node {v}");
                stack.extend(missing);
                continue;
            }
            stack.pop();
            let start = self.arena.len();
            for &rf in up.root_refs(v) {
                self.arena.push((rf, 0));
            }
            for &(p, name) in up.node_parents(v) {
                let (a, b) = self.memo[&p];
                for i in a..b {
                    let (rf, dir) = self.arena[i];
                    let d = self.cat.dir_child(dir, name).with_context(|| {
                        format!("catalog has no dir for node {v} under dir {dir}")
                    })?;
                    self.arena.push((rf, d));
                }
            }
            self.memo.insert(v, (start, self.arena.len()));
        }
        Ok(self.memo[&node])
    }

    /// Append the `(ref, path)` occurrences of `doc` to `out`, sorted by
    /// `(ref, path)`.
    pub fn occurrences(&mut self, doc: u32, out: &mut Vec<(u32, u32)>) -> Result<()> {
        let up = self.cat.upward();
        ensure!(
            (doc as usize) + 1 < up.doc_at.len(),
            "doc {doc} out of range"
        );
        let from = out.len();
        for &(node, name) in up.doc_parents(doc) {
            let (a, b) = self.placements(node)?;
            for i in a..b {
                let (rf, dir) = self.arena[i];
                let p = self
                    .cat
                    .file(dir, name)
                    .with_context(|| format!("catalog has no path for doc {doc} in dir {dir}"))?;
                out.push((rf, p));
            }
        }
        out[from..].sort_unstable();
        Ok(())
    }
}

/// What one ref costs in the catalog, in first-seen order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct RefCost {
    /// Ref index.
    pub ref_idx: u32,
    /// The first ref of its repo in index order.
    pub first_of_repo: bool,
    /// Indexed occurrences of the ref.
    pub occurrences: u64,
    /// Sum of the content bytes of those occurrences (per-ref bytes).
    pub per_ref_bytes: u64,
    /// Nodes first seen in this ref.
    pub new_nodes: u64,
    /// Catalog bytes this ref adds: its new nodes (key, index and entries),
    /// names, dirs, files and path strings, its root and its ref metadata.
    pub catalog_bytes: u64,
    /// What the flat (format 3/4) layout spent on it: 8 bytes per
    /// occurrence, plus its new path strings and its ref metadata.
    pub flat_bytes: u64,
}

/// Per-ref marginal catalog costs, refs in index order. `ref_meta_bytes(r)`
/// is the JSON size of ref r's metadata; `doc_len(d)` a doc's content
/// length; `path_len(p)` a path string's length.
pub fn ref_costs(
    cat: &CatalogView<'_>,
    ref_repo: &[u32],
    ref_meta_bytes: impl Fn(u32) -> u64,
    doc_len: impl Fn(u32) -> u64,
    path_len: impl Fn(u32) -> u64,
) -> Result<Vec<RefCost>> {
    let n_nodes = cat.n_nodes() as usize;
    let mut entries_of: Vec<Vec<(u32, u32)>> = Vec::with_capacity(n_nodes);
    for n in 0..n_nodes as u32 {
        entries_of.push(cat.entries(n)?.collect());
    }
    let counts = subtree_sums(n_nodes, |n| &entries_of[n as usize], |_| 1)?;
    let bytes = subtree_sums(n_nodes, |n| &entries_of[n as usize], &doc_len)?;
    let mut node_seen = vec![false; n_nodes];
    let mut name_seen = vec![false; cat.n_names as usize];
    let mut dir_seen: HashSet<u32> = HashSet::new();
    let mut path_seen: HashSet<u32> = HashSet::new();
    let mut placed: HashSet<(u32, u32)> = HashSet::new();
    let mut repo_seen: HashSet<u32> = HashSet::new();
    let mut out = Vec::with_capacity(ref_repo.len());
    for (rf, &repo) in ref_repo.iter().enumerate() {
        let rf = rf as u32;
        let root = cat.root(rf);
        let mut c = RefCost {
            ref_idx: rf,
            first_of_repo: repo_seen.insert(repo),
            ..RefCost::default()
        };
        c.catalog_bytes = 4 + ref_meta_bytes(rf);
        c.flat_bytes = ref_meta_bytes(rf);
        if root != NO_NODE {
            c.occurrences = counts[root as usize];
            c.per_ref_bytes = bytes[root as usize];
            c.flat_bytes += 8 * c.occurrences;
            let mut stack = Vec::new();
            if placed.insert((root, 0)) {
                stack.push((root, 0u32));
            }
            while let Some((node, dir)) = stack.pop() {
                let es = &entries_of[node as usize];
                if !node_seen[node as usize] {
                    node_seen[node as usize] = true;
                    c.new_nodes += 1;
                    c.catalog_bytes += (KEY_LEN + 8 + es.len() * ENTRY_LEN) as u64;
                    for &(name, _) in es {
                        if !name_seen[name as usize] {
                            name_seen[name as usize] = true;
                            c.catalog_bytes += 4 + cat.name(name)?.len() as u64;
                        }
                    }
                }
                for &(name, ch) in es {
                    if ch & TREE_BIT != 0 {
                        let d = cat.dir_child(dir, name).context("missing dir")?;
                        if dir_seen.insert(d) {
                            c.catalog_bytes += TRIPLE_LEN as u64;
                        }
                        if placed.insert((ch & !TREE_BIT, d)) {
                            stack.push((ch & !TREE_BIT, d));
                        }
                    } else {
                        let p = cat.file(dir, name).context("missing file")?;
                        if path_seen.insert(p) {
                            // The file record, plus the path string in the
                            // meta JSON (quotes and comma).
                            let s = path_len(p) + 3;
                            c.catalog_bytes += TRIPLE_LEN as u64 + s;
                            c.flat_bytes += s;
                        }
                    }
                }
            }
        }
        out.push(c);
    }
    Ok(out)
}
