use crate::protocol::{MouseButtonId, KEY_FLAG_EXTENDED, KEY_FLAG_UP};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Unique extra-info tag attached to every synthetic SendInput event so our own
/// low-level hooks never recapture or loop back injected input.
pub const PCLINK_EXTRA_INFO: usize = 0x5043_4C4B; // "PCLK"

static LAST_MOUSE_INJECT_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Returns true if PCLink injected synthetic mouse input within the last `window_ms`.
pub fn recently_injected_mouse(window_ms: u64) -> bool {
    let last = LAST_MOUSE_INJECT_MS.load(Ordering::Relaxed);
    if last == 0 {
        return false;
    }
    now_ms().saturating_sub(last) <= window_ms
}

/// Tracks currently pressed injected keys & mouse buttons so switching targets
/// or network disconnects NEVER leave stuck Ctrl/Alt/Shift/Mouse buttons.
/// Also preserves sub-pixel fractional remainders for smooth sensitivity scaling.
pub struct InputInjector {
    held_keys: HashSet<(u16, u16, bool)>, // (scan_code, vk_code, extended)
    held_buttons: HashSet<u8>,
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
        }
    }

    pub fn inject_key(&mut self, scan_code: u16, vk_code: u16, flags: u8) {
        let is_up = (flags & KEY_FLAG_UP) != 0;
        let extended = (flags & KEY_FLAG_EXTENDED) != 0;
        let key_tuple = (scan_code, vk_code, extended);

        if is_up {
            self.held_keys.remove(&key_tuple);
        } else {
            self.held_keys.insert(key_tuple);
        }

        send_key_input(scan_code, vk_code, is_up, extended);
    }

    pub fn inject_mouse_button(&mut self, button: MouseButtonId, pressed: bool) {
        let id = button as u8;
        if pressed {
            self.held_buttons.insert(id);
        } else {
            self.held_buttons.remove(&id);
        }
        send_mouse_button(button, pressed);
    }

    /// Cleanly releases every currently held remote key and mouse button.
    pub fn release_all(&mut self) {
        let keys: Vec<(u16, u16, bool)> = self.held_keys.drain().collect();
        for (scan, vk, ext) in keys {
            send_key_input(scan, vk, true, ext);
        }
        let buttons: Vec<u8> = self.held_buttons.drain().collect();
        for b in buttons {
            if let Some(btn) = MouseButtonId::from_u8(b) {
                send_mouse_button(btn, false);
            }
        }
    }
}

#[cfg(windows)]
pub fn send_key_input(scan_code: u16, vk_code: u16, is_up: bool, extended: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VIRTUAL_KEY,
    };

    let use_scancode = scan_code != 0 && vk_code != 0x13;

    let mut dw_flags = KEYBD_EVENT_FLAGS(0);
    if use_scancode {
        dw_flags |= KEYEVENTF_SCANCODE;
    }
    if extended {
        dw_flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if is_up {
        dw_flags |= KEYEVENTF_KEYUP;
    }

    let ki = KEYBDINPUT {
        wVk: if use_scancode {
            VIRTUAL_KEY(0)
        } else {
            VIRTUAL_KEY(vk_code)
        },
        wScan: if use_scancode { scan_code } else { 0 },
        dwFlags: dw_flags,
        time: 0,
        dwExtraInfo: PCLINK_EXTRA_INFO,
    };

    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    };

    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(not(windows))]
pub fn send_key_input(_scan_code: u16, _vk_code: u16, _is_up: bool, _extended: bool) {}

#[cfg(windows)]
pub fn synthesize_capslock_tap() {
    send_key_input(0x3A, 0x14, false, false);
    send_key_input(0x3A, 0x14, true, false);
}

#[cfg(not(windows))]
pub fn synthesize_capslock_tap() {}

#[cfg(windows)]
#[inline]
pub fn inject_mouse_move(dx: i32, dy: i32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    LAST_MOUSE_INJECT_MS.store(now_ms(), Ordering::Relaxed);
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: 0,
        dwFlags: MOUSEEVENTF_MOVE,
        time: 0,
        dwExtraInfo: PCLINK_EXTRA_INFO,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    };
    unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) > 0 }
}

#[cfg(not(windows))]
pub fn inject_mouse_move(_dx: i32, _dy: i32) -> bool {
    true
}

/// Sends a zero-net-displacement mouse wake nudge (`+1, 0` then `-1, 0`) tagged with
/// `PCLINK_EXTRA_INFO`. Forces Windows `win32k` to un-hide any cursor vanished by
/// "Hide pointer while typing" (`SPI_SETMOUSEVANISH`) or touchpad suppression —
/// something `SetCursorPos` alone does NOT do!
#[cfg(windows)]
pub fn nudge_cursor_visible() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    LAST_MOUSE_INJECT_MS.store(now_ms(), Ordering::Relaxed);
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 1,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: PCLINK_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: -1,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: PCLINK_EXTRA_INFO,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(not(windows))]
pub fn nudge_cursor_visible() {}

#[cfg(windows)]
pub fn send_mouse_button(button: MouseButtonId, pressed: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    };

    LAST_MOUSE_INJECT_MS.store(now_ms(), Ordering::Relaxed);
    let (flags, data) = match (button, pressed) {
        (MouseButtonId::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButtonId::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButtonId::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButtonId::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButtonId::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButtonId::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButtonId::X1, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButtonId::X1, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButtonId::X2, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButtonId::X2, false) => (MOUSEEVENTF_XUP, 2),
    };

    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: data,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: PCLINK_EXTRA_INFO,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(not(windows))]
pub fn send_mouse_button(_button: MouseButtonId, _pressed: bool) {}

#[cfg(windows)]
pub fn inject_mouse_wheel(delta_x: i16, delta_y: i16) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };

    LAST_MOUSE_INJECT_MS.store(now_ms(), Ordering::Relaxed);
    let mut inputs = Vec::with_capacity(2);
    if delta_y != 0 {
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta_y as i32 as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: PCLINK_EXTRA_INFO,
                },
            },
        });
    }
    if delta_x != 0 {
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta_x as i32 as u32,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: PCLINK_EXTRA_INFO,
                },
            },
        });
    }
    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(not(windows))]
pub fn inject_mouse_wheel(_delta_x: i16, _delta_y: i16) {}
