// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use ::windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use ::windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessHandleCount, WaitForSingleObject,
};

use super::*;

#[test]
fn terminal_conpty_exit_before_poll_registration() {
    let dir = tempfile::tempdir().unwrap();
    let hostname = system_shell().with_file_name("hostname.exe");
    let (program, options) = launch::options(dir.path(), Some(&hostname)).unwrap();
    let pty = launch::windows_pty(&options, SIZE).unwrap();
    let handle = HANDLE(pty.child_watcher().raw_handle());
    // SAFETY: pty owns this process handle for the duration of the wait.
    let result = unsafe { WaitForSingleObject(handle, u32::try_from(LIMIT.as_millis()).unwrap()) };
    assert_eq!(result, WAIT_OBJECT_0);

    // Deliberately start the poller after the real process is already gone.
    let session = Session::new(program, SIZE);
    let events = EventLoop::new(
        Arc::clone(&session.grid),
        Listener(Arc::clone(&session.state)),
        pty,
        true,
        false,
    )
    .unwrap();
    let reader = events.spawn();
    let (done, joined) = flume::bounded(1);
    thread::spawn(move || done.send(reader.join().is_ok()).unwrap());
    assert!(joined.recv_timeout(LIMIT).unwrap());
    assert_eq!(session.state.exit.get(), Some(&Some(0)));
    assert!(!screen(&session).trim().is_empty());
}

#[test]
fn terminal_conpty_replaces_full_width_autocomplete_rows() {
    let dir = tempfile::tempdir().unwrap();
    let size = WindowSize {
        num_cols: 68,
        ..SIZE
    };
    // A prompt redraws above a full line that ends with a supplementary Nerd Font icon.
    // Windows 10's console can wrap that icon onto another line despite DECAWM being off.
    let mut output = String::from("\x1b[2J\x1b[H");
    let row = "x".repeat(67);
    for input in ["/a", "/ad", "/re"] {
        output.push_str(&format!(
            "\x1b[?2026h\x1b[?7l\r\x1b[2K{input}\x1b[B\r{row}\u{f0257}\x1b[A\x1b[?7h\x1b[?2026l"
        ));
    }
    fs::write(dir.path().join("redraw.txt"), output).unwrap();
    let session = start(dir.path(), Some(&system_shell()), size).unwrap();
    session
        .input(
            concat!(
                "%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe -NoProfile -Command ",
                "\"[Console]::OutputEncoding=[Text.Encoding]::UTF8;",
                "[Console]::Write([IO.File]::ReadAllText('redraw.txt'))\" & exit 0\r"
            )
            .as_bytes()
            .to_vec(),
        )
        .unwrap();
    wait_for(&session, || session.status() != Status::Running);
    let text = screen(&session);
    assert!(text.contains("/re") && !text.contains("/a"), "{text:?}");
    assert!(text.contains('\u{f0257}'), "{text:?}");
}

#[test]
fn terminal_conpty_exit_includes_the_last_output() {
    let dir = tempfile::tempdir().unwrap();
    let session = start(dir.path(), Some(&system_shell()), SIZE).unwrap();
    // The marker is not present in the command echo. No wait between output and exit.
    session
        .input(b"@for /l %i in (1,1,3000) do @echo ARKE_FINAL_%i\rexit 19\r".to_vec())
        .unwrap();
    wait_for(&session, || session.status() != Status::Running);
    assert_eq!(session.status(), Status::Exited(Some(19)));
    assert!(screen(&session).contains("ARKE_FINAL_3000"));
}

#[test]
fn terminal_conpty_close_during_heavy_output_releases_the_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let session = start(dir.path(), Some(&system_shell()), SIZE).unwrap();
    session
        .input(b"@for /l %i in (1,1,1000000) do @echo ARKE_STREAM_%i\r".to_vec())
        .unwrap();
    wait_for(&session, || {
        screen(&session).lines().any(|line| {
            line.strip_prefix("ARKE_STREAM_")
                .is_some_and(|n| n.trim_end().parse::<u32>().is_ok())
        })
    });
    close_and_wait(session);
}

fn close_and_wait(session: Session) {
    let changes = session.changes();
    drop(session);
    let deadline = Instant::now() + LIMIT;
    while changes.recv_deadline(deadline).is_ok() {
        assert!(Instant::now() < deadline, "terminal kept producing output");
    }
    assert!(changes.is_disconnected(), "terminal did not shut down");
}

#[test]
fn terminal_conpty_releases_handles_on_exit_and_launch_failure() {
    // Other tests open handles in parallel. Count only in an isolated copy of this test.
    const CHILD: &str = "ARKE_CONPTY_COUNT_HANDLES";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("terminal_conpty_releases_handles_on_exit_and_launch_failure")
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    fn handles() -> u32 {
        let mut count = 0;
        // SAFETY: the process pseudo-handle needs no cleanup and count is writable.
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
        count
    }

    let dir = tempfile::tempdir().unwrap();
    let hostname = system_shell().with_file_name("hostname.exe");
    let (_, mut missing) = launch::options(dir.path(), Some(&hostname)).unwrap();
    // Fail in CreateProcessW, after the pipes and console have been created.
    missing.working_directory = Some(dir.path().join("missing"));
    let cycle = || {
        assert!(launch::windows_pty(&missing, SIZE).is_err());
        let session = start(dir.path(), Some(&hostname), SIZE).unwrap();
        wait_for(&session, || session.status() != Status::Running);
        assert_eq!(session.status(), Status::Exited(Some(0)));
        close_and_wait(session);
    };
    // Windows 10 itself retains a handle per CreatePseudoConsole/ClosePseudoConsole pair.
    // Compare the same number of native consoles, without any Arke pipes or workers.
    fn bare_console() {
        use ::windows::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole};
        use std::os::windows::io::AsRawHandle;
        let (input, _write) = io::pipe().unwrap();
        let (_read, output) = io::pipe().unwrap();
        // SAFETY: both pipes are open and remain alive until the console is closed.
        let console = unsafe {
            CreatePseudoConsole(
                COORD { X: 80, Y: 24 },
                HANDLE(input.as_raw_handle()),
                HANDLE(output.as_raw_handle()),
                0,
            )
        }
        .unwrap();
        // SAFETY: this is the only owner of the successfully created console.
        unsafe { ClosePseudoConsole(console) };
    }
    cycle(); // Initialize the Windows thread pool and the poller.
    bare_console();
    let before = handles();
    for _ in 0..12 {
        bare_console();
    }
    let baseline = handles();
    let native = baseline.saturating_sub(before);
    for _ in 0..6 {
        cycle();
    }
    let after = handles();
    assert!(
        after <= baseline + native + 3,
        "handle count grew from {baseline} to {after}; native consoles added {native}"
    );
}
