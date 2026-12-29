// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use std::os::unix::fs::PermissionsExt;

use super::*;

fn executable(dir: &Path, contents: &str) -> PathBuf {
    let path = dir.join("shell ; Ω");
    fs::write(&path, contents).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn terminal_rejects_executable_text_without_an_interpreter() {
    let dir = tempfile::tempdir().unwrap();
    for contents in ["exit 13\n", "#!\nexit 13\n"] {
        let shell = executable(dir.path(), contents);
        assert!(start(dir.path(), Some(&shell), SIZE).is_err());
    }
}

#[test]
fn terminal_fails_if_the_folder_disappears_after_validation() {
    let dir = tempfile::tempdir().unwrap();
    let (_, options) = launch::options(dir.path(), Some(&system_shell())).unwrap();
    dir.close().unwrap();
    let result = launch::linux_pty(&options, SIZE);
    assert!(matches!(result, Err(err) if err.kind() == io::ErrorKind::NotFound));
}

#[test]
fn terminal_close_reaps_a_shell_that_ignores_hangup() {
    let dir = tempfile::tempdir().unwrap();
    let shell = executable(
        dir.path(),
        "#!/bin/sh\ntrap '' HUP\necho $$ > pid\necho ARKE_READY\nexec /bin/sleep 20\n",
    );
    let session = start(dir.path(), Some(&shell), SIZE).unwrap();
    wait_for(&session, || screen(&session).contains("ARKE_READY"));
    let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
    let process = Path::new("/proc").join(pid.trim());
    assert!(process.exists());
    let changes = session.changes();
    drop(session);

    let deadline = Instant::now() + LIMIT;
    while let Ok(()) = changes.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        assert!(Instant::now() < deadline);
    }
    assert!(changes.is_disconnected(), "terminal waiter did not finish");
    assert!(!process.exists(), "shell was not reaped");
}
