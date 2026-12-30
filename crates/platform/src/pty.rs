// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Interactive terminal sessions. One owner, one IO loop, and a grid kept after the shell exits.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSendError, EventLoopSender, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52, Term};
use parking_lot::Mutex;

mod launch;
#[cfg(any(test, feature = "test-support"))]
mod test_support;
#[cfg(any(test, feature = "test-support"))]
pub use test_support::{TestPeer, test_session};
#[cfg(test)]
mod tests;

/// The shell's state, independent of pending redraws.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Input can still be sent.
    Running,
    /// The last output has been read. A signal or a missing exit code gives `None`.
    Exited(Option<i32>),
    /// IO stopped without a shell exit.
    Failed,
}

/// The only owner of a running shell. Dropping it requests shutdown without waiting for IO.
pub struct Session {
    program: PathBuf,
    grid: Arc<FairMutex<Term<Listener>>>,
    state: Arc<State>,
    changes: flume::Receiver<()>,
}

/// Receives terminal events on the IO thread, including callbacks made with the grid locked.
#[derive(Clone)]
pub struct Listener(Arc<State>);

struct State {
    sender: OnceLock<Sender>,
    wake: flume::Sender<()>,
    size: Mutex<WindowSize>,
    pending_title: Mutex<Option<String>>,
    // ChildExit precedes the last read; only the waiter publishes the final status.
    exit: OnceLock<Option<i32>>,
    finished: OnceLock<Status>,
}

enum Sender {
    Pty(EventLoopSender),
    #[cfg(any(test, feature = "test-support"))]
    Test(flume::Sender<Msg>),
}

/// Start a shell in a disk folder. Resolve the program and access the folder on a worker.
pub fn start(dir: &Path, shell: Option<&Path>, size: WindowSize) -> io::Result<Session> {
    let size = Size::checked(size)?;
    let (program, options) = launch::options(dir, shell)?;
    let session = Session::new(program, size.0);
    #[cfg(windows)]
    let pty = launch::windows_pty(&options, size.0)?;
    #[cfg(target_os = "linux")]
    let pty = launch::linux_pty(&options, size.0)?;
    let state = Arc::clone(&session.state);
    let events = EventLoop::new(
        Arc::clone(&session.grid),
        Listener(Arc::clone(&state)),
        pty,
        options.drain_on_exit,
        false,
    )?;
    let _ = state.sender.set(Sender::Pty(events.channel()));
    let reader = events.try_spawn()?;
    // Dropping the returned loop closes the PTY and can block in ClosePseudoConsole.
    // If the waiter can't start, returning the error drops the session and sends Shutdown.
    thread::Builder::new()
        .name("terminal-wait".into())
        .spawn(move || {
            let joined = reader.join().is_ok();
            let status = match (joined, state.exit.get()) {
                (true, Some(code)) => Status::Exited(*code),
                _ => Status::Failed,
            };
            state.finish(status);
        })?;
    Ok(session)
}

impl Session {
    fn new(program: PathBuf, size: WindowSize) -> Self {
        let (wake, changes) = flume::bounded(1);
        let state = Arc::new(State {
            sender: OnceLock::new(),
            wake,
            size: Mutex::new(size),
            pending_title: Mutex::new(None),
            exit: OnceLock::new(),
            finished: OnceLock::new(),
        });
        let config = Config {
            osc52: Osc52::Disabled,
            ..Config::default()
        };
        let term = Term::new(config, &Size(size), Listener(Arc::clone(&state)));
        Self {
            program,
            grid: Arc::new(FairMutex::new(term)),
            state,
            changes,
        }
    }

    /// The absolute executable path, without command-line quoting.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// The live terminal, or the last screen and scrollback after exit.
    pub fn grid(&self) -> &FairMutex<Term<Listener>> {
        &self.grid
    }

    /// One pending wake at most. Read [`Self::status`] and the grid on every wake.
    pub fn changes(&self) -> flume::Receiver<()> {
        self.changes.clone()
    }

    /// Latest shell title since the previous wake. An empty title restores the tab label.
    pub fn take_title(&self) -> Option<String> {
        self.state.pending_title.lock().take()
    }

    /// Whether to keep accepting input.
    pub fn status(&self) -> Status {
        self.state
            .finished
            .get()
            .copied()
            .unwrap_or(Status::Running)
    }

    /// Queue bytes for the shell without blocking on the PTY.
    pub fn input(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.state.input(bytes)
    }

    /// Resize the PTY and grid together. On `WouldBlock` neither changed; retry next frame.
    pub fn resize(&self, size: WindowSize) -> io::Result<()> {
        let dimensions = Size::checked(size)?;
        let mut term = self
            .grid
            .try_lock_unfair()
            .ok_or(io::ErrorKind::WouldBlock)?;
        // After exit only the final grid remains, and it still needs to fit the pane.
        if self.status() == Status::Running {
            self.state.send(Msg::Resize(size))?;
        }
        term.resize(dimensions);
        *self.state.size.lock() = size;
        drop(term);
        self.state.wake();
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.state.send(Msg::Shutdown);
    }
}

impl State {
    fn send(&self, message: Msg) -> io::Result<()> {
        if self.finished.get().is_some() && !matches!(message, Msg::Shutdown) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match self.sender.get().ok_or(io::ErrorKind::BrokenPipe)? {
            Sender::Pty(tx) => tx.send(message).map_err(|err| match err {
                EventLoopSendError::Io(err) => err,
                EventLoopSendError::Send(_) => io::ErrorKind::BrokenPipe.into(),
            }),
            #[cfg(any(test, feature = "test-support"))]
            Sender::Test(tx) => tx
                .send(message)
                .map_err(|flume::SendError(_)| io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn input(&self, bytes: Vec<u8>) -> io::Result<()> {
        // A zero-length write stalls the PTY writer.
        if bytes.is_empty() {
            return Ok(());
        }
        self.send(Msg::Input(bytes.into()))
    }

    fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    fn finish(&self, status: Status) {
        let _ = self.finished.set(status);
        self.wake();
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup => self.0.wake(),
            Event::PtyWrite(text) => {
                let _ = self.0.input(text.into_bytes());
            }
            Event::TextAreaSizeRequest(format) => {
                let size = *self.0.size.lock();
                let _ = self.0.input(format(size).into_bytes());
            }
            Event::ChildExit(status) => {
                let _ = self.0.exit.set(status.code());
            }
            Event::Exit => {
                let _ = self.0.exit.set(None);
            }
            Event::Title(title) => *self.0.pending_title.lock() = Some(title),
            Event::ResetTitle => *self.0.pending_title.lock() = Some(String::new()),
            // Shell titles are tab labels only. Never change the OS window or clipboard.
            _ => (),
        }
    }
}

struct Size(WindowSize);

impl Size {
    fn checked(size: WindowSize) -> io::Result<Self> {
        // ConPTY takes signed dimensions. Alacritty also computes pixel sizes in u16.
        if !(2..=i16::MAX as u16).contains(&size.num_cols)
            || !(1..=i16::MAX as u16).contains(&size.num_lines)
            || size.num_cols.checked_mul(size.cell_width).is_none()
            || size.num_lines.checked_mul(size.cell_height).is_none()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self(size))
    }
}

impl Dimensions for Size {
    fn columns(&self) -> usize {
        usize::from(self.0.num_cols)
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.0.num_lines)
    }

    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
}
