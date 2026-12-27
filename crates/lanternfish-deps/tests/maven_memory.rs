//! What the modules of a Maven build have from the same parents is not held once for
//! each of them by the reader of POMs. The allocator counts, so this is the only test
//! here.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use lanternfish_deps::jvm::JvmParser;
use lanternfish_deps::{EcosystemParser, FileKind, Limits, ParseInput, SnapshotId, SourceFile};

struct Counted;

static HELD: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes on to the allocator of the system as it is.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let held = HELD.fetch_add(layout.size(), Relaxed) + layout.size();
        MOST.fetch_max(held, Relaxed);
        // SAFETY: the caller keeps what `alloc` asks for.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Relaxed);
        // SAFETY: `at` is from `alloc` above, with this layout.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTED: Counted = Counted;

const PARENTS: usize = 3;
const ENTRIES: usize = 400;

fn pom(name: &str, parent: Option<usize>, rest: &str) -> String {
    let parent = parent.map_or(String::new(), |p| {
        format!(
            "<parent><groupId>g</groupId><artifactId>p{p}</artifactId><version>1</version>\
             <relativePath>/p{p}/pom.xml</relativePath></parent>"
        )
    });
    format!(
        "<project>{parent}<groupId>g</groupId><artifactId>{name}</artifactId>\
         <version>1</version>{rest}</project>"
    )
}

/// A chain of parents that manage and define much, and `modules` below the last one.
fn build(modules: usize) -> Vec<SourceFile> {
    let mut all = Vec::new();
    for p in 0..PARENTS {
        let (mut managed, mut props) = (String::new(), String::new());
        for i in 0..ENTRIES {
            let _ = write!(
                managed,
                "<dependency><groupId>m</groupId><artifactId>a{p}-{i}</artifactId>\
                 <version>1.{i}</version></dependency>"
            );
            let _ = write!(props, "<v{p}-{i}>1.{i}</v{p}-{i}>");
        }
        let rest = format!(
            "<packaging>pom</packaging><properties>{props}</properties><dependencyManagement>\
             <dependencies>{managed}</dependencies></dependencyManagement>"
        );
        let text = pom(&format!("p{p}"), p.checked_sub(1), &rest);
        all.push((format!("p{p}/pom.xml"), text));
    }
    for m in 0..modules {
        let i = m % ENTRIES;
        let rest = format!(
            "<dependencies><dependency><groupId>m</groupId><artifactId>a0-{i}</artifactId>\
             </dependency></dependencies>"
        );
        let text = pom(&format!("m{m}"), Some(PARENTS - 1), &rest);
        all.push((format!("m{m}/pom.xml"), text));
    }
    all.into_iter()
        .enumerate()
        .map(|(i, (path, text))| SourceFile {
            path,
            blob_oid: format!("{i:040}"),
            kind: FileKind::Manifest,
            bytes: text.into_bytes(),
        })
        .collect()
}

/// The most memory that is held at once to read a build with `modules`.
fn most_for(modules: usize) -> usize {
    let files = build(modules);
    let snapshot = SnapshotId {
        repo_id: "example.com/r".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c".into(),
    };
    let before = HELD.load(Relaxed);
    MOST.store(before, Relaxed);
    let out = JvmParser.parse(&ParseInput {
        snapshot: &snapshot,
        files: &files,
        unread: &[],
        gitlinks: &[],
        symlinks: &[],
        superproject_url: "",
        limits: &Limits::DEFAULT,
    });
    let most = MOST.load(Relaxed) - before;
    // Each still has its version from the parent at the top.
    let managed = out.dependencies.iter().filter_map(|d| {
        let name = d.coordinate.name.strip_prefix("m:a0-")?;
        Some((name.to_string(), d.constraint.as_ref()?.raw.clone()))
    });
    let managed: Vec<(String, String)> = managed.collect();
    assert_eq!(managed.len(), modules);
    for (name, version) in managed {
        assert_eq!(version, format!("1.{name}"));
    }
    most
}

#[test]
fn modules_with_the_same_parents_do_not_each_hold_what_these_say() {
    let (few, many) = (most_for(50), most_for(200));
    // A module here is some hundred bytes of text, and the parents have 150 kB.
    let each = many.saturating_sub(few) / 150;
    assert!(each < 20_000, "{each} bytes for a module: {few}, {many}");
}
