//! Windows 10's inbox console reflows full-width TUI rows and loses cursor moves.
//! Keep the matched Microsoft console and DLL together, including in portable builds.

use std::fs::{self, File};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE};
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

use super::win32_string;

// ConPTY's conpty.h: match the grid's per-codepoint width accounting.
pub(super) const GLYPH_WIDTH_WCSWIDTH: u32 = 0x10;

macro_rules! runtime {
    ($arch:literal) => {
        const FILES: [(&str, &[u8]); 2] = [
            (
                "conpty.dll",
                include_bytes!(concat!("../../../../conpty/", $arch, "/conpty.dll")),
            ),
            (
                "OpenConsole.exe",
                include_bytes!(concat!("../../../../conpty/", $arch, "/OpenConsole.exe")),
            ),
        ];
    };
}
#[cfg(target_arch = "x86_64")]
runtime!("x64");
#[cfg(target_arch = "aarch64")]
runtime!("arm64");
#[cfg(target_arch = "x86")]
runtime!("x86");

type Create = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type Resize = unsafe extern "system" fn(HPCON, COORD) -> i32;
type Close = unsafe extern "system" fn(HPCON);

pub(super) struct Api {
    pub create: Create,
    pub resize: Resize,
    pub close: Close,
    // Deny writes and replacement for as long as the DLL can start another console.
    _files: [File; 2],
}

static API: OnceLock<Api> = OnceLock::new();

pub(super) fn api() -> &'static Api {
    API.get().expect("console created before resize or close")
}

fn verified(dir: &Path, (name, bytes): (&str, &[u8])) -> Result<File> {
    let mut file = File::options()
        .read(true)
        .share_mode(1)
        .open(dir.join(name))?;
    if file.metadata()?.len() != bytes.len() as u64 {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut buf = [0; 16384];
    for part in bytes.chunks(buf.len()) {
        file.read_exact(&mut buf[..part.len()])?;
        if part != &buf[..part.len()] {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(file)
}

fn install(dir: &Path) -> Result<()> {
    if dir.try_exists()? {
        return Ok(());
    }
    // Publish the pair atomically. Another Arke process can win the same race.
    let staging = dir.with_extension(format!("tmp-{}", std::process::id()));
    fs::create_dir(&staging)?;
    let result = (|| {
        for (name, bytes) in FILES {
            File::create_new(staging.join(name))?.write_all(bytes)?;
        }
        fs::rename(&staging, dir)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
        if dir.is_dir() {
            return Ok(());
        }
    }
    result
}

pub(super) fn load(cache: &Path) -> Result<&'static Api> {
    static INIT: Mutex<()> = Mutex::new(());
    let _lock = INIT.lock().unwrap();
    if let Some(api) = API.get() {
        return Ok(api);
    }
    if !cache.is_absolute() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let root = cache.join("conpty-1.25.261218001");
    fs::create_dir_all(&root)?;
    let dir = root.join(std::env::consts::ARCH);
    install(&dir)?;
    let files = [verified(&dir, FILES[0])?, verified(&dir, FILES[1])?];
    let path = win32_string(&dir.join("conpty.dll"));
    // The path is absolute, both files match the embedded bytes, and dependencies
    // resolve only from System32. Never search the shell's directory or PATH.
    let module = unsafe {
        LoadLibraryExW(
            path.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(Error::last_os_error());
    }
    // These signatures are from the same package's inc/conpty.h. A successfully
    // loaded module stays mapped for the process lifetime, including close callbacks.
    unsafe {
        let (Some(create), Some(resize), Some(close)) = (
            GetProcAddress(module, c"ConptyCreatePseudoConsole".as_ptr().cast()),
            GetProcAddress(module, c"ConptyResizePseudoConsole".as_ptr().cast()),
            GetProcAddress(module, c"ConptyClosePseudoConsole".as_ptr().cast()),
        ) else {
            FreeLibrary(module);
            return Err(ErrorKind::Unsupported.into());
        };
        Ok(API.get_or_init(|| Api {
            create: std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(create),
            resize: std::mem::transmute::<unsafe extern "system" fn() -> isize, Resize>(resize),
            close: std::mem::transmute::<unsafe extern "system" fn() -> isize, Close>(close),
            _files: files,
        }))
    }
}
