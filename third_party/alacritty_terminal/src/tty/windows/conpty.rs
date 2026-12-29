use log::warn;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, c_void};
use std::io::{Error, Result};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::{mem, ptr};

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CloseThreadpoolWork, CreateProcessW, CreateThreadpoolWork,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, PTP_CALLBACK_INSTANCE, PTP_WORK,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, SubmitThreadpoolWork, UpdateProcThreadAttribute,
    WaitForThreadpoolWorkCallbacks,
};

use crate::event::{OnResize, WindowSize};
use crate::tty::Options;
use crate::tty::windows::blocking::{UnblockedReader, UnblockedWriter};
use crate::tty::windows::child::ChildExitWatcher;
use crate::tty::windows::{Pty, ReadPipe, cmdline, win32_string};

mod runtime;

const PIPE_CAPACITY: usize = crate::event_loop::READ_BUFFER_SIZE;

/// The output reader must outlive the console, including on a failed launch.
pub struct Conpty {
    handle: HPCON,
    close_work: PTP_WORK,
    pub(super) conout: ReadPipe,
}

unsafe extern "system" fn close_console(_: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WORK) {
    // The callback owns the HPCON from the moment start_close submits it.
    unsafe { (runtime::api().close)(ctx as HPCON) };
}

impl Conpty {
    pub(super) fn start_close(&mut self) {
        if self.handle != 0 {
            self.handle = 0;
            self.conout.start_draining();
            // On Windows 10 this can block until the last output has been read.
            unsafe { SubmitThreadpoolWork(self.close_work) };
        }
    }
}

impl Drop for Conpty {
    fn drop(&mut self) {
        self.start_close();
        self.conout.discard_remaining();
        unsafe {
            WaitForThreadpoolWorkCallbacks(self.close_work, FALSE);
            CloseThreadpoolWork(self.close_work);
        }
    }
}

struct AttributeList(Vec<usize>);

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast()) };
    }
}

pub fn new(config: &Options, window_size: WindowSize, cache: &std::path::Path) -> Result<Pty> {
    let api = runtime::load(cache)?;
    // Use the system default pipe size. Neither parent copy of a console endpoint may
    // survive launch, or ReadFile/WriteFile cannot see the peer disconnect.
    let (conout, conout_pty_handle) = miow::pipe::anonymous(0)?;
    let (conin_pty_handle, conin) = miow::pipe::anonymous(0)?;
    let conin = UnblockedWriter::new(conin, PIPE_CAPACITY)?;
    let mut handle: HPCON = 0;
    let result = unsafe {
        (api.create)(
            window_size.into(),
            conin_pty_handle.as_raw_handle(),
            conout_pty_handle.as_raw_handle(),
            runtime::GLYPH_WIDTH_WCSWIDTH,
            &mut handle,
        )
    };
    if result < 0 {
        return Err(Error::from_raw_os_error(result));
    }

    // Reserve the close operation before starting a child. If setup fails here, close the
    // output pipe first so even a synchronous ClosePseudoConsole cannot block on a write.
    let close_work = unsafe {
        CreateThreadpoolWork(Some(close_console), handle as *mut c_void, ptr::null())
    };
    if close_work == 0 {
        let error = Error::last_os_error();
        drop(conout);
        unsafe { (api.close)(handle) };
        return Err(error);
    }
    let conout = UnblockedReader::new(conout, PIPE_CAPACITY).inspect_err(|_| unsafe {
        CloseThreadpoolWork(close_work);
        (api.close)(handle);
    })?;
    let backend = Conpty { handle, close_work, conout };
    // Drop these before the backend on every error path as well as on success.
    let _console_ends = (conin_pty_handle, conout_pty_handle);
    let child = spawn_child(config, handle)?;
    let child_watcher = ChildExitWatcher::new(child)?;
    Ok(Pty { backend, conin, child_watcher })
}

fn spawn_child(config: &Options, handle: HPCON) -> Result<OwnedHandle> {
    let mut startup: STARTUPINFOEXW = unsafe { mem::zeroed() };
    startup.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
    // Leave the standard handles null so the child does not inherit the host's handles.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;

    // The first call fails by design and supplies the required size in bytes. Allocate
    // pointer-aligned storage and only delete lists that were successfully initialized.
    let mut size = 0;
    unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
    if size == 0 {
        return Err(Error::last_os_error());
    }
    let mut storage = vec![0usize; size.div_ceil(mem::size_of::<usize>())];
    startup.lpAttributeList = storage.as_mut_ptr().cast();
    if unsafe { InitializeProcThreadAttributeList(startup.lpAttributeList, 1, 0, &mut size) } == 0 {
        return Err(Error::last_os_error());
    }
    let _attributes = AttributeList(storage);
    let success = unsafe {
        UpdateProcThreadAttribute(
            startup.lpAttributeList,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            handle as *const c_void,
            mem::size_of::<HPCON>(),
            ptr::null_mut(),
            ptr::null(),
        )
    };
    if success == 0 {
        return Err(Error::last_os_error());
    }

    let mut cmdline = win32_string(&cmdline(config));
    let cwd = config.working_directory.as_ref().map(win32_string);
    let mut creation_flags = EXTENDED_STARTUPINFO_PRESENT;
    let custom_env_block = convert_custom_env(&config.env);
    let custom_env_block_pointer = match &custom_env_block {
        Some(custom_env_block) => {
            creation_flags |= CREATE_UNICODE_ENVIRONMENT;
            custom_env_block.as_ptr().cast()
        },
        None => ptr::null(),
    };

    let mut proc_info: PROCESS_INFORMATION = unsafe { mem::zeroed() };
    let success = unsafe {
        CreateProcessW(
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            creation_flags,
            custom_env_block_pointer,
            cwd.as_ref().map_or_else(ptr::null, |s| s.as_ptr()),
            &startup.StartupInfo,
            &mut proc_info,
        )
    };
    if success == 0 {
        return Err(Error::last_os_error());
    }

    // CreateProcessW gives the caller ownership of both handles.
    unsafe {
        drop(OwnedHandle::from_raw_handle(proc_info.hThread));
        Ok(OwnedHandle::from_raw_handle(proc_info.hProcess))
    }
}

// Windows environment variables are case-insensitive, and the caller is responsible for
// deduplicating environment variables, so do that here while converting.
//
// https://learn.microsoft.com/en-us/previous-versions/troubleshoot/windows/win32/createprocess-cannot-eliminate-duplicate-variables#environment-variables
fn convert_custom_env(custom_env: &HashMap<String, String>) -> Option<Vec<u16>> {
    // Windows inherits parent's env when no `lpEnvironment` parameter is specified.
    if custom_env.is_empty() {
        return None;
    }

    let mut converted_block = Vec::new();
    let mut all_env_keys = HashSet::new();
    for (custom_key, custom_value) in custom_env {
        let custom_key_os = OsStr::new(custom_key);
        if all_env_keys.insert(custom_key_os.to_ascii_uppercase()) {
            add_windows_env_key_value_to_block(
                &mut converted_block,
                custom_key_os,
                OsStr::new(&custom_value),
            );
        } else {
            warn!(
                "Omitting environment variable pair with duplicate key: \
                 '{custom_key}={custom_value}'"
            );
        }
    }

    // Pull the current process environment after, to avoid overwriting the user provided one.
    for (inherited_key, inherited_value) in std::env::vars_os() {
        if all_env_keys.insert(inherited_key.to_ascii_uppercase()) {
            add_windows_env_key_value_to_block(
                &mut converted_block,
                &inherited_key,
                &inherited_value,
            );
        }
    }

    converted_block.push(0);
    Some(converted_block)
}

// According to the `lpEnvironment` parameter description:
// https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessa#parameters
//
// > An environment block consists of a null-terminated block of null-terminated strings. Each
// string is in the following form:
// >
// > name=value\0
fn add_windows_env_key_value_to_block(block: &mut Vec<u16>, key: &OsStr, value: &OsStr) {
    block.extend(key.encode_wide());
    block.push('=' as u16);
    block.extend(value.encode_wide());
    block.push(0);
}

impl OnResize for Conpty {
    fn on_resize(&mut self, window_size: WindowSize) {
        if self.handle != 0 {
            let result = unsafe { (runtime::api().resize)(self.handle, window_size.into()) };
            if result < 0 {
                // OnResize has no result; surface the error through the IO loop.
                self.conout.fail(Error::from_raw_os_error(result));
            }
        }
    }
}

impl From<WindowSize> for COORD {
    fn from(window_size: WindowSize) -> Self {
        let lines = window_size.num_lines;
        let columns = window_size.num_cols;
        COORD { X: columns as i16, Y: lines as i16 }
    }
}
