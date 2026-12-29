// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use std::sync::{Arc, Weak};

use alacritty_terminal::Term;
use alacritty_terminal::event::WindowSize;
use alacritty_terminal::event_loop::Msg;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::vte::ansi::Processor;

use super::{Listener, Sender, Session, State, Status};

/// A real terminal model with a recording channel in place of the native IO loop.
pub fn test_session(size: WindowSize) -> (Session, TestPeer) {
    let program = if cfg!(windows) {
        r"C:\Windows\System32\cmd.exe"
    } else {
        "/bin/sh"
    };
    let session = Session::new(program.into(), size);
    let (tx, messages) = flume::unbounded();
    let _ = session.state.sender.set(Sender::Test(tx));
    let peer = TestPeer {
        messages,
        grid: Arc::downgrade(&session.grid),
        state: Arc::downgrade(&session.state),
        parser: Processor::new(),
    };
    (session, peer)
}

/// The shell side of a [`test_session`]. Keeping it must not keep a terminal alive.
pub struct TestPeer {
    /// Input, size changes and shutdown requests from the session.
    pub messages: flume::Receiver<Msg>,
    grid: Weak<FairMutex<Term<Listener>>>,
    state: Weak<State>,
    parser: Processor,
}

impl TestPeer {
    /// Feed the next chunk of shell output, retaining partial VT and UTF-8 sequences.
    pub fn output(&mut self, bytes: &[u8]) {
        if let Some(state) = self.state.upgrade()
            && state.finished.get().is_none()
            && let Some(grid) = self.grid.upgrade()
        {
            self.parser.advance(&mut *grid.lock(), bytes);
            if self.parser.sync_bytes_count() < bytes.len() {
                state.wake();
            }
        }
    }

    /// Publish a normal child exit after the last output.
    pub fn exit(&self, code: i32) {
        if let Some(state) = self.state.upgrade() {
            state.finish(Status::Exited(Some(code)));
        }
    }
}
