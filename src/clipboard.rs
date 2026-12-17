//! Minimal Windows clipboard access.
//!
//! Three formats matter for this tool:
//!   * `CF_HDROP` – Explorer "copy file" produces a file-drop list; the data
//!     is a `DROPFILES` structure that `DragQueryFileW` understands.
//!   * `FileNameW` / `FileName` – the OLE file-list formats.  Their payload is
//!     a list of paths terminated by an extra NUL, *not* a `DROPFILES`
//!     structure, so they are parsed by hand.  Apps built on .NET (and other
//!     OLE-only writers) publish files this way.
//!   * `CF_UNICODETEXT` – plain text paste.
//!
//! Note that `IsClipboardFormatAvailable` is not a reliable gate here: it only
//! reports what the *classic* clipboard knows about, so a file list published
//! by an OLE-only writer can be present while the check answers "not
//! available".  We therefore try every candidate format and use whichever one
//! actually carries data.

use std::path::PathBuf;
use std::time::Duration;

#[cfg(windows)]
mod sys {
    use core::ffi::c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn OpenClipboard(hwnd: *mut c_void) -> i32;
        pub fn CloseClipboard() -> i32;
        pub fn GetClipboardData(format: u32) -> *mut c_void;
        pub fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }

    // `DragQueryFileW` lives in shell32.dll, not user32.dll.
    #[link(name = "shell32")]
    unsafe extern "system" {
        pub fn DragQueryFileW(
            hdrop: *mut c_void,
            index: u32,
            buffer: *mut u16,
            buffer_len: u32,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        pub fn GlobalUnlock(mem: *mut c_void) -> i32;
        pub fn GlobalSize(mem: *mut c_void) -> usize;
        pub fn MultiByteToWideChar(
            codepage: u32,
            flags: u32,
            mb: *const u8,
            cb: i32,
            wide: *mut u16,
            wide_len: i32,
        ) -> i32;
    }
}

const CF_HDROP: u32 = 0x000E;
const CF_UNICODETEXT: u32 = 0x000D;

/// How long we are willing to wait for a clipboard owner to hand over its data.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(5000);

/// How often we retry opening the clipboard before giving up.
const OPEN_ATTEMPTS: usize = 12;

/// Pause between two attempts to open the clipboard.
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(80);

/// Everything a single clipboard read can yield.
#[derive(Default)]
pub struct Payload {
    /// File paths on the clipboard (Explorer "copy file", .NET file lists).
    pub files: Vec<PathBuf>,
    /// Plain text on the clipboard.
    pub text: Option<String>,
}

/// Read the clipboard once: file list and text together.
///
/// The clipboard is a single global resource and `OpenClipboard` fails with
/// `ERROR_ACCESS_DENIED` whenever another process happens to hold it open for
/// a moment (a file manager refreshing its view, another app copying, an
/// RDP/clipboard-manager hook, …).  Such a failure says nothing about the
/// *content* of the clipboard, so it must not be reported as "the clipboard is
/// empty" – the read is simply retried a few times.
///
/// Both the file list and the text are read inside the *same* open session:
/// opening the clipboard twice doubles the window in which another process can
/// grab it, and it would also let the content change between the two reads.
pub fn read_payload() -> Payload {
    #[cfg(windows)]
    {
        read_off_thread(read_payload_with_retry).unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        Payload::default()
    }
}

/// Open the clipboard, retrying while another process holds it.
#[cfg(windows)]
fn read_payload_with_retry() -> Payload {
    for attempt in 0..OPEN_ATTEMPTS {
        match read_payload_once() {
            Some(payload) => return payload,
            None if attempt + 1 < OPEN_ATTEMPTS => {
                std::thread::sleep(OPEN_RETRY_DELAY);
            }
            None => break,
        }
    }
    Payload::default()
}

/// Read the clipboard once. `None` means "could not open the clipboard".
#[cfg(windows)]
fn read_payload_once() -> Option<Payload> {
    use sys::*;
    use std::ffi::c_void;

    unsafe {
        if OpenClipboard(std::ptr::null_mut::<c_void>()) == 0 {
            return None;
        }
        let payload = read_payload_locked();
        CloseClipboard();
        Some(payload)
    }
}

/// Read every interesting format from the (already opened) clipboard.
#[cfg(windows)]
fn read_payload_locked() -> Payload {
    use sys::*;

    unsafe {
        let mut payload = Payload::default();

        // 1. The regular file-drop list (Explorer and most Windows apps).
        let hdrop = GetClipboardData(CF_HDROP);
        if !hdrop.is_null() {
            payload.files = files_from_drop_handle(hdrop);
        }

        // 2. The OLE path-list formats used by .NET based apps.
        if payload.files.is_empty() {
            for name in ["FileNameW", "FileName"] {
                let format = register_format(name);
                if format == 0 {
                    continue;
                }
                let handle = GetClipboardData(format);
                if handle.is_null() {
                    continue;
                }
                payload.files = paths_from_list_handle(handle, name.ends_with('W'));
                if !payload.files.is_empty() {
                    break;
                }
            }
        }

        // 3. Plain text.
        let handle = GetClipboardData(CF_UNICODETEXT);
        if !handle.is_null() {
            payload.text = text_from_global(handle);
        }

        payload
    }
}

/// Run a clipboard read on a worker thread.
///
/// Reading the clipboard can block: when the owner renders a format on demand
/// the request goes to the owning process, and if that process is busy the
/// call blocks.  Doing this on the GUI thread would freeze the window, so the
/// read happens elsewhere and the GUI gives up waiting after a short timeout.
#[cfg(windows)]
fn read_off_thread<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("patcher-clipboard".into())
        .spawn(move || {
            let _ = tx.send(read());
        });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(CLIPBOARD_TIMEOUT).ok()
}

/// Register a clipboard format by name (`RegisterClipboardFormatW`).
#[cfg(windows)]
fn register_format(name: &str) -> u32 {
    use sys::*;

    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
}

/// Read the file list out of a `DROPFILES` memory handle.
#[cfg(windows)]
fn files_from_drop_handle(handle: *mut std::ffi::c_void) -> Vec<PathBuf> {
    use sys::*;

    let mut result = Vec::new();
    unsafe {
        let count = DragQueryFileW(handle, u32::MAX, std::ptr::null_mut(), 0);
        for index in 0..count {
            let len = DragQueryFileW(handle, index, std::ptr::null_mut(), 0);
            let mut buf = vec![0u16; len as usize + 1];
            if DragQueryFileW(handle, index, buf.as_mut_ptr(), len + 1) > 0 {
                let text = String::from_utf16_lossy(&buf);
                let text = text.trim_end_matches('\0').to_string();
                if !text.is_empty() {
                    result.push(PathBuf::from(text));
                }
            }
        }
    }
    result
}

/// Read a NUL-separated list of paths (`FileNameW` / `FileName`).
#[cfg(windows)]
fn paths_from_list_handle(handle: *mut std::ffi::c_void, wide: bool) -> Vec<PathBuf> {
    use sys::*;

    let mut result = Vec::new();
    unsafe {
        let size = GlobalSize(handle);
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return result;
        }
        let text = if wide {
            let units = size / 2;
            let slice = std::slice::from_raw_parts(ptr as *const u16, units);
            // Decode the whole block at once so surrogate pairs stay intact.
            String::from_utf16_lossy(slice)
        } else {
            // The ANSI variant uses the system code page (GBK on zh-CN).
            let bytes = std::slice::from_raw_parts(ptr as *const u8, size);
            // The list ends at the first double NUL.
            let mut end = bytes.len();
            let mut i = 0;
            while i + 1 < bytes.len() {
                if bytes[i] == 0 && bytes[i + 1] == 0 {
                    end = i;
                    break;
                }
                i += 1;
            }
            ansi_to_wide(&bytes[..end])
        };
        for part in text.split('\0') {
            if part.is_empty() {
                break; // double NUL: end of list
            }
            result.push(PathBuf::from(part));
        }
        GlobalUnlock(handle);
    }
    result
}

/// Decode an ANSI (system code page) byte string into a Rust string.
#[cfg(windows)]
fn ansi_to_wide(bytes: &[u8]) -> String {
    use sys::*;

    const CP_ACP: u32 = 0;
    unsafe {
        if bytes.is_empty() {
            return String::new();
        }
        let needed = MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if needed <= 0 {
            return String::from_utf8_lossy(bytes).to_string();
        }
        let mut buf = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            buf.as_mut_ptr(),
            needed,
        );
        if written <= 0 {
            return String::from_utf8_lossy(bytes).to_string();
        }
        buf.truncate(written as usize);
        String::from_utf16_lossy(&buf)
    }
}

/// Read a NUL-terminated UTF-16 string out of a global memory handle.
///
/// The scan is bounded by the size of the global memory block: a payload
/// that is not NUL-terminated must not make us walk past the end of the
/// allocation.
#[cfg(windows)]
fn text_from_global(handle: *mut std::ffi::c_void) -> Option<String> {
    use sys::*;

    unsafe {
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let units = GlobalSize(handle) / std::mem::size_of::<u16>();
        let slice = std::slice::from_raw_parts(ptr as *const u16, units);
        let len = scan_utf16_units(slice);
        let text = String::from_utf16_lossy(&slice[..len]);
        GlobalUnlock(handle);
        Some(text)
    }
}

/// Length of the UTF-16 text at the start of `slice`, up to the first NUL.
///
/// The whole slice is scanned at most once and never past its end, so a
/// buffer without a terminator simply yields the full slice.
fn scan_utf16_units(slice: &[u16]) -> usize {
    slice
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(slice.len())
}

#[cfg(test)]
mod tests {
    use super::scan_utf16_units;

    #[test]
    fn scan_stops_at_the_first_nul() {
        let data: Vec<u16> = "abc\0def\0".encode_utf16().collect();
        assert_eq!(scan_utf16_units(&data), 3);
    }

    #[test]
    fn scan_without_terminator_stops_at_the_end() {
        let data: Vec<u16> = "abc".encode_utf16().collect();
        assert_eq!(scan_utf16_units(&data), 3);
    }

    #[test]
    fn scan_of_an_empty_slice_is_zero() {
        assert_eq!(scan_utf16_units(&[]), 0);
    }

    #[test]
    fn scan_keeps_surrogate_pairs_intact() {
        let text = "\u{1F600}";
        let data: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(scan_utf16_units(&data), data.len());
    }
}
