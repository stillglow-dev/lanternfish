//! Places read as a stream.
//!
//! A *place* is one `(ref, path)` at which a doc stands. One doc can
//! have very many places, on every ref: a search must not hold them, and
//! must not hold (or be stopped by) places of refs its caller cannot see.
//! [`Places`] gives the places of a set of docs on a set of refs, and
//! nothing else, in canonical order (`(repo, ref name, path)`, bytewise),
//! one at a time.
//!
//! **How.** The tree nodes above the docs are marked, through the upward
//! links; of those, the nodes reached from the wanted refs are kept. Then
//! each ref is walked from its root through kept nodes only, in path order,
//! and merged with what its overlay adds.
//!
//! **Memory.** Two bits per tree node of the base; the entries that lead to
//! the docs in the directories on the way to the current place; a cache of
//! such entry lists of at most [`LISTS_KEPT`] entries; and what the overlay
//! adds to the current ref. Never a list of places.
//!
//! **Time.** Marking reads each link above the docs once, those from refs
//! that are not wanted included. The walk then reads kept nodes only, so it
//! depends on the wanted refs' content alone. [`Places::of_doc`] reads the
//! links above one doc once more, never once per place.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::{Context, Result, bail, ensure};
use roaring::RoaringBitmap;

use crate::catalog::{CatalogView, NO_NODE, TREE_BIT};
use crate::generation::{GDoc, GPath, Generation, LiveRef};

/// Entries of directory lists kept for the next ref that has the same
/// directory (8 bytes each).
pub const LISTS_KEPT: usize = 1 << 20;

/// A set of tree nodes.
#[derive(Debug)]
struct NodeSet(Vec<u64>);

impl NodeSet {
    fn new(n: u32) -> Self {
        NodeSet(vec![0; (n as usize).div_ceil(64)])
    }

    /// Whether `n` was not in the set before.
    fn insert(&mut self, n: u32) -> bool {
        let w = &mut self.0[n as usize / 64];
        let bit = 1u64 << (n % 64);
        let new = *w & bit == 0;
        *w |= bit;
        new
    }

    fn contains(&self, n: u32) -> bool {
        self.0[n as usize / 64] & (1u64 << (n % 64)) != 0
    }
}

/// One directory on the way to the current place.
#[derive(Debug)]
struct Frame {
    /// The wanted entries, in path order.
    list: Rc<[(u32, u32)]>,
    at: usize,
    dir: u32,
    /// The dir's part of the file table.
    files: std::ops::Range<usize>,
}

/// The base part of the walk: base refs, from their roots down.
#[derive(Debug)]
struct Down<'a> {
    cat: CatalogView<'a>,
    /// The nodes that lead to a wanted doc from a wanted ref (`None`:
    /// every node).
    nodes: Option<NodeSet>,
    lists: HashMap<u32, Rc<[(u32, u32)]>>,
    kept: usize,
    /// Most entries kept, of each kind of list ([`LISTS_KEPT`]).
    keep: usize,
    frames: Vec<Frame>,
}

impl<'a> Down<'a> {
    /// The walk over every doc.
    fn all(cat: CatalogView<'a>) -> Self {
        Down {
            cat,
            nodes: None,
            lists: HashMap::new(),
            kept: 0,
            keep: LISTS_KEPT,
            frames: Vec::new(),
        }
    }

    /// The walk to `docs` (ids past the base's are ignored) from `roots`.
    fn to(cat: CatalogView<'a>, docs: &RoaringBitmap, refs: &[u32]) -> Result<Self> {
        let up = cat.upward();
        let mut above = NodeSet::new(cat.n_nodes());
        let mut stack = Vec::new();
        for d in docs.iter().take_while(|&d| d < up.n_docs()) {
            for &(p, _) in up.doc_parents(d) {
                if above.insert(p) {
                    stack.push(p);
                }
            }
            while let Some(n) = stack.pop() {
                for &(p, _) in up.node_parents(n) {
                    if above.insert(p) {
                        stack.push(p);
                    }
                }
            }
        }
        let mut nodes = NodeSet::new(cat.n_nodes());
        for &r in refs {
            let root = cat.root(r);
            if root != NO_NODE && above.contains(root) && nodes.insert(root) {
                stack.push(root);
            }
        }
        while let Some(n) = stack.pop() {
            for (_, c) in cat.entries(n)? {
                if c & TREE_BIT != 0 {
                    let c = c & !TREE_BIT;
                    if above.contains(c) && nodes.insert(c) {
                        stack.push(c);
                    }
                }
            }
        }
        Ok(Down {
            nodes: Some(nodes),
            ..Down::all(cat)
        })
    }

    /// The entries of `node` that lead to a wanted doc, in path order: a
    /// directory sorts as its name with a `/`.
    fn list(&mut self, node: u32, docs: &RoaringBitmap) -> Result<Rc<[(u32, u32)]>> {
        if let Some(l) = self.lists.get(&node) {
            return Ok(l.clone());
        }
        let mut v: Vec<(u32, u32)> = Vec::new();
        for (name, c) in self.cat.entries(node)? {
            let wanted = match &self.nodes {
                None => true,
                Some(n) if c & TREE_BIT != 0 => n.contains(c & !TREE_BIT),
                Some(_) => docs.contains(c),
            };
            if wanted {
                v.push((name, c));
            }
        }
        // Git lists a tree in this order already; a catalog built from
        // plain lists of paths may not.
        let cat = &self.cat;
        let key = |&(name, c): &(u32, u32)| -> Result<(&'a [u8], bool)> {
            Ok((cat.name(name)?.as_bytes(), c & TREE_BIT != 0))
        };
        let mut keys = v.iter().map(key).collect::<Result<Vec<_>>>()?;
        let order = |a: &(&[u8], bool), b: &(&[u8], bool)| {
            let end = |x: &(&[u8], bool)| x.1.then_some(b'/');
            a.0.iter()
                .copied()
                .chain(end(a))
                .cmp(b.0.iter().copied().chain(end(b)))
        };
        if !keys.is_sorted_by(|a, b| order(a, b).is_le()) {
            let mut both: Vec<_> = keys.drain(..).zip(v).collect();
            both.sort_by(|a, b| order(&a.0, &b.0));
            v = both.into_iter().map(|(_, e)| e).collect();
        }
        let l: Rc<[(u32, u32)]> = v.into();
        // The map's own cost counts as a few entries.
        let len = l.len() + 8;
        if self.kept + len <= self.keep {
            self.kept += len;
            self.lists.insert(node, l.clone());
        }
        Ok(l)
    }

    fn enter(&mut self, node: u32, dir: u32, docs: &RoaringBitmap) -> Result<()> {
        ensure!(
            self.frames.len() <= self.cat.n_nodes() as usize,
            "tree cycle at node {node}"
        );
        let list = self.list(node, docs)?;
        let files = self.cat.files_of(dir);
        self.frames.push(Frame {
            list,
            at: 0,
            dir,
            files,
        });
        Ok(())
    }

    fn keeps(&self, node: u32) -> bool {
        self.nodes.as_ref().is_none_or(|n| n.contains(node))
    }

    /// Whether base ref `b` leads to a wanted doc.
    fn leads(&self, b: u32) -> bool {
        let root = self.cat.root(b);
        root != NO_NODE && self.keeps(root)
    }

    /// Start on base ref `b`.
    fn start(&mut self, b: u32, docs: &RoaringBitmap) -> Result<()> {
        self.frames.clear();
        if self.leads(b) {
            self.enter(self.cat.root(b), 0, docs)?;
        }
        Ok(())
    }

    /// The next `(path, doc)` of the ref.
    fn next(&mut self, docs: &RoaringBitmap) -> Result<Option<(u32, u32)>> {
        while let Some(f) = self.frames.last_mut() {
            let Some(&(name, c)) = f.list.get(f.at) else {
                self.frames.pop();
                continue;
            };
            f.at += 1;
            let dir = f.dir;
            if c & TREE_BIT == 0 {
                let p = self
                    .cat
                    .file_in(f.files.clone(), dir, name)
                    .with_context(|| format!("catalog has no path for doc {c} in dir {dir}"))?;
                return Ok(Some((p, c)));
            }
            let node = c & !TREE_BIT;
            let d = self
                .cat
                .dir_child(dir, name)
                .with_context(|| format!("catalog has no dir for node {node} under dir {dir}"))?;
            self.enter(node, d, docs)?;
        }
        Ok(None)
    }
}

/// What stands above a kept node.
#[derive(Debug)]
struct Above {
    /// Its kept parents, with its name in each.
    parents: Vec<(u32, u32)>,
    /// The wanted live refs whose base part has it as the root, with what
    /// each buries.
    readers: Vec<(LiveRef, Option<u32>)>,
}

/// The places of a set of docs on a set of live refs. See the module docs.
#[derive(Debug)]
pub struct Places<'a> {
    g: &'a Generation,
    docs: RoaringBitmap,
    refs: RoaringBitmap,
    /// The refs in canonical order.
    order: Vec<LiveRef>,
    /// The ref being walked is `order[at - 1]`.
    at: usize,
    down: Down<'a>,
    /// What is left of the current ref: its next base place, and its adds
    /// (`(path rank, path, doc)`, in reverse).
    base: Option<(u32, GPath, GDoc)>,
    adds: Vec<(u32, GPath, GDoc)>,
    tomb: Option<u32>,
    last: Option<GPath>,
    /// [`Places::above`] of nodes looked at, and their entries together
    /// (at most [`LISTS_KEPT`]).
    above: RefCell<(HashMap<u32, Rc<Above>>, usize)>,
}

impl<'a> Places<'a> {
    pub(crate) fn new(
        g: &'a Generation,
        docs: &RoaringBitmap,
        refs: &RoaringBitmap,
    ) -> Result<Self> {
        if let Some(max) = refs.max() {
            ensure!(
                (max as usize) < g.live_refs().len(),
                "live ref {max} out of range"
            );
        }
        let mut order: Vec<LiveRef> = refs.iter().collect();
        order.sort_unstable_by_key(|&s| g.ref_rank(s));
        let base: Vec<u32> = order.iter().filter_map(|&s| g.base_of(s).0).collect();
        Ok(Places {
            g,
            down: Down::to(g.base_index().catalog()?, docs, &base)?,
            docs: docs.clone(),
            refs: refs.clone(),
            order,
            at: 0,
            base: None,
            adds: Vec::new(),
            tomb: None,
            last: None,
            above: RefCell::default(),
        })
    }

    fn step_base(&mut self) -> Result<()> {
        self.base = None;
        while let Some((p, d)) = self.down.next(&self.docs)? {
            if self.tomb.is_some_and(|t| self.g.buried(t, p)) {
                continue;
            }
            self.base = Some((self.g.path_rank(p)?, p, d));
            break;
        }
        Ok(())
    }

    /// The next place, in canonical order.
    ///
    /// The same `(ref, path)` twice is an error (the overlay is
    /// inconsistent), never merged silently.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(LiveRef, GPath, GDoc)>> {
        loop {
            let take_base = match (&self.base, self.adds.last()) {
                (Some(b), Some(a)) => b.0 <= a.0,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => {
                    let Some(&s) = self.order.get(self.at) else {
                        return Ok(None);
                    };
                    self.at += 1;
                    self.last = None;
                    let (b, tomb) = self.g.base_of(s);
                    self.tomb = tomb;
                    for &(p, d) in self.g.adds_on(s) {
                        if self.docs.contains(d) {
                            self.adds.push((self.g.path_rank(p)?, p, d));
                        }
                    }
                    self.adds.sort_unstable_by(|a, b| b.cmp(a));
                    if let Some(b) = b {
                        self.down.start(b, &self.docs)?;
                        self.step_base()?;
                    }
                    continue;
                }
            };
            let got = if take_base {
                let got = self.base;
                self.step_base()?;
                got
            } else {
                self.adds.pop()
            };
            let Some((_, p, d)) = got else { continue };
            let s = self.order[self.at - 1];
            if self.last.replace(p) == Some(p) {
                let lr = &self.g.live_refs()[s as usize];
                bail!(
                    "snapshot lists {} {} {} twice (overlay is inconsistent)",
                    lr.repo,
                    lr.name,
                    self.g.path(p)?
                );
            }
            return Ok(Some((s, p, d)));
        }
    }

    /// The refs with more places than [`Places::next`] gave so far, in
    /// canonical order.
    ///
    /// Exactly those: the base part of a ref can be another ref's tree,
    /// which leads to docs that this one does not have. So for a ref that
    /// buries paths it is walked up to the first place that is left, past
    /// at most as many as the ref buries.
    pub fn rest(&mut self) -> Result<Vec<LiveRef>> {
        let mut v = Vec::new();
        if self.base.is_some() || !self.adds.is_empty() {
            v.push(self.order[self.at - 1]);
        }
        let here = std::mem::take(&mut self.down.frames);
        for i in self.at..self.order.len() {
            let s = self.order[i];
            let mut adds = self.g.adds_on(s).iter();
            if adds.any(|&(_, d)| self.docs.contains(d)) || self.base_left(s)? {
                v.push(s);
            }
        }
        self.down.frames = here;
        Ok(v)
    }

    /// Whether the base part of `s` has a place. Leaves the walk elsewhere.
    fn base_left(&mut self, s: LiveRef) -> Result<bool> {
        let (Some(b), tomb) = self.g.base_of(s) else {
            return Ok(false);
        };
        let Some(t) = tomb else {
            return Ok(self.down.leads(b));
        };
        self.down.start(b, &self.docs)?;
        while let Some((p, _)) = self.down.next(&self.docs)? {
            if !self.g.buried(t, p) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What stands above kept node `n`. The links lead to every ref's
    /// trees: those that are not wanted are read once, not at each place.
    fn above(&self, n: u32) -> Rc<Above> {
        let mut kept = self.above.borrow_mut();
        if let Some(a) = kept.0.get(&n) {
            return a.clone();
        }
        let up = self.down.cat.upward();
        let a = Rc::new(Above {
            parents: up
                .node_parents(n)
                .iter()
                .copied()
                .filter(|&(p, _)| self.down.keeps(p))
                .collect(),
            readers: up
                .root_refs(n)
                .iter()
                .flat_map(|&b| self.g.readers_of(b).iter().copied())
                .filter(|(s, _)| self.refs.contains(*s))
                .collect(),
        });
        // The map's own cost counts as a few entries.
        let len = a.parents.len() + a.readers.len() + 8;
        if kept.1 + len > self.down.keep {
            *kept = Default::default();
        }
        kept.1 += len;
        kept.0.insert(n, a.clone());
        a
    }

    /// [`Places::of_doc`] in the base.
    fn up(&self, doc: GDoc, f: &mut dyn FnMut(LiveRef, GPath) -> Result<bool>) -> Result<bool> {
        let cat = &self.down.cat;
        // The way up: each node, and the next of its parents to try. And
        // the names on it, from the doc's.
        let mut way: Vec<(Rc<Above>, usize)> = Vec::new();
        let mut names: Vec<u32> = Vec::new();
        for &(first, name) in cat.upward().doc_parents(doc) {
            if !self.down.keeps(first) {
                continue;
            }
            names.push(name);
            way.push((self.above(first), 0));
            while let Some((node, at)) = way.last_mut() {
                if *at == 0 && !node.readers.is_empty() {
                    let mut dir = 0;
                    for &n in names[1..].iter().rev() {
                        dir = cat.dir_child(dir, n).with_context(|| {
                            format!("catalog has no dir above doc {doc} under dir {dir}")
                        })?;
                    }
                    let p = cat.file(dir, names[0]).with_context(|| {
                        format!("catalog has no path for doc {doc} in dir {dir}")
                    })?;
                    for &(s, t) in &node.readers {
                        if !t.is_some_and(|t| self.g.buried(t, p)) && !f(s, p)? {
                            return Ok(false);
                        }
                    }
                }
                let Some(&(p, name)) = node.parents.get(*at) else {
                    way.pop();
                    names.pop();
                    continue;
                };
                *at += 1;
                ensure!(
                    way.len() <= cat.n_nodes() as usize,
                    "tree cycle above doc {doc}"
                );
                names.push(name);
                way.push((self.above(p), 0));
            }
        }
        Ok(true)
    }

    /// Every place of `doc` (one of the docs) on the refs, wherever
    /// [`Places::next`] is, in no particular order, until `f` answers false
    /// (then so does this). Nothing is held.
    pub fn of_doc(
        &self,
        doc: GDoc,
        f: &mut dyn FnMut(LiveRef, GPath) -> Result<bool>,
    ) -> Result<bool> {
        ensure!(
            self.docs.contains(doc),
            "doc {doc} is not one of the walk's"
        );
        if doc < self.g.n_base_docs() && !self.up(doc, f)? {
            return Ok(false);
        }
        for &(s, p) in self.g.adds_of(doc)? {
            if self.refs.contains(s) && !f(s, p)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Generation {
    /// The places of `docs` on `refs`, as a stream.
    pub fn places(&self, docs: &RoaringBitmap, refs: &RoaringBitmap) -> Result<Places<'_>> {
        Places::new(self, docs, refs)
    }

    /// The live refs that hold `doc`, whoever may see them.
    pub fn refs_of_doc(&self, doc: GDoc) -> Result<RoaringBitmap> {
        let mut out = RoaringBitmap::new();
        if doc < self.n_base_docs() {
            let cat = self.base_index().catalog()?;
            let up = cat.upward();
            let mut seen = RoaringBitmap::new();
            let mut stack: Vec<u32> = Vec::new();
            for &(p, _) in up.doc_parents(doc) {
                if seen.insert(p) {
                    stack.push(p);
                }
            }
            while let Some(n) = stack.pop() {
                for &b in up.root_refs(n) {
                    for &(s, t) in self.readers_of(b) {
                        if t.is_none() || !self.gone(s)?.contains(doc) {
                            out.insert(s);
                        }
                    }
                }
                for &(p, _) in up.node_parents(n) {
                    if seen.insert(p) {
                        stack.push(p);
                    }
                }
            }
        }
        out.extend(self.adds_of(doc)?.iter().map(|&(s, _)| s));
        Ok(out)
    }

    /// Of the docs at the paths `tomb` buries on base ref `b`, those that
    /// stand at no other path of it.
    pub(crate) fn left_only_buried(&self, b: u32, tomb: u32) -> Result<RoaringBitmap> {
        let n = self.buried_len(tomb);
        let mut gone = RoaringBitmap::new();
        if n <= LOOKUPS {
            for p in self.buried_paths(tomb) {
                if let Some(d) = self.base_lookup(b, self.path(p)?)? {
                    gone.insert(d);
                }
            }
        } else {
            // Looking each path up reads its whole directories every time:
            // read the ref once instead.
            let mut all = Down::all(self.base_index().catalog()?);
            all.start(b, &gone)?;
            while let Some((p, d)) = all.next(&RoaringBitmap::new())? {
                if self.buried(tomb, p) {
                    gone.insert(d);
                }
            }
        }
        if gone.is_empty() {
            return Ok(gone);
        }
        let docs = gone.clone();
        let mut walk = Down::to(self.base_index().catalog()?, &docs, &[b])?;
        walk.start(b, &docs)?;
        while let Some((p, d)) = walk.next(&docs)? {
            if !self.buried(tomb, p) && gone.remove(d) && gone.is_empty() {
                break;
            }
        }
        Ok(gone)
    }
}

/// Buried paths that are looked up one by one.
const LOOKUPS: usize = 256;

#[cfg(test)]
mod tests {
    use lanternfish_core::{Engine, fixtures};

    use super::*;
    use crate::SpikeEngine;
    use crate::generation::SegmentCache;

    fn generation(dir: &std::path::Path) -> Generation {
        let m = fixtures::build(&dir.join("fixtures")).unwrap();
        let idx = dir.join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        Generation::open_current(&idx, &SegmentCache::new()).unwrap()
    }

    /// The lists that are kept only save time.
    #[test]
    fn the_lists_kept_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let g = generation(dir.path());
        let docs: RoaringBitmap = (0..g.n_docs()).collect();
        let refs: RoaringBitmap = (0..g.live_refs().len() as u32).collect();
        let walk = |keep: usize| {
            let mut places = g.places(&docs, &refs).unwrap();
            places.down.keep = keep;
            let mut all = Vec::new();
            while let Some(p) = places.next().unwrap() {
                all.push(p);
                let d = p.2;
                places
                    .of_doc(d, &mut |s, p| {
                        all.push((s, p, d));
                        Ok(true)
                    })
                    .unwrap();
                let size = |len: usize| len + 8;
                let lists: usize = places.down.lists.values().map(|l| size(l.len())).sum();
                assert!(lists == places.down.kept && lists <= keep, "{lists}");
                let above = places.above.borrow();
                let above = above.0.values();
                let above = above.map(|a| size(a.parents.len() + a.readers.len()));
                // One is always kept, whatever its size.
                let above: Vec<usize> = above.collect();
                assert!(above.len() <= 1 || above.iter().sum::<usize>() <= keep);
            }
            (all, places.down.lists.len())
        };
        let (all, lists) = walk(LISTS_KEPT);
        let (same, fewer) = walk(40);
        assert_eq!(all, same);
        assert!(0 < fewer && fewer < lists, "{fewer} of {lists}");
    }

    /// An overlay that adds a file where the base part of the ref has one
    /// is broken: refused, not read as one place.
    #[test]
    fn a_path_twice_on_a_ref_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut g = generation(dir.path());
        let docs: RoaringBitmap = (0..g.n_docs()).collect();
        let refs = RoaringBitmap::from([0]);
        let first = g.places(&docs, &refs).unwrap().next().unwrap().unwrap();
        g.add_for_test(first.0, first.1, first.2);
        let mut places = g.places(&docs, &refs).unwrap();
        assert_eq!(places.next().unwrap(), Some(first));
        let e = places.next().unwrap_err().to_string();
        assert!(e.contains("twice (overlay is inconsistent)"), "{e}");
    }
}
