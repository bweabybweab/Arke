// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Resolve the executable separately from the working directory. Neither is a command line.

use std::path::{Path, PathBuf};
use std::{env, io};

use alacritty_terminal::tty;
use arke_core::net::bare_server;
use arke_core::site::{Site, site_of};

pub(super) fn options(dir: &Path, shell: Option<&Path>) -> io::Result<(PathBuf, tty::Options)> {
    if site_of(dir) != Site::Disk || !dir.is_absolute() || bare_server(dir).is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let (path, program) = match shell {
        Some(path) => executable(path).ok_or(io::ErrorKind::InvalidInput)?,
        None => default_shell().ok_or(io::ErrorKind::NotFound)?,
    };
    #[cfg(windows)]
    if arke_core::path::is_unc(dir)
        && path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"))
    {
        // cmd would silently switch to the Windows folder.
        return Err(io::ErrorKind::Unsupported.into());
    }
    if !dir.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    // Check search permission before allocating a PTY. The child also checks the actual chdir.
    #[cfg(target_os = "linux")]
    can_execute(dir)?;

    let options = tty::Options {
        shell: Some(tty::Shell::new(program, Vec::new())),
        working_directory: Some(dir.to_owned()),
        drain_on_exit: true,
        env: [
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
        ]
        .into(),
        #[cfg(windows)]
        escape_args: true,
    };
    Ok((path, options))
}

#[cfg(windows)]
pub(super) fn windows_pty(options: &tty::Options, size: super::WindowSize) -> io::Result<tty::Pty> {
    let cache = crate::paths::local_dir().ok_or(io::ErrorKind::NotFound)?;
    tty::new(options, size, &cache)
}

fn default_shell() -> Option<(PathBuf, String)> {
    #[cfg(windows)]
    let var = "ComSpec";
    #[cfg(target_os = "linux")]
    let var = "SHELL";
    if let Some(value) = env::var_os(var)
        && let Some(found) = executable(Path::new(&value))
    {
        return Some(found);
    }
    #[cfg(windows)]
    {
        executable(&PathBuf::from(env::var_os("SystemRoot")?).join(r"System32\cmd.exe"))
    }
    #[cfg(target_os = "linux")]
    {
        executable(Path::new("/bin/sh"))
    }
}

/// The path the user sees and the one program string the PTY backend takes.
fn executable(path: &Path) -> Option<(PathBuf, String)> {
    let text = path.to_str()?;
    if !path.is_absolute() || text.contains('\0') {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let found = crate::linux::apps::find_program(text)?;
        can_execute(&found).ok()?;
        Some((found, text.to_owned()))
    }
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::GetBinaryTypeW;
        use windows::Win32::System::WindowsProgramming::{SCS_32BIT_BINARY, SCS_64BIT_BINARY};
        use windows::core::PCWSTR;

        if text.contains('"') || !path.extension()?.eq_ignore_ascii_case("exe") {
            return None;
        }
        let name = arke_core::wide(path);
        let mut kind = 0;
        // SAFETY: name is NUL-terminated and kind is writable for the call.
        unsafe { GetBinaryTypeW(PCWSTR(name.as_ptr()), &mut kind) }.ok()?;
        if !matches!(kind, SCS_32BIT_BINARY | SCS_64BIT_BINARY) {
            return None;
        }
        // Alacritty quotes arguments only; CreateProcess gets the program verbatim.
        Some((path.to_owned(), format!("\"{text}\"")))
    }
}

// Open the slave by name: older kernels reject TIOCGPTPEER with EINVAL, which
// rustix-openpty treats as fatal. Both descriptors must be close-on-exec from birth.
#[cfg(target_os = "linux")]
pub(super) fn linux_pty(
    options: &tty::Options,
    size: alacritty_terminal::event::WindowSize,
) -> io::Result<tty::Pty> {
    use rustix::fs::{Mode, open};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use tty::ToWinsize as _;

    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = openpt(flags)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave = open(ptsname(&master, Vec::new())?, flags.into(), Mode::empty())?;
    rustix::termios::tcsetwinsize(&slave, size.to_winsize())?;
    tty::from_fd(options, 0, master, slave)
}

#[cfg(target_os = "linux")]
fn can_execute(path: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: name stays alive and NUL-terminated throughout access.
    if unsafe { libc::access(name.as_ptr(), libc::X_OK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
