// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use std::fs;
use std::time::{Duration, Instant};

use alacritty_terminal::index::Point;

use super::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

const SIZE: WindowSize = WindowSize {
    num_lines: 24,
    num_cols: 160,
    cell_width: 8,
    cell_height: 16,
};
const LIMIT: Duration = Duration::from_secs(10);

fn system_shell() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe")
    }
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/bin/sh")
    }
}

fn wait_for(session: &Session, ready: impl Fn() -> bool) {
    let changes = session.changes();
    let deadline = Instant::now() + LIMIT;
    while !ready() {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "terminal did not reach the expected state");
        changes.recv_timeout(left).unwrap();
    }
}

fn screen(session: &Session) -> String {
    let term = session.grid().lock();
    term.bounds_to_string(
        Point::default(),
        Point::new(term.bottommost_line(), term.last_column()),
    )
}

#[test]
fn terminal_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("space ; Ω");
    fs::create_dir(&dir).unwrap();
    #[cfg(target_os = "linux")]
    let dir = dir.canonicalize().unwrap();
    let shell = system_shell();
    let session = start(&dir, Some(&shell), SIZE).unwrap();
    assert_eq!(session.program(), shell);

    // Only the shell's answer, not its echo of the command, contains the expanded path.
    let command = if cfg!(windows) {
        "echo ARKE_%CD%\r"
    } else {
        "printf 'ARKE_%s\\n' \"$PWD\"\r"
    };
    session.input(command.as_bytes().to_vec()).unwrap();
    let expected = format!("ARKE_{}", dir.display());
    wait_for(&session, || screen(&session).contains(&expected));

    let size = WindowSize {
        num_lines: 20,
        num_cols: 100,
        ..SIZE
    };
    let deadline = Instant::now() + LIMIT;
    while let Err(err) = session.resize(size) {
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    {
        let term = session.grid().lock();
        assert_eq!((term.columns(), term.screen_lines()), (100, 20));
    }
    session.input(b"exit 7\r".to_vec()).unwrap();
    wait_for(&session, || session.status() != Status::Running);
    assert_eq!(session.status(), Status::Exited(Some(7)));
    assert!(session.input(vec![b'x']).is_err());
}

#[test]
fn terminal_closing_a_live_shell_releases_the_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let session = start(dir.path(), Some(&system_shell()), SIZE).unwrap();
    session.input(b"echo ARKE_READY\r".to_vec()).unwrap();
    wait_for(&session, || screen(&session).contains("ARKE_READY"));
    assert_eq!(session.status(), Status::Running);
    let changes = session.changes();
    drop(session);

    // The waiter holds the last sender until the IO loop and its PTY have been dropped.
    let deadline = Instant::now() + LIMIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero());
        match changes.recv_timeout(left) {
            Ok(()) => (),
            Err(flume::RecvTimeoutError::Disconnected) => break,
            Err(flume::RecvTimeoutError::Timeout) => panic!("terminal did not shut down"),
        }
    }
}

#[test]
fn terminal_rejects_invalid_launches_instead_of_substituting_a_shell_or_folder() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let file = dir.join("not a program ; Ω.exe");
    fs::write(&file, "not an executable").unwrap();
    let missing = dir.join("missing.exe");
    let system = system_shell();
    let mut nul = system.clone();
    nul.as_mut_os_string().push("\0other.exe");
    for shell in [
        Path::new(""),
        Path::new(system.file_name().unwrap()),
        &missing,
        &file,
        &nul,
        dir,
    ] {
        assert!(
            start(dir, Some(shell), SIZE).is_err(),
            "{}",
            shell.display()
        );
    }
    for folder in [
        Path::new("."),
        &file,
        &missing,
        Path::new("sftp://h/dir"),
        Path::new("archive:///test.zip!/"),
    ] {
        assert!(
            start(folder, Some(&system), SIZE).is_err(),
            "{}",
            folder.display()
        );
    }
}

#[test]
fn terminal_disconnected_io_does_not_resize_just_the_grid() {
    let (session, peer) = test_session(SIZE);
    drop(peer);
    assert_eq!(
        session.input(vec![b'x']).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    let size = WindowSize {
        num_cols: 80,
        ..SIZE
    };
    assert_eq!(
        session.resize(size).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(session.grid().lock().columns(), 160);
}

#[test]
fn terminal_busy_resize_and_replies_use_the_last_applied_size() {
    let (session, mut peer) = test_session(SIZE);
    let changes = session.changes();
    let next = WindowSize {
        num_cols: 80,
        num_lines: 12,
        ..SIZE
    };
    {
        let _busy = session.grid().lock();
        assert_eq!(
            session.resize(next).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    session.input(Vec::new()).unwrap();
    assert!(peer.messages.is_empty());
    session.resize(next).unwrap();
    assert!(
        matches!(peer.messages.try_recv(), Ok(Msg::Resize(size)) if size.num_cols == 80 && size.num_lines == 12)
    );
    peer.output(b"\xce");
    peer.output(b"\xa9\x1b[14t\x1b[18t");
    assert_eq!(screen(&session).trim(), "Ω");
    for reply in ["\x1b[4;192;640t", "\x1b[8;12;80t"] {
        assert!(
            matches!(peer.messages.try_recv(), Ok(Msg::Input(bytes)) if bytes.as_ref() == reply.as_bytes())
        );
    }
    // A final result must survive an already outstanding redraw.
    peer.exit(9);
    assert_eq!(changes.try_recv(), Ok(()));
    assert!(changes.is_empty());
    assert_eq!(session.status(), Status::Exited(Some(9)));
    session.resize(SIZE).unwrap();
    assert_eq!(session.grid().lock().columns(), 160);
    assert_eq!(screen(&session).trim(), "Ω");
    assert!(peer.messages.is_empty(), "resizing scrollback needs no PTY");
    drop(session);
    assert!(matches!(peer.messages.try_recv(), Ok(Msg::Shutdown)));
    assert!(peer.messages.is_empty());
}
