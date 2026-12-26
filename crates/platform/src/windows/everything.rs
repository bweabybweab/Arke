// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Everything 1.4.1 QUERY2W, from voidtools' ipc/everything_ipc.h. Background threads only.

use arke_core::index_query::BestBy;
use std::cell::RefCell;
use std::io::{ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

#[cfg(test)]
mod tests;

const PROBE: u32 = 0x204;
const RESULTS: u32 = 0x354;
const MAX_BYTES: usize = 16 << 20;

/// A live index entry. Everything can omit metadata it hasn't gathered.
pub struct Item {
    /// Full path as reported by the index.
    pub path: PathBuf,
    /// Folder result flag.
    pub is_dir: bool,
    /// Bytes, when indexed.
    pub size: Option<u64>,
    /// Last write time.
    pub modified: Option<SystemTime>,
    /// Windows file attributes.
    pub attributes: Option<u32>,
}

fn letter(path: &Path) -> Option<u8> {
    match path.as_os_str().as_encoded_bytes() {
        [c, b':'] | [c, b':', b'\\'] if c.is_ascii_alphabetic() => Some(c.to_ascii_uppercase()),
        _ => None,
    }
}

/// The requested volumes present in the loaded default database. NTFS has a second check.
pub fn indexed_drives(letters: &[(u8, bool)], cancel: &AtomicBool) -> Result<Vec<u8>> {
    let mut roots = Vec::new();
    if letters.is_empty() {
        return Ok(roots);
    }
    let client = client(cancel)?;
    if !request(client, r"^[A-Z]:\\?$", PROBE, 1, cancel, &mut |item| {
        if let Some(c) = letter(&item.path) {
            roots.push(c);
        }
        true
    })? {
        return Err(ErrorKind::TimedOut.into());
    }
    let mut covered = Vec::new();
    for &(c, ntfs) in letters {
        check(cancel)?;
        if roots.contains(&c)
            && (!ntfs
                || send(
                    client,
                    WM_USER,
                    400,
                    isize::from(c - b'A'),
                    Duration::from_millis(250),
                )? != 0)
        {
            covered.push(c);
        }
    }
    Ok(covered)
}

/// Visit live candidates. False means a deliberate stop or a partial answer at the deadline.
pub fn query(
    pattern: &str,
    sort: BestBy,
    cancel: &AtomicBool,
    visit: &mut dyn FnMut(Item) -> bool,
) -> Result<bool> {
    let order = match sort {
        BestBy::Match => 1,
        BestBy::Smallest => 5,
        BestBy::Largest => 6,
        BestBy::Oldest => 13,
        BestBy::Newest => 14,
    };
    request(client(cancel)?, pattern, RESULTS, order, cancel, visit)
}

fn check(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

fn client(cancel: &AtomicBool) -> Result<HWND> {
    check(cancel)?;
    // SAFETY: static class name, no title filter.
    let hwnd = unsafe { FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION"), None) }
        .map_err(|_| ErrorKind::NotConnected)?;
    if send(hwnd, WM_USER, 401, 0, Duration::from_millis(250))? == 0 {
        return Err(ErrorKind::NotConnected.into());
    }
    Ok(hwnd)
}

fn send(hwnd: HWND, msg: u32, w: usize, l: isize, remaining: Duration) -> Result<usize> {
    let mut result = 0;
    let ms = remaining.as_millis().min(250) as u32;
    if ms == 0 {
        return Err(ErrorKind::TimedOut.into());
    }
    // SAFETY: synchronous; any COPYDATA and its backing storage are live through the send.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(w),
            LPARAM(l),
            SMTO_ABORTIFHUNG,
            ms,
            Some(&raw mut result),
        )
    };
    if ok.0 == 0 {
        return Err(ErrorKind::TimedOut.into());
    }
    Ok(result)
}

thread_local! {
    static REPLY: RefCell<(HWND, usize, Option<Vec<u8>>)> = RefCell::default();
}

fn accept(hwnd: HWND, id: usize, len: usize) -> bool {
    id != 0
        && len <= MAX_BYTES
        && REPLY.with_borrow(|(window, expected, data)| {
            *window == hwnd && *expected == id && data.is_none()
        })
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA && l.0 != 0 {
        // SAFETY: Windows marshals the COPYDATASTRUCT for the duration of this message.
        let data = unsafe { &*(l.0 as *const COPYDATASTRUCT) };
        let len = data.cbData as usize;
        if !data.lpData.is_null() && accept(hwnd, data.dwData, len) {
            // SAFETY: cbData bytes are readable until the callback returns.
            let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), len) };
            REPLY.with_borrow_mut(|state| state.2 = Some(bytes.to_vec()));
            return LRESULT(1);
        }
        return LRESULT(0);
    }
    // SAFETY: unchanged window procedure arguments.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

struct Window(HWND);

impl Window {
    fn new() -> Result<Self> {
        static REGISTERED: OnceLock<bool> = OnceLock::new();
        let name = w!("ArkeEverythingReply");
        // SAFETY: the current executable stays loaded.
        let instance = unsafe { GetModuleHandleW(None) }.map_err(std::io::Error::other)?;
        if !REGISTERED.get_or_init(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance.into(),
                lpszClassName: name,
                ..Default::default()
            };
            // SAFETY: static procedure and class name.
            unsafe { RegisterClassW(&raw const wc) != 0 }
        }) {
            return Err(ErrorKind::NotConnected.into());
        }
        // SAFETY: message-only window of our registered class, destroyed on this thread.
        unsafe {
            CreateWindowExW(
                Default::default(),
                name,
                None,
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            )
        }
        .map(Self)
        .map_err(std::io::Error::other)
    }

    fn expect(&self, id: u32) {
        REPLY.set((self.0, id as usize, None));
    }

    fn receive(&self, cancel: &AtomicBool, until: Instant) -> Result<Vec<u8>> {
        loop {
            check(cancel)?;
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            if let Some(data) = REPLY.with_borrow_mut(|state| state.2.take()) {
                return Ok(data);
            }
            super::overlays::wait(remaining.min(Duration::from_millis(20)));
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        REPLY.take();
        // SAFETY: owned by this thread and not used after drop.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn maximum(mask: u32) -> u32 {
    if mask == PROBE { 64 } else { 1024 }
}

fn request(
    client: HWND,
    pattern: &str,
    mask: u32,
    sort: u32,
    cancel: &AtomicBool,
    visit: &mut dyn FnMut(Item) -> bool,
) -> Result<bool> {
    let reply = Window::new()?;
    let hwnd = reply.0.0 as usize;
    let mut data: Vec<_> = [hwnd as u32, 0, 12, 0, maximum(mask), mask, sort]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    data.extend(
        arke_core::wide(pattern)
            .into_iter()
            .flat_map(u16::to_le_bytes),
    );
    pages(
        mask,
        cancel,
        |offset, deadline| {
            static NEXT: AtomicU32 = AtomicU32::new(1);
            let id = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
            reply.expect(id);
            data[4..8].copy_from_slice(&id.to_le_bytes());
            data[12..16].copy_from_slice(&offset.to_le_bytes());
            let copy = COPYDATASTRUCT {
                dwData: 18,
                cbData: data.len().try_into().map_err(|_| ErrorKind::InvalidInput)?,
                lpData: data.as_mut_ptr().cast(),
            };
            if send(
                client,
                WM_COPYDATA,
                hwnd,
                (&raw const copy) as isize,
                deadline.saturating_duration_since(Instant::now()),
            )? == 0
            {
                return Err(ErrorKind::NotConnected.into());
            }
            reply.receive(cancel, deadline)
        },
        visit,
    )
}

fn take<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    let (value, rest) = data.split_first_chunk().ok_or(ErrorKind::InvalidData)?;
    *data = rest;
    Ok(*value)
}

fn word(data: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(data)?))
}

fn string(data: &mut &[u8]) -> Result<String> {
    let len = (word(data)? as usize)
        .checked_mul(2)
        .ok_or(ErrorKind::InvalidData)?;
    let bytes = data.split_off(..len).ok_or(ErrorKind::InvalidData)?;
    if take::<2>(data)? != [0; 2] {
        return Err(ErrorKind::InvalidData.into());
    }
    char::decode_utf16(
        bytes
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]])),
    )
    .map(|c| {
        c.ok()
            .filter(|c| *c != '\0')
            .ok_or_else(|| ErrorKind::InvalidData.into())
    })
    .collect()
}

fn pages(
    mask: u32,
    cancel: &AtomicBool,
    mut fetch: impl FnMut(u32, Instant) -> Result<Vec<u8>>,
    visit: &mut dyn FnMut(Item) -> bool,
) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut offset = 0;
    let mut end = u32::MAX;
    loop {
        check(cancel)?;
        let until = deadline.min(Instant::now() + Duration::from_secs(1));
        let bytes = match fetch(offset, until) {
            Err(e)
                if offset != 0 && e.kind() == ErrorKind::TimedOut && Instant::now() >= deadline =>
            {
                return Ok(false);
            }
            result => result?,
        };
        let mut header = bytes.as_slice();
        let total = word(&mut header)?;
        let count = word(&mut header)?;
        let next = offset.checked_add(count).ok_or(ErrorKind::InvalidData)?;
        if bytes.len() > MAX_BYTES
            || count > maximum(mask)
            || word(&mut header)? != offset
            || word(&mut header)? != mask
            || (count == 0 && offset < total)
            || (count != 0 && next > total)
        {
            return Err(ErrorKind::InvalidData.into());
        }
        let _returned_sort = word(&mut header)?;
        end = end.min(total);
        let mut previous = 20 + 8 * count as usize;
        for index in offset..next {
            check(cancel)?;
            if Instant::now() >= deadline {
                return Ok(false);
            }
            if index >= end {
                break;
            }
            let flags = word(&mut header)?;
            let start = word(&mut header)? as usize;
            if start < previous {
                return Err(ErrorKind::InvalidData.into());
            }
            let mut row = bytes.get(start..).ok_or(ErrorKind::InvalidData)?;
            let path = string(&mut row)?;
            let (size, modified, attributes) = if mask == RESULTS {
                let size = i64::from_le_bytes(take(&mut row)?);
                let ticks = u64::from_le_bytes(take(&mut row)?);
                let attrs = word(&mut row)?;
                (
                    u64::try_from(size).ok(),
                    match ticks {
                        0 | u64::MAX => None,
                        _ => arke_core::time::system_time_from_filetime(ticks),
                    },
                    (attrs != u32::MAX).then_some(attrs),
                )
            } else {
                (None, None, None)
            };
            let file_list = string(&mut row)?;
            previous = bytes.len() - row.len();
            if file_list.is_empty()
                && (flags & 2 != 0) == (mask == PROBE)
                && !visit(Item {
                    path: path.into(),
                    is_dir: flags & 1 != 0,
                    size,
                    modified,
                    attributes,
                })
            {
                return Ok(false);
            }
        }
        if next >= end {
            return Ok(true);
        }
        offset = next;
    }
}
