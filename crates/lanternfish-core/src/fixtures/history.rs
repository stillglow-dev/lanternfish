//! A bare repository with real history, for the history walker's tests,
//! its oracle (`lanternfish_oracle::history`) and, from S2, the server's
//! history leak tests (`design/history.md` §8).
//!
//! Built with plumbing only (`hash-object`, `mktree`, `commit-tree`,
//! `update-ref`) and fixed dates, so every build of the visible history
//! has the same commit ids: two builds that differ only in their hidden
//! refs ([`Hidden`]) can be compared byte for byte.
//!
//! The visible refs are `refs/heads/main` and the lightweight tag
//! `refs/tags/v1`. Main's history has: a root commit; 40 edits by two
//! authors with `Signed-off-by:` trailers, some touching a binary file and
//! a non-ASCII path; a side branch of three commits merged in; a
//! whole-file rename (`src/a.rs` to `src/b.rs`); a needle added and later
//! removed; a deletion; a commit whose committer date is older than its
//! parent's; a raw commit with a multi-line `gpgsig` header and an
//! `encoding` header; and the literal paths `lit/*`, `lit/:(glob)a` and
//! `lit/a`, and at the root `:(glob)*.md` and `:!README.md` (pathspec magic
//! without `--literal-pathspecs`), each changed in its own commit.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::blob::HashAlgo;
use crate::error::{Error, Result};
use crate::git::hardened_git;

/// What the repository holds besides its visible history. Every variant
/// has the same visible refs and the same visible commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hidden {
    /// No hidden ref (a hidden ref deleted).
    None,
    /// `refs/heads/hidden`: one commit on top of `c30` with its own
    /// author and a file of its own.
    Base,
    /// As [`Hidden::Base`], with the hidden branch moved to another
    /// commit.
    Moved,
    /// As [`Hidden::Base`], plus `refs/heads/hidden2` on top of main, an
    /// annotated tag on the hidden commit, and a hidden annotated tag on
    /// the visible `c10` (its object id is `commits["tag_on_visible"]`).
    Added,
    /// `HEAD` points at a hidden branch whose tree adds a `.mailmap`
    /// (renaming both main authors) and a `.gitattributes` (binary and
    /// diff drivers for every file), plus a note on main's tip; the
    /// repository config sets `attr.tree=HEAD`, `log.follow`,
    /// `log.decorate`, `log.showSignature`, `log.mailmap` and
    /// `diff.renames`, which H9's `-c` options must override.
    HiddenHead,
    /// As [`Hidden::Base`], plus an `info/grafts` file that cuts main's
    /// history at `c38`.
    Grafts,
    /// As [`Hidden::Base`], plus a replace ref that swaps `c39` for a
    /// commit with another author and parent.
    Replace,
    /// As [`Hidden::Base`], plus repository config that H9's `-c` options
    /// must override (L1, L2): `blame.showRoot`, `diff.algorithm`,
    /// `diff.indentHeuristic`, `log.showRoot`, `color.ui`,
    /// `i18n.logOutputEncoding`, `core.attributesFile` (naming a file
    /// that marks every file `-diff` or gives it a textconv driver),
    /// `core.bigFileThreshold=1` and
    /// `core.warnAmbiguousRefs`, with a hidden ref whose name is main's
    /// full hex id.
    HiddenConfig,
}

/// A built fixture.
#[derive(Debug, Clone)]
pub struct HistoryFixture {
    /// The bare repository.
    pub git_dir: PathBuf,
    /// Its hash.
    pub algo: HashAlgo,
    /// Named commits: `root`, `c1`..`c40`, `s1`..`s3`, `merge`, `rename`,
    /// `needle_add`, `delete`, `skew`, `signed`, `needle_remove`,
    /// `forge_target` (a commit no visible ref reaches; behind
    /// `refs/heads/forge-target` in every variant but [`Hidden::None`]), and the
    /// hidden ones (`hidden`, `hidden2`) when built.
    pub commits: BTreeMap<String, String>,
    /// `refs/heads/main`'s commit.
    pub main: String,
    /// `refs/tags/v1`'s commit (`c30`).
    pub v1: String,
}

impl HistoryFixture {
    /// The id of the named commit.
    pub fn id(&self, name: &str) -> &str {
        &self.commits[name]
    }
}

const T0: i64 = 1_700_000_000;
const ALICE: (&str, &str) = ("Alice Example", "alice@example.com");
const BOB: (&str, &str) = ("Bob Example", "bob@example.com");
const CAROL: (&str, &str) = ("Carol Side", "carol@example.com");
const DAVE: (&str, &str) = ("D\u{e4}v\u{e9} Signer", "dave@example.com");
const MALLORY: (&str, &str) = ("Mallory Hidden", "mallory@hidden.example");

type Files = BTreeMap<Vec<u8>, (u32, Vec<u8>)>;

struct Repo {
    dir: PathBuf,
}

impl Repo {
    fn git(&self, args: &[&str], stdin: &[u8], env: &[(&str, String)]) -> Result<Vec<u8>> {
        let mut cmd = hardened_git();
        cmd.arg("--git-dir").arg(&self.dir).args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Git(format!("spawn git {args:?}: {e}")))?;
        let mut w = child.stdin.take().expect("piped");
        let data = stdin.to_vec();
        let t = std::thread::spawn(move || w.write_all(&data));
        let out = child
            .wait_with_output()
            .map_err(|e| Error::Git(format!("git {args:?}: {e}")))?;
        let _ = t.join();
        if !out.status.success() {
            return Err(Error::Git(format!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(out.stdout)
    }

    fn line(&self, args: &[&str], stdin: &[u8], env: &[(&str, String)]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.git(args, stdin, env)?)
            .trim()
            .to_owned())
    }

    fn blob(&self, content: &[u8]) -> Result<String> {
        self.line(&["hash-object", "-w", "--stdin"], content, &[])
    }

    /// A tree from `files` (paths with `/`), built bottom-up with `mktree`.
    fn tree(&self, files: &Files) -> Result<String> {
        let mut here: BTreeMap<Vec<u8>, (u32, &'static str, String)> = BTreeMap::new();
        let mut sub: BTreeMap<Vec<u8>, Files> = BTreeMap::new();
        for (path, (mode, content)) in files {
            match path.iter().position(|&b| b == b'/') {
                Some(i) => {
                    sub.entry(path[..i].to_vec())
                        .or_default()
                        .insert(path[i + 1..].to_vec(), (*mode, content.clone()));
                }
                None => {
                    here.insert(path.clone(), (*mode, "blob", self.blob(content)?));
                }
            }
        }
        for (name, files) in &sub {
            here.insert(name.clone(), (0o040000, "tree", self.tree(files)?));
        }
        let mut input = Vec::new();
        for (name, (mode, ty, oid)) in &here {
            input.extend_from_slice(format!("{mode:06o} {ty} {oid}\t").as_bytes());
            input.extend_from_slice(name);
            input.push(0);
        }
        self.line(&["mktree", "-z"], &input, &[])
    }

    fn commit(
        &self,
        files: &Files,
        parents: &[&str],
        who: (&str, &str),
        time: i64,
        committer_time: i64,
        msg: &str,
    ) -> Result<String> {
        let tree = self.tree(files)?;
        let mut args = vec!["commit-tree".to_owned(), tree];
        for p in parents {
            args.push("-p".to_owned());
            args.push((*p).to_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let env = [
            ("GIT_AUTHOR_NAME", who.0.to_owned()),
            ("GIT_AUTHOR_EMAIL", who.1.to_owned()),
            ("GIT_AUTHOR_DATE", format!("{time} +0000")),
            ("GIT_COMMITTER_NAME", who.0.to_owned()),
            ("GIT_COMMITTER_EMAIL", who.1.to_owned()),
            ("GIT_COMMITTER_DATE", format!("{committer_time} +0000")),
        ];
        self.line(&args, msg.as_bytes(), &env)
    }

    fn set_ref(&self, name: &str, id: &str) -> Result<()> {
        self.git(&["update-ref", name, id], b"", &[]).map(|_| ())
    }
}

fn set(files: &mut Files, path: &str, content: impl Into<Vec<u8>>) {
    files.insert(path.as_bytes().to_vec(), (0o100644, content.into()));
}

fn a_rs(lines: &[String]) -> Vec<u8> {
    let mut s = String::new();
    for l in lines {
        s.push_str(l);
        s.push('\n');
    }
    s.into_bytes()
}

/// A text file (added by `c18`) whose line [`FORGE_LINE`] is
/// `x<NUL><forge_target id>`. git decides binary-ness from the first 8000
/// bytes only, so the NUL, past byte 8000, leaves the file text and the
/// line comes out verbatim in `log -L` (M1).
pub const FORGE_PATH: &str = "forge/log.txt";

/// A file (added by `c18`, changed by `c19`) whose blame differs between
/// the myers and histogram diff algorithms.
pub const ALG_PATH: &str = "alg/x.txt";

/// A file (added by `c18`, changed by `c19`) whose blame differs with the
/// diff indent heuristic on and off.
pub const INDENT_PATH: &str = "alg/y.txt";

/// The 1-based line of [`FORGE_PATH`] that carries the forged record.
pub const FORGE_LINE: u32 = 121;

fn forge_content(target: &str) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 1..FORGE_LINE {
        v.extend_from_slice(format!("padding line {i:04} {}\n", "-".repeat(50)).as_bytes());
    }
    assert!(v.len() > 8000);
    v.extend_from_slice(b"x\0");
    v.extend_from_slice(target.as_bytes());
    v.extend_from_slice(b"\nafter the forged line\n");
    v
}

fn signed(subject: &str, who: (&str, &str)) -> String {
    format!("{subject}\n\nSigned-off-by: {} <{}>\n", who.0, who.1)
}

/// Build the fixture in `dir/history.git`.
pub fn build(dir: &Path, algo: HashAlgo, hidden: Hidden) -> Result<HistoryFixture> {
    let git_dir = dir.join("history.git");
    let ok = hardened_git()
        .args(["init", "--bare", "-q"])
        .arg(format!("--object-format={algo}"))
        .arg(&git_dir)
        .stdout(Stdio::null())
        .status()
        .map_err(|e| Error::Git(format!("git init: {e}")))?;
    if !ok.success() {
        return Err(Error::Git("git init failed".into()));
    }
    let r = Repo {
        dir: git_dir.clone(),
    };
    r.git(&["symbolic-ref", "HEAD", "refs/heads/main"], b"", &[])?;
    let mut c: BTreeMap<String, String> = BTreeMap::new();

    let mut files = Files::new();
    let mut lines: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
    set(&mut files, "README.md", "hello\n");
    set(&mut files, "src/a.rs", a_rs(&lines));
    set(
        &mut files,
        "data/bin.dat",
        b"\x00\x01binary\x00\xff\n".to_vec(),
    );
    set(&mut files, "docs/ünï.txt", "unicode path\n");
    set(&mut files, "secret/key.pem", "KEY-ROOT\n");
    set(&mut files, "lit/*", "star\n");
    set(&mut files, "lit/:(glob)a", "glob\n");
    set(&mut files, "lit/a", "a\n");
    // Pathspec magic only works at a pathspec's start: these two names
    // would be a glob and an exclusion without `--literal-pathspecs`.
    set(&mut files, ":(glob)*.md", "magic glob\n");
    set(&mut files, ":!README.md", "magic exclude\n");
    let root = r.commit(&files, &[], ALICE, T0, T0, &signed("root", ALICE))?;
    c.insert("root".into(), root.clone());

    // A commit off the root that no visible ref reaches (`forge_target`);
    // its id is written into `forge/log.txt` below (M1).
    let mut ff = Files::new();
    set(&mut ff, "hidden-forge.txt", "HIDDEN-ONLY forge target\n");
    let forge_target = r.commit(
        &ff,
        &[&root],
        MALLORY,
        T0 + 100,
        T0 + 100,
        "hidden forge target\n",
    )?;
    c.insert("forge_target".into(), forge_target.clone());

    let mut tip = root;
    let mut t = T0;
    let mut side_files = None;
    for i in 1..=40u32 {
        t += 600;
        let who = if i % 2 == 0 { ALICE } else { BOB };
        lines[(i % 10) as usize] = format!("line {i} token{i}");
        set(&mut files, "src/a.rs", a_rs(&lines));
        if i % 7 == 0 {
            set(
                &mut files,
                "data/bin.dat",
                format!("\x00binary {i}\x00\n").into_bytes(),
            );
        }
        if i % 5 == 0 {
            let mut u = files[&b"docs/\xc3\xbcn\xc3\xaf.txt"[..]].1.clone();
            u.extend_from_slice(format!("unicode {i}\n").as_bytes());
            set(&mut files, "docs/ünï.txt", u);
        }
        if i == 12 {
            set(&mut files, "lit/a", "a changed\n");
        }
        if i == 13 {
            set(&mut files, "lit/*", "star changed\n");
        }
        if i == 14 {
            set(&mut files, "lit/:(glob)a", "glob changed\n");
        }
        if i == 15 {
            set(&mut files, ":(glob)*.md", "magic glob changed\n");
        }
        if i == 16 {
            set(&mut files, ":!README.md", "magic exclude changed\n");
        }
        if i == 18 {
            set(&mut files, FORGE_PATH, forge_content(&forge_target));
            // Contents whose diffs differ by algorithm and by indent
            // heuristic (blame's answer changes with each, L2).
            set(&mut files, ALG_PATH, "e\na\nd\nc\nb\ne\na\n");
            set(&mut files, INDENT_PATH, "a\n    x\n\n    y\nb\n");
        }
        if i == 19 {
            set(&mut files, ALG_PATH, "a\na\na\ne\na\nd\n");
            set(
                &mut files,
                INDENT_PATH,
                "a\n    x\n\n    y\n    x\n\n    y\nb\n",
            );
        }
        if i == 25 {
            set(&mut files, "secret/key.pem", "KEY-25\n");
        }
        tip = r.commit(
            &files,
            &[&tip],
            who,
            t,
            t,
            &signed(&format!("change {i}"), who),
        )?;
        c.insert(format!("c{i}"), tip.clone());
        if i == 20 {
            side_files = Some((files.clone(), tip.clone()));
        }
    }

    // A side branch from c20, merged after c40.
    let (mut sf, mut stip) = side_files.expect("c20");
    let mut st = T0 + 20 * 600;
    for (j, (path, content)) in [
        ("side.txt", "side one\n"),
        ("README.md", "hello from side\n"),
        ("side.txt", "side one\nside three\n"),
    ]
    .into_iter()
    .enumerate()
    {
        st += 100;
        set(&mut sf, path, content);
        stip = r.commit(
            &sf,
            &[&stip],
            CAROL,
            st,
            st,
            &signed(&format!("side {}", j + 1), CAROL),
        )?;
        c.insert(format!("s{}", j + 1), stip.clone());
    }
    t += 600;
    set(&mut files, "side.txt", "side one\nside three\n");
    set(&mut files, "README.md", "hello from side\n");
    tip = r.commit(&files, &[&tip, &stip], ALICE, t, t, "Merge branch 'side'\n")?;
    c.insert("merge".into(), tip.clone());

    // A whole-file rename.
    t += 600;
    let moved = files.remove(&b"src/a.rs"[..]).expect("a.rs");
    files.insert(b"src/b.rs".to_vec(), moved);
    tip = r.commit(
        &files,
        &[&tip],
        BOB,
        t,
        t,
        &signed("rename a.rs to b.rs", BOB),
    )?;
    c.insert("rename".into(), tip.clone());

    // A needle added.
    t += 600;
    lines.push("let needle = 1;".to_owned());
    set(&mut files, "src/b.rs", a_rs(&lines));
    tip = r.commit(
        &files,
        &[&tip],
        ALICE,
        t,
        t,
        &signed("add the needle", ALICE),
    )?;
    c.insert("needle_add".into(), tip.clone());

    // A deletion.
    t += 600;
    files.remove(&b"data/bin.dat"[..]);
    tip = r.commit(&files, &[&tip], BOB, t, t, &signed("delete bin.dat", BOB))?;
    c.insert("delete".into(), tip.clone());

    // A committer date older than the parent's.
    t += 600;
    set(&mut files, "README.md", "hello, skewed\n");
    tip = r.commit(
        &files,
        &[&tip],
        ALICE,
        t,
        T0 - 5000,
        &signed("skewed date", ALICE),
    )?;
    c.insert("skew".into(), tip.clone());

    // A raw commit with continuation headers and an `encoding
    // ISO-8859-1` header: its author name is Latin-1 bytes (`Dävé`), and
    // its message holds the bytes C3 A9, which are `Ã©` in Latin-1 (and
    // would be `é` if read as UTF-8). L5 pins the decoded text.
    t += 600;
    set(&mut files, "docs/ünï.txt", "unicode path\nsigned\n");
    let tree = r.tree(&files)?;
    let name = DAVE
        .0
        .chars()
        .map(|ch| u8::try_from(u32::from(ch)).expect("Latin-1"))
        .collect::<Vec<u8>>();
    let mut raw = format!("tree {tree}\nparent {tip}\nauthor ").into_bytes();
    raw.extend_from_slice(&name);
    raw.extend_from_slice(format!(" <{e}> {t} +0100\ncommitter ", e = DAVE.1).as_bytes());
    raw.extend_from_slice(&name);
    raw.extend_from_slice(
        format!(
            " <{e}> {t} +0100\nencoding ISO-8859-1\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n\n\
signed commit\n\nwith a body caf",
            e = DAVE.1
        )
        .as_bytes(),
    );
    raw.extend_from_slice(b"\xc3\xa9\n");
    tip = r.line(&["hash-object", "-t", "commit", "-w", "--stdin"], &raw, &[])?;
    c.insert("signed".into(), tip.clone());

    // The needle removed.
    t += 600;
    lines.pop();
    set(&mut files, "src/b.rs", a_rs(&lines));
    tip = r.commit(
        &files,
        &[&tip],
        BOB,
        t,
        t,
        &signed("remove the needle", BOB),
    )?;
    c.insert("needle_remove".into(), tip.clone());

    r.set_ref("refs/heads/main", &tip)?;
    let v1 = c["c30"].clone();
    r.set_ref("refs/tags/v1", &v1)?;

    // Hidden state.
    let hidden_commit = |r: &Repo, base: &str, extra: &str, time: i64| -> Result<String> {
        let mut hf = Files::new();
        let base_tree = r.line(&["rev-parse", &format!("{base}^{{tree}}")], b"", &[])?;
        // Rebuild from the base's flat listing.
        let ls = r.git(&["ls-tree", "-r", "-z", &base_tree], b"", &[])?;
        for rec in ls.split(|&b| b == 0).filter(|x| !x.is_empty()) {
            let tab = rec.iter().position(|&b| b == b'\t').expect("tab");
            let meta = String::from_utf8_lossy(&rec[..tab]).into_owned();
            let oid = meta.split(' ').nth(2).expect("oid").to_owned();
            let content = r.git(&["cat-file", "blob", &oid], b"", &[])?;
            hf.insert(rec[tab + 1..].to_vec(), (0o100644, content));
        }
        set(
            &mut hf,
            "hidden.txt",
            format!("HIDDEN-ONLY needle {extra}\n"),
        );
        r.commit(
            &hf,
            &[base],
            MALLORY,
            time,
            time,
            &signed(&format!("hidden work {extra} needle"), MALLORY),
        )
    };
    if !matches!(hidden, Hidden::None) {
        r.set_ref("refs/heads/forge-target", &forge_target)?;
    }
    let base_hidden = |r: &Repo, c: &mut BTreeMap<String, String>| -> Result<()> {
        let h = hidden_commit(r, &c["c30"], "one", T0 + 30 * 600 + 50)?;
        r.set_ref("refs/heads/hidden", &h)?;
        c.insert("hidden".into(), h);
        Ok(())
    };
    match hidden {
        Hidden::None => {}
        Hidden::Base => base_hidden(&r, &mut c)?,
        Hidden::Moved => {
            let h = hidden_commit(&r, &c["c35"], "moved", T0 + 35 * 600 + 50)?;
            r.set_ref("refs/heads/hidden", &h)?;
            c.insert("hidden".into(), h);
        }
        Hidden::Added => {
            base_hidden(&r, &mut c)?;
            let h2 = hidden_commit(&r, &tip, "two", t + 600)?;
            r.set_ref("refs/heads/hidden2", &h2)?;
            c.insert("hidden2".into(), h2);
            let tag = format!(
                "object {}\ntype commit\ntag hidden-annotated\ntagger {} <{}> {} +0000\n\nhidden tag\n",
                c["hidden"], MALLORY.0, MALLORY.1, T0
            );
            let tag_id = r.line(&["mktag"], tag.as_bytes(), &[])?;
            r.set_ref("refs/tags/hidden-annotated", &tag_id)?;
            // A hidden annotated tag on a visible commit: its object id
            // must never stand in for c10 (p5-server §4.3: never peeled).
            let tag = format!(
                "object {}\ntype commit\ntag hidden-on-visible\ntagger {} <{}> {} +0000\n\nhidden tag on a visible commit\n",
                c["c10"], MALLORY.0, MALLORY.1, T0
            );
            let tag_id = r.line(&["mktag"], tag.as_bytes(), &[])?;
            r.set_ref("refs/tags/hidden-on-visible", &tag_id)?;
            c.insert("tag_on_visible".into(), tag_id);
        }
        Hidden::HiddenHead => {
            let mut hf = files.clone();
            set(
                &mut hf,
                ".mailmap",
                format!(
                    "Mapped Alice <mapped-alice@example.com> <{}>\nMapped Bob <mapped-bob@example.com> <{}>\n",
                    ALICE.1, BOB.1
                ),
            );
            set(
                &mut hf,
                ".gitattributes",
                "* binary\n*.rs diff=evil\n*.txt -diff\n*.md text eol=crlf\n",
            );
            let h = r.commit(&hf, &[&tip], MALLORY, t + 600, t + 600, "hidden head\n")?;
            r.set_ref("refs/heads/hidden", &h)?;
            r.git(&["symbolic-ref", "HEAD", "refs/heads/hidden"], b"", &[])?;
            // Repository config a reader's fixed `-c` options must override:
            // attributes from the hidden HEAD (git 2.56.1 reads none from
            // HEAD in a bare repository by default; `attr.tree=HEAD` makes
            // it), rename following, decorations, signatures, mailmap.
            for (k, v) in [
                ("attr.tree", "HEAD"),
                ("log.follow", "true"),
                ("log.decorate", "full"),
                ("log.showSignature", "true"),
                ("log.mailmap", "true"),
                ("diff.renames", "copies"),
            ] {
                r.git(&["config", k, v], b"", &[])?;
            }
            c.insert("hidden".into(), h);
            // A note on main's tip, under the default notes ref.
            let mut nf = Files::new();
            set(&mut nf, &tip, "a hidden note\n");
            let note = r.commit(&nf, &[], MALLORY, t, t, "Notes added\n")?;
            r.set_ref("refs/notes/commits", &note)?;
        }
        Hidden::HiddenConfig => {
            base_hidden(&r, &mut c)?;
            let attrs = git_dir.join("hidden-attributes");
            std::fs::write(&attrs, "*.txt -diff\n*.rs diff=up\n*.md diff=up\n")
                .map_err(|e| Error::io(&attrs, e))?;
            let attrs = attrs.to_string_lossy().into_owned();
            for (k, v) in [
                ("blame.showRoot", "true"),
                ("diff.algorithm", "histogram"),
                ("diff.indentHeuristic", "false"),
                ("log.showRoot", "false"),
                ("color.ui", "always"),
                ("i18n.logOutputEncoding", "ISO-8859-1"),
                ("core.attributesFile", attrs.as_str()),
                ("diff.up.textconv", "tr a-z A-Z <"),
                ("core.warnAmbiguousRefs", "true"),
                ("core.bigFileThreshold", "1"),
            ] {
                r.git(&["config", k, v], b"", &[])?;
            }
            r.set_ref(&format!("refs/heads/{tip}"), &forge_target)?;
        }
        Hidden::Grafts => {
            base_hidden(&r, &mut c)?;
            let info = git_dir.join("info");
            std::fs::create_dir_all(&info).map_err(|e| Error::io(&info, e))?;
            let grafts = info.join("grafts");
            std::fs::write(&grafts, format!("{}\n", c["c38"]))
                .map_err(|e| Error::io(&grafts, e))?;
        }
        Hidden::Replace => {
            base_hidden(&r, &mut c)?;
            let c39_tree = r.line(&["rev-parse", &format!("{}^{{tree}}", c["c39"])], b"", &[])?;
            let raw = format!(
                "tree {c39_tree}\nparent {}\nauthor {n} <{e}> {T0} +0000\ncommitter {n} <{e}> {T0} +0000\n\nreplaced\n",
                c["c20"],
                n = MALLORY.0,
                e = MALLORY.1,
            );
            let rep = r.line(
                &["hash-object", "-t", "commit", "-w", "--stdin"],
                raw.as_bytes(),
                &[],
            )?;
            r.set_ref(&format!("refs/replace/{}", c["c39"]), &rep)?;
        }
    }

    Ok(HistoryFixture {
        git_dir,
        algo,
        commits: c,
        main: tip,
        v1,
    })
}

/// Write a commit-graph with changed-path Bloom filters into the
/// fixture (as S0 will into mirrors), so tests can run both ways.
pub fn write_commit_graph(git_dir: &Path) -> Result<()> {
    let r = Repo {
        dir: git_dir.to_path_buf(),
    };
    r.git(
        &[
            "-c",
            "commitGraph.changedPathsVersion=2",
            "commit-graph",
            "write",
            "--reachable",
            "--changed-paths",
        ],
        b"",
        // Git writes no commit-graph while a grafts file is in force.
        &[("GIT_GRAFT_FILE", crate::git::history::GRAFT_FILE.to_owned())],
    )
    .map(|_| ())
}

/// Copy a bare repository directory tree (tests: a second copy to give a
/// commit-graph).
pub fn copy_repo(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).map_err(|e| Error::io(to, e))?;
    for e in std::fs::read_dir(from).map_err(|e| Error::io(from, e))? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type()?.is_dir() {
            copy_repo(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst).map_err(|e| Error::io(&src, e))?;
        }
    }
    Ok(())
}
