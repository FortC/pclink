use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_DISCOVERY_PORT: u16 = 45678;
pub const DEFAULT_TCP_PORT: u16 = 45679;
pub const DEFAULT_UDP_PORT: u16 = 45680;
pub const DEFAULT_BULK_PORT: u16 = 45681;
pub const DEFAULT_STREAM_PORT: u16 = 45682;

pub fn default_bulk_port() -> u16 {
    DEFAULT_BULK_PORT
}

pub fn default_stream_port() -> u16 {
    DEFAULT_STREAM_PORT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsdCorner {
    BottomCenter,
    BottomRight,
    TopRight,
    TopCenter,
}

impl OsdCorner {
    pub fn label(&self) -> &'static str {
        match self {
            OsdCorner::BottomCenter => "底部居中",
            OsdCorner::BottomRight => "右下角",
            OsdCorner::TopRight => "右上角",
            OsdCorner::TopCenter => "顶部居中",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseSwitchButton {
    Disabled,
    XButton1,
    XButton2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub capslock: bool,
    pub right_alt_only: bool,
}

impl HotkeyModifiers {
    pub fn ctrl_alt() -> Self {
        Self {
            ctrl: true,
            alt: true,
            ..Default::default()
        }
    }

    pub fn capslock() -> Self {
        Self {
            capslock: true,
            ..Default::default()
        }
    }

    pub fn right_alt() -> Self {
        Self {
            alt: true,
            right_alt_only: true,
            ..Default::default()
        }
    }

    pub fn any(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.win || self.capslock
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub modifiers: HotkeyModifiers,
    /// Windows Virtual-Key code (e.g., 0x31 = '1', 0x32 = '2', 0xC0 = '`')
    pub vk_code: u16,
    pub enabled: bool,
}

impl HotkeySpec {
    pub fn new(modifiers: HotkeyModifiers, vk_code: u16) -> Self {
        Self {
            modifiers,
            vk_code,
            enabled: true,
        }
    }

    pub fn disabled() -> Self {
        Self {
            modifiers: HotkeyModifiers::default(),
            vk_code: 0,
            enabled: false,
        }
    }

    pub fn display_string(&self) -> String {
        if !self.enabled || self.vk_code == 0 {
            return "未设置".to_string();
        }
        let mut parts: Vec<String> = Vec::new();
        if self.modifiers.capslock {
            parts.push("CapsLock".to_string());
        }
        if self.modifiers.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers.alt {
            if self.modifiers.right_alt_only {
                parts.push("Right Alt".to_string());
            } else {
                parts.push("Alt".to_string());
            }
        }
        if self.modifiers.shift {
            parts.push("Shift".to_string());
        }
        if self.modifiers.win {
            parts.push("Win".to_string());
        }
        parts.push(vk_to_name(self.vk_code));
        parts.join(" + ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub slot_hotkeys: [HotkeySpec; 4],
    pub toggle_hotkey: HotkeySpec,
    pub mouse_switch_button: MouseSwitchButton,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self::preset_ctrl_alt()
    }
}

impl HotkeyConfig {
    pub fn preset_ctrl_alt() -> Self {
        Self {
            slot_hotkeys: [
                HotkeySpec::new(HotkeyModifiers::ctrl_alt(), 0x31), // '1'
                HotkeySpec::new(HotkeyModifiers::ctrl_alt(), 0x32), // '2'
                HotkeySpec::new(HotkeyModifiers::ctrl_alt(), 0x33), // '3'
                HotkeySpec::new(HotkeyModifiers::ctrl_alt(), 0x34), // '4'
            ],
            toggle_hotkey: HotkeySpec::new(HotkeyModifiers::ctrl_alt(), 0xC0), // '`' (~)
            mouse_switch_button: MouseSwitchButton::Disabled,
        }
    }

    pub fn preset_capslock() -> Self {
        Self {
            slot_hotkeys: [
                HotkeySpec::new(HotkeyModifiers::capslock(), 0x31), // '1'
                HotkeySpec::new(HotkeyModifiers::capslock(), 0x32), // '2'
                HotkeySpec::new(HotkeyModifiers::capslock(), 0x33), // '3'
                HotkeySpec::new(HotkeyModifiers::capslock(), 0x34), // '4'
            ],
            toggle_hotkey: HotkeySpec::new(HotkeyModifiers::capslock(), 0xC0), // '`' (~)
            mouse_switch_button: MouseSwitchButton::Disabled,
        }
    }

    pub fn preset_right_alt() -> Self {
        Self {
            slot_hotkeys: [
                HotkeySpec::new(HotkeyModifiers::right_alt(), 0x31),
                HotkeySpec::new(HotkeyModifiers::right_alt(), 0x32),
                HotkeySpec::new(HotkeyModifiers::right_alt(), 0x33),
                HotkeySpec::new(HotkeyModifiers::right_alt(), 0x34),
            ],
            toggle_hotkey: HotkeySpec::new(HotkeyModifiers::right_alt(), 0xC0),
            mouse_switch_button: MouseSwitchButton::Disabled,
        }
    }

    pub fn uses_capslock_layer(&self) -> bool {
        self.slot_hotkeys
            .iter()
            .chain(std::iter::once(&self.toggle_hotkey))
            .any(|h| h.enabled && h.modifiers.capslock)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseTransportMode {
    /// Prefer UDP hole-punching; automatically fall back to TCP_NODELAY if UDP is blocked by firewall
    Auto,
    /// Force TCP_NODELAY tunnel for mouse movement (maximum compatibility on strict corporate laptops)
    ForceTcp,
    /// Force UDP cumulative delta stream
    ForceUdp,
}

impl Default for MouseTransportMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeSwitchConfig {
    pub enabled: bool,
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
    /// Seconds to dwell at the selected screen edge before switching (default 3.0s)
    pub dwell_secs: f32,
}

impl Default for EdgeSwitchConfig {
    fn default() -> Self {
        let is_laptop = crate::sysutil::detect_is_laptop();
        Self {
            enabled: true,
            // Smart default for user's desk layout (Laptop sits in front/below Desktop monitor):
            // Desktop -> dwell on Bottom edge to switch to Laptop;
            // Laptop  -> dwell on Top edge to switch back to Desktop!
            top: is_laptop,
            bottom: !is_laptop,
            left: false,
            right: false,
            dwell_secs: 3.0,
        }
    }
}

impl EdgeSwitchConfig {
    pub fn any_edge_enabled(&self) -> bool {
        self.enabled && (self.top || self.bottom || self.left || self.right)
    }

    pub fn summary(&self) -> String {
        if !self.enabled {
            return "已关闭".to_string();
        }
        let mut edges = Vec::new();
        if self.top {
            edges.push("上");
        }
        if self.bottom {
            edges.push("下");
        }
        if self.left {
            edges.push("左");
        }
        if self.right {
            edges.push("右");
        }
        if edges.is_empty() {
            return "未选边缘".to_string();
        }
        format!("{}边缘 · {:.1}秒", edges.join("/"), self.dwell_secs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardSyncConfig {
    pub enabled: bool,
    pub sync_text: bool,
    pub sync_image: bool,
    pub sync_files: bool,
    /// Maximum total size (in MB) for automatic Ctrl+C -> Ctrl+V file synchronization
    pub max_file_mb: u32,
    pub notify_osd: bool,
}

impl Default for ClipboardSyncConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sync_text: true,
            sync_image: true,
            sync_files: true,
            max_file_mb: 200,
            notify_osd: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    /// Allow other paired LAN devices to stream this PC's screen on demand
    pub allow_host: bool,
    /// Target height in pixels (720, 900, 1080, 1440, or 0 = native)
    pub target_height: u16,
    /// Target FPS (30 or 60)
    pub fps: u8,
    /// Mean H.264 bitrate in Mbps (8, 15, 25, 40)
    pub bitrate_mbps: u8,
    /// Automatically switch active keyboard/mouse control to the host when opening stream viewer
    pub auto_switch_control: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            allow_host: true,
            target_height: 1080,
            fps: 60,
            bitrate_mbps: 20,
            auto_switch_control: true,
        }
    }
}

pub fn generate_anonymous_client_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConfig {
    /// Automatically check for gray-rollout updates in the background on startup
    pub auto_check: bool,
    /// Release channel ("stable" by default, or "beta" for early preview builds)
    pub channel: String,
    /// Persistent anonymous random client ID used strictly for deterministic
    /// local gray-rollout bucket assignment `sha256("pclink:<id>") % 100`.
    pub client_id: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            channel: "stable".to_string(),
            client_id: generate_anonymous_client_id(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub device_id: u64,
    pub device_name: String,
    /// Slot index 1..=4 (1 = Desktop, 2 = Laptop by default)
    pub slot: u8,
    pub group_code: String,
    pub discovery_port: u16,
    pub tcp_port: u16,
    pub udp_port: u16,
    #[serde(default = "default_bulk_port")]
    pub bulk_port: u16,
    #[serde(default = "default_stream_port")]
    pub stream_port: u16,
    /// Share this machine's physical keyboard when another device is active
    pub share_keyboard: bool,
    /// Share this machine's physical mouse when another device is active
    pub share_mouse: bool,
    /// Multiplier for mouse deltas injected on this machine
    pub mouse_sensitivity: f32,
    /// Microseconds to coalesce ultra-high-polling mouse packets (1000 = 1000Hz silky smooth!)
    pub mouse_coalesce_us: u32,
    #[serde(default)]
    pub mouse_transport: MouseTransportMode,
    #[serde(default)]
    pub edge_switch: EdgeSwitchConfig,
    #[serde(default)]
    pub clipboard_sync: ClipboardSyncConfig,
    #[serde(default)]
    pub stream: StreamConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    pub hotkeys: HotkeyConfig,
    pub manual_peers: Vec<String>,
    pub osd_enabled: bool,
    pub osd_corner: OsdCorner,
    pub close_to_tray: bool,
    pub start_minimized: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        let is_laptop = crate::sysutil::detect_is_laptop();
        let host = crate::sysutil::get_computer_name();
        let default_name = if is_laptop {
            format!("笔记本 ({})", host)
        } else {
            format!("台式机 ({})", host)
        };
        let default_slot = if is_laptop { 2 } else { 1 };
        let device_id: u64 = rand::random::<u64>() | 1; // never 0

        Self {
            device_id,
            device_name: default_name,
            slot: default_slot,
            group_code: "pclink".to_string(),
            discovery_port: DEFAULT_DISCOVERY_PORT,
            tcp_port: DEFAULT_TCP_PORT,
            udp_port: DEFAULT_UDP_PORT,
            bulk_port: DEFAULT_BULK_PORT,
            stream_port: DEFAULT_STREAM_PORT,
            share_keyboard: true,
            share_mouse: true,
            mouse_sensitivity: 1.0,
            mouse_coalesce_us: 1000,
            mouse_transport: MouseTransportMode::Auto,
            edge_switch: EdgeSwitchConfig::default(),
            clipboard_sync: ClipboardSyncConfig::default(),
            stream: StreamConfig::default(),
            update: UpdateConfig::default(),
            hotkeys: HotkeyConfig::default(),
            manual_peers: Vec::new(),
            osd_enabled: true,
            osd_corner: OsdCorner::BottomCenter,
            close_to_tray: true,
            start_minimized: false,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        // Portable mode: if pclink.config.json exists next to the executable, use it.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let portable = dir.join("pclink.config.json");
                if portable.exists() {
                    return portable;
                }
            }
        }
        let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        base.join("PCLink").join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(data) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&data) {
                let mut needs_save = false;
                if cfg.device_id == 0 {
                    cfg.device_id = rand::random::<u64>() | 1;
                    needs_save = true;
                }
                if cfg.slot == 0 || cfg.slot > 4 {
                    cfg.slot = 1;
                    needs_save = true;
                }
                if cfg.update.client_id.trim().is_empty() || !data.contains("\"client_id\"") {
                    if cfg.update.client_id.trim().is_empty() {
                        cfg.update.client_id = generate_anonymous_client_id();
                    }
                    needs_save = true;
                }
                if cfg.update.channel.trim().is_empty()
                    || !cfg
                        .update
                        .channel
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
                {
                    cfg.update.channel = "stable".to_string();
                    needs_save = true;
                }
                cfg.mouse_sensitivity = cfg.mouse_sensitivity.clamp(0.25, 3.0);
                cfg.edge_switch.dwell_secs = cfg.edge_switch.dwell_secs.clamp(0.2, 10.0);
                if needs_save {
                    let _ = cfg.save();
                }
                return cfg;
            }
        }
        let cfg = Self::default();
        let _ = cfg.save();
        cfg
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(path, json)
    }
}

pub fn vk_to_name(vk: u16) -> String {
    match vk {
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0xC0 => "~ (`)".to_string(),
        0xBD => "-".to_string(),
        0xBB => "=".to_string(),
        0xDB => "[".to_string(),
        0xDD => "]".to_string(),
        0xDC => "\\".to_string(),
        0xBA => ";".to_string(),
        0xDE => "'".to_string(),
        0xBC => ",".to_string(),
        0xBE => ".".to_string(),
        0xBF => "/".to_string(),
        0x09 => "Tab".to_string(),
        0x20 => "Space".to_string(),
        0x1B => "Esc".to_string(),
        0x0D => "Enter".to_string(),
        0x08 => "Backspace".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x24 => "Home".to_string(),
        0x23 => "End".to_string(),
        0x21 => "PageUp".to_string(),
        0x22 => "PageDown".to_string(),
        0x25 => "Left".to_string(),
        0x26 => "Up".to_string(),
        0x27 => "Right".to_string(),
        0x28 => "Down".to_string(),
        0x13 => "Pause".to_string(),
        0x91 => "ScrollLock".to_string(),
        0x2C => "PrintScreen".to_string(),
        _ => format!("VK(0x{:02X})", vk),
    }
}
