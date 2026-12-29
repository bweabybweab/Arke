use std::ffi::c_void;
use std::io::Error;
use std::num::NonZeroU32;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::ptr;
use std::sync::{Arc, mpsc};

use parking_lot::Mutex;
use polling::os::iocp::{CompletionPacket, PollerIocpExt};
use polling::{Event, Poller};

use windows_sys::Win32::Foundation::{FALSE, HANDLE, TRUE};
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, GetExitCodeProcess, GetProcessId,
    PTP_CALLBACK_INSTANCE, PTP_WAIT, SetThreadpoolWait, WaitForThreadpoolWaitCallbacks,
};

use crate::tty::ChildEvent;

#[derive(Default)]
struct Registration {
    interest: Option<(Arc<Poller>, Event)>,
    pending: bool,
}

struct ChildExitSender {
    sender: mpsc::Sender<ChildEvent>,
    registration: Mutex<Registration>,
    child_handle: OwnedHandle,
}

/// WinAPI callback to run when child process exits.
unsafe extern "system" fn child_exit_callback(
    _: PTP_CALLBACK_INSTANCE,
    ctx: *mut c_void,
    _: PTP_WAIT,
    _: u32,
) {
    // The watcher waits for this callback before dropping the sender or its process handle.
    let event_tx = unsafe { &*ctx.cast::<ChildExitSender>() };
    let mut exit_code = 0_u32;
    let status = unsafe { GetExitCodeProcess(event_tx.child_handle.as_raw_handle(), &mut exit_code) };
    let exit_status = if status == FALSE { None } else { Some(ExitStatus::from_raw(exit_code)) };
    event_tx.sender.send(ChildEvent::Exited(exit_status)).ok();

    let mut registration = event_tx.registration.lock();
    if let Some((poller, event)) = registration.interest.take() {
        poller.post(CompletionPacket::new(event)).ok();
    } else {
        // A short-lived child may already be gone before the IO thread starts.
        registration.pending = true;
    }
}

pub struct ChildExitWatcher {
    wait: PTP_WAIT,
    event_rx: mpsc::Receiver<ChildEvent>,
    context: Arc<ChildExitSender>,
    pid: Option<NonZeroU32>,
}

impl ChildExitWatcher {
    pub fn new(child_handle: OwnedHandle) -> Result<ChildExitWatcher, Error> {
        let (sender, event_rx) = mpsc::channel();
        let context = Arc::new(ChildExitSender {
            sender,
            registration: Mutex::default(),
            child_handle,
        });
        let wait = unsafe {
            CreateThreadpoolWait(
                Some(child_exit_callback),
                Arc::as_ptr(&context).cast_mut().cast(),
                ptr::null(),
            )
        };
        if wait == 0 {
            return Err(Error::last_os_error());
        }

        let handle = context.child_handle.as_raw_handle();
        let pid = unsafe { NonZeroU32::new(GetProcessId(handle)) };
        unsafe { SetThreadpoolWait(wait, handle, ptr::null()) };
        Ok(ChildExitWatcher { event_rx, context, pid, wait })
    }

    pub fn event_rx(&self) -> &mpsc::Receiver<ChildEvent> {
        &self.event_rx
    }

    pub fn register(&self, poller: &Arc<Poller>, event: Event) {
        let mut registration = self.context.registration.lock();
        if registration.pending {
            registration.pending = false;
            poller.post(CompletionPacket::new(event)).ok();
        } else {
            registration.interest = Some((poller.clone(), event));
        }
    }

    pub fn deregister(&self) {
        self.context.registration.lock().interest = None;
    }

    /// Retrieve the process handle of the underlying child process.
    ///
    /// This function does **not** pass ownership of the raw handle to you,
    /// and the handle is only guaranteed to be valid while the hosted application
    /// has not yet been destroyed.
    ///
    /// If you terminate the process using this handle, the terminal will get a
    /// timeout error, and the child watcher will emit an `Exited` event.
    pub fn raw_handle(&self) -> HANDLE {
        self.context.child_handle.as_raw_handle()
    }

    /// Retrieve the Process ID associated to the underlying child process.
    pub fn pid(&self) -> Option<NonZeroU32> {
        self.pid
    }
}

impl Drop for ChildExitWatcher {
    fn drop(&mut self) {
        unsafe {
            // Disarm first, then cancel queued work and wait out any callback already running.
            SetThreadpoolWait(self.wait, ptr::null_mut(), ptr::null());
            WaitForThreadpoolWaitCallbacks(self.wait, TRUE);
            CloseThreadpoolWait(self.wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsHandle;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::PTY_CHILD_EVENT_TOKEN;
    use super::*;

    #[test]
    pub fn event_is_emitted_when_child_exits() {
        const WAIT_TIMEOUT: Duration = Duration::from_millis(200);

        let poller = Arc::new(Poller::new().unwrap());

        let mut child = Command::new("cmd.exe").spawn().unwrap();
        let child_exit_watcher =
            ChildExitWatcher::new(child.as_handle().try_clone_to_owned().unwrap()).unwrap();
        child_exit_watcher.register(&poller, Event::readable(PTY_CHILD_EVENT_TOKEN));

        child.kill().unwrap();

        // Poll for the event or fail with timeout if nothing has been sent.
        let mut events = polling::Events::new();
        poller.wait(&mut events, Some(WAIT_TIMEOUT)).unwrap();
        assert_eq!(events.iter().next().unwrap().key, PTY_CHILD_EVENT_TOKEN);
        // Verify that at least one `ChildEvent::Exited` was received.
        let expected_status = ExitStatus::from_raw(1);
        assert_eq!(
            child_exit_watcher.event_rx().try_recv(),
            Ok(ChildEvent::Exited(Some(expected_status)))
        );
    }
}
