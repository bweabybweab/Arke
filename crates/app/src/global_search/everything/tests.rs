// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;
use arke_core::fake::FakeFs;

fn source() -> Source {
    let fs = FakeFs::new();
    let dir = |name: &str| Entry::new(name, EntryKind::Dir, 0, None, 0);
    fs.insert_dir(
        r"C:\",
        vec![
            dir("Users"),
            dir("excluded"),
            dir("project"),
            dir("target"),
            Entry::new("link", EntryKind::Link { is_dir: true }, 0, None, 0),
        ],
    );
    fs.insert_dir(
        r"C:\project",
        vec![
            dir("target"),
            Entry::new("Cargo.toml", EntryKind::File, 0, None, 0),
        ],
    );
    Source::new(
        vec![r"C:\".into()],
        fs,
        Profiles {
            dir: r"C:\Users".into(),
            mine: Some(r"C:\Users\me".into()),
        },
        BuildRules {
            skip_build_dirs: true,
            excluded: vec![r"C:\excluded".into()],
            ..Default::default()
        },
        flume::bounded(1).0,
    )
}

fn item(path: &str) -> ipc::Item {
    ipc::Item {
        path: path.into(),
        is_dir: false,
        size: Some(42),
        modified: Some(std::time::SystemTime::UNIX_EPOCH),
        attributes: Some(0),
    }
}

#[test]
fn scope_and_rules_precede_filesystem_access() {
    let source = source();
    let rules = source.rules.read();
    let cancel = AtomicBool::new(false);
    let mut rows = Rows::new(&source, &rules, &cancel);
    for path in [
        r"C:",
        r"C:\",
        r"C:rel",
        r"D:\a",
        r"\\host\a",
        r"\\?\C:\a",
        r"C:\x\..\b",
        r"C:\a:b",
        r"C:\NUL.txt",
        r"C:\bad.\x",
        r"C:\a \x",
        r"C:\.\x",
        r"C:\Users\other\doc",
        r"C:\excluded\x",
        r"C:\project\target\a",
        r"C:\link\b",
        r"C:\#recycle\child.txt",
    ] {
        assert!(!rows.allowed(Path::new(path)), "{path}");
    }
    for path in [
        r"C:\excluded",
        r"C:\project\target",
        r"C:\target\doc",
        r"C:\#recycle",
    ] {
        assert!(rows.allowed(Path::new(path)), "{path}");
    }
}

#[test]
fn impossible_passes_never_scan_the_drive() {
    let source = source();
    for (text, names) in [
        (r"docs\", NameMatch::Exact),
        (r"docs\ ext:txt", NameMatch::Similar),
    ] {
        let q = iq::Query {
            names,
            ..iq::Query::parse(text, Default::default())
        };
        let (hits, partial) = source
            .run(
                &q,
                10,
                false,
                &Default::default(),
                &AtomicBool::new(false),
                |_, _, _, _| panic!("a query without a searchable name requested a scan"),
            )
            .unwrap();
        assert!(hits.is_empty() && !partial);
    }
}

#[test]
fn omitted_metadata_is_read_only_for_matching_names_and_kinds() {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\",
        vec![Entry::new("report", EntryKind::Dir, 0, None, 0)],
    );
    let mut source = source();
    source.fs = fs.clone();
    let q = iq::Query::parse("folder: report", Default::default());
    let (hits, partial) = source
        .run(
            &q,
            10,
            false,
            &Default::default(),
            &AtomicBool::new(false),
            |_, _, _, visit| {
                for (path, is_dir) in [
                    (r"C:\report.txt", false),
                    (r"C:\other", true),
                    (r"C:\report", true),
                ] {
                    visit(ipc::Item {
                        is_dir,
                        attributes: None,
                        ..item(path)
                    });
                }
                Ok(true)
            },
        )
        .unwrap();
    assert!(!partial);
    assert_eq!(hits[0].path, Path::new(r"C:\report"));
    assert_eq!(fs.statted(), [PathBuf::from(r"C:\report")]);
}

#[test]
fn pages_are_filtered_before_limits_and_deduplicated() {
    let source = source();
    let q = iq::Query {
        names: NameMatch::Exact,
        ..iq::Query::parse("report ext:txt", Default::default())
    };
    let (hits, partial) = source
        .run(
            &q,
            3,
            false,
            &Default::default(),
            &AtomicBool::new(false),
            |pattern, _, _, visit| {
                assert!(pattern.contains("report"));
                assert!(pattern.contains("txt"));
                for _ in 0..1024 {
                    assert!(visit(item(r"C:\excluded\report.txt")));
                }
                for p in [
                    r"c:\report.txt",
                    r"C:\REPORT.txt",
                    r"C:\report.png",
                    r"C:\report2.txt",
                ] {
                    assert!(visit(item(p)));
                }
                Ok(false)
            },
        )
        .unwrap();
    assert!(partial);
    assert_eq!(hits.len(), 2);
    assert!(
        hits.iter()
            .all(|h| h.path.starts_with(r"C:\") && h.size == 42)
    );
    assert!(
        !candidate_pattern(
            &source.roots,
            &iq::Query::parse("!no (.*) content:private", Default::default())
        )
        .contains("private")
    );
}
