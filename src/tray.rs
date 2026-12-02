//! Native Win32 System Tray Icon & Context Menu
//!
//! Uses the embedded Easy-series multi-resolution Windows icon (`assets/icons/icon.ico`)
//! at native system tray DPI (`SM_CXSMICON`/`SM_CYSMICON`), with clean 64x64 RGBA fallback
//! for window titlebar & sidebar branding, plus dynamic device names & Explorer restart recovery.

use crate::state::AppState;
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const APP_ICON_SIZE: usize = 64;
const APP_ICON_64_RGBA: &[u8] = include_bytes!("../assets/icons/icon_64x64.rgba");

/// Returns the crisp 64x64 Easy-series `PL` logo RGBA pixels for window/taskbar/UI branding.
pub fn app_icon_rgba_64() -> Vec<u8> {
    APP_ICON_64_RGBA.to_vec()
}

#[derive(Debug, Clone, Copy)]
pub enum TrayCommand {
    ShowWindow,
    CheckUpdate,
}

static TRAY_HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static TRAY_SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
use std::cell::RefCell;

#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC,
        ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    },
    Win32::System::LibraryLoader::GetModuleHandleW,
    Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    },
    Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
        LoadImageW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
        SetForegroundWindow, TrackPopupMenu, HICON, ICONINFO, IMAGE_ICON, LR_DEFAULTCOLOR,
        MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_ENDSESSION, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_NULL, WM_QUERYENDSESSION, WM_RBUTTONUP, WNDCLASSW,
    },
};

#[cfg(windows)]
const WM_TRAY_ICON: u32 = WM_APP + 42;
#[cfg(windows)]
const WM_TRAY_EXIT: u32 = WM_APP + 44;
#[cfg(windows)]
const IDM_SHOW: usize = 1001;
#[cfg(windows)]
const IDM_SLOT1: usize = 1002;
#[cfg(windows)]
const IDM_SLOT2: usize = 1003;
#[cfg(windows)]
const IDM_SLOT3: usize = 1008;
#[cfg(windows)]
const IDM_SLOT4: usize = 1009;
#[cfg(windows)]
const IDM_TOGGLE: usize = 1004;
#[cfg(windows)]
const IDM_PAUSE: usize = 1005;
#[cfg(windows)]
const IDM_RESET: usize = 1006;
#[cfg(windows)]
const IDM_CHECK_UPDATE: usize = 1010;
#[cfg(windows)]
const IDM_EXIT: usize = 1007;

#[cfg(windows)]
struct TrayCtx {
    state: Arc<AppState>,
    cmd_tx: Sender<TrayCommand>,
    taskbar_created_msg: u32,
    nid: NOTIFYICONDATAW,
}

#[cfg(windows)]
thread_local! {
    static TRAY_CTX: RefCell<Option<TrayCtx>> = const { RefCell::new(None) };
}

pub fn shutdown_system_tray() {
    #[cfg(windows)]
    unsafe {
        let raw = TRAY_HWND_RAW.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut _);
            if !hwnd.is_invalid() {
                let _ = PostMessageW(hwnd, WM_TRAY_EXIT, WPARAM(0), LPARAM(0));
                let deadline = Instant::now() + Duration::from_millis(160);
                while !TRAY_SHUTDOWN_DONE.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

pub fn start_system_tray(state: Arc<AppState>, cmd_tx: Sender<TrayCommand>) {
    #[cfg(windows)]
    {
        thread::Builder::new()
            .name("pclink-tray".into())
            .spawn(move || unsafe {
                TRAY_SHUTDOWN_DONE.store(false, Ordering::Release);

                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let class_name: Vec<u16> = "PCLinkTrayHostWin\0".encode_utf16().collect();
                let taskbar_msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
                let taskbar_created_msg = RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr()));
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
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
                    None,
                    None,
                    hinstance,
                    None,
                ) else {
                    TRAY_SHUTDOWN_DONE.store(true, Ordering::Release);
                    return;
                };
                TRAY_HWND_RAW.store(hwnd.0 as isize, Ordering::Release);

                let hicon = load_tray_icon(hinstance);
                let mut nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                    uCallbackMessage: WM_TRAY_ICON,
                    hIcon: hicon,
                    ..Default::default()
                };
                let tip: Vec<u16> = format!(
                    "PCLink v{} · 局域网键鼠互通与画面串流",
                    env!("CARGO_PKG_VERSION")
                )
                .encode_utf16()
                .collect();
                for (i, ch) in tip.iter().take(nid.szTip.len() - 1).enumerate() {
                    nid.szTip[i] = *ch;
                }

                TRAY_CTX.with(|slot| {
                    *slot.borrow_mut() = Some(TrayCtx {
                        state,
                        cmd_tx,
                        taskbar_created_msg,
                        nid,
                    });
                });

                // At early Windows logon, explorer.exe may not have initialized the notification
                // area yet; retry briefly so the tray icon is guaranteed to register.
                for attempt in 0..20 {
                    if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                        break;
                    }
                    if attempt < 19 {
                        thread::sleep(Duration::from_millis(500));
                    }
                }

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }

                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                if !hicon.is_invalid() {
                    let _ = DestroyIcon(hicon);
                }
                TRAY_HWND_RAW.store(0, Ordering::Release);
                TRAY_SHUTDOWN_DONE.store(true, Ordering::Release);
            })
            .expect("spawn tray thread");
    }
}

/// Loads the embedded Easy-series multi-layer icon (resource ID 1) at native system tray DPI,
/// falling back cleanly to the embedded 64x64 RGBA buffer if resource loading is unavailable.
#[cfg(windows)]
unsafe fn load_tray_icon(hinstance: windows::Win32::Foundation::HMODULE) -> HICON {
    let cx = GetSystemMetrics(SM_CXSMICON).max(16);
    let cy = GetSystemMetrics(SM_CYSMICON).max(16);
    if let Ok(handle) = LoadImageW(
        hinstance,
        PCWSTR(1usize as *const u16),
        IMAGE_ICON,
        cx,
        cy,
        LR_DEFAULTCOLOR,
    ) {
        if !handle.is_invalid() {
            return HICON(handle.0);
        }
    }
    create_icon_from_rgba64()
}

#[cfg(windows)]
unsafe fn create_icon_from_rgba64() -> HICON {
    let size = APP_ICON_SIZE;
    let rgba = APP_ICON_64_RGBA;
    let mut bgra = vec![0u8; size * size * 4];
    for i in 0..(size * size) {
        bgra[i * 4] = rgba[i * 4 + 2];
        bgra[i * 4 + 1] = rgba[i * 4 + 1];
        bgra[i * 4 + 2] = rgba[i * 4];
        bgra[i * 4 + 3] = rgba[i * 4 + 3];
    }

    let screen_dc = GetDC(HWND::default());
    let mem_dc = CreateCompatibleDC(screen_dc);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(hcolor) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return HICON::default();
    };
    if !bits_ptr.is_null() {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits_ptr as *mut u8, bgra.len());
    }

    let mask_bytes = vec![0u8; size * size / 8];
    let hmask = CreateBitmap(size as i32, size as i32, 1, 1, Some(mask_bytes.as_ptr() as _));

    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hmask,
        hbmColor: hcolor,
    };
    let hicon = CreateIconIndirect(&ii).unwrap_or_default();

    let _ = DeleteObject(hcolor);
    let _ = DeleteObject(hmask);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
    hicon
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAY_EXIT {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    // Automatically restore the system tray icon if explorer.exe finishes starting late or restarts
    let mut handled_taskbar = false;
    TRAY_CTX.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
                let _ = Shell_NotifyIconW(NIM_ADD, &ctx.nid);
                handled_taskbar = true;
            }
        }
    });
    if handled_taskbar {
        return LRESULT(0);
    }
    if msg == WM_CLOSE {
        TRAY_CTX.with(|slot| {
            if let Some(ctx) = slot.borrow().as_ref() {
                let st = Arc::clone(&ctx.state);
                thread::spawn(move || st.request_clean_exit());
            }
        });
        return LRESULT(0);
    }
    if msg == WM_QUERYENDSESSION {
        crate::input::capture::force_release_local_hooks_immediately();
        return LRESULT(1);
    }
    if msg == WM_ENDSESSION {
        crate::input::capture::shutdown_input_engine();
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if msg == crate::sysutil::WM_APP_SHOW_EXISTING {
        TRAY_CTX.with(|slot| {
            if let Some(ctx) = slot.borrow().as_ref() {
                let _ = ctx.cmd_tx.try_send(TrayCommand::ShowWindow);
                ctx.state.wake_ui_even_if_hidden();
            }
        });
        return LRESULT(0);
    }
    if msg == WM_TRAY_ICON {
        let ev = (lparam.0 & 0xFFFF) as u32;
        if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
            TRAY_CTX.with(|slot| {
                if let Some(ctx) = slot.borrow().as_ref() {
                    let _ = ctx.cmd_tx.try_send(TrayCommand::ShowWindow);
                    ctx.state.wake_ui_even_if_hidden();
                }
            });
            return LRESULT(0);
        }
        if ev == WM_RBUTTONUP {
            show_context_menu(hwnd);
            return LRESULT(0);
        }
    } else if msg == WM_COMMAND {
        let cmd_id = (wparam.0 & 0xFFFF) as usize;
        TRAY_CTX.with(|slot| {
            let guard = slot.borrow();
            let Some(ctx) = guard.as_ref() else {
                return;
            };
            match cmd_id {
                IDM_SHOW => {
                    let _ = ctx.cmd_tx.try_send(TrayCommand::ShowWindow);
                    ctx.state.wake_ui_even_if_hidden();
                }
                IDM_SLOT1 => {
                    ctx.state.switch_to_slot(1);
                }
                IDM_SLOT2 => {
                    ctx.state.switch_to_slot(2);
                }
                IDM_SLOT3 => {
                    ctx.state.switch_to_slot(3);
                }
                IDM_SLOT4 => {
                    ctx.state.switch_to_slot(4);
                }
                IDM_TOGGLE => {
                    ctx.state.toggle_next_device();
                }
                IDM_PAUSE => {
                    ctx.state.toggle_pause();
                }
                IDM_RESET => {
                    ctx.state.emergency_reset_local();
                }
                IDM_CHECK_UPDATE => {
                    let _ = ctx.cmd_tx.try_send(TrayCommand::CheckUpdate);
                    ctx.state.wake_ui_even_if_hidden();
                }
                IDM_EXIT => {
                    // Spawn on helper thread so tray's own WndProc can promptly handle WM_TRAY_EXIT!
                    let st = Arc::clone(&ctx.state);
                    thread::spawn(move || st.request_clean_exit());
                }
                _ => {}
            }
        });
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(windows)]
unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };

    let (paused, active_label, slot_labels) = TRAY_CTX.with(|slot| {
        if let Some(ctx) = slot.borrow().as_ref() {
            let p = ctx.state.paused.load(std::sync::atomic::Ordering::Relaxed);
            let a = ctx.state.active_target.read().clone();
            let cfg = ctx.state.config.read().clone();
            let peers = ctx.state.peers_snapshot();

            let mut slots: Vec<(u8, String)> = Vec::new();
            let local_mark = if a.device_id == cfg.device_id {
                "● "
            } else {
                ""
            };
            slots.push((
                cfg.slot,
                format!("{}切换到 [{}] {}（本机）", local_mark, cfg.slot, cfg.device_name),
            ));
            for peer in peers {
                if !slots.iter().any(|(s, _)| *s == peer.slot) {
                    let mark = if a.device_id == peer.device_id {
                        "● "
                    } else {
                        ""
                    };
                    slots.push((peer.slot, format!("{}切换到 [{}] {}", mark, peer.slot, peer.name)));
                }
            }
            // Ensure at least slots 1 and 2 are listed for quick glance
            for fallback_s in [1u8, 2u8] {
                if !slots.iter().any(|(s, _)| *s == fallback_s) {
                    slots.push((fallback_s, format!("切换到设备 [{}]（未连接）", fallback_s)));
                }
            }
            slots.sort_by_key(|(s, _)| *s);

            (p, format!("[{}] {}", a.slot, a.name), slots)
        } else {
            (false, "PCLink".to_string(), Vec::new())
        }
    });

    let mut items: Vec<(Option<usize>, String)> = vec![
        (Some(IDM_SHOW), format!("打开主界面 · 当前 {}", active_label)),
        (None, String::new()),
    ];
    for (s, label) in slot_labels {
        let id = match s {
            1 => IDM_SLOT1,
            2 => IDM_SLOT2,
            3 => IDM_SLOT3,
            _ => IDM_SLOT4,
        };
        items.push((Some(id), label));
    }
    items.push((Some(IDM_TOGGLE), "一键轮换设备".to_string()));
    items.push((None, String::new()));
    items.push((
        Some(IDM_PAUSE),
        if paused {
            "恢复键鼠共享".to_string()
        } else {
            "临时暂停键鼠共享".to_string()
        },
    ));
    items.push((Some(IDM_RESET), "紧急切回本机控制".to_string()));
    items.push((None, String::new()));
    items.push((Some(IDM_CHECK_UPDATE), "检查更新...".to_string()));
    items.push((Some(IDM_EXIT), "退出 PCLink".to_string()));

    for (id_opt, label) in &items {
        if let Some(id) = id_opt {
            let w = wide(label);
            let _ = AppendMenuW(hmenu, MF_STRING, *id, PCWSTR(w.as_ptr()));
        } else {
            let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        }
    }

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        hmenu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(hmenu);
}
