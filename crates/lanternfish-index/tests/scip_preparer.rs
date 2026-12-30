//! The preparer: from the store and the served commits to staged files and
//! the request of the next publish.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{BlobKey, Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_index::limits::BuildOpts;
use lanternfish_index::scip::preparer::{Eligible, Pass, Served, StorePreparer};
use lanternfish_index::scip::publish::{Published, Publisher, Request};
use lanternfish_index::scip::table::{self, LogKind, LogRecord, Opened, Table};
use lanternfish_index::scip::{Label, Listing, View};
use lanternfish_index::snapshot::read_record;
use lanternfish_index::update::update_with_scip;
use lanternfish_nav::scip_store::DirStore;

#[path = "common/scip_index.rs"]
mod scip_index;
use scip_index::{DEF, SYM, Tree, UTF8, doc, file_indexes, index_by, occ, place, store};

const A: &str = "synth/a";
const B: &str = "synth/b";

// ----------------------------------------------------------------- helpers

/// Two repositories with three commits each, each commit on a branch of its
/// own; an index directory, and a store.
struct Fx {
    t: tempfile::TempDir,
    dir: PathBuf,
    /// By repository: (commit, root tree).
    commits: [Vec<(String, String)>; 2],
    _store: tempfile::TempDir,
    store: DirStore,
    tree: Tree,
}

/// A commit of the fixture: the repository's number and its own.
type At = (usize, usize);

impl Fx {
    fn new() -> Fx {
        let t = tempfile::tempdir().unwrap();
        let commits = ["a", "b"].map(|repo| {
            let mirror = t.path().join(format!("{repo}.git"));
            let commit = |n: usize| {
                let own = format!("{repo}{n}");
                let files: [(&str, &[u8]); 3] = [
                    ("a.go", b"func Open() {}\n"),
                    ("use.go", b"x.Open()\n"),
                    (&own, own.as_bytes()),
                ];
                tree_commit(&mirror, &format!("refs/heads/{n}"), &files)
            };
            (0..3).map(commit).collect()
        });
        let (s, store) = store();
        Fx {
            dir: t.path().join("ix"),
            t,
            commits,
            _store: s,
            store,
            tree: Tree::new(&[("a.go", b"func Open() {}\n"), ("use.go", b"x.Open()\n")]),
        }
    }

    fn commit(&self, (repo, n): At) -> &str {
        &self.commits[repo][n].0
    }

    /// File an index for the commit, whose bytes are of `tool`.
    fn file(&self, at: At, tool: &str) {
        let bytes = index_by(
            tool,
            &[
                doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
                doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
            ],
        );
        let repo = [A, B][at.0];
        file_indexes(
            &self.store,
            repo,
            self.commit(at),
            &[("x.scip", "", &bytes)],
        );
    }

    fn eligible(&self, of: &[At]) -> Vec<Eligible> {
        let each = of.iter().map(|at| Eligible {
            repo: [A, B][at.0].into(),
            commit: self.commit(*at).into(),
            listing: *self.tree.listing.identity(),
            ref_name: format!("refs/heads/{}", at.1),
        });
        each.collect()
    }

    fn manifest(&self) -> Manifest {
        let repos = [(A, "a.git"), (B, "b.git")].into_iter().zip(&self.commits);
        let repos = repos.map(|((repo, mirror), commits)| {
            let names = ["refs/heads/main", "refs/heads/1", "refs/heads/2"];
            let refs = names.iter().zip(commits).map(|(name, c)| ref_at(name, c));
            repo_entry(repo, &self.t.path().join(mirror), refs.collect())
        });
        let mut m = Manifest {
            format_version: 1,
            tier: "scip".into(),
            repos: repos.collect(),
        };
        m.sort();
        m
    }

    /// Publish as the first build or as an update.
    fn publish(&self, request: Request) -> Published {
        let m = self.manifest();
        if read_record(&self.dir).unwrap().is_none() {
            let mut engine = SpikeEngine::legacy_d2();
            return engine
                .index_with_scip(&m, &self.dir, Some(request))
                .unwrap()
                .1;
        }
        let (rules, opts) = (&SkipRules::LEGACY_D2, BuildOpts::default());
        let made = update_with_scip(&self.dir, &m, rules, &opts, None, Some(request));
        made.unwrap().unwrap().1
    }

    /// Which commits have their label, in order.
    fn labels(&self) -> Vec<At> {
        let rec = read_record(&self.dir).unwrap().unwrap();
        let table = match Table::serving(&self.dir, &rec) {
            Opened::On(table) => table,
            Opened::Off(_) => return Vec::new(),
        };
        let all = (0..2).flat_map(|repo| (0..3).map(move |n| (repo, n)));
        let has = |at: &At| {
            let view = View::new([A, B][at.0], self.commit(*at), &self.tree.listing);
            let (commit, event) = table.commit(view);
            assert!(event.is_none());
            let Some(commit) = commit else {
                return false;
            };
            let (label, event) = table::lookup(&commit, view, "use.go", 2..6);
            assert!(event.is_none());
            assert_eq!(label, Label::Places(vec![place("a.go", 5..9)]));
            true
        };
        all.filter(has).collect()
    }
}

/// The served commits' files.
struct Files<'a>(&'a Fx);

impl Served for Files<'_> {
    type Blob = Cursor<Vec<u8>>;

    fn listing(&mut self, _: &Eligible) -> anyhow::Result<Listing> {
        Ok(self.0.tree.listing.clone())
    }

    fn blob(&mut self, _: &Eligible, id: &BlobKey) -> anyhow::Result<Self::Blob> {
        Ok(Cursor::new(self.0.tree.blobs[id].clone()))
    }
}

fn start(dir: &Path) -> Publisher {
    let (publisher, event) = Publisher::start(dir);
    assert!(event.is_none());
    publisher
}

/// What the operator is told of a pass, but for what was staged, and its
/// request.
fn told(pass: Pass<'_>) -> (Vec<LogRecord>, Request<'_>) {
    let events = pass.events.into_iter().map(|e| e.for_log());
    let events = events.filter(|e| e.kind != LogKind::Staged);
    (events.collect(), pass.request)
}

/// The request of a pass that had nothing to complain of.
#[track_caller]
fn quiet(pass: Pass<'_>) -> Request<'_> {
    let (events, request) = told(pass);
    let events: Vec<_> = events.iter().map(LogRecord::text).collect();
    assert_eq!(events, [""; 0]);
    request
}

/// That all of it was published.
#[track_caller]
fn whole(published: Published) {
    assert!(published.repair.is_none());
    let events = published.events.into_iter().map(|e| e.for_log());
    let events: Vec<_> = events.map(|e| e.text().to_string()).collect();
    assert_eq!(events, [""; 0]);
}

/// The files in the staging directory.
fn staged(fx: &Fx) -> usize {
    let staging = fx.dir.join(lanternfish_index::scip::publish::STAGING_DIR);
    fs::read_dir(staging).map_or(0, |d| d.count())
}

// ------------------------------------------------------------------- tests

#[test]
fn a_pass_prepares_one_index_at_a_time_and_builds_the_request() {
    let fx = Fx::new();
    fx.file((0, 0), "a");
    fx.file((1, 0), "b");
    let publisher = start(&fx.dir);
    let mut preparer = StorePreparer::new(fx.store.clone(), &publisher, 0);
    let pass = preparer.pass(&fx.eligible(&[(0, 0), (1, 0), (1, 1)]), &mut Files(&fx));
    assert_eq!(staged(&fx), 2);
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(0, 0), (1, 0)]);
    assert_eq!(staged(&fx), 0);
}
