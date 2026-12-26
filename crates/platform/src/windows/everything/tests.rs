// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;

fn string(out: &mut Vec<u8>, value: &str) {
    let units = arke_core::wide(value);
    out.extend(((units.len() - 1) as u32).to_le_bytes());
    out.extend(units.into_iter().flat_map(u16::to_le_bytes));
}

fn page(offset: u32, flags: u32, list: &str) -> Vec<u8> {
    let mut bytes: Vec<_> = [2, 1, offset, RESULTS, 1, flags, 28]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    string(&mut bytes, r"C:\春 day.txt");
    bytes.extend((1_i64 << 35).to_le_bytes());
    bytes.extend(116_444_736_000_000_000_u64.to_le_bytes());
    bytes.extend(32_u32.to_le_bytes());
    string(&mut bytes, list);
    bytes
}

#[test]
fn imported_first_page_does_not_hide_local_rows() {
    let mut items = vec![];
    let done = pages(
        RESULTS,
        &AtomicBool::new(false),
        |offset, _| {
            Ok(page(
                offset,
                1,
                if offset == 0 { "offline.efu" } else { "" },
            ))
        },
        &mut |item| {
            items.push(item);
            true
        },
    )
    .unwrap();
    assert!(done);
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.path, PathBuf::from(r"C:\春 day.txt"));
    assert!(item.is_dir);
    assert_eq!(item.size, Some(1 << 35));
    assert_eq!(item.modified, Some(SystemTime::UNIX_EPOCH));
    assert_eq!(item.attributes, Some(32));
}

#[test]
fn volume_requires_drive_flag_and_root() {
    for (name, flags, expected) in [
        ("c:", 2, Some(b'C')),
        (r"D:\", 3, Some(b'D')),
        (r"D:\dir", 2, None),
        ("C:", 1, None),
    ] {
        let mut data: Vec<_> = [1, 1, 0, PROBE, 1, flags, 28]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        string(&mut data, name);
        string(&mut data, "");
        let mut root = None;
        pages(
            PROBE,
            &AtomicBool::new(false),
            |_, _| Ok(data.clone()),
            &mut |item| {
                root = letter(&item.path);
                true
            },
        )
        .unwrap();
        assert_eq!(root, expected);
    }
    assert!(
        indexed_drives(&[], &AtomicBool::new(false))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn malformed_replies_never_reach_visitor() {
    let bytes = page(0, 0, "");
    let mut cases: Vec<_> = (0..bytes.len()).map(|end| bytes[..end].to_vec()).collect();
    for at in [4, 8, 12, 24, 28] {
        let mut bad = bytes.clone();
        bad[at..at + 4].fill(255);
        cases.push(bad);
    }
    for bad in cases {
        let err = pages(
            RESULTS,
            &AtomicBool::new(false),
            |_, _| Ok(bad.clone()),
            &mut |_| panic!(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn wait_is_bounded_and_ignores_unrelated_messages() {
    let cancel = AtomicBool::new(false);
    let window = Window::new().unwrap();
    window.expect(42);
    assert!(!accept(window.0, 43, 20));
    assert!(!accept(window.0, 42, MAX_BYTES + 1));
    assert_eq!(
        window.receive(&cancel, Instant::now()).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(
        window.receive(&cancel, Instant::now()).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
}

#[test]
#[ignore = "requires the default Everything instance and an indexed NTFS temp drive"]
fn running_client() {
    let cancel = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ArkeProbe7G-report.txt");
    std::fs::write(&path, b"probe").unwrap();
    let drive = path.as_os_str().as_encoded_bytes()[0].to_ascii_uppercase();
    assert_eq!(indexed_drives(&[(drive, true)], &cancel).unwrap(), [drive]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut found = false;
        assert!(
            query(
                r"ArkeProbe7G-report\.txt$",
                BestBy::Match,
                &cancel,
                &mut |item| {
                    found |= item.path == path && !item.is_dir && item.size == Some(5);
                    true
                }
            )
            .unwrap()
        );
        if found {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(200));
    }
}
