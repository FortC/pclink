use std::net::Ipv4Addr;

pub const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\PCLink_SingleInstance_Mutex_v1";
pub const TRAY_WINDOW_CLASS: &str = "PCLinkTrayHostWin";
#[cfg(windows)]
pub const WM_APP_SHOW_EXISTING: u32 =
    windows::Win32::UI::WindowsAndMessaging::WM_APP + 43;

#[cfg(windows)]
pub struct SingleInstanceGuard {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_invalid() {
                let _ = windows::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// Acquires a per-user Windows named mutex to prevent multiple PCLink instances
/// from colliding on ports 45678-45680. Returns `None` if another instance is already active.
#[cfg(windows)]
pub fn try_acquire_single_instance() -> Option<SingleInstanceGuard> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = SINGLE_INSTANCE_MUTEX_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let Ok(handle) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return None;
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard { handle })
    }
}

/// Wakes an already-running PCLink instance (even if minimized to the system tray)
/// and brings its main control panel to the foreground.
#[cfg(windows)]
pub fn notify_existing_instance() {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

    let class: Vec<u16> = TRAY_WINDOW_CLASS
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) {
            if !hwnd.is_invalid() {
                let _ = PostMessageW(hwnd, WM_APP_SHOW_EXISTING, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[cfg(windows)]
pub fn is_autostart_enabled() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };

    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "PCLink\0".encode_utf16().collect();

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let exists = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            None,
            None,
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

#[cfg(windows)]
pub fn set_autostart_enabled(enable: bool) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_WRITE, REG_SZ,
    };

    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "PCLink\0".encode_utf16().collect();

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_WRITE,
            &mut hkey,
        )
        .is_err()
        {
            return Err("无法打开开机启动注册表项".to_string());
        }

        let res = if enable {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("写入开机启动失败：{}", e))
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            Ok(())
        };

        let _ = RegCloseKey(hkey);
        res
    }
}

#[cfg(windows)]
pub fn detect_is_laptop() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    unsafe {
        let mut status = SYSTEM_POWER_STATUS::default();
        if GetSystemPowerStatus(&mut status).is_ok() {
            return status.BatteryFlag != 128 && status.BatteryFlag != 255;
        }
    }
    false
}

#[cfg(not(windows))]
pub fn detect_is_laptop() -> bool {
    false
}

pub fn get_computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "PC".to_string())
}

#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

#[cfg(windows)]
pub fn relaunch_as_admin() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let params: Vec<u16> = "--allow-relaunch\0".encode_utf16().collect();

    unsafe {
        let res = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        (res.0 as isize) > 32
    }
}

#[cfg(windows)]
pub fn configure_windows_firewall(
    discovery_port: u16,
    tcp_port: u16,
    udp_port: u16,
    bulk_port: u16,
    stream_port: u16,
) -> Result<String, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let exe_str = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let prog_rule = if !exe_str.is_empty() {
        format!(
            " & netsh advfirewall firewall delete rule name=\"PCLink App\" >nul 2>&1 \
             & netsh advfirewall firewall add rule name=\"PCLink App\" dir=in action=allow program=\"{}\" profile=private,domain,public",
            exe_str
        )
    } else {
        String::new()
    };

    let cmd_args = format!(
        "/C netsh advfirewall firewall delete rule name=\"PCLink Discovery\" >nul 2>&1 & \
         netsh advfirewall firewall delete rule name=\"PCLink Control TCP\" >nul 2>&1 & \
         netsh advfirewall firewall delete rule name=\"PCLink Mouse UDP\" >nul 2>&1 & \
         netsh advfirewall firewall delete rule name=\"PCLink Bulk TCP\" >nul 2>&1 & \
         netsh advfirewall firewall delete rule name=\"PCLink Stream TCP\" >nul 2>&1 & \
         netsh advfirewall firewall add rule name=\"PCLink Discovery\" dir=in action=allow protocol=UDP localport={} profile=private,domain,public & \
         netsh advfirewall firewall add rule name=\"PCLink Control TCP\" dir=in action=allow protocol=TCP localport={} profile=private,domain,public & \
         netsh advfirewall firewall add rule name=\"PCLink Mouse UDP\" dir=in action=allow protocol=UDP localport={} profile=private,domain,public & \
         netsh advfirewall firewall add rule name=\"PCLink Bulk TCP\" dir=in action=allow protocol=TCP localport={} profile=private,domain,public & \
         netsh advfirewall firewall add rule name=\"PCLink Stream TCP\" dir=in action=allow protocol=TCP localport={} profile=private,domain,public{}",
        discovery_port, tcp_port, udp_port, bulk_port, stream_port, prog_rule
    );

    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = "cmd.exe\0".encode_utf16().collect();
    let params: Vec<u16> = std::ffi::OsStr::new(&cmd_args)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let res = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        );
        if (res.0 as isize) > 32 {
            Ok(format!(
                "已请求添加防火墙规则（TCP {}, {}, {} / UDP {}, {}）",
                tcp_port, bulk_port, stream_port, discovery_port, udp_port
            ))
        } else {
            Err("未能启动提权命令，请手动允许 PCLink 通过防火墙".to_string())
        }
    }
}

/// Enable 1ms Windows multimedia timer resolution AND disable Windows 11 background
/// timer/EcoQoS throttling so minimized-to-tray mouse streaming stays silky-smooth at 500-1000Hz!
#[cfg(windows)]
pub fn enable_high_res_timer() {
    use windows::Win32::Media::timeBeginPeriod;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
        ABOVE_NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    };

    unsafe {
        let _ = timeBeginPeriod(1);
        let proc = GetCurrentProcess();
        let _ = SetPriorityClass(proc, ABOVE_NORMAL_PRIORITY_CLASS);

        // Opt OUT of Windows 11 EcoQoS and background timer resolution throttling (15.6ms cap!)
        let mut throttle = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
                | PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        let _ = SetProcessInformation(
            proc,
            ProcessPowerThrottling,
            &mut throttle as *mut _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[cfg(windows)]
pub fn disable_high_res_timer() {
    use windows::Win32::Media::timeEndPeriod;
    unsafe {
        let _ = timeEndPeriod(1);
    }
}

/// Gently hints Windows to trim unused physical working set pages when hiding the UI to tray.
#[cfg(windows)]
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Reusable zero-CPU kernel high-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`).
/// Achieves true ~0.5ms sleep accuracy on Windows 10/11 even when the app is minimized to tray!
#[cfg(windows)]
pub struct HighResSleeper {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl HighResSleeper {
    pub fn new() -> Self {
        use windows::core::PCWSTR;
        use windows::Win32::System::Threading::{
            CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
        };
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .unwrap_or_default()
        };
        Self { handle }
    }

    #[inline]
    pub fn sleep_us(&self, us: u64) {
        use windows::Win32::System::Threading::{
            SetWaitableTimerEx, WaitForSingleObject, INFINITE,
        };
        if us == 0 {
            return;
        }
        if !self.handle.is_invalid() {
            // Negative relative time in 100-nanosecond units
            let due_100ns: i64 = -((us as i64) * 10);
            unsafe {
                if SetWaitableTimerEx(self.handle, &due_100ns, 0, None, None, None, 0).is_ok() {
                    let _ = WaitForSingleObject(self.handle, INFINITE);
                    return;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_micros(us));
    }
}

#[cfg(windows)]
impl Drop for HighResSleeper {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_invalid() {
                let _ = windows::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// Sets explicit Windows AppUserModelID so taskbar pins & notifications always use our Easy PL icon.
#[cfg(windows)]
pub fn set_app_user_model_id() {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let id: Vec<u16> = "Easy.PCLink\0".encode_utf16().collect();
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr()));
    }
}

#[cfg(not(windows))]
pub fn set_app_user_model_id() {}

/// Returns the primary monitor resolution in physical pixels (fallback 1920x1080).
#[cfg(windows)]
pub fn primary_screen_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        if w > 0 && h > 0 {
            (w, h)
        } else {
            (1920, 1080)
        }
    }
}

#[cfg(not(windows))]
pub fn primary_screen_size() -> (i32, i32) {
    (1920, 1080)
}

/// Opens a URL or mailto link using the default Windows shell handler.
#[cfg(windows)]
pub fn open_external_url(url: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(not(windows))]
pub fn open_external_url(_url: &str) {}

pub fn local_lan_ipv4_and_broadcasts() -> (Vec<Ipv4Addr>, Vec<Ipv4Addr>) {
    let mut ips = Vec::new();
    let mut broadcasts = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                if ip.octets()[0] == 169 && ip.octets()[1] == 254 {
                    continue;
                }
                ips.push(ip);
                if let Some(bcast) = v4.broadcast {
                    if !broadcasts.contains(&bcast) {
                        broadcasts.push(bcast);
                    }
                } else {
                    let ip_u32 = u32::from(ip);
                    let mask_u32 = u32::from(v4.netmask);
                    let bcast = Ipv4Addr::from(ip_u32 | !mask_u32);
                    if !broadcasts.contains(&bcast) {
                        broadcasts.push(bcast);
                    }
                }
            }
        }
    }
    if !broadcasts.contains(&Ipv4Addr::BROADCAST) {
        broadcasts.push(Ipv4Addr::BROADCAST);
    }
    (ips, broadcasts)
}
