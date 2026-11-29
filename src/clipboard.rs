//! Native Win32 Shared Clipboard Engine (Text, Screenshots/Images, and Explorer Files/Folders)
//!
//! Uses `AddClipboardFormatListener` (`WM_CLIPBOARDUPDATE`) on a dedicated hidden `HWND_MESSAGE`
//! thread — 0% idle CPU, instant event-driven detection for:
//! - `CF_HDROP` (Windows Explorer Ctrl+C on files & folders)
//! - `CF_DIB` (Screenshots / Snipaste / Win+Shift+S / copied images)
//! - `CF_UNICODETEXT` (Text / code / URLs)
//!
//! Built-in content-hash anti-echo guard prevents infinite sync loops between machines.

use crate::state::AppState;
use crate::transfer::{BulkJob, TransferEngine};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM},
    Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        IsClipboardFormatAvailable, OpenClipboard, RemoveClipboardFormatListener, SetClipboardData,
    },
    Win32::System::LibraryLoader::GetModuleHandleW,
    Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT},
    Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
    Win32::UI::Shell::{DragQueryFileW, ShellExecuteW, DROPFILES, HDROP},
    Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        HWND_MESSAGE, MSG, SW_SHOWNORMAL, WM_CLIPBOARDUPDATE, WNDCLASSW,
    },
};

#[derive(Default)]
struct EchoGuard {
    last_remote_hash: u64,
    last_remote_at: Option<Instant>,
    last_local_hash: u64,
}

static ECHO_GUARD: OnceLock<Mutex<EchoGuard>> = OnceLock::new();

fn echo_guard() -> &'static Mutex<EchoGuard> {
    ECHO_GUARD.get_or_init(|| Mutex::new(EchoGuard::default()))
}

pub fn hash_bytes(tag: u8, data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (tag as u64).wrapping_mul(0x9e37_79b9);
    // Sample evenly for huge buffers (> 1MB) while still hashing full length + boundaries
    let step = if data.len() > 1_048_576 {
        data.len() / 65536
    } else {
        1
    };
    let mut i = 0;
    while i < data.len() {
        h ^= data[i] as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
        i += step;
    }
    h ^= data.len() as u64;
    h = h.wrapping_mul(0x100_0000_01b3);
    h ^ (h >> 33)
}

pub fn hash_paths(paths: &[PathBuf]) -> u64 {
    let mut buf = Vec::new();
    for p in paths {
        buf.extend_from_slice(p.to_string_lossy().as_bytes());
        buf.push(0);
    }
    hash_bytes(3, &buf)
}

fn mark_remote_written(hash: u64) {
    let mut g = echo_guard().lock();
    g.last_remote_hash = hash;
    g.last_remote_at = Some(Instant::now());
    g.last_local_hash = hash;
}

fn is_echo_or_duplicate(hash: u64) -> bool {
    let mut g = echo_guard().lock();
    if let Some(at) = g.last_remote_at {
        if g.last_remote_hash == hash && at.elapsed() < Duration::from_secs(3) {
            return true;
        }
    }
    if g.last_local_hash == hash {
        return true;
    }
    g.last_local_hash = hash;
    false
}

#[cfg(windows)]
unsafe fn open_clipboard_retry(hwnd: HWND) -> bool {
    for _ in 0..8 {
        if OpenClipboard(hwnd).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    false
}

/// Writes UTF-8 text into the local Windows clipboard (`CF_UNICODETEXT`) without echoing back.
#[cfg(windows)]
pub fn write_clipboard_text(text: &str) -> bool {
    let hash = hash_bytes(1, text.as_bytes());
    mark_remote_written(hash);

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * 2;

    unsafe {
        if !open_clipboard_retry(HWND::default()) {
            return false;
        }
        let ok = (|| -> bool {
            if EmptyClipboard().is_err() {
                return false;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
                return false;
            };
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hmem.0)).is_err() {
                let _ = GlobalFree(hmem);
                return false;
            }
            true
        })();
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(windows))]
pub fn write_clipboard_text(_text: &str) -> bool {
    false
}

/// Writes raw `CF_DIB` bitmap bytes into the local Windows clipboard without echoing back.
#[cfg(windows)]
pub fn write_clipboard_dib(dib_bytes: &[u8]) -> bool {
    if dib_bytes.len() < 40 {
        return false;
    }
    let hash = hash_bytes(2, dib_bytes);
    mark_remote_written(hash);

    unsafe {
        if !open_clipboard_retry(HWND::default()) {
            return false;
        }
        let ok = (|| -> bool {
            if EmptyClipboard().is_err() {
                return false;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, dib_bytes.len()) else {
                return false;
            };
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(dib_bytes.as_ptr(), ptr as *mut u8, dib_bytes.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_DIB.0 as u32, HANDLE(hmem.0)).is_err() {
                let _ = GlobalFree(hmem);
                return false;
            }
            true
        })();
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(windows))]
pub fn write_clipboard_dib(_dib_bytes: &[u8]) -> bool {
    false
}

/// Writes local file/folder paths into Windows clipboard as native `CF_HDROP` (`DROPFILES`),
/// enabling native `Ctrl+V` paste in File Explorer, Desktop, WeChat, Feishu, VS Code, etc.!
#[cfg(windows)]
pub fn write_clipboard_files(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let hash = hash_paths(paths);
    mark_remote_written(hash);

    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        wide_list.extend(p.as_os_str().to_string_lossy().encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0); // Double-null terminator required by DROPFILES

    let header_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = header_size + wide_list.len() * 2;

    let drop_hdr = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: false.into(),
        fWide: true.into(),
    };

    unsafe {
        if !open_clipboard_retry(HWND::default()) {
            return false;
        }
        let ok = (|| -> bool {
            if EmptyClipboard().is_err() {
                return false;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes) else {
                return false;
            };
            let ptr = GlobalLock(hmem) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(
                &drop_hdr as *const DROPFILES as *const u8,
                ptr,
                header_size,
            );
            std::ptr::copy_nonoverlapping(
                wide_list.as_ptr() as *const u8,
                ptr.add(header_size),
                wide_list.len() * 2,
            );
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_HDROP.0 as u32, HANDLE(hmem.0)).is_err() {
                let _ = GlobalFree(hmem);
                return false;
            }
            true
        })();
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(windows))]
pub fn write_clipboard_files(_paths: &[PathBuf]) -> bool {
    false
}

#[cfg(windows)]
enum LocalClipboardPayload {
    Files(Vec<PathBuf>),
    ImageDib(Vec<u8>),
    Text(String),
}

#[cfg(windows)]
unsafe fn read_local_clipboard(
    sync_text: bool,
    sync_image: bool,
    sync_files: bool,
) -> Option<LocalClipboardPayload> {
    if !open_clipboard_retry(HWND::default()) {
        return None;
    }

    let result = (|| -> Option<LocalClipboardPayload> {
        // Priority 1: Explorer Files / Folders (CF_HDROP)
        if sync_files && IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() {
            if let Ok(handle) = GetClipboardData(CF_HDROP.0 as u32) {
                let hdrop = HDROP(handle.0);
                let count = DragQueryFileW(hdrop, u32::MAX, None);
                if count > 0 && count <= 5000 {
                    let mut paths = Vec::with_capacity(count as usize);
                    for idx in 0..count {
                        let len = DragQueryFileW(hdrop, idx, None);
                        if len > 0 {
                            let mut buf = vec![0u16; (len + 1) as usize];
                            let written = DragQueryFileW(hdrop, idx, Some(&mut buf));
                            if written > 0 {
                                let s = String::from_utf16_lossy(&buf[..written as usize]);
                                paths.push(PathBuf::from(s));
                            }
                        }
                    }
                    if !paths.is_empty() {
                        return Some(LocalClipboardPayload::Files(paths));
                    }
                }
            }
        }

        // Priority 2: Images / Screenshots (CF_DIB)
        if sync_image && IsClipboardFormatAvailable(CF_DIB.0 as u32).is_ok() {
            if let Ok(handle) = GetClipboardData(CF_DIB.0 as u32) {
                let hmem = HGLOBAL(handle.0);
                let size = GlobalSize(hmem);
                // Cap raw DIB read at 64 MB
                if size >= 40 && size <= 64 * 1024 * 1024 {
                    let ptr = GlobalLock(hmem) as *const u8;
                    if !ptr.is_null() {
                        let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
                        let _ = GlobalUnlock(hmem);
                        return Some(LocalClipboardPayload::ImageDib(bytes));
                    }
                }
            }
        }

        // Priority 3: Unicode Text (CF_UNICODETEXT)
        if sync_text && IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() {
            if let Ok(handle) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
                let hmem = HGLOBAL(handle.0);
                let size = GlobalSize(hmem);
                if size >= 2 && size <= 8 * 1024 * 1024 {
                    let ptr = GlobalLock(hmem) as *const u16;
                    if !ptr.is_null() {
                        let max_u16 = size / 2;
                        let slice = std::slice::from_raw_parts(ptr, max_u16);
                        let end = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
                        let text = String::from_utf16_lossy(&slice[..end]);
                        let _ = GlobalUnlock(hmem);
                        if !text.is_empty() {
                            return Some(LocalClipboardPayload::Text(text));
                        }
                    }
                }
            }
        }

        None
    })();

    let _ = CloseClipboard();
    result
}

#[cfg(windows)]
struct ClipboardThreadCtx {
    state: Arc<AppState>,
    transfer: Arc<TransferEngine>,
}

#[cfg(windows)]
thread_local! {
    static CLIP_CTX: std::cell::RefCell<Option<ClipboardThreadCtx>> = const { std::cell::RefCell::new(None) };
}

pub fn start_clipboard_monitor(state: Arc<AppState>, transfer: Arc<TransferEngine>) {
    #[cfg(windows)]
    {
        thread::Builder::new()
            .name("pclink-clipboard".into())
            .spawn(move || unsafe {
                CLIP_CTX.with(|slot| {
                    *slot.borrow_mut() = Some(ClipboardThreadCtx { state, transfer });
                });

                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let class_name: Vec<u16> = "PCLinkClipboardMonWin\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(clipboard_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                RegisterClassW(&wc);

                let Ok(hwnd) = CreateWindowExW(
                    Default::default(),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR::null(),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    None,
                    hinstance,
                    None,
                ) else {
                    return;
                };

                if AddClipboardFormatListener(hwnd).is_err() {
                    tracing::error!("AddClipboardFormatListener failed");
                    return;
                }

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }

                let _ = RemoveClipboardFormatListener(hwnd);
            })
            .expect("spawn clipboard monitor");
    }
}

#[cfg(windows)]
unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        on_local_clipboard_changed();
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(windows)]
unsafe fn on_local_clipboard_changed() {
    let Some((state, transfer)) = CLIP_CTX.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|c| (Arc::clone(&c.state), Arc::clone(&c.transfer)))
    }) else {
        return;
    };

    let clip_cfg = state.config.read().clipboard_sync.clone();
    if !clip_cfg.enabled || state.paused.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if state.peers.read().is_empty() {
        return;
    }

    let Some(payload) =
        read_local_clipboard(clip_cfg.sync_text, clip_cfg.sync_image, clip_cfg.sync_files)
    else {
        return;
    };

    match payload {
        LocalClipboardPayload::Files(paths) => {
            // Ignore files that live inside our OWN received staging folder to prevent echo!
            let staging_root = crate::transfer::clipboard_files_root();
            if paths.iter().all(|p| p.starts_with(&staging_root)) {
                return;
            }
            let h = hash_paths(&paths);
            if is_echo_or_duplicate(h) {
                return;
            }
            transfer.broadcast_job(BulkJob::Files(paths));
        }
        LocalClipboardPayload::ImageDib(dib) => {
            let h = hash_bytes(2, &dib);
            if is_echo_or_duplicate(h) {
                return;
            }
            transfer.broadcast_job(BulkJob::ImageDib(dib));
        }
        LocalClipboardPayload::Text(text) => {
            let h = hash_bytes(1, text.as_bytes());
            if is_echo_or_duplicate(h) {
                return;
            }
            transfer.broadcast_job(BulkJob::Text(text));
        }
    }
}

/// Opens Windows File Explorer at the given directory path.
#[cfg(windows)]
pub fn open_folder_in_explorer(dir: &Path) {
    use std::os::windows::ffi::OsStrExt;
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let path_w: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Native Windows multi-file open dialog (`GetOpenFileNameW`) for manual file send from UI.
#[cfg(windows)]
pub fn pick_files_native_dialog() -> Vec<PathBuf> {
    use windows::core::PWSTR;
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OPENFILENAMEW,
    };

    let mut file_buf = vec![0u16; 32768];
    let filter: Vec<u16> = "所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择要发送到对方设备的文件（可多选）\0"
        .encode_utf16()
        .collect();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_ALLOWMULTISELECT | OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    unsafe {
        if !GetOpenFileNameW(&mut ofn).as_bool() {
            return Vec::new();
        }
    }

    // Parse double-null terminated list:
    // Single file -> [full_path, "", ...]
    // Multiple files -> [dir_path, file1, file2, ..., "", ...]
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0usize;
    for (i, &ch) in file_buf.iter().enumerate() {
        if ch == 0 {
            if i == start {
                break;
            }
            parts.push(String::from_utf16_lossy(&file_buf[start..i]));
            start = i + 1;
        }
    }

    if parts.is_empty() {
        Vec::new()
    } else if parts.len() == 1 {
        vec![PathBuf::from(&parts[0])]
    } else {
        let dir = PathBuf::from(&parts[0]);
        parts[1..].iter().map(|name| dir.join(name)).collect()
    }
}
