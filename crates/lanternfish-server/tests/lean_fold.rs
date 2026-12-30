//! The grouped text of the `lean` arm writes files of a `search_code`
//! answer that read the same (one path, the same lines) once, with every
//! repository and ref that holds them (`src/lean_text.rs`).
//!
//! - **What folds.** Forks and branches with one file do; one byte, one
//!   line number or one more line apart, they do not.
//! - **Only the text.** A twin of the fixture has files of the same length
//!   that differ in one letter per holder, so nothing in it folds. Every
//!   page of it holds the rows, and goes on at the row, that the page with
//!   folds does.
//! - **No leak.** The text is that of an index that never held what the
//!   caller may not see.
//! - **Nothing else moved.** The other arms, the other formats and the web
//!   UI's calls answer by a digest as they did at 7eb9795, before.
//! - **Unfolding.** Of generated rows, the text read back gives each
//!   repository, ref, path, line and note of the text without folds.
//! - **Size.** `the_folded_text_is_shorter` holds the characters before and
//!   after.
#[path = "support/cached.rs"]
mod cached;
#[path = "support/corpus.rs"]
mod corpus;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use lanternfish_core::Manifest;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::page::PAGE_BYTES;
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{ProfileSetting, RankConfig};
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::tools::{self, AnswerForm};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::RefSetVisibility;
use rand_chacha::ChaCha8Rng;
use rand_chacha::rand_core::{RngCore, SeedableRng};
use serde_json::{Value, json};

// ------------------------------------------------------------ the fixture

const ACME: &str = "h/acme/api";
const FORK: &str = "h/fork/api";
/// Repositories that bob may not see, before and after the others.
const HIDDEN: [&str; 2] = ["a/hidden/api", "z/hidden/api"];
/// Files of `bulk/` in each ref.
const BULK: usize = 90;

/// The files of one holder. `tag` stands in every file that the holders
/// share, `own` in one where they differ by it.
fn files(tag: char, own: char, first: bool) -> corpus::Files {
    let mut all = vec![
        (
            "src/shared.rs",
            format!("// top\nNeedle shared {tag}\n\nNeedle again {tag}\n// end {tag}\n"),
        ),
        ("src/byte.rs", format!("Needle one byte apart: {own}\n")),
        // The same line at another number, and one line more.
        (
            "src/number.rs",
            format!("{}Needle number\n", if first { "" } else { "\n" }),
        ),
        (
            "src/more.rs",
            format!("Needle more\n{}", if first { "" } else { "Needle more\n" }),
        ),
    ];
    for i in 0..BULK {
        let path: &'static str = format!("bulk/f{i:03}.txt").leak();
        let pad = "n".repeat(90);
        all.push((path, format!("Needle {i} {pad} {tag}\nNeedle too {i}\n")));
    }
    all
}

struct Fx {
    /// The holders share files, and what bob may not see holds them too.
    all: Arc<dyn IndexSnapshot>,
    /// The same without what bob may not see.
    fewer: Arc<dyn IndexSnapshot>,
    /// Each holder's files differ from the others' in one letter.
    twin: Arc<dyn IndexSnapshot>,
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let make = |name: &str, twin: bool| -> Manifest {
            cached::manifest(name, |d| {
                let of = |own: char, first| files(if twin { own } else { 's' }, own, first);
                let hidden = |id| (id, "main", vec![("main", of('s', true))]);
                let specs = vec![
                    hidden(HIDDEN[0]),
                    (ACME, "main", vec![("main", of('1', true))]),
                    (
                        FORK,
                        "main",
                        vec![
                            ("main", of('2', false)),
                            ("dev", of('3', false)),
                            ("hidden", of('s', true)),
                        ],
                    ),
                    hidden(HIDDEN[1]),
                ];
                corpus::make_corpus(d, "fixtures", specs)
            })
        };
        let m = make("fold", false);
        let seen = |id: &str, rf: &str| id.starts_with("h/") && rf != "refs/heads/hidden";
        Fx {
            all: cached::open(&m),
            fewer: cached::open(&corpus::restrict(&m, seen)),
            twin: cached::open(&make("fold-twin", true)),
        }
    })
}

/// bob reads `h/*` without the branch `hidden`. Ranked order has the profile
/// of a caller who may not see all, also over the index of which bob sees
/// all.
fn core_on(snap: &Arc<dyn IndexSnapshot>, arm: Arm) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let some = &["h/**", "!h/fork/api@refs/heads/hidden"][..];
    let vis = RefSetVisibility::from_rules([("bob", some)], clock.now()).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(vis),
        clock,
        CoreConfig {
            toolset: Toolset::new(arm, None).unwrap(),
            budgets: Budgets::default().without_wall_time(),
            rank: RankConfig {
                profile: ProfileSetting::Strict,
                ..Default::default()
            },
            ..Default::default()
        },
    )
}

fn call_as(core: &Core, ui: bool, form: AnswerForm, args: &Value) -> Value {
    let bob = Principal::user("bob");
    let o = tools::call_in_form(
        core,
        &bob,
        "search_code",
        args,
        CancelToken::new(),
        ui,
        form,
    );
    let o = o.unwrap_or_else(|e| panic!("{args}: {}", e.to_json()));
    json!({"ok": o.structured, "text": o.text})
}

fn ask(core: &Core, args: &Value) -> Value {
    call_as(core, false, AnswerForm::Text, args)
}

fn text(a: &Value) -> &str {
    a["text"].as_str().unwrap()
}

fn results(a: &Value) -> &[Value] {
    a["ok"]["results"].as_array().unwrap()
}

/// Every page of the call.
fn pages(core: &Core, form: AnswerForm, args: &Value) -> Vec<Value> {
    let (mut out, mut args) = (Vec::new(), args.clone());
    loop {
        assert!(out.len() < 400, "{args}: no end");
        let a = call_as(core, false, form, &args);
        let next = a["ok"].get("cursor").cloned();
        out.push(a);
        match next {
            Some(c) => args["cursor"] = c,
            None => return out,
        }
    }
}

/// `text` without the tokens a server makes anew for each answer.
fn settled(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = ["lfc1.", "lfs1."].iter().filter_map(|p| rest.find(p)).min() {
        out.push_str(&rest[..at]);
        out.push_str("<token>");
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        rest = rest[at..].trim_start_matches(token);
    }
    out + rest
}

/// The rows of a grouped text, up to its facts.
fn body(text: &str) -> &str {
    let end = match text.starts_with("answer: ") {
        true => 0,
        false => text.find("\nanswer: ").expect("a status line"),
    };
    &text[..end]
}

/// A row as the caller names it: repository, ref, path.
fn key(row: &Value) -> [String; 3] {
    ["repo", "ref", "path"].map(|k| row[k].as_str().unwrap().to_owned())
}

/// The text of `env` as it was before files were folded. One ref has a path
/// once, so an answer with the rows of one header has nothing to fold: the
/// server's own text of each, one after the other.
fn before(args: &Value, env: &Value) -> String {
    let mut bare = env.clone();
    bare["results"] = Value::Null;
    let said = |rows: &[Value]| {
        let mut e = bare.clone();
        e["results"] = json!(rows);
        tools::output_on(Arm::Lean, "search_code", args, e).text
    };
    let rows = env["results"].as_array().unwrap();
    let mut out: Vec<String> = rows
        .chunk_by(|a, b| key(a)[..2] == key(b)[..2])
        .map(|group| body(&said(group)).to_owned())
        .collect();
    if rows.is_empty() {
        out.push("(no results)".into());
    }
    // The facts are about the whole answer; no fold is in them.
    let whole = said(rows);
    out.push(whole[body(&whole).len()..].trim_start_matches('\n').into());
    out.join("\n")
}

// --------------------------------------------------------- reading it back

/// One file as the text has it: its places in order (`repo@ref`), its path
/// and everything written under them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct File {
    places: Vec<String>,
    path: String,
    under: Vec<String>,
}

/// The files of a grouped text, read from it alone. The counts of each
/// header are those of what stands under it, and of what stands above.
fn read(text: &str) -> Vec<File> {
    let mut out: Vec<File> = Vec::new();
    let mut lines = body(text).split('\n').peekable();
    let number = |s: &str| -> usize { s.split(' ').next().unwrap().parse().unwrap() };
    while let Some(l) = lines.next() {
        let rest = l
            .strip_prefix("repo ")
            .unwrap_or_else(|| panic!("no header: {l:?}\n{text}"));
        let (at, counts) = rest.split_once(" (").unwrap();
        let counts = counts.strip_suffix(')').unwrap();
        let (here, above) = match counts.split_once("; ") {
            Some((here, above)) => (here, Some(above)),
            None => (counts, None),
        };
        if let Some(above) = above {
            let n = number(above);
            let files = if n == 1 { "file" } else { "files" };
            assert_eq!(above, format!("{n} more {files} above"));
        }
        let first = out.len();
        while let Some(path) = lines.peek().and_then(|l| l.strip_prefix("file ")) {
            lines.next();
            let (mut places, mut part) = (vec![at.to_owned()], false);
            if let Some(more) = lines.peek().and_then(|l| l.strip_prefix("  same in ")) {
                lines.next();
                let (n, all) = more.split_once(": ").unwrap();
                places.extend(all.split(", ").map(str::to_owned));
                part = n.ends_with(" as far as shown");
                let n = n.trim_end_matches(" as far as shown");
                assert_eq!(n, format!("{} more", places.len() - 1), "{more}");
            }
            let mut under = Vec::new();
            while let Some(l) = lines.next_if(|l| l.starts_with("  ")) {
                under.push(l.to_owned());
            }
            // Said where matching lines are left out, and only there.
            let left_out = |l: &String| {
                l.starts_with("  … ")
                    && (l.ends_with(" more matching line") || l.ends_with(" more matching lines"))
            };
            assert!(
                places.len() == 1 || part == under.iter().any(left_out),
                "{text}"
            );
            out.push(File {
                places,
                path: path.to_owned(),
                under,
            });
        }
        let (files, hits) = here.split_once(", ").unwrap();
        assert_eq!(number(files), out.len() - first, "{l}\n{text}");
        let under = out[first..].iter().flat_map(|f| &f.under);
        let found = under
            .filter(|l| {
                let l = l[2..].trim_start_matches(|c: char| c.is_ascii_digit());
                l.starts_with(": ")
            })
            .count();
        assert_eq!(number(hits), found, "{l}\n{text}");
    }
    out
}

/// Each file once for each of its places.
fn unfolded(files: &[File]) -> Vec<File> {
    let one = |f: &File| {
        let f = f.clone();
        let places = f.places.clone().into_iter();
        places
            .map(move |p| File {
                places: vec![p],
                ..f.clone()
            })
            .collect::<Vec<_>>()
    };
    let mut all: Vec<File> = files.iter().flat_map(one).collect();
    all.sort();
    all
}

/// `repo@ref` of a JSON row, as the text writes it.
fn place(row: &Value) -> String {
    let [repo, rf, _] = key(row);
    let rf = match rf.strip_prefix("refs/heads/") {
        Some(branch) => format!("heads/{branch}"),
        None => rf,
    };
    format!("{repo}@{rf}")
}

/// The text of `env` says what it said without folds, in no more bytes, and
/// the places of each file are in the order of the rows. How many files
/// stand with others.
fn assert_unfolds(args: &Value, env: &Value, text: &str) -> usize {
    let was = before(args, env);
    let (now, plain) = (read(text), read(&was));
    assert!(plain.iter().all(|f| f.places.len() == 1), "{was}");
    assert_eq!(unfolded(&now), unfolded(&plain), "{text}\n---\n{was}");
    assert_eq!(text[body(text).len()..], was[body(&was).len()..]);
    assert!(text.len() <= was.len(), "longer:\n{text}\n---\n{was}");
    // The order: each file stands where its first row does.
    let rows = env["results"].as_array().unwrap();
    let at = |p: &str, path: &str| {
        let same = |r: &Value| place(r) == p && r["path"] == path;
        rows.iter().position(same).unwrap()
    };
    let order: Vec<Vec<usize>> = now
        .iter()
        .map(|f| f.places.iter().map(|p| at(p, &f.path)).collect())
        .collect();
    assert!(order.iter().all(|o| o.is_sorted()), "{text}");
    assert!(order.iter().map(|o| o[0]).is_sorted(), "{text}");
    // The headers: one for each run of rows of which any stands under it,
    // and it says how many stand above. Two runs of one place between which
    // all rows stand above are one.
    let firsts: BTreeSet<usize> = order.iter().map(|o| o[0]).collect();
    let (mut from, mut want) = (0, Vec::<(String, usize, usize)>::new());
    for run in rows.chunk_by(|a, b| place(a) == place(b)) {
        let here = firsts.range(from..from + run.len()).count();
        from += run.len();
        let (at, above) = (place(&run[0]), run.len() - here);
        match want.last_mut() {
            _ if here == 0 => {}
            Some(last) if last.0 == at => {
                last.1 += here;
                last.2 += above;
            }
            _ => want.push((at, here, above)),
        }
    }
    let headers = body(text).split('\n').filter_map(|l| {
        let (at, counts) = l.strip_prefix("repo ")?.split_once(" (")?;
        let number = |s: &str| s.split(' ').next().unwrap().parse::<usize>().unwrap();
        let above = counts.split_once("; ").map_or(0, |(_, n)| number(n));
        Some((at.to_owned(), number(counts), above))
    });
    assert_eq!(headers.collect::<Vec<_>>(), want, "{text}");
    // What stands together is the same in the JSON too, to the byte.
    for o in order {
        for i in &o[1..] {
            for k in ["path", "lines", "context", "lines_omitted"] {
                assert_eq!(rows[o[0]][k], rows[*i][k], "{k}");
            }
        }
    }
    plain.len() - now.len()
}

fn shared(more: Value) -> Value {
    let mut args = json!({"query": "Needle", "scope": {"path": "src/shared.rs"},
                          "refs": ["refs/heads/*"]});
    for (k, v) in more.as_object().unwrap() {
        args[k] = v.clone();
    }
    args
}

// ------------------------------------------------------------- what folds

#[test]
fn an_identical_file_of_two_forks_is_one_block_with_both() {
    let core = core_on(&fx().all, Arm::Lean);
    let mut args = shared(json!({}));
    args.as_object_mut().unwrap().remove("refs");
    let a = ask(&core, &args);
    assert_eq!(results(&a).len(), 2);
    assert_eq!(
        text(&a).rsplit_once('\n').unwrap().0,
        "repo h/acme/api@heads/main (1 file, 2 lines)\n\
         file src/shared.rs\n  \
         same in 1 more: h/fork/api@heads/main\n  \
         2: Needle shared s\n  4: Needle again s\n\
         answer: complete; 2 files shown; 2 repos in scope, default branches, narrowed by \
         scope.path"
    );
    assert_eq!(assert_unfolds(&args, &a["ok"], text(&a)), 1);
    // A third holder, and context: they are one block as well.
    let args = shared(json!({"context": 1}));
    let a = ask(&core, &args);
    assert_eq!(
        body(text(&a)),
        "repo h/acme/api@heads/main (1 file, 2 matching lines)\n\
         file src/shared.rs\n  \
         same in 2 more: h/fork/api@heads/dev, h/fork/api@heads/main\n  \
         1- // top\n  2: Needle shared s\n  3- \n  4: Needle again s\n  5- // end s"
    );
    assert!(text(&a).contains("; 3 files shown; "), "{}", text(&a));
}

/// The three files that nearly agree: a byte, a line number, a line more.
/// (The two branches of the fork agree on the last two.)
#[test]
fn a_file_that_differs_does_not_fold() {
    let core = core_on(&fx().all, Arm::Lean);
    for (path, together) in [("src/byte.rs", 0), ("src/number.rs", 1), ("src/more.rs", 1)] {
        let args = shared(json!({"scope": {"path": path}}));
        let a = ask(&core, &args);
        assert_eq!(results(&a).len(), 3);
        assert_eq!(assert_unfolds(&args, &a["ok"], text(&a)), together);
        let acme = &read(text(&a))[0];
        assert_eq!(acme.places, ["h/acme/api@heads/main"], "{path}");
        // The same without the fork's other branch: nothing to fold.
        let args = json!({"query": "Needle", "scope": {"path": path}});
        let a = ask(&core, &args);
        assert_eq!(results(&a).len(), 2);
        assert_eq!(assert_unfolds(&args, &a["ok"], text(&a)), 0, "{path}");
        assert!(!text(&a).contains("same in"), "{}", text(&a));
    }
}

/// A hand-built answer of `rows`.
fn said(rows: Vec<Value>) -> (Value, String) {
    let env = json!({"complete": true, "truncation_reason": null, "skipped": [],
                     "snapshot": "lfs1.t", "results": rows});
    let args = json!({"query": "x"});
    let text = tools::output_on(Arm::Lean, "search_code", &args, env.clone()).text;
    (env, text)
}

fn row(repo: &str, path: &str, line: &str) -> Value {
    json!({"repo": repo, "ref": "refs/heads/main", "path": path, "match_count": 1,
           "lines": [[7, line]]})
}

/// Where the text does not show all of a file, or does not say it, two that
/// read the same may differ: they stay apart.
#[test]
fn what_the_text_does_not_show_keeps_files_apart() {
    let long = "x".repeat(200);
    let two = |more: Value| {
        let mut rows = vec![row("h/a", "p", &long), row("h/b", "p", &long)];
        for r in &mut rows {
            for (k, v) in more.as_object().unwrap() {
                r[k] = v.clone();
            }
        }
        let (env, text) = said(rows);
        assert_unfolds(&json!({"query": "x"}), &env, &text)
    };
    assert_eq!(two(json!({})), 1);
    // A count under the lines is said of both.
    assert_eq!(two(json!({"lines_omitted": 3})), 1);
    for apart in [
        json!({"path_cut": true}),
        json!({"text_lossy": true}),
        json!({"cut_lines": 1}),
        json!({"context_cut_lines": 1}),
        json!({"context_cut": "deadline"}),
    ] {
        assert_eq!(two(apart.clone()), 0, "{apart}");
    }
    // A note that one of them has.
    let mut rows = vec![row("h/a", "p", &long), row("h/b", "p", &long)];
    rows[1]["lines_omitted"] = json!(3);
    let (env, text) = said(rows);
    assert_eq!(assert_unfolds(&json!({"query": "x"}), &env, &text), 0);
    // Context stops at the second: that the third has none is no fact of
    // the file.
    let mut rows: Vec<Value> = ["h/a", "h/b", "h/c"]
        .iter()
        .map(|r| row(r, "p", &long))
        .collect();
    rows[1]["context_cut"] = json!("deadline");
    let (env, text) = said(rows);
    assert_eq!(assert_unfolds(&json!({"query": "x"}), &env, &text), 0);
    // Two texts that are written the same, of which one is written out.
    let (env, text) = said(vec![
        row("h/a", "p", &format!("{long}\u{2028}")),
        row("h/b", "p", &format!("{long}U+2028")),
    ]);
    assert_eq!(assert_unfolds(&json!({"query": "x"}), &env, &text), 0);
    assert_eq!(text.matches("xU+2028").count(), 2, "{text}");
}

/// Files of which matching lines are left out are the same only as far as
/// they are shown, and the line of the places says that. The longer line
/// counts when the text is measured: it never makes the text longer.
#[test]
fn files_with_lines_left_out_are_the_same_as_far_as_shown() {
    let of = |line: &str, omitted: u64| {
        let rows = ["h/a", "h/b", "h/c"].map(|r| {
            let mut r = row(r, "p", line);
            if omitted > 0 {
                r["lines_omitted"] = json!(omitted);
            }
            r
        });
        let (env, text) = said(rows.to_vec());
        (assert_unfolds(&json!({"query": "x"}), &env, &text), text)
    };
    let long = "x".repeat(200);
    let places = "h/b@heads/main, h/c@heads/main";
    let (n, text) = of(&long, 0);
    assert_eq!(n, 2);
    assert!(text.contains(&format!("\n  same in 2 more: {places}\n  7: x")));
    let (n, text) = of(&long, 3);
    assert_eq!(n, 2);
    let line = format!("\n  same in 2 more as far as shown: {places}\n  7: x");
    assert!(text.contains(&line), "{text}");
    assert!(text.contains("\n  … 3 more matching lines\n"), "{text}");
    for len in 1..60 {
        of(&"x".repeat(len), 3);
    }
}

/// Does anything of a hand-built answer stand with an earlier file?
fn any_together(rows: Vec<Value>) -> bool {
    said(rows).1.contains("\n  same in ")
}

/// A call that shows no line of a file (`lines_per_file: 0`) says nothing of
/// what its lines are: two files with one path and one count stay apart.
#[test]
fn a_file_of_which_no_line_is_shown_does_not_fold() {
    let core = core_on(&fx().all, Arm::Lean);
    for path in ["src/byte.rs", "src/shared.rs"] {
        let args = shared(json!({"scope": {"path": path}, "lines_per_file": 0}));
        let a = ask(&core, &args);
        assert_eq!(results(&a).len(), 3);
        for r in results(&a) {
            assert_eq!(r["lines"], json!([]), "{r}");
        }
        assert_eq!(assert_unfolds(&args, &a["ok"], text(&a)), 0, "{path}");
        assert!(!text(&a).contains("same in"), "{}", text(&a));
    }
    // With one line shown, that line is what is the same.
    let args = shared(json!({"lines_per_file": 1}));
    let a = ask(&core, &args);
    assert_eq!(assert_unfolds(&args, &a["ok"], text(&a)), 2);
    assert!(text(&a).contains("\n  … 1 more matching line\n"));
}

/// Two paths that are written the same, of which one is written out.
#[test]
fn paths_that_differ_in_a_character_that_is_written_out_do_not_fold() {
    let long = "x".repeat(200);
    for c in ['\u{2028}', '\u{85}', '\u{1b}', '\n'] {
        let raw = format!("src/a{c}.rs");
        let out = format!("src/aU+{:04X}.rs", c as u32);
        let (_, text) = said(vec![row("h/a", &raw, &long), row("h/b", &out, &long)]);
        let file = format!("\nfile {out}\n");
        assert_eq!(text.matches(&file).count(), 2, "{text}");
        assert!(!text.contains("same in"), "{text}");
        // The same path does.
        assert!(any_together(vec![
            row("h/a", &raw, &long),
            row("h/b", &raw, &long)
        ]));
    }
}

/// No line of an answer holds a line break: the splitter ends a line at each
/// `\n`, and so does the search, also where a match could run over one. And
/// if a row had such a line, it would not be taken for one with two lines.
#[test]
fn a_line_never_holds_a_line_break() {
    let odd = "Needle a\r\nNeedle b\rc\u{2028}d\n\nNeedle\u{b}e\n\nNeedle last";
    let split: Vec<&[u8]> = lanternfish_core::split_lines(odd.as_bytes())
        .map(|(_, l)| l)
        .collect();
    assert_eq!(split.len(), 6);
    assert!(split.iter().all(|l| !l.contains(&b'\n')), "{split:?}");
    let m = cached::manifest("fold-breaks", |d| {
        let files = vec![("odd.txt", odd.to_owned())];
        corpus::make_corpus(d, "fixtures", vec![(ACME, "main", vec![("main", files)])])
    });
    let core = core_on(&cached::open(&m), Arm::Lean);
    for query in ["Needle", r"Needle.*", r"Needle[^x]*", r"Needle\s*\S"] {
        let args = json!({"query": query, "regex": true, "context": 5, "lines_per_file": null});
        let a = ask(&core, &args);
        let r = &results(&a)[0];
        assert_eq!(r["lines"].as_array().unwrap().len(), 4, "{query}: {r}");
        for l in ["lines", "context"].iter().flat_map(|k| r[k].as_array()) {
            for l in l {
                assert!(!l[1].as_str().unwrap().contains('\n'), "{query}: {l}");
            }
        }
    }
    let long = "x".repeat(200);
    let one = row("h/a", "p", &format!("{long}\n  8: y"));
    let mut two = row("h/b", "p", &long);
    two["lines"] = json!([[7, long], [8, "y"]]);
    assert!(!any_together(vec![one, two]));
}

/// A list of places is read by its `, ` and the first `@` of each: a place
/// that could be read otherwise is in none, and heads none.
#[test]
fn a_place_that_could_be_misread_stands_in_no_list() {
    let long = "x".repeat(200);
    let on = |repo: &str, rf: &str| {
        let mut r = row(repo, "p", &long);
        r["ref"] = json!(rf);
        r
    };
    let main = "refs/heads/main";
    let mut listed = Vec::new();
    for (repo, rf) in [
        ("h/b@heads/x", main),
        ("h/b,h/c", main),
        ("h/b, h/c", main),
        ("h/b\u{2028}", main),
        ("h/b\u{85}c", main),
        ("h/b\rc", main),
        // A branch may be named like a further place.
        ("h/b", "refs/heads/a,h/c@heads/x"),
        ("h/b", "refs/heads/a\u{2029}b"),
    ] {
        let (odd, a) = (on(repo, rf), on("h/a", main));
        for two in [[&a, &odd], [&odd, &a]] {
            if any_together(two.map(Value::clone).to_vec()) {
                listed.push((repo, rf));
                break;
            }
        }
    }
    assert!(listed.is_empty(), "{listed:?}");
    // The others fold without it.
    let odd = on("h/b@heads/x", main);
    let (_, text) = said(vec![on("h/a", main), odd, on("h/z", main)]);
    assert!(text.contains("\n  same in 1 more: h/z@heads/main\n"));
    assert!(text.contains("\nanswer: complete; 3 files shown; "));
    // A ref may hold an `@`, which is not the first.
    assert!(any_together(vec![
        on("h/a", main),
        on("h/b", "refs/heads/a@b")
    ]));
}

/// The arm says of the line what holds: the lines shown are the same, and
/// (in ranked order) the file stands where the first of its places ranks.
#[test]
fn the_instructions_say_what_is_the_same_and_where_it_stands() {
    let all = Toolset::new(Arm::Lean, None).unwrap().instructions();
    let rule = all.lines().find(|l| l.contains("`same in N more")).unwrap();
    for says in [
        "same path",
        "same lines shown",
        "it stands where the first does",
    ] {
        assert!(rule.contains(says), "{says}: {rule}");
    }
}

/// A repository of which some files stand above says how many, and one of
/// which all do has no header. Files so short that the names of their
/// places are longer stay as they are.
#[test]
fn a_header_says_how_many_of_its_files_stand_above() {
    let long = "x".repeat(200);
    let (env, text) = said(vec![
        row("h/a", "p", &long),
        row("h/a", "q", &long),
        row("h/a", "s", "x"),
        row("h/b", "own", "x"),
        row("h/b", "p", &long),
        row("h/b", "q", &long),
        row("h/b", "s", "x"),
        row("h/c", "p", &long),
    ]);
    assert_eq!(assert_unfolds(&json!({"query": "x"}), &env, &text), 3);
    let headers: Vec<&str> = text.lines().filter(|l| l.starts_with("repo ")).collect();
    assert_eq!(
        headers,
        [
            "repo h/a@heads/main (3 files, 3 lines)",
            "repo h/b@heads/main (2 files, 2 lines; 2 more files above)"
        ]
    );
    assert!(text.contains("\n  same in 2 more: h/b@heads/main, h/c@heads/main\n"));
    assert!(
        text.contains("\nanswer: complete; 8 files shown; "),
        "{text}"
    );
}

/// In ranked order the rows of one place are not together. Where all that
/// is between two runs of them stands above, they have one header, never the
/// same one twice in a row; where a file stands between, each has its own.
#[test]
fn runs_with_nothing_between_them_share_a_header() {
    let long = "x".repeat(200);
    let headers = |rows: Vec<Value>| -> Vec<String> {
        let (env, text) = said(rows);
        assert!(assert_unfolds(&json!({"query": "x"}), &env, &text) > 0);
        let all = text.lines().filter(|l| l.starts_with("repo "));
        all.map(str::to_owned).collect()
    };
    let start = [
        row("h/a", "p", &long),
        row("h/a", "q", &long),
        row("h/b", "own", "x"),
        row("h/b", "p", &long),
        // All of it stands above.
        row("h/c", "q", &long),
    ];
    let mut rows = start.to_vec();
    rows.extend([row("h/b", "last", "x"), row("h/b", "q", &long)]);
    assert_eq!(
        headers(rows),
        [
            "repo h/a@heads/main (2 files, 2 lines)",
            "repo h/b@heads/main (2 files, 2 lines; 2 more files above)"
        ]
    );
    let mut rows = start.to_vec();
    rows.extend([row("h/c", "own", "x"), row("h/b", "last", "x")]);
    assert_eq!(
        headers(rows),
        [
            "repo h/a@heads/main (2 files, 2 lines)",
            "repo h/b@heads/main (1 file, 1 line; 1 more file above)",
            "repo h/c@heads/main (1 file, 1 line; 1 more file above)",
            "repo h/b@heads/main (1 file, 1 line)"
        ]
    );
}

/// Every place is listed, however many there are.
#[test]
fn a_long_list_of_places_is_whole() {
    let line = "x".repeat(60);
    let rows: Vec<Value> = (0..300)
        .map(|i| row(&format!("h/r{i}"), "p", &line))
        .collect();
    let (env, text) = said(rows);
    assert_eq!(assert_unfolds(&json!({"query": "x"}), &env, &text), 299);
    assert!(text.contains("  same in 299 more: h/r1@heads/main, "));
    assert!(text.contains(", h/r299@heads/main\n"));
}

// ---------------------------------------------------------- only the text

/// Each page holds the rows it holds where nothing folds, and the next one
/// starts at the same row, whether `k` cuts it or its size does.
#[test]
fn a_page_ends_where_it_would_without_folds() {
    let (core, twin) = (
        core_on(&fx().all, Arm::Lean),
        core_on(&fx().twin, Arm::Lean),
    );
    let bulk = |k: usize, order: &str| {
        json!({"query": "Needle", "refs": ["refs/heads/*"], "k": k, "order": order,
               "scope": {"path": "bulk/**"}})
    };
    let mut cut_by_size = 0;
    for args in [
        shared(json!({"k": 2})),
        shared(json!({"k": 1})),
        bulk(5000, "canonical"),
        bulk(5000, "rank"),
        bulk(100, "canonical"),
        bulk(7, "canonical"),
    ] {
        for form in [AnswerForm::Text, AnswerForm::Both] {
            let (now, was) = (pages(&core, form, &args), pages(&twin, form, &args));
            assert!(now.len() > 1, "{args}: one page");
            assert_eq!(now.len(), was.len(), "{args}");
            for (a, b) in now.iter().zip(&was) {
                let keys = |a: &Value| results(a).iter().map(key).collect::<Vec<_>>();
                assert_eq!(keys(a), keys(b), "{args}");
                for k in ["complete", "truncation_reason", "skipped", "before"] {
                    assert_eq!(a["ok"][k], b["ok"][k], "{k} {args}");
                }
                let status = |a: &Value| {
                    let l = text(a).lines().find(|l| l.starts_with("answer: "));
                    l.unwrap().to_owned()
                };
                assert_eq!(status(a), status(b));
                assert!(!text(b).contains("  same in "), "{}", text(b));
                assert_unfolds(&args, &a["ok"], text(a));
                // What is sent fits, and so did the longer one.
                assert!(text(a).len() <= text(b).len());
                assert!(text(b).len() <= PAGE_BYTES, "{}", text(b).len());
                let kind = &a["ok"]["truncation_reason"]["kind"];
                cut_by_size += usize::from(kind == "cap");
            }
            // All of them, once.
            let all: Vec<_> = now
                .iter()
                .flat_map(|a| results(a).iter().map(key))
                .collect();
            let once: BTreeSet<_> = all.iter().collect();
            assert_eq!(once.len(), all.len(), "{args}");
            let want = if args["scope"]["path"] == "bulk/**" {
                3 * BULK
            } else {
                3
            };
            assert_eq!(all.len(), want, "{args}");
        }
    }
    assert!(cut_by_size > 4, "{cut_by_size}: no page is cut by its size");
}

/// Three holders on two pages of two: each page lists those of its own rows
/// and no other.
#[test]
fn a_page_names_only_the_holders_of_its_own_rows() {
    let core = core_on(&fx().all, Arm::Lean);
    let all = pages(&core, AnswerForm::Text, &shared(json!({"k": 2})));
    assert_eq!(all.len(), 2);
    let places =
        |a: &Value| -> Vec<Vec<String>> { read(text(a)).into_iter().map(|f| f.places).collect() };
    assert_eq!(
        places(&all[0]),
        [["h/acme/api@heads/main", "h/fork/api@heads/dev"]]
    );
    assert_eq!(places(&all[1]), [["h/fork/api@heads/main"]]);
}

// ---------------------------------------------------------------- no leak

/// What bob may not see holds the same files. It is on no page, in no list
/// and in no count: the answers are those of an index without it.
#[test]
fn a_hidden_holder_is_absent() {
    let (all, fewer) = (
        core_on(&fx().all, Arm::Lean),
        core_on(&fx().fewer, Arm::Lean),
    );
    for args in [
        shared(json!({})),
        shared(json!({"k": 2})),
        shared(json!({"refs": ["refs/**"], "context": 2})),
        shared(json!({"scope": {"path": "**"}, "k": 5000})),
        shared(json!({"scope": {"path": "src/*"}, "order": "rank"})),
    ] {
        let of = |core: &Core| -> Vec<String> {
            let all = pages(core, AnswerForm::Text, &args);
            all.iter().map(|a| settled(text(a))).collect()
        };
        let (got, want) = (of(&all), of(&fewer));
        assert_eq!(got, want, "{args}");
        assert!(got.iter().any(|t| t.contains("  same in ")), "{args}");
        assert!(got.iter().all(|t| !t.contains("hidden")), "{got:?}");
    }
    let a = ask(&all, &shared(json!({})));
    assert!(text(&a).contains("  same in 2 more: "), "{}", text(&a));
    assert!(text(&a).contains("; 3 files shown; 2 repos in scope"));
}

// ------------------------------------------------------ nothing else moved

/// The digest of bob's answers over the fixture: text and JSON.
fn walked(arm: Arm, ui: bool, format: Option<&str>) -> String {
    let core = core_on(&fx().all, arm);
    let mut all = blake3::Hasher::new();
    for form in [AnswerForm::Both, AnswerForm::Text] {
        for more in [
            json!({}),
            json!({"k": 2}),
            json!({"scope": {"path": "**"}, "k": 5000}),
            json!({"mode": "files"}),
            json!({"mode": "repo_counts"}),
        ] {
            let mut args = shared(more);
            if let Some(f) = format {
                args["response_format"] = json!(f);
            }
            let a = call_as(&core, ui, form, &args);
            assert!(!text(&a).contains("same in "), "{arm} {args}");
            all.update(settled(&a.to_string()).as_bytes());
        }
    }
    all.finalize().to_hex().to_string()
}

/// The digests, printed by this file over the server at 7eb9795.
const AS_IT_WAS: &[(Arm, bool, Option<&str>, &str)] = &[
    (
        Arm::Default,
        false,
        None,
        "8b23de5dfe8cda6d2d0b66e3dca0e31a58ca2f0bd76289d388be5a7347f60f91",
    ),
    (
        Arm::Default,
        false,
        Some("detailed"),
        "6010b048b567599ab5b2b9a062f61b2d97275df83ec526aac7828b5c82d4bec9",
    ),
    (
        Arm::Search,
        false,
        None,
        "9130b17be28bef3f61da3551f2d3f97ec3d0fffd07fb71915fe677522be714d9",
    ),
    (
        Arm::Search1,
        false,
        None,
        "3a564b1f295dc5c15c08a21865d023d3f9538bed30c2b4d8fa0bcf001c144bd4",
    ),
    (
        Arm::SearchRanked1,
        false,
        None,
        "1cf376b32bcca9e00a7a3302c040462e51e14662a645980870ad5387d3c8951a",
    ),
    (
        Arm::Default,
        true,
        None,
        "c0f4446003f940a6a74fa95789c18154f55a8f3a14eb3c382fda62ba2fd2850b",
    ),
    // On the lean arm: the other two formats, and the web UI's calls.
    (
        Arm::Lean,
        false,
        Some("concise"),
        "8b23de5dfe8cda6d2d0b66e3dca0e31a58ca2f0bd76289d388be5a7347f60f91",
    ),
    (
        Arm::Lean,
        false,
        Some("detailed"),
        "6010b048b567599ab5b2b9a062f61b2d97275df83ec526aac7828b5c82d4bec9",
    ),
    (
        Arm::Lean,
        true,
        None,
        "c0f4446003f940a6a74fa95789c18154f55a8f3a14eb3c382fda62ba2fd2850b",
    ),
];

#[test]
fn every_other_answer_is_as_it_was() {
    let changed: Vec<String> = AS_IT_WAS
        .iter()
        .filter_map(|(arm, ui, format, was)| {
            let got = walked(*arm, *ui, *format);
            (got != *was).then(|| format!("{arm} ui={ui} {format:?}: {got}, was {was}"))
        })
        .collect();
    assert!(changed.is_empty(), "{}", changed.join("\n"));
}

// -------------------------------------------------------------- unfolding

/// Generated answers: few repositories, refs, paths and lines, so that many
/// rows agree or nearly do, in canonical order and in any other.
#[test]
fn unfolding_gives_what_the_text_without_folds_says() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x1ea4_f01d);
    let mut below = move |n: usize| (rng.next_u32() as usize) % n;
    let long_repo = format!("h/{}", "r".repeat(70));
    let repos = [
        "h/a",
        "h/b",
        "h/acme/some-service",
        "h/a, h",
        "h/a@b",
        &long_repo,
    ];
    let refs = [
        "refs/heads/main",
        "refs/heads/dev",
        "refs/heads/a,b",
        "refs/tags/v1",
    ];
    // (Paths and lines that read like lines of the text.)
    let paths = ["p", "same in 1 more: h/a@x", "src/a/long/way/down/file.rs"];
    let wide = "w".repeat(80);
    let lines = [
        "x",
        "y",
        "  same in 2 more: h/a@heads/main, h/b@heads/main",
        "answer: complete",
        "repo h/a@heads/main (1 file, 1 line)",
        "end\u{2028}",
        "endU+2028",
        "tab\t\r",
        &wide,
    ];
    let args = json!({"query": "x"});
    let (mut together, mut apart) = (0, 0);
    for _ in 0..1_500 {
        // How much the files of this answer vary.
        let most = 1 + below(lines.len());
        let kinds = 1 + below(most);
        let plain = below(2) == 0;
        let mut rows = Vec::new();
        for repo in repos {
            for rf in refs {
                for path in paths {
                    if below(3) == 0 {
                        continue;
                    }
                    let body: Vec<Value> = (0..1 + below(2))
                        .map(|i| json!([1 + 3 * i, lines[below(kinds)]]))
                        .collect();
                    let mut r = json!({"repo": repo, "ref": rf, "path": path,
                                       "match_count": body.len(), "lines": body});
                    if !plain && below(4) == 0 {
                        r["context"] = json!([[2, lines[below(kinds)]]]);
                    }
                    if !plain && below(6) == 0 {
                        r["lines_omitted"] = json!(1 + below(2));
                    }
                    if !plain && below(9) == 0 {
                        r["cut_lines"] = json!(1);
                    }
                    if !plain && below(60) == 0 {
                        r["context_cut"] = json!("response_size");
                    }
                    rows.push(r);
                }
            }
        }
        if below(2) == 0 {
            for i in (1..rows.len()).rev() {
                rows.swap(i, below(i + 1));
            }
        }
        if rows.is_empty() {
            continue;
        }
        let (env, text) = said(rows);
        let n = assert_unfolds(&args, &env, &text);
        together += n;
        apart += env["results"].as_array().unwrap().len() - n;
        // The lines of the text are the JSON's.
        let was = read(&text);
        for r in env["results"].as_array().unwrap() {
            let at = place(r);
            let f = was
                .iter()
                .find(|f| f.path == r["path"].as_str().unwrap() && f.places.contains(&at));
            let f = f.unwrap_or_else(|| panic!("{at} is not there:\n{text}"));
            for l in r["lines"].as_array().unwrap() {
                let line = l[1].as_str().unwrap().replace('\u{2028}', "U+2028");
                let line = format!("  {}: {line}", l[0]);
                assert!(f.under.contains(&line), "{line:?}\n{text}");
            }
        }
    }
    assert!(together > 5_000 && apart > 5_000, "{together} {apart}");
}

// ------------------------------------------------------------------- size

/// The characters of the text before and after, over the fixture's own
/// answers, of each and in all.
#[test]
fn the_folded_text_is_shorter() {
    let core = core_on(&fx().all, Arm::Lean);
    let (mut was, mut is) = (0, 0);
    let mut moved = Vec::new();
    for (name, args, want) in [
        ("three holders of one file", shared(json!({})), (444, 297)),
        (
            "forks, default branches",
            json!({"query": "Needle", "k": 5000}),
            (26_820, 17_318),
        ),
        (
            "forks and branches",
            json!({"query": "Needle", "k": 5000, "refs": ["refs/heads/*"]}),
            (40_550, 30_185),
        ),
        (
            "files that nearly agree",
            shared(json!({"scope": {"path": "src/{byte,number,more}.rs"}})),
            (658, 658),
        ),
    ] {
        let (mut b, mut a) = (0, 0);
        for p in pages(&core, AnswerForm::Text, &args) {
            assert_unfolds(&args, &p["ok"], text(&p));
            b += before(&args, &p["ok"]).chars().count();
            a += text(&p).chars().count();
        }
        if (b, a) != want {
            moved.push(format!("{name}: {b} before, {a} after, not {want:?}"));
        }
        was += b;
        is += a;
    }
    // What the change was measured by. A text that moves changes them, and
    // one that saves here what it loses there changes only the first.
    assert!(moved.is_empty(), "{}", moved.join("\n"));
    assert_eq!((was, is), (68_472, 48_458));
}
