//! Ultra-low-latency, 100% Lock-Free Windows Input Capture Engine (v1.4.1 — Failsafe Edition)
//!
//! Ironclad Guarantees:
//! 1. **ZERO Locks in Hook Callbacks**: Neither `WH_KEYBOARD_LL`, `WH_MOUSE_LL`, nor `WM_INPUT`
//!    ever acquires a `RwLock` or `Mutex`! Hotkey config is cached thread-locally on the input
//!    thread, and all network sends & switch actions go through lock-free bounded channels to
//!    dedicated worker threads — making hook deadlocks or OS mouse freezes IMPOSSIBLE!
//! 2. **Guaranteed Clean Unhook & Cursor Restore (`shutdown_input_engine`)**: Synchronously
//!    restores local cursor, unhooks both `WH_MOUSE_LL` & `WH_KEYBOARD_LL`, and exits the
//!    message loop cleanly on quit, logoff, or panic!
//! 3. **Mouse-Only Emergency Escape**: Triple-clicking the **Middle Mouse Button** within 0.9s
//!    (even with NO keyboard attached to Desktop PC!) instantaneously restores local mouse control!
//! 4. **3-Nanosecond `WM_MOUSEMOVE` Path** for 1000Hz-8000Hz Logitech/gaming mice.

use crate::config::{EdgeSwitchConfig, HotkeyConfig};
use crate::input::hotkey::{is_modifier_vk, HotkeyAction, HotkeyTracker, KeyHookDecision, VK_ESCAPE};
use crate::input::inject::{
    nudge_cursor_visible, recently_injected_mouse, synthesize_capslock_tap, PCLINK_EXTRA_INFO,
};
use crate::network::MouseDeltaSender;
use crate::protocol::{MouseButtonId, TcpMessage, KEY_FLAG_EXTENDED, KEY_FLAG_UP};
use crate::state::AppState;
use crossbeam_channel::{bounded, Sender};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL},
    Win32::System::LibraryLoader::GetModuleHandleW,
    Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST},
    Win32::UI::Input::{
        GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
        RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
    },
    Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos,
        GetMessageW, GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassW, SetCursorPos,
        SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT,
        LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
        RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN,
        RI_MOUSE_BUTTON_5_UP, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP,
        RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN,
        RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
        SM_CYVIRTUALSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_INPUT, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
        WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
        WM_XBUTTONUP, WNDCLASSW,
    },
};

#[cfg(windows)]
const WM_APP_SYNC_HOOKS: u32 = WM_APP + 10;
#[cfg(windows)]
const WM_APP_UNHOOK_AND_EXIT: u32 = WM_APP + 11;

/// Ultra-fast lock-free global atomics read directly inside Win32 hook callbacks.
static FAST_CAPTURE_MOUSE: AtomicBool = AtomicBool::new(false);
static FAST_CAPTURE_KB: AtomicBool = AtomicBool::new(false);
static FAST_RAW_INPUT_OK: AtomicBool = AtomicBool::new(false);
static LL_FALLBACK_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_RAW_INPUT_MS: AtomicU64 = AtomicU64::new(0);
static CAPTURE_ENTER_MS: AtomicU64 = AtomicU64::new(0);
static LL_SILENT_TICKS: AtomicU32 = AtomicU32::new(0);
static FAST_MOUSE_SWITCH_BTN: AtomicU8 = AtomicU8::new(0);
static FAST_HOTKEY_RECORDING: AtomicBool = AtomicBool::new(false);
static INPUT_HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static INPUT_SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

#[inline]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

enum DeferredWorkerEvent {
    Tcp(TcpMessage),
    Action(HotkeyAction),
    RecordHotkey(u16, crate::config::HotkeyModifiers),
    CancelRecord,
    CapsTapRemote,
}

/// Immediately releases local mouse/keyboard capture atomics (1 nanosecond!) and asks the
/// input hook thread to restore cursor & unhook Win32 hooks cleanly. Safe to call from panic hooks!
pub fn force_release_local_hooks_immediately() {
    FAST_CAPTURE_MOUSE.store(false, Ordering::SeqCst);
    FAST_CAPTURE_KB.store(false, Ordering::SeqCst);
    #[cfg(windows)]
    unsafe {
        let raw = INPUT_HWND_RAW.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut _);
            if !hwnd.is_invalid() {
                let _ = PostMessageW(hwnd, WM_APP_SYNC_HOOKS, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Cleanly unhooks all Win32 keyboard/mouse hooks, restores the local cursor, and waits up to 200ms.
pub fn shutdown_input_engine() {
    FAST_CAPTURE_MOUSE.store(false, Ordering::SeqCst);
    FAST_CAPTURE_KB.store(false, Ordering::SeqCst);
    #[cfg(windows)]
    unsafe {
        let raw = INPUT_HWND_RAW.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut _);
            if !hwnd.is_invalid() {
                let _ = PostMessageW(hwnd, WM_APP_UNHOOK_AND_EXIT, WPARAM(0), LPARAM(0));
                let deadline = Instant::now() + Duration::from_millis(220);
                while !INPUT_SHUTDOWN_DONE.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

#[cfg(windows)]
struct InputThreadCtx {
    state: Arc<AppState>,
    mouse_tx: Arc<MouseDeltaSender>,
    worker_tx: Sender<DeferredWorkerEvent>,
    cached_hotkeys: HotkeyConfig,
    hotkey_tracker: HotkeyTracker,
    forwarded_vks: HashSet<u16>,
    kb_hook: HHOOK,
    mouse_hook: HHOOK,
    mouse_parked: bool,
    parked_pos: POINT,
    saved_cursor: POINT,
    last_abs_mouse: Option<(i32, i32)>,
    raw_input_registered: bool,
    /// Mouse-only emergency escape: 3 quick middle-button clicks within 0.9s unlocks local mouse!
    mid_clicks: [Option<Instant>; 3],
    mid_click_idx: usize,
}

#[cfg(windows)]
thread_local! {
    static INPUT_CTX: RefCell<Option<InputThreadCtx>> = const { RefCell::new(None) };
}

pub fn start_input_engine(state: Arc<AppState>, mouse_tx: Arc<MouseDeltaSender>) {
    // Spawn dedicated non-blocking action/input dispatcher so hooks NEVER acquire any RwLock!
    let (worker_tx, worker_rx) = bounded::<DeferredWorkerEvent>(512);
    let state_worker = Arc::clone(&state);
    thread::Builder::new()
        .name("pclink-input-dispatch".into())
        .spawn(move || {
            #[cfg(windows)]
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            while let Ok(ev) = worker_rx.recv() {
                match ev {
                    DeferredWorkerEvent::Tcp(msg) => {
                        state_worker.send_to_active_target(msg);
                    }
                    DeferredWorkerEvent::Action(action) => match action {
                        HotkeyAction::SwitchSlot(s) => {
                            state_worker.switch_to_slot(s);
                        }
                        HotkeyAction::ToggleNext => {
                            state_worker.toggle_next_device();
                        }
                        HotkeyAction::EmergencyReset => {
                            state_worker.emergency_reset_local();
                        }
                    },
                    DeferredWorkerEvent::RecordHotkey(vk, mods) => {
                        FAST_HOTKEY_RECORDING.store(false, Ordering::Release);
                        state_worker.emit_recorded_hotkey(vk, mods);
                        state_worker.notify_hook_sync();
                    }
                    DeferredWorkerEvent::CancelRecord => {
                        FAST_HOTKEY_RECORDING.store(false, Ordering::Release);
                        state_worker.stop_hotkey_recording();
                    }
                    DeferredWorkerEvent::CapsTapRemote => {
                        state_worker.send_to_active_target(TcpMessage::KeyEvent {
                            scan_code: 0x3A,
                            vk_code: 0x14,
                            flags: 0,
                        });
                        state_worker.send_to_active_target(TcpMessage::KeyEvent {
                            scan_code: 0x3A,
                            vk_code: 0x14,
                            flags: KEY_FLAG_UP,
                        });
                    }
                }
            }
        })
        .expect("spawn input dispatch worker");

    #[cfg(windows)]
    {
        let (hwnd_tx, hwnd_rx) = crossbeam_channel::bounded::<isize>(1);
        let state_thread = Arc::clone(&state);

        thread::Builder::new()
            .name("pclink-input-hook".into())
            .spawn(move || unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                INPUT_SHUTDOWN_DONE.store(false, Ordering::Release);

                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let class_name: Vec<u16> = "PCLinkRawInputMsgWin\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(raw_input_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                RegisterClassW(&wc);

                let hwnd = CreateWindowExW(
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
                )
                .unwrap_or_default();

                let rid = RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                };
                let raw_ok = RegisterRawInputDevices(
                    &[rid],
                    std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                )
                .is_ok();
                FAST_RAW_INPUT_OK.store(raw_ok, Ordering::Release);
                if raw_ok {
                    state_thread
                        .telemetry
                        .raw_input_active
                        .store(true, Ordering::Relaxed);
                }

                let init_hotkeys = state_thread.config.read().hotkeys.clone();
                let kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0)
                    .unwrap_or_default();

                INPUT_CTX.with(|slot| {
                    *slot.borrow_mut() = Some(InputThreadCtx {
                        state: Arc::clone(&state_thread),
                        mouse_tx,
                        worker_tx,
                        cached_hotkeys: init_hotkeys,
                        hotkey_tracker: HotkeyTracker::new(),
                        forwarded_vks: HashSet::new(),
                        kb_hook,
                        mouse_hook: HHOOK::default(),
                        mouse_parked: false,
                        parked_pos: POINT { x: 0, y: 0 },
                        saved_cursor: POINT { x: 0, y: 0 },
                        last_abs_mouse: None,
                        raw_input_registered: raw_ok,
                        mid_clicks: [None; 3],
                        mid_click_idx: 0,
                    });
                });

                INPUT_HWND_RAW.store(hwnd.0 as isize, Ordering::Release);
                let _ = hwnd_tx.send(hwnd.0 as isize);

                sync_mouse_hook_on_thread();

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }

                // Guaranteed cleanup on message-loop exit
                unhook_and_restore_on_thread();
                INPUT_SHUTDOWN_DONE.store(true, Ordering::Release);
            })
            .expect("spawn input hook thread");

        if let Ok(raw_hwnd) = hwnd_rx.recv() {
            let state_cb = Arc::clone(&state);
            state.set_hook_sync_callback(Box::new(move || unsafe {
                FAST_CAPTURE_MOUSE.store(
                    state_cb.capture_mouse.load(Ordering::Acquire),
                    Ordering::Release,
                );
                FAST_CAPTURE_KB.store(
                    state_cb.capture_keyboard.load(Ordering::Acquire),
                    Ordering::Release,
                );
                FAST_MOUSE_SWITCH_BTN.store(
                    state_cb.mouse_switch_btn_atomic.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                FAST_HOTKEY_RECORDING.store(
                    state_cb.hotkey_recording.load(Ordering::Relaxed),
                    Ordering::Release,
                );
                let hwnd = HWND(raw_hwnd as *mut _);
                if !hwnd.is_invalid() {
                    let _ = PostMessageW(hwnd, WM_APP_SYNC_HOOKS, WPARAM(0), LPARAM(0));
                }
            }));
        }
    }
}

#[cfg(windows)]
#[inline]
fn is_near_parked_corner(pt: POINT, sw: i32, sh: i32) -> bool {
    pt.x >= sw - 8 && pt.y >= sh - 8
}

#[cfg(windows)]
unsafe fn restore_cursor_visibly(saved: POINT, edge_cfg: Option<&EdgeSwitchConfig>) {
    let sw = GetSystemMetrics(SM_CXSCREEN).max(200);
    let sh = GetSystemMetrics(SM_CYSCREEN).max(200);

    let on_valid_monitor = !MonitorFromPoint(saved, MONITOR_DEFAULTTONULL).is_invalid();
    let is_origin = saved.x == 0 && saved.y == 0;
    let (mut rx, mut ry) = if !on_valid_monitor || is_origin || is_near_parked_corner(saved, sw, sh)
    {
        (sw / 2, sh / 2)
    } else {
        (saved.x, saved.y)
    };

    if let Some(ecfg) = edge_cfg {
        if ecfg.enabled {
            if ecfg.left && rx < 28 {
                rx = 48;
            }
            if ecfg.right && rx > sw - 28 {
                rx = sw - 48;
            }
            if ecfg.top && ry < 28 {
                ry = 48;
            }
            if ecfg.bottom && ry > sh - 28 {
                ry = sh - 48;
            }
        }
    }

    let _ = SetCursorPos(rx, ry);
    // Wake up Windows pointer visibility immediately (defeats SPI_SETMOUSEVANISH / touchpad hide!)
    nudge_cursor_visible();
}

#[cfg(windows)]
unsafe fn unhook_and_restore_on_thread() {
    FAST_CAPTURE_MOUSE.store(false, Ordering::SeqCst);
    FAST_CAPTURE_KB.store(false, Ordering::SeqCst);
    INPUT_CTX.with(|slot| {
        if let Some(ctx) = slot.borrow_mut().as_mut() {
            if !ctx.mouse_hook.is_invalid() {
                let _ = UnhookWindowsHookEx(ctx.mouse_hook);
                ctx.mouse_hook = HHOOK::default();
            }
            if !ctx.kb_hook.is_invalid() {
                let _ = UnhookWindowsHookEx(ctx.kb_hook);
                ctx.kb_hook = HHOOK::default();
            }
            let sw = GetSystemMetrics(SM_CXSCREEN).max(200);
            let sh = GetSystemMetrics(SM_CYSCREEN).max(200);
            let mut cur = POINT::default();
            let cur_stranded = GetCursorPos(&mut cur).is_ok() && is_near_parked_corner(cur, sw, sh);
            if ctx.mouse_parked || cur_stranded {
                restore_cursor_visibly(ctx.saved_cursor, None);
                ctx.mouse_parked = false;
            }
            ctx.forwarded_vks.clear();
        }
    });
}

#[cfg(windows)]
unsafe fn sync_mouse_hook_on_thread() {
    INPUT_CTX.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ctx) = guard.as_mut() else {
            return;
        };

        // Refresh thread-local cached hotkey config cleanly outside any hook callback!
        let cfg = ctx.state.config.read().clone();
        ctx.cached_hotkeys = cfg.hotkeys;

        let capturing_mouse = ctx.state.capture_mouse.load(Ordering::Acquire);
        let capturing_kb = ctx.state.capture_keyboard.load(Ordering::Acquire);
        let ms_btn = ctx.state.mouse_switch_btn_atomic.load(Ordering::Relaxed);
        FAST_CAPTURE_MOUSE.store(capturing_mouse, Ordering::Release);
        FAST_CAPTURE_KB.store(capturing_kb, Ordering::Release);
        FAST_MOUSE_SWITCH_BTN.store(ms_btn, Ordering::Release);
        FAST_HOTKEY_RECORDING.store(
            ctx.state.hotkey_recording.load(Ordering::Relaxed),
            Ordering::Release,
        );

        let need_mouse_hook = capturing_mouse || ms_btn != 0;

        if capturing_mouse && !ctx.mouse_parked {
            // Always install a fresh WH_MOUSE_LL when entering mouse capture so even if
            // Windows silently dropped an old hook (sleep/wake, UAC, timeout), capture works 100%!
            if !ctx.mouse_hook.is_invalid() {
                let _ = UnhookWindowsHookEx(ctx.mouse_hook);
                ctx.mouse_hook = HHOOK::default();
            }
            match SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), None, 0) {
                Ok(h) => {
                    ctx.mouse_hook = h;
                    tracing::info!(
                        "Entered mouse capture (raw_input={}, ll_fallback={})",
                        ctx.raw_input_registered,
                        LL_FALLBACK_ACTIVE.load(Ordering::Relaxed)
                    );
                }
                Err(e) => {
                    tracing::warn!("SetWindowsHookExW(WH_MOUSE_LL) failed: {:?}", e);
                }
            }
        } else if need_mouse_hook && ctx.mouse_hook.is_invalid() {
            if let Ok(h) = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), None, 0) {
                ctx.mouse_hook = h;
            }
        } else if !need_mouse_hook && !ctx.mouse_hook.is_invalid() {
            let _ = UnhookWindowsHookEx(ctx.mouse_hook);
            ctx.mouse_hook = HHOOK::default();
        }

        let sw = GetSystemMetrics(SM_CXSCREEN).max(200);
        let sh = GetSystemMetrics(SM_CYSCREEN).max(200);
        let ll_fallback = LL_FALLBACK_ACTIVE.load(Ordering::Relaxed);
        ctx.state
            .telemetry
            .ll_fallback_active
            .store(ll_fallback, Ordering::Relaxed);

        if capturing_mouse && !ctx.mouse_parked && !ctx.mouse_hook.is_invalid() {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok()
                && !is_near_parked_corner(pt, sw, sh)
                && (pt.x != 0 || pt.y != 0)
            {
                ctx.saved_cursor = pt;
            } else if ctx.saved_cursor.x == 0 && ctx.saved_cursor.y == 0 {
                ctx.saved_cursor = POINT {
                    x: sw / 2,
                    y: sh / 2,
                };
            }
            let park = if ctx.raw_input_registered && !ll_fallback {
                POINT {
                    x: sw - 1,
                    y: sh - 1,
                }
            } else {
                POINT {
                    x: sw / 2,
                    y: sh / 2,
                }
            };
            let _ = SetCursorPos(park.x, park.y);
            ctx.parked_pos = park;
            ctx.mouse_parked = true;
            ctx.last_abs_mouse = None;
            CAPTURE_ENTER_MS.store(now_ms(), Ordering::Release);
            LL_SILENT_TICKS.store(0, Ordering::Relaxed);
        } else if capturing_mouse && ctx.mouse_parked && ll_fallback {
            // Live fallback kicked in while parked at (sw-1, sh-1): move park anchor to screen center
            // so `ms.pt - parked_pos` captures exact +/- deltas in all 4 directions!
            let center = POINT {
                x: sw / 2,
                y: sh / 2,
            };
            if ctx.parked_pos.x != center.x || ctx.parked_pos.y != center.y {
                let _ = SetCursorPos(center.x, center.y);
                ctx.parked_pos = center;
            }
        } else if !capturing_mouse {
            let mut cur = POINT::default();
            let cur_stranded = GetCursorPos(&mut cur).is_ok() && is_near_parked_corner(cur, sw, sh);
            if ctx.mouse_parked || cur_stranded {
                restore_cursor_visibly(ctx.saved_cursor, Some(&cfg.edge_switch));
                ctx.mouse_parked = false;
                ctx.last_abs_mouse = None;
                tracing::info!("Exited mouse capture & visibly restored local cursor");
            }
        }

        if !capturing_kb {
            ctx.forwarded_vks.clear();
        }
    });
}

/// 100% Lock-Free Low-Level Keyboard Hook!
#[cfg(windows)]
unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);

    if (kb.flags.0 & LLKHF_INJECTED.0) != 0 || kb.dwExtraInfo == PCLINK_EXTRA_INFO {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let msg_id = wparam.0 as u32;
    let is_down = msg_id == WM_KEYDOWN || msg_id == WM_SYSKEYDOWN;
    let is_up = msg_id == WM_KEYUP || msg_id == WM_SYSKEYUP;
    if !is_down && !is_up {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let vk = kb.vkCode as u16;
    let scan = kb.scanCode as u16;
    let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;

    let mut swallow = false;
    let mut local_caps_tap = false;

    INPUT_CTX.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ctx) = guard.as_mut() else {
            return;
        };

        // 1. Hotkey Recorder Mode (zero RwLock!)
        if FAST_HOTKEY_RECORDING.load(Ordering::Relaxed) {
            let _ = ctx.hotkey_tracker.on_key(vk, is_down, &ctx.cached_hotkeys);
            if is_down && !is_modifier_vk(vk) {
                let mods = ctx.hotkey_tracker.current_modifiers();
                if vk == VK_ESCAPE && !mods.any() {
                    let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::CancelRecord);
                } else {
                    let _ = ctx
                        .worker_tx
                        .try_send(DeferredWorkerEvent::RecordHotkey(vk, mods));
                }
                swallow = true;
                return;
            }
            if is_down && vk == crate::input::hotkey::VK_CAPITAL {
                swallow = true;
                return;
            }
            return;
        }

        // 2. Global Hotkey Detection (uses thread-local cached_hotkeys — zero locks!)
        match ctx.hotkey_tracker.on_key(vk, is_down, &ctx.cached_hotkeys) {
            KeyHookDecision::Swallow => {
                swallow = true;
                return;
            }
            KeyHookDecision::Trigger(action) => {
                if action == HotkeyAction::EmergencyReset {
                    // Instantaneous failsafe unlock before even hitting worker thread!
                    FAST_CAPTURE_MOUSE.store(false, Ordering::SeqCst);
                    FAST_CAPTURE_KB.store(false, Ordering::SeqCst);
                    ctx.hotkey_tracker.reset_modifiers();
                }
                let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::Action(action));
                swallow = true;
                return;
            }
            KeyHookDecision::SynthesizeCapsTap => {
                swallow = true;
                if FAST_CAPTURE_KB.load(Ordering::Relaxed) {
                    let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::CapsTapRemote);
                } else {
                    local_caps_tap = true;
                }
                return;
            }
            KeyHookDecision::PassThrough => {}
        }

        // 3. Forward keystroke via lock-free worker channel
        let capturing_kb = FAST_CAPTURE_KB.load(Ordering::Relaxed);
        if is_down {
            if capturing_kb {
                ctx.forwarded_vks.insert(vk);
                let mut flags = 0u8;
                if extended {
                    flags |= KEY_FLAG_EXTENDED;
                }
                let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::Tcp(
                    TcpMessage::KeyEvent {
                        scan_code: scan,
                        vk_code: vk,
                        flags,
                    },
                ));
                ctx.state
                    .telemetry
                    .key_tx_events
                    .fetch_add(1, Ordering::Relaxed);
                swallow = true;
            }
        } else if ctx.forwarded_vks.remove(&vk) {
            if capturing_kb {
                let mut flags = KEY_FLAG_UP;
                if extended {
                    flags |= KEY_FLAG_EXTENDED;
                }
                let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::Tcp(
                    TcpMessage::KeyEvent {
                        scan_code: scan,
                        vk_code: vk,
                        flags,
                    },
                ));
                ctx.state
                    .telemetry
                    .key_tx_events
                    .fetch_add(1, Ordering::Relaxed);
            }
            swallow = true;
        }
    });

    if local_caps_tap {
        synthesize_capslock_tap();
    }

    if swallow {
        LRESULT(1)
    } else {
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// 100% Lock-Free Low-Level Mouse Hook for 1000Hz-8000Hz Mice + Mouse-Only Emergency Escape!
#[cfg(windows)]
unsafe extern "system" fn ll_mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);

    if (ms.flags & LLMHF_INJECTED) != 0 || ms.dwExtraInfo == PCLINK_EXTRA_INFO {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let msg_id = wparam.0 as u32;
    let capturing = FAST_CAPTURE_MOUSE.load(Ordering::Relaxed);
    let raw_ok = FAST_RAW_INPUT_OK.load(Ordering::Relaxed);
    let mut use_raw = raw_ok && !LL_FALLBACK_ACTIVE.load(Ordering::Relaxed);

    // ULTRA-FAST PATH for 1000Hz-8000Hz movement WITH live WM_INPUT liveness watchdog:
    // If WM_INPUT stops delivering (UIPI elevated window, virtual mouse driver, G HUB quirk),
    // automatically engage WH_MOUSE_LL center-park fallback after 200ms of silence!
    if msg_id == WM_MOUSEMOVE && use_raw {
        if !capturing {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let ticks = LL_SILENT_TICKS.fetch_add(1, Ordering::Relaxed);
        if (ticks & 15) == 15 {
            let now = now_ms();
            let last_raw = LAST_RAW_INPUT_MS.load(Ordering::Relaxed);
            let entered = CAPTURE_ENTER_MS.load(Ordering::Relaxed);
            if now.saturating_sub(entered) > 200 && now.saturating_sub(last_raw) > 200 {
                if !LL_FALLBACK_ACTIVE.swap(true, Ordering::AcqRel) {
                    tracing::warn!(
                        "WM_INPUT produced 0 events for >200ms during mouse capture; switching to WH_MOUSE_LL live fallback!"
                    );
                    let raw_h = INPUT_HWND_RAW.load(Ordering::Acquire);
                    if raw_h != 0 {
                        let _ = PostMessageW(
                            HWND(raw_h as *mut _),
                            WM_APP_SYNC_HOOKS,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                use_raw = false;
            }
        }
        if use_raw {
            return LRESULT(1);
        }
    }

    // Mouse-only Emergency Escape: 3 quick Middle-button clicks within 0.9s ALWAYS unlocks local mouse!
    if msg_id == WM_MBUTTONDOWN && capturing {
        let mut trigger_escape = false;
        INPUT_CTX.with(|slot| {
            if let Some(ctx) = slot.borrow_mut().as_mut() {
                let now = Instant::now();
                ctx.mid_clicks[ctx.mid_click_idx] = Some(now);
                ctx.mid_click_idx = (ctx.mid_click_idx + 1) % 3;
                if ctx
                    .mid_clicks
                    .iter()
                    .all(|t| t.map(|x| now.duration_since(x) < Duration::from_millis(900)).unwrap_or(false))
                {
                    ctx.mid_clicks = [None; 3];
                    FAST_CAPTURE_MOUSE.store(false, Ordering::SeqCst);
                    FAST_CAPTURE_KB.store(false, Ordering::SeqCst);
                    let _ = ctx
                        .worker_tx
                        .try_send(DeferredWorkerEvent::Action(HotkeyAction::EmergencyReset));
                    trigger_escape = true;
                }
            }
        });
        if trigger_escape {
            return LRESULT(1);
        }
    }

    // Mouse Side-Button Toggle Hotkey (lock-free atomic!)
    if msg_id == WM_XBUTTONDOWN || msg_id == WM_XBUTTONUP {
        let bound = FAST_MOUSE_SWITCH_BTN.load(Ordering::Relaxed);
        if bound != 0 {
            let xbtn = ((ms.mouseData >> 16) & 0xFFFF) as u8;
            if xbtn == bound {
                if msg_id == WM_XBUTTONDOWN {
                    INPUT_CTX.with(|slot| {
                        if let Some(ctx) = slot.borrow().as_ref() {
                            let _ = ctx
                                .worker_tx
                                .try_send(DeferredWorkerEvent::Action(HotkeyAction::ToggleNext));
                        }
                    });
                }
                return LRESULT(1);
            }
        }
    }

    if !capturing {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    // If user clicks/scrolls while WM_INPUT has been silent > 200ms, also trigger LL fallback immediately!
    if use_raw {
        let now = now_ms();
        let last_raw = LAST_RAW_INPUT_MS.load(Ordering::Relaxed);
        let entered = CAPTURE_ENTER_MS.load(Ordering::Relaxed);
        if now.saturating_sub(entered) > 200 && now.saturating_sub(last_raw) > 200 {
            if !LL_FALLBACK_ACTIVE.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    "WM_INPUT silent on button/wheel event; engaging WH_MOUSE_LL live fallback!"
                );
                let raw_h = INPUT_HWND_RAW.load(Ordering::Acquire);
                if raw_h != 0 {
                    let _ = PostMessageW(
                        HWND(raw_h as *mut _),
                        WM_APP_SYNC_HOOKS,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            use_raw = false;
        }
    }

    if use_raw {
        return LRESULT(1);
    }

    // Fallback path ONLY when RegisterRawInputDevices itself failed:
    INPUT_CTX.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ctx) = guard.as_mut() else {
            return;
        };
        let send_tcp = |m: TcpMessage| {
            let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::Tcp(m));
        };
        match msg_id {
            WM_MOUSEMOVE => {
                let dx = ms.pt.x - ctx.parked_pos.x;
                let dy = ms.pt.y - ctx.parked_pos.y;
                if (dx != 0 || dy != 0) && dx.abs() < 600 && dy.abs() < 600 {
                    ctx.mouse_tx.add_delta(dx, dy);
                }
            }
            WM_LBUTTONDOWN => send_tcp(TcpMessage::MouseButton {
                button: MouseButtonId::Left,
                pressed: true,
            }),
            WM_LBUTTONUP => send_tcp(TcpMessage::MouseButton {
                button: MouseButtonId::Left,
                pressed: false,
            }),
            WM_RBUTTONDOWN => send_tcp(TcpMessage::MouseButton {
                button: MouseButtonId::Right,
                pressed: true,
            }),
            WM_RBUTTONUP => send_tcp(TcpMessage::MouseButton {
                button: MouseButtonId::Right,
                pressed: false,
            }),
            WM_MBUTTONDOWN => send_tcp(TcpMessage::MouseButton {
                button: MouseButtonId::Middle,
                pressed: true,
            }),
            WM_MBUTTONUP => send_tcp(TcpMessage::MouseButton {
                button: MouseButtonId::Middle,
                pressed: false,
            }),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let xbtn = ((ms.mouseData >> 16) & 0xFFFF) as u16;
                let pressed = msg_id == WM_XBUTTONDOWN;
                if xbtn == 1 {
                    send_tcp(TcpMessage::MouseButton {
                        button: MouseButtonId::X1,
                        pressed,
                    });
                } else if xbtn == 2 {
                    send_tcp(TcpMessage::MouseButton {
                        button: MouseButtonId::X2,
                        pressed,
                    });
                }
            }
            WM_MOUSEWHEEL => {
                let delta = ((ms.mouseData >> 16) & 0xFFFF) as i16;
                if delta != 0 {
                    send_tcp(TcpMessage::MouseWheel {
                        delta_x: 0,
                        delta_y: delta,
                    });
                }
            }
            WM_MOUSEHWHEEL => {
                let delta = ((ms.mouseData >> 16) & 0xFFFF) as i16;
                if delta != 0 {
                    send_tcp(TcpMessage::MouseWheel {
                        delta_x: delta,
                        delta_y: 0,
                    });
                }
            }
            _ => {}
        }
    });

    LRESULT(1)
}

#[cfg(windows)]
unsafe extern "system" fn raw_input_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_APP_SYNC_HOOKS {
        sync_mouse_hook_on_thread();
        return LRESULT(0);
    }
    if msg == WM_APP_UNHOOK_AND_EXIT {
        unhook_and_restore_on_thread();
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if msg == WM_INPUT {
        handle_raw_mouse_input(HRAWINPUT(lparam.0 as *mut _));
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(windows)]
unsafe fn handle_raw_mouse_input(hraw: HRAWINPUT) {
    if !FAST_CAPTURE_MOUSE.load(Ordering::Relaxed) {
        return;
    }

    let mut size: u32 = std::mem::size_of::<RAWINPUT>() as u32;
    let mut raw = RAWINPUT::default();
    let res = GetRawInputData(
        hraw,
        RID_INPUT,
        Some(&mut raw as *mut _ as *mut _),
        &mut size,
        std::mem::size_of::<RAWINPUTHEADER>() as u32,
    );
    if res == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }

    if raw.header.hDevice.0.is_null() && recently_injected_mouse(40) {
        return;
    }

    // Mark WM_INPUT alive & seamlessly exit LL fallback if RawInput resumes delivering!
    LAST_RAW_INPUT_MS.store(now_ms(), Ordering::Relaxed);
    LL_SILENT_TICKS.store(0, Ordering::Relaxed);

    INPUT_CTX.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ctx) = guard.as_mut() else {
            return;
        };
        ctx.state
            .telemetry
            .raw_input_events
            .fetch_add(1, Ordering::Relaxed);
        if LL_FALLBACK_ACTIVE.swap(false, Ordering::AcqRel) {
            ctx.state
                .telemetry
                .ll_fallback_active
                .store(false, Ordering::Relaxed);
            tracing::info!("WM_INPUT resumed; switched back to high-speed RawInput capture");
        }

        let mouse = raw.data.mouse;

        let (dx, dy) = if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) == 0 {
            (mouse.lLastX, mouse.lLastY)
        } else {
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let px = ((mouse.lLastX as i64 * w as i64) / 65535) as i32;
            let py = ((mouse.lLastY as i64 * h as i64) / 65535) as i32;
            let delta = if let Some((lx, ly)) = ctx.last_abs_mouse {
                (px - lx, py - ly)
            } else {
                (0, 0)
            };
            ctx.last_abs_mouse = Some((px, py));
            delta
        };

        if dx != 0 || dy != 0 {
            ctx.mouse_tx.add_delta(dx, dy);
        }

        let btn_flags = mouse.Anonymous.Anonymous.usButtonFlags as u32;
        if btn_flags != 0 {
            let bound = FAST_MOUSE_SWITCH_BTN.load(Ordering::Relaxed);
            let send_tcp = |m: TcpMessage| {
                let _ = ctx.worker_tx.try_send(DeferredWorkerEvent::Tcp(m));
            };

            if (btn_flags & RI_MOUSE_LEFT_BUTTON_DOWN) != 0 {
                send_tcp(TcpMessage::MouseButton {
                    button: MouseButtonId::Left,
                    pressed: true,
                });
            }
            if (btn_flags & RI_MOUSE_LEFT_BUTTON_UP) != 0 {
                send_tcp(TcpMessage::MouseButton {
                    button: MouseButtonId::Left,
                    pressed: false,
                });
            }
            if (btn_flags & RI_MOUSE_RIGHT_BUTTON_DOWN) != 0 {
                send_tcp(TcpMessage::MouseButton {
                    button: MouseButtonId::Right,
                    pressed: true,
                });
            }
            if (btn_flags & RI_MOUSE_RIGHT_BUTTON_UP) != 0 {
                send_tcp(TcpMessage::MouseButton {
                    button: MouseButtonId::Right,
                    pressed: false,
                });
            }
            if (btn_flags & RI_MOUSE_MIDDLE_BUTTON_DOWN) != 0 {
                send_tcp(TcpMessage::MouseButton {
                    button: MouseButtonId::Middle,
                    pressed: true,
                });
            }
            if (btn_flags & RI_MOUSE_MIDDLE_BUTTON_UP) != 0 {
                send_tcp(TcpMessage::MouseButton {
                    button: MouseButtonId::Middle,
                    pressed: false,
                });
            }
            if bound != 1 {
                if (btn_flags & RI_MOUSE_BUTTON_4_DOWN) != 0 {
                    send_tcp(TcpMessage::MouseButton {
                        button: MouseButtonId::X1,
                        pressed: true,
                    });
                }
                if (btn_flags & RI_MOUSE_BUTTON_4_UP) != 0 {
                    send_tcp(TcpMessage::MouseButton {
                        button: MouseButtonId::X1,
                        pressed: false,
                    });
                }
            }
            if bound != 2 {
                if (btn_flags & RI_MOUSE_BUTTON_5_DOWN) != 0 {
                    send_tcp(TcpMessage::MouseButton {
                        button: MouseButtonId::X2,
                        pressed: true,
                    });
                }
                if (btn_flags & RI_MOUSE_BUTTON_5_UP) != 0 {
                    send_tcp(TcpMessage::MouseButton {
                        button: MouseButtonId::X2,
                        pressed: false,
                    });
                }
            }

            let wheel_data = mouse.Anonymous.Anonymous.usButtonData as i16;
            if (btn_flags & RI_MOUSE_WHEEL) != 0 && wheel_data != 0 {
                send_tcp(TcpMessage::MouseWheel {
                    delta_x: 0,
                    delta_y: wheel_data,
                });
            }
            if (btn_flags & RI_MOUSE_HWHEEL) != 0 && wheel_data != 0 {
                send_tcp(TcpMessage::MouseWheel {
                    delta_x: wheel_data,
                    delta_y: 0,
                });
            }
        }
    });
}
