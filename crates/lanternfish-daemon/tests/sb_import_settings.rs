//! Settings parity (design `sb-import.md` §6.1, review 6 items 1, 2, 4).
//!
//! No differential reaches the `settings` block, so each key of the v3
//! schema's `Settings` has one row here stating its class. The rows are
//! checked against the schema fixture: a key added to the schema fails
//! this test until it is classified.

use lanternfish_daemon::sbimport::sections::{Dir, SETTINGS};
use lanternfish_daemon::sbimport::{
    self, Answers, Class, Disposition, Opts, Plan, WIDENINGS, Widening, disposition,
};

fn plan(input: &str) -> Plan {
    sbimport::plan(
        input.as_bytes(),
        &Answers::default(),
        &Opts::new("/etc/lanternfish/secrets"),
    )
    .unwrap_or_else(|e| panic!("{input}: {e}"))
}

/// (key, a value, the class of its item, the direction in words)
const ROWS: &[(&str, &str, Class, &str)] = &[
    (
        "maxFileSize",
        "1000",
        Class::Residual,
        "carried as max_content_bytes (D42)",
    ),
    (
        "maxTrigramCount",
        "5",
        Class::Wider,
        "indexes more (no trigram cap)",
    ),
    (
        "reindexIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (timing)",
    ),
    (
        "resyncConnectionIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (timing)",
    ),
    (
        "resyncConnectionPollingIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (timing)",
    ),
    (
        "reindexRepoPollingIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (timing)",
    ),
    (
        "maxConnectionSyncJobConcurrency",
        "2",
        Class::NotTranslated,
        "none (concurrency)",
    ),
    (
        "maxRepoIndexingJobConcurrency",
        "2",
        Class::NotTranslated,
        "none (concurrency)",
    ),
    (
        "maxKnowledgeScanJobConcurrency",
        "2",
        Class::NotTranslated,
        "none (concurrency)",
    ),
    (
        "maxRepoGarbageCollectionJobConcurrency",
        "2",
        Class::NotTranslated,
        "none (concurrency)",
    ),
    (
        "maxAccountPermissionSyncJobConcurrency",
        "2",
        Class::NotTranslated,
        "none (concurrency)",
    ),
    (
        "maxRepoPermissionSyncJobConcurrency",
        "2",
        Class::NotTranslated,
        "none (concurrency)",
    ),
    (
        "repoGarbageCollectionGracePeriodMs",
        "1000",
        Class::NotTranslated,
        "none (shard retention)",
    ),
    (
        "repoIndexTimeoutMs",
        "1000",
        Class::NotTranslated,
        "none (not read by v5.1.16)",
    ),
    (
        "enablePublicAccess",
        "true",
        Class::NotTranslated,
        "none (access only)",
    ),
    (
        "repoDrivenPermissionSyncIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (access only)",
    ),
    (
        "userDrivenPermissionSyncIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (access only)",
    ),
    (
        "experiment_repoDrivenPermissionSyncIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (access only)",
    ),
    (
        "experiment_userDrivenPermissionSyncIntervalMs",
        "1000",
        Class::NotTranslated,
        "none (access only)",
    ),
];

#[test]
fn every_schema_settings_key_has_one_row() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/sourcebot/schema-v3/index.json")).unwrap();
    let mut keys: Vec<&str> = schema["definitions"]["Settings"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut table: Vec<&str> = SETTINGS.iter().map(|(k, _)| *k).collect();
    table.sort_unstable();
    let mut rows: Vec<&str> = ROWS.iter().map(|r| r.0).collect();
    rows.sort_unstable();
    assert_eq!(
        table, keys,
        "the importer's SETTINGS table against the schema"
    );
    assert_eq!(rows, keys, "this test's rows against the schema");
}

#[test]
fn each_settings_key_gets_its_class_and_a_direction() {
    for (key, value, class, dir) in ROWS {
        let p = plan(&format!(r#"{{"settings": {{"{key}": {value}}}}}"#));
        let ptr = format!("/settings/{key}");
        let it: Vec<_> = p.items.iter().filter(|i| i.pointer == ptr).collect();
        assert_eq!(it.len(), 1, "{key}: {it:#?}");
        assert_eq!(it[0].class, *class, "{key} ({dir}): {}", it[0].text);
        match it[0].class {
            Class::NotTranslated => assert!(
                it[0].text.contains("what is indexed"),
                "{key}: no direction: {}",
                it[0].text
            ),
            Class::Wider => assert!(it[0].text.starts_with("indexes more than the source")),
            _ => {}
        }
        let row = SETTINGS.iter().find(|(k, _)| k == key).unwrap().1;
        // By value: the trigram cap indexes more; the file-size cap is
        // carried (D42), the same on both sides.
        assert_eq!(
            matches!(row, Dir::ByValue),
            matches!(*class, Class::Wider | Class::Residual),
            "{key}"
        );
    }
}

/// The caps are compared by value, with the source's defaults when the
/// file is silent: 2,097,152 bytes and 20,000 trigrams.
#[test]
fn the_caps_by_value_and_by_default() {
    let class = |p: &Plan, ptr: &str| {
        p.items
            .iter()
            .find(|i| i.pointer == ptr)
            .map(|i| (i.class, i.text.clone()))
            .unwrap()
    };
    let p = plan("{}");
    let (c, t) = class(&p, "/settings/maxFileSize");
    assert_eq!(c, Class::Residual);
    assert!(
        t.contains("max_content_bytes = 2097152 (its default) (lanternfish's default too"),
        "{t}"
    );
    assert_eq!(
        p.content.max_content_bytes, None,
        "the default is not written"
    );
    let (c, t) = class(&p, "/settings/maxTrigramCount");
    assert_eq!(c, Class::Wider);
    assert!(t.contains("-max_trigram_count 20000 (its default)"), "{t}");
    // D42: carried as max_content_bytes up to the 16 MiB ceiling; above
    // it the ceiling is written and the rest named; 0 keeps the default.
    for (v, want, written) in [
        ("1048576", Class::Residual, Some(1_048_576)),
        ("2097152", Class::Residual, None),
        ("4000000", Class::Residual, Some(4_000_000)),
        ("16777216", Class::Residual, Some(16_777_216)),
        ("16777217", Class::FalseNegative, Some(16_777_216)),
    ] {
        let p = plan(&format!(r#"{{"settings": {{"maxFileSize": {v}}}}}"#));
        assert_eq!(class(&p, "/settings/maxFileSize").0, want, "{v}");
        assert_eq!(p.content.max_content_bytes, written, "{v}");
    }
    let (_, t) = class(
        &plan(r#"{"settings": {"maxFileSize": 20000000}}"#),
        "/settings/maxFileSize",
    );
    assert!(t.contains("files of 16777217 to 20000000 bytes"), "{t}");
    // No source value removes the trigram difference.
    let p = plan(r#"{"settings": {"maxTrigramCount": 1000000000}}"#);
    assert_eq!(class(&p, "/settings/maxTrigramCount").0, Class::Wider);
}

/// An environment override is named with its direction. The one that
/// indexes large files in the source is carried onto
/// `always_index_content` where its patterns translate (D42), each also at
/// any depth; a pattern that does not translate is named as a loss; any
/// other override is unverified.
#[test]
fn environment_overrides_carry_a_direction() {
    let p = plan(
        r#"{"environmentOverrides": {
          "ALWAYS_INDEX_FILE_PATTERNS": {"type": "string", "value": "*.sql, data/**/*.csv,{a,b}.txt"},
          "SOME_FLAG": {"type": "boolean", "value": true},
          "SOME_NUMBER": {"type": "number", "value": 3}}}"#,
    );
    let at = |k: &str, c: Class| {
        p.items
            .iter()
            .any(|i| i.pointer == format!("/environmentOverrides/{k}") && i.class == c)
    };
    assert!(at(
        "ALWAYS_INDEX_FILE_PATTERNS",
        Class::PossibleFalseNegative
    ));
    assert_eq!(
        p.content.always,
        ["*.sql", "**/*.sql", "data/**/*.csv", "**/data/**/*.csv"]
    );
    // The copies at any depth may index more: a widening, under the switch.
    assert!(at("ALWAYS_INDEX_FILE_PATTERNS", Class::Wider));
    let lost: Vec<&str> = p
        .items
        .iter()
        .filter(|i| {
            i.pointer == "/environmentOverrides/ALWAYS_INDEX_FILE_PATTERNS"
                && i.class == Class::FalseNegative
        })
        .map(|i| i.text.as_str())
        .collect();
    // "{a,b}.txt" splits at its comma (the importer's reading); both
    // halves are named, neither is carried.
    assert_eq!(lost.len(), 2, "{lost:?}");
    assert!(lost[0].contains(r#"pattern "{a" not carried"#), "{lost:?}");
    assert!(
        lost[1].contains(r#"pattern "b}.txt" not carried"#),
        "{lost:?}"
    );
    assert!(at("SOME_FLAG", Class::Residual));
    assert!(at("SOME_NUMBER", Class::Residual));
    // A value that is not a glob is named by position, never printed.
    let p = plan(
        r#"{"environmentOverrides": {"ALWAYS_INDEX_FILE_PATTERNS":
          {"type": "string", "value": "*.sql,postgres://u:SBCANARY-pw@db"}}}"#,
    );
    assert_eq!(p.content.always, ["*.sql", "**/*.sql"]);
    assert!(!format!("{:?}", p.items).contains("SBCANARY"));
    assert!(
        p.items
            .iter()
            .any(|i| i.class == Class::FalseNegative && i.text.contains("pattern #2 (not shown"))
    );
    // A credential-shaped pattern is a Secret by position: never carried,
    // shown or written.
    let p = plan(
        r#"{"environmentOverrides": {"ALWAYS_INDEX_FILE_PATTERNS":
          {"type": "string", "value": "**/*.sql,ghp_SBCANARY0123456789abcdefghijklmnop"}}}"#,
    );
    assert_eq!(p.content.always, ["**/*.sql"]);
    assert!(!format!("{:?}", p.items).contains("SBCANARY"));
    assert!(
        p.items
            .iter()
            .any(|i| i.class == Class::Secret && i.text.contains("pattern #2"))
    );
    // "**/*.sql" needs no copy, but its "**" may not mean what zoekt's
    // match meant: still a widening, under the switch (review LOW A).
    let wider = |p: &Plan| {
        p.items.iter().any(|i| {
            i.class == Class::Wider
                && i.pointer == "/environmentOverrides/ALWAYS_INDEX_FILE_PATTERNS"
        })
    };
    assert!(wider(&p));
    for v in ["a/**/b", "**/x"] {
        let p = plan(&format!(
            r#"{{"environmentOverrides": {{"ALWAYS_INDEX_FILE_PATTERNS":
              {{"type": "string", "value": "{v}"}}}}}}"#
        ));
        assert!(wider(&p), "{v}: {:#?}", p.items);
    }
    // Empty entries are listed, not skipped (review LOW B).
    let p = plan(
        r#"{"environmentOverrides": {"ALWAYS_INDEX_FILE_PATTERNS":
          {"type": "string", "value": "*.sql,, ,"}}}"#,
    );
    let empty: Vec<&str> = p
        .items
        .iter()
        .filter(|i| i.class == Class::PossibleFalseNegative && i.text.contains("is empty"))
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(empty.len(), 3, "{empty:?}");
    for n in ["#2 ", "#3 ", "#4 "] {
        assert!(empty.iter().any(|t| t.contains(n)), "{n}: {empty:?}");
    }
    // Not a string: not carried, named.
    let p = plan(
        r#"{"environmentOverrides": {"ALWAYS_INDEX_FILE_PATTERNS": {"type": "number", "value": 1}}}"#,
    );
    assert!(p.content.always.is_empty());
    assert!(p.items.iter().any(|i| {
        i.pointer == "/environmentOverrides/ALWAYS_INDEX_FILE_PATTERNS"
            && i.class == Class::FalseNegative
    }));
}

/// The switch: every widening has one entry, and each is listed today
/// (owner decision pending). Changing an entry to `Refused` is the change.
#[test]
fn every_widening_has_one_switchable_entry() {
    for w in [
        Widening::FileSizeCap,
        Widening::TrigramCap,
        Widening::TagCut,
        Widening::AmbiguousRefs,
        Widening::UncappedRevisions,
    ] {
        assert_eq!(
            WIDENINGS.iter().filter(|(x, _)| *x == w).count(),
            1,
            "{w:?}"
        );
        assert!(matches!(disposition(w), Disposition::Listed(_)), "{w:?}");
    }
    assert_eq!(WIDENINGS.len(), 5);
}

/// Every Not translated item anywhere carries a direction.
#[test]
fn every_not_translated_item_states_its_direction() {
    let p = plan(
        r#"{"settings": {"reindexIntervalMs": 5},
          "contexts": {"web": {"include": ["x"]}},
          "connections": {
            "g": {"type": "git", "url": "https://git.example.test/a/b.git"},
            "gl": {"type": "gitlab", "url": "https://gl.example.test", "groups": ["g"],
              "exclude": {"projects": ["zz/*"]}}}}"#,
    );
    let nt: Vec<_> = p.of(Class::NotTranslated).collect();
    assert!(nt.len() >= 2, "{nt:#?}");
    for i in nt {
        assert!(
            i.text.contains("what is indexed"),
            "{}: {}",
            i.pointer,
            i.text
        );
    }
}
