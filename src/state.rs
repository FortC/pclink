use crate::config::{AppConfig, MouseSwitchButton, MouseTransportMode};
use crate::protocol::{derive_group_key, SwitchTargetPayload, TcpMessage, UpdateMetaPayload};
use crossbeam_channel::{bounded, Sender};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct StreamStatus {
    pub hosting: bool,
    pub host_viewer_name: String,
    pub host_fps: f32,
    pub host_encoder: String,
    pub viewing: bool,
    pub view_peer_name: String,
    pub view_resolution: String,
    pub view_fps: f32,
    pub view_mbps: f32,
    pub view_latency_ms: f32,
    pub last_error: String,
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub is_sending: bool,
    pub peer_name: String,
    pub summary: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub speed_mbps: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferKind {
    Text,
    Image,
    Files,
}

#[derive(Debug, Clone)]
pub struct TransferRecord {
    pub is_outgoing: bool,
    pub kind: TransferKind,
    pub peer_name: String,
    pub summary: String,
    pub size_bytes: u64,
    pub saved_dir: Option<PathBuf>,
    pub saved_paths: Vec<PathBuf>,
    pub text_preview: Option<String>,
    pub full_text: Option<String>,
    pub time_label: String,
}

#[derive(Debug, Clone)]
pub struct OsdNotification {
    pub slot: u8,
    pub target_name: String,
    pub is_local: bool,
    pub subtitle: String,
    pub progress: Option<f32>,
}

#[derive(Debug, Clone)]
pub enum OsdCommand {
    Show(OsdNotification),
    CancelProgress,
}

#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    pub device_id: u64,
    pub name: String,
    pub slot: u8,
    pub ip: String,
    pub stream_addr: SocketAddr,
    pub rtt_ms: f32,
    pub udp_verified: bool,
    pub bulk_connected: bool,
    pub remote_paused: bool,
}

/// Zero-bloat lock-free TCP mouse delta coalescer attached to each peer.
/// High-polling mice (1000Hz-8000Hz Logitech/Razer) can NEVER flood the control channel
/// or cause TCP bufferbloat: pending deltas coalesce atomically into a single 5-byte frame!
pub struct PendingTcpMouse {
    pub dx: AtomicI32,
    pub dy: AtomicI32,
    pub dirty: AtomicBool,
    pub wake_tx: Sender<()>,
}

impl PendingTcpMouse {
    pub fn new(wake_tx: Sender<()>) -> Arc<Self> {
        Arc::new(Self {
            dx: AtomicI32::new(0),
            dy: AtomicI32::new(0),
            dirty: AtomicBool::new(false),
            wake_tx,
        })
    }

    #[inline]
    pub fn push_delta(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.dx.fetch_add(dx, Ordering::Relaxed);
        self.dy.fetch_add(dy, Ordering::Relaxed);
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let _ = self.wake_tx.try_send(());
        }
    }

    #[inline]
    pub fn take_delta(&self) -> (i32, i32) {
        self.dirty.store(false, Ordering::Release);
        let dx = self.dx.swap(0, Ordering::AcqRel);
        let dy = self.dy.swap(0, Ordering::AcqRel);
        (dx, dy)
    }

    pub fn clear(&self) {
        self.dx.store(0, Ordering::Relaxed);
        self.dy.store(0, Ordering::Relaxed);
        self.dirty.store(false, Ordering::Release);
    }
}

pub struct PeerConnection {
    pub conn_id: u64,
    pub device_id: u64,
    pub name: String,
    pub slot: u8,
    pub ip: String,
    pub udp_addr: SocketAddr,
    pub bulk_addr: SocketAddr,
    pub stream_addr: SocketAddr,
    pub rtt_ms: f32,
    pub connected_at: Instant,
    /// Refreshed on ANY incoming TCP or UDP traffic (never drops an active peer!)
    pub last_seen: Instant,
    pub last_udp_ack: Option<Instant>,
    pub bulk_connected: bool,
    pub remote_paused: bool,
    /// Set to false the instant either reader or writer terminates or connection is replaced
    pub alive: Arc<AtomicBool>,
    /// Shuts down the underlying TCP socket immediately so evicted zombie threads exit in <1ms
    pub close_fn: Box<dyn Fn() + Send + Sync>,
    /// Dedicated high-priority control/key/click/heartbeat channel (never flooded by mouse moves!)
    pub tx: Sender<TcpMessage>,
    /// Zero-bloat atomic coalesced TCP fallback mouse channel
    pub tcp_mouse: Arc<PendingTcpMouse>,
}

impl PeerConnection {
    pub fn is_udp_verified(&self) -> bool {
        self.last_udp_ack
            .map(|t| t.elapsed() < Duration::from_secs(6))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone)]
pub struct ActiveTarget {
    pub device_id: u64,
    pub slot: u8,
    pub name: String,
    pub switch_seq: u64,
}

pub struct Telemetry {
    pub mouse_tx_packets: AtomicU64,
    pub mouse_rx_packets: AtomicU64,
    pub mouse_tx_hz: AtomicU32,
    pub mouse_rx_hz: AtomicU32,
    pub key_tx_events: AtomicU64,
    pub key_rx_events: AtomicU64,
    pub raw_input_active: AtomicBool,
    /// True if `WH_MOUSE_LL` live fallback kicked in because `WM_INPUT` stopped delivering
    pub ll_fallback_active: AtomicBool,
    /// Count of `WM_INPUT` mouse frames observed
    pub raw_input_events: AtomicU64,
    /// Count of `SendInput` calls blocked (returned 0 — typically Windows UIPI admin window!)
    pub inject_blocked_count: AtomicU64,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self {
            mouse_tx_packets: AtomicU64::new(0),
            mouse_rx_packets: AtomicU64::new(0),
            mouse_tx_hz: AtomicU32::new(0),
            mouse_rx_hz: AtomicU32::new(0),
            key_tx_events: AtomicU64::new(0),
            key_rx_events: AtomicU64::new(0),
            raw_input_active: AtomicBool::new(false),
            ll_fallback_active: AtomicBool::new(false),
            raw_input_events: AtomicU64::new(0),
            inject_blocked_count: AtomicU64::new(0),
        }
    }
}

pub struct AppState {
    pub config: RwLock<AppConfig>,
    pub group_key: AtomicU64,
    conn_seq: AtomicU64,
    pub active_target: RwLock<ActiveTarget>,
    pub peers: RwLock<HashMap<u64, PeerConnection>>,
    /// Remembers previously connected peer `ip:tcp_port` for instant automatic reconnect after Wi-Fi blips
    pub known_peer_addrs: RwLock<HashMap<u64, String>>,
    pub last_switch_at: RwLock<Instant>,

    // Lock-free hot-path atomics read directly inside WH_KEYBOARD_LL / WH_MOUSE_LL / WM_INPUT
    pub capture_keyboard: AtomicBool,
    pub capture_mouse: AtomicBool,
    pub active_target_id: AtomicU64,
    pub paused: AtomicBool,
    pub hotkey_recording: AtomicBool,
    /// True while main egui window is visible; when hidden to tray, skips OpenGL repaints (0% GPU!)
    pub ui_visible: AtomicBool,
    /// 0 = Disabled, 1 = XButton1, 2 = XButton2 (lock-free read inside WH_MOUSE_LL!)
    pub mouse_switch_btn_atomic: AtomicU8,
    /// Lock-free mirrored mouse hot-path parameters (zero RwLock on 1000Hz mouse path!)
    pub mouse_sens_bits: AtomicU32,
    pub mouse_coalesce_us_atomic: AtomicU32,
    pub mouse_transport_atomic: AtomicU8,

    hook_sync_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    shutdown_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    osd_tx: Mutex<Option<Sender<OsdCommand>>>,
    ui_repaint_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    udp_reset_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    record_tx: Mutex<Option<Sender<(u16, crate::config::HotkeyModifiers)>>>,
    pub status_log: RwLock<String>,
    pub telemetry: Telemetry,
    pub transfer_progress: RwLock<Option<TransferProgress>>,
    pub transfer_history: RwLock<Vec<TransferRecord>>,
    pub stream_status: RwLock<StreamStatus>,
    pub update_status: RwLock<crate::updater::UpdateStatus>,
}

pub fn mouse_switch_btn_to_u8(btn: MouseSwitchButton) -> u8 {
    match btn {
        MouseSwitchButton::Disabled => 0,
        MouseSwitchButton::XButton1 => 1,
        MouseSwitchButton::XButton2 => 2,
    }
}

pub fn mouse_transport_to_u8(mode: MouseTransportMode) -> u8 {
    match mode {
        MouseTransportMode::Auto => 0,
        MouseTransportMode::ForceTcp => 1,
        MouseTransportMode::ForceUdp => 2,
    }
}

pub fn u8_to_mouse_transport(v: u8) -> MouseTransportMode {
    match v {
        1 => MouseTransportMode::ForceTcp,
        2 => MouseTransportMode::ForceUdp,
        _ => MouseTransportMode::Auto,
    }
}

impl AppState {
    pub fn new(config: AppConfig) -> Arc<Self> {
        let key = derive_group_key(&config.group_code);
        let initial_target = ActiveTarget {
            device_id: config.device_id,
            slot: config.slot,
            name: config.device_name.clone(),
            switch_seq: 0,
        };
        let local_id = config.device_id;
        let ms_btn = mouse_switch_btn_to_u8(config.hotkeys.mouse_switch_button);
        let sens_bits = config.mouse_sensitivity.to_bits();
        let coal_us = config.mouse_coalesce_us;
        let trans_u8 = mouse_transport_to_u8(config.mouse_transport);

        Arc::new(Self {
            config: RwLock::new(config),
            group_key: AtomicU64::new(key),
            conn_seq: AtomicU64::new(1),
            active_target: RwLock::new(initial_target),
            peers: RwLock::new(HashMap::new()),
            known_peer_addrs: RwLock::new(HashMap::new()),
            last_switch_at: RwLock::new(Instant::now() - Duration::from_secs(10)),
            capture_keyboard: AtomicBool::new(false),
            capture_mouse: AtomicBool::new(false),
            active_target_id: AtomicU64::new(local_id),
            paused: AtomicBool::new(false),
            hotkey_recording: AtomicBool::new(false),
            ui_visible: AtomicBool::new(true),
            mouse_switch_btn_atomic: AtomicU8::new(ms_btn),
            mouse_sens_bits: AtomicU32::new(sens_bits),
            mouse_coalesce_us_atomic: AtomicU32::new(coal_us),
            mouse_transport_atomic: AtomicU8::new(trans_u8),
            hook_sync_cb: Mutex::new(None),
            shutdown_cb: Mutex::new(None),
            osd_tx: Mutex::new(None),
            ui_repaint_cb: Mutex::new(None),
            udp_reset_cb: Mutex::new(None),
            record_tx: Mutex::new(None),
            status_log: RwLock::new("已就绪，正在自动搜索同一局域网内的 PCLink 设备...".to_string()),
            telemetry: Telemetry::default(),
            transfer_progress: RwLock::new(None),
            transfer_history: RwLock::new(Vec::new()),
            stream_status: RwLock::new(StreamStatus::default()),
            update_status: RwLock::new(crate::updater::UpdateStatus::Idle),
        })
    }

    pub fn sync_mouse_tuning_atomics(&self) {
        let c = self.config.read();
        self.mouse_sens_bits
            .store(c.mouse_sensitivity.to_bits(), Ordering::Relaxed);
        self.mouse_coalesce_us_atomic
            .store(c.mouse_coalesce_us, Ordering::Relaxed);
        self.mouse_transport_atomic
            .store(mouse_transport_to_u8(c.mouse_transport), Ordering::Relaxed);
    }

    pub fn push_transfer_record(&self, rec: TransferRecord) {
        let mut hist = self.transfer_history.write();
        hist.insert(0, rec);
        if hist.len() > 20 {
            hist.truncate(20);
        }
        drop(hist);
        self.request_ui_repaint();
    }

    pub fn set_transfer_progress(&self, prog: Option<TransferProgress>) {
        *self.transfer_progress.write() = prog;
        self.request_ui_repaint();
    }

    pub fn set_peer_bulk_connected(&self, peer_id: u64, connected: bool) {
        if let Some(p) = self.peers.write().get_mut(&peer_id) {
            p.bulk_connected = connected;
        }
        self.request_ui_repaint();
    }

    pub fn set_hook_sync_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        *self.hook_sync_cb.lock() = Some(cb);
    }

    pub fn set_shutdown_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        *self.shutdown_cb.lock() = Some(cb);
    }

    pub fn next_conn_id(&self) -> u64 {
        self.conn_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Triggers deterministic, guaranteed clean shutdown (unhooks mouse/keyboard immediately,
    /// sends `Goodbye` so the peer unlocks in <1ms, restores cursor, deletes tray icon, and exits).
    pub fn request_clean_exit(&self) {
        self.capture_mouse.store(false, Ordering::SeqCst);
        self.capture_keyboard.store(false, Ordering::SeqCst);
        self.paused.store(true, Ordering::SeqCst);
        crate::input::capture::force_release_local_hooks_immediately();
        self.send_release_all_to_peers();
        self.broadcast_tcp(TcpMessage::Goodbye);
        // Brief flush window so TCP writer delivers Goodbye before process exits
        std::thread::sleep(Duration::from_millis(45));
        if let Some(cb) = self.shutdown_cb.lock().as_ref() {
            cb();
        } else {
            std::process::exit(0);
        }
    }

    pub fn set_osd_sender(&self, tx: Sender<OsdCommand>) {
        *self.osd_tx.lock() = Some(tx);
    }

    pub fn set_ui_repaint_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        *self.ui_repaint_cb.lock() = Some(cb);
    }

    pub fn set_udp_reset_callback(&self, cb: Box<dyn Fn() + Send + Sync>) {
        *self.udp_reset_cb.lock() = Some(cb);
    }

    pub fn start_hotkey_recording(
        &self,
    ) -> crossbeam_channel::Receiver<(u16, crate::config::HotkeyModifiers)> {
        let (tx, rx) = bounded(4);
        *self.record_tx.lock() = Some(tx);
        self.hotkey_recording.store(true, Ordering::SeqCst);
        self.notify_hook_sync();
        rx
    }

    pub fn stop_hotkey_recording(&self) {
        self.hotkey_recording.store(false, Ordering::SeqCst);
        *self.record_tx.lock() = None;
        self.notify_hook_sync();
    }

    pub fn emit_recorded_hotkey(&self, vk: u16, mods: crate::config::HotkeyModifiers) {
        if let Some(tx) = self.record_tx.lock().as_ref() {
            let _ = tx.try_send((vk, mods));
        }
        self.hotkey_recording.store(false, Ordering::SeqCst);
        *self.record_tx.lock() = None;
        self.request_ui_repaint();
    }

    pub fn notify_hook_sync(&self) {
        let btn = self.config.read().hotkeys.mouse_switch_button;
        self.mouse_switch_btn_atomic
            .store(mouse_switch_btn_to_u8(btn), Ordering::Relaxed);
        if let Some(cb) = self.hook_sync_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn request_ui_repaint(&self) {
        if !self.ui_visible.load(Ordering::Relaxed) {
            return;
        }
        if let Some(cb) = self.ui_repaint_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn wake_ui_even_if_hidden(&self) {
        self.ui_visible.store(true, Ordering::Release);
        if let Some(cb) = self.ui_repaint_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn set_status(&self, msg: impl Into<String>) {
        *self.status_log.write() = msg.into();
        self.request_ui_repaint();
    }

    pub fn local_device_id(&self) -> u64 {
        self.config.read().device_id
    }

    pub fn current_group_key(&self) -> u64 {
        self.group_key.load(Ordering::Relaxed)
    }

    pub fn refresh_group_key(&self) {
        let code = self.config.read().group_code.clone();
        self.group_key
            .store(derive_group_key(&code), Ordering::Relaxed);
    }

    fn reset_local_active_target_only(&self) -> (u8, String) {
        let local_cfg = self.config.read().clone();
        {
            let mut active = self.active_target.write();
            active.device_id = local_cfg.device_id;
            active.slot = local_cfg.slot;
            active.name = local_cfg.device_name.clone();
        }
        *self.last_switch_at.write() = Instant::now();
        (local_cfg.slot, local_cfg.device_name)
    }

    /// Auto-heals receiver state if an authenticated peer is actively streaming input to us
    /// while we are NOT paused, preventing any momentary `active_target_id` desync from
    /// silently dropping incoming mouse control from PC!
    pub fn ensure_local_receiving_if_unpaused(&self) -> bool {
        if self.paused.load(Ordering::Relaxed) {
            return false;
        }
        let local_id = self.local_device_id();
        if self.active_target_id.load(Ordering::Relaxed) == local_id {
            return true;
        }
        // Grace window (350ms) right after an explicit switch so stale in-flight packets don't bounce us back
        if self.last_switch_at.read().elapsed() < Duration::from_millis(350) {
            return false;
        }
        tracing::info!("Auto-healing local receiver active_target to receive active remote mouse");
        self.reset_local_active_target_only();
        self.recompute_capture_flags();
        crate::input::inject::nudge_cursor_visible();
        true
    }

    pub fn recompute_capture_flags(&self) {
        let cfg = self.config.read();
        let local_id = cfg.device_id;
        let share_kb = cfg.share_keyboard;
        let share_ms = cfg.share_mouse;
        let ms_btn = cfg.hotkeys.mouse_switch_button;
        drop(cfg);

        self.mouse_switch_btn_atomic
            .store(mouse_switch_btn_to_u8(ms_btn), Ordering::Relaxed);

        let target_id = self.active_target.read().device_id;
        let local_paused = self.paused.load(Ordering::Relaxed);
        let target_is_remote = target_id != local_id;
        let (target_connected, target_remote_paused) = if target_is_remote {
            match self.peers.read().get(&target_id) {
                Some(p) => (p.alive.load(Ordering::Acquire), p.remote_paused),
                None => (false, false),
            }
        } else {
            (true, false)
        };

        let can_forward =
            !local_paused && target_is_remote && target_connected && !target_remote_paused;
        let new_kb = can_forward && share_kb;
        let new_ms = can_forward && share_ms;

        self.capture_mouse.store(new_ms, Ordering::SeqCst);
        self.capture_keyboard.store(new_kb, Ordering::SeqCst);
        self.active_target_id.store(target_id, Ordering::SeqCst);

        // ALWAYS sync the Win32 hook thread on state recomputation: guarantees zero drift
        // between AppState and InputThreadCtx and guarantees stranded cursor rescue when !new_ms!
        self.notify_hook_sync();
        self.request_ui_repaint();
    }

    pub fn disconnect_all_peers(&self) {
        self.send_release_all_to_peers();
        self.broadcast_tcp(TcpMessage::Goodbye);
        let peer_ids: Vec<(u64, u64)> = self
            .peers
            .read()
            .iter()
            .map(|(id, p)| (*id, p.conn_id))
            .collect();
        for (id, cid) in peer_ids {
            self.on_peer_disconnected(id, Some(cid));
        }
    }

    pub fn toggle_pause(&self) {
        let was_paused = self.paused.fetch_xor(true, Ordering::SeqCst);
        let now_paused = !was_paused;
        if now_paused {
            // Immediately release local capture & notify all peers so NEITHER machine
            // ever stays locked or hides its cursor while sharing is paused!
            self.capture_mouse.store(false, Ordering::SeqCst);
            self.capture_keyboard.store(false, Ordering::SeqCst);
            crate::input::capture::force_release_local_hooks_immediately();
            for p in self.peers.read().values() {
                p.tcp_mouse.clear();
            }
            self.reset_local_active_target_only();
            self.send_release_all_to_peers();
            self.broadcast_tcp(TcpMessage::PauseState { paused: true });
            self.broadcast_tcp(TcpMessage::ResetToLocal);
            self.push_osd(OsdNotification {
                slot: 0,
                target_name: "已暂停共享".to_string(),
                is_local: true,
                subtitle: "双端键鼠均已恢复本机控制".to_string(),
                progress: None,
            });
            self.set_status("已暂停键鼠共享（双端均已恢复本机控制）");
        } else {
            self.broadcast_tcp(TcpMessage::PauseState { paused: false });
            let (slot, name) = self.reset_local_active_target_only();
            self.push_osd(OsdNotification {
                slot,
                target_name: name,
                is_local: true,
                subtitle: "已恢复键鼠共享 · 按快捷键或屏幕边缘随时切换".to_string(),
                progress: None,
            });
            self.set_status("已恢复键鼠共享");
        }
        self.recompute_capture_flags();
    }

    pub fn on_peer_pause_state(&self, peer_id: u64, remote_paused: bool) {
        let peer_name = {
            let mut peers = self.peers.write();
            let Some(p) = peers.get_mut(&peer_id) else {
                return;
            };
            p.remote_paused = remote_paused;
            if remote_paused {
                p.tcp_mouse.clear();
            }
            p.name.clone()
        };

        if remote_paused {
            let active_id = self.active_target.read().device_id;
            if active_id == peer_id {
                self.capture_mouse.store(false, Ordering::SeqCst);
                self.capture_keyboard.store(false, Ordering::SeqCst);
                crate::input::capture::force_release_local_hooks_immediately();
                let (slot, local_name) = self.reset_local_active_target_only();
                self.push_osd(OsdNotification {
                    slot,
                    target_name: local_name,
                    is_local: true,
                    subtitle: format!("{} 已暂停共享 · 本机键鼠已自动恢复", peer_name),
                    progress: None,
                });
            }
            self.set_status(format!("{} 已暂停键鼠共享，已保持本机控制", peer_name));
            self.recompute_capture_flags();
        } else {
            self.set_status(format!("{} 已恢复键鼠共享，可随时切换控制", peer_name));
            self.recompute_capture_flags();
        }
    }

    pub fn push_osd(&self, note: OsdNotification) {
        if !self.config.read().osd_enabled && note.progress.is_none() {
            return;
        }
        if let Some(tx) = self.osd_tx.lock().as_ref() {
            let _ = tx.try_send(OsdCommand::Show(note));
        }
    }

    pub fn cancel_osd_progress(&self) {
        if let Some(tx) = self.osd_tx.lock().as_ref() {
            let _ = tx.try_send(OsdCommand::CancelProgress);
        }
    }

    pub fn switch_to_device(&self, target_device_id: u64) -> bool {
        let (target_slot, target_name, rtt_ms, udp_ok, remote_paused) = {
            let cfg = self.config.read();
            if target_device_id == cfg.device_id {
                (cfg.slot, cfg.device_name.clone(), 0.0, true, false)
            } else if let Some(p) = self.peers.read().get(&target_device_id) {
                if !p.alive.load(Ordering::Acquire) {
                    return false;
                }
                (
                    p.slot,
                    p.name.clone(),
                    p.rtt_ms,
                    p.is_udp_verified(),
                    p.remote_paused,
                )
            } else {
                return false;
            }
        };

        // Never lock local mouse toward a peer that has paused sharing!
        if target_device_id != self.local_device_id() && remote_paused {
            self.capture_mouse.store(false, Ordering::SeqCst);
            self.capture_keyboard.store(false, Ordering::SeqCst);
            self.reset_local_active_target_only();
            self.recompute_capture_flags();
            self.push_osd(OsdNotification {
                slot: target_slot,
                target_name: format!("{} 已暂停共享", target_name),
                is_local: true,
                subtitle: "请在对方点击「恢复共享」后再切 · 本机键鼠保持可用".to_string(),
                progress: None,
            });
            self.set_status(format!(
                "无法切换至 {}：对方当前处于「暂停共享」状态",
                target_name
            ));
            return false;
        }

        // If THIS machine was locally paused and the user explicitly initiates a switch,
        // automatically resume local pause and notify peers so switching works effortlessly!
        if self.paused.swap(false, Ordering::SeqCst) {
            self.broadcast_tcp(TcpMessage::PauseState { paused: false });
        }

        let prev_target = self.active_target.read().device_id;
        if prev_target != self.local_device_id() {
            if let Some(p) = self.peers.read().get(&prev_target) {
                p.tcp_mouse.clear();
            }
            self.send_to_peer(prev_target, TcpMessage::ReleaseAllKeys);
        }

        let new_seq = {
            let mut active = self.active_target.write();
            active.switch_seq = active.switch_seq.wrapping_add(1);
            active.device_id = target_device_id;
            active.slot = target_slot;
            active.name = target_name.clone();
            active.switch_seq
        };
        *self.last_switch_at.write() = Instant::now();

        if let Some(cb) = self.udp_reset_cb.lock().as_ref() {
            cb();
        }

        let payload = SwitchTargetPayload {
            target_device_id,
            target_slot,
            target_name: target_name.clone(),
            switch_seq: new_seq,
        };
        self.broadcast_tcp(TcpMessage::SwitchTarget(payload));

        self.recompute_capture_flags();

        let is_local = target_device_id == self.local_device_id();
        let mode_str = if udp_ok { "UDP" } else { "TCP穿透" };
        let subtitle = if is_local {
            "本机原生控制 · 0.0 ms".to_string()
        } else if rtt_ms > 0.0 {
            format!("远程转发 ({}) · {:.1} ms", mode_str, rtt_ms)
        } else {
            format!("远程转发 ({})", mode_str)
        };

        self.push_osd(OsdNotification {
            slot: target_slot,
            target_name: target_name.clone(),
            is_local,
            subtitle,
            progress: None,
        });
        self.set_status(format!("已切换至 [{}] {}", target_slot, target_name));
        true
    }

    pub fn switch_to_slot(&self, slot: u8) -> bool {
        let local_cfg = self.config.read();
        if local_cfg.slot == slot {
            let id = local_cfg.device_id;
            drop(local_cfg);
            return self.switch_to_device(id);
        }
        drop(local_cfg);

        let peer_id = self
            .peers
            .read()
            .values()
            .find(|p| p.slot == slot)
            .map(|p| p.device_id);
        if let Some(id) = peer_id {
            self.switch_to_device(id)
        } else {
            self.push_osd(OsdNotification {
                slot,
                target_name: format!("设备 {} 未连接", slot),
                is_local: true,
                subtitle: "请确认对方已启动 PCLink 并在同一局域网".to_string(),
                progress: None,
            });
            false
        }
    }

    pub fn next_toggle_target(&self) -> Option<(u8, String, u64)> {
        let mut candidates: Vec<(u8, u64, String)> = Vec::new();
        {
            let cfg = self.config.read();
            candidates.push((cfg.slot, cfg.device_id, cfg.device_name.clone()));
        }
        {
            let peers = self.peers.read();
            for p in peers.values() {
                candidates.push((p.slot, p.device_id, p.name.clone()));
            }
        }
        if candidates.len() <= 1 {
            return None;
        }
        candidates.sort_by_key(|(slot, id, _)| (*slot, *id));
        let cur = self.active_target.read().device_id;
        let idx = candidates
            .iter()
            .position(|(_, id, _)| *id == cur)
            .unwrap_or(0);
        let next = &candidates[(idx + 1) % candidates.len()];
        Some((next.0, next.2.clone(), next.1))
    }

    pub fn toggle_next_device(&self) -> bool {
        if let Some((_, _, next_id)) = self.next_toggle_target() {
            self.switch_to_device(next_id)
        } else {
            false
        }
    }

    /// Symmetric failsafe reset: IMMEDIATELY releases local mouse & keyboard capture,
    /// restores local cursor visibly, and sends `ResetToLocal` (NEVER `SwitchTarget`!) so the
    /// remote peer ALSO unlocks to safe local control instead of having its cursor stolen!
    pub fn emergency_reset_local(&self) {
        self.capture_mouse.store(false, Ordering::SeqCst);
        self.capture_keyboard.store(false, Ordering::SeqCst);
        crate::input::capture::force_release_local_hooks_immediately();
        let was_paused = self.paused.swap(false, Ordering::SeqCst);
        for p in self.peers.read().values() {
            p.tcp_mouse.clear();
        }
        let (slot, local_name) = self.reset_local_active_target_only();
        if let Some(cb) = self.udp_reset_cb.lock().as_ref() {
            cb();
        }
        self.send_release_all_to_peers();
        if was_paused {
            self.broadcast_tcp(TcpMessage::PauseState { paused: false });
        }
        self.broadcast_tcp(TcpMessage::ResetToLocal);
        self.recompute_capture_flags();
        self.push_osd(OsdNotification {
            slot,
            target_name: local_name,
            is_local: true,
            subtitle: "已紧急复位 · 双端键鼠均恢复本机控制".to_string(),
            progress: None,
        });
        self.set_status("紧急复位：已强制切回本机控制（双端安全解锁）");
    }

    /// Invoked when the peer triggers `ResetToLocal` (pause, watchdog timeout, or emergency escape).
    /// Releases any local mouse/keyboard capture cleanly so THIS machine's cursor is visibly free!
    pub fn apply_remote_reset_to_local(&self, _peer_id: u64) {
        let was_capturing = self.capture_mouse.load(Ordering::Acquire)
            || self.capture_keyboard.load(Ordering::Acquire)
            || self.active_target.read().device_id != self.local_device_id();
        self.capture_mouse.store(false, Ordering::SeqCst);
        self.capture_keyboard.store(false, Ordering::SeqCst);
        crate::input::capture::force_release_local_hooks_immediately();
        for p in self.peers.read().values() {
            p.tcp_mouse.clear();
        }
        let (slot, local_name) = self.reset_local_active_target_only();
        if let Some(cb) = self.udp_reset_cb.lock().as_ref() {
            cb();
        }
        self.recompute_capture_flags();
        if was_capturing {
            self.push_osd(OsdNotification {
                slot,
                target_name: local_name,
                is_local: true,
                subtitle: "对方已释放控制 · 本机键鼠已恢复".to_string(),
                progress: None,
            });
            self.set_status("对方已释放控制，本机键鼠已恢复");
        }
    }

    pub fn apply_remote_switch(&self, payload: SwitchTargetPayload) {
        let local_id = self.local_device_id();

        // If THIS machine is locally paused, never let a remote switch lock our mouse/keyboard!
        if self.paused.load(Ordering::Relaxed) && payload.target_device_id != local_id {
            self.broadcast_tcp(TcpMessage::PauseState { paused: true });
            self.recompute_capture_flags();
            return;
        }

        // If remote asked us to forward to a peer that is itself paused or offline, stay local!
        if payload.target_device_id != local_id {
            let target_ok = self
                .peers
                .read()
                .get(&payload.target_device_id)
                .map(|p| p.alive.load(Ordering::Acquire) && !p.remote_paused)
                .unwrap_or(false);
            if !target_ok {
                self.reset_local_active_target_only();
                self.recompute_capture_flags();
                return;
            }
        }

        let prev_id = self.active_target.read().device_id;
        if prev_id != local_id && prev_id != payload.target_device_id {
            if let Some(p) = self.peers.read().get(&prev_id) {
                p.tcp_mouse.clear();
            }
            self.send_to_peer(prev_id, TcpMessage::ReleaseAllKeys);
        }

        let (resolved_name, rtt_ms) = if payload.target_device_id == local_id {
            (self.config.read().device_name.clone(), 0.0)
        } else if let Some(p) = self.peers.read().get(&payload.target_device_id) {
            (p.name.clone(), p.rtt_ms)
        } else {
            (payload.target_name.clone(), 0.0)
        };

        {
            let mut active = self.active_target.write();
            active.device_id = payload.target_device_id;
            active.slot = payload.target_slot;
            active.name = resolved_name.clone();
            active.switch_seq = payload.switch_seq.max(active.switch_seq);
        }
        *self.last_switch_at.write() = Instant::now();

        if let Some(cb) = self.udp_reset_cb.lock().as_ref() {
            cb();
        }

        self.recompute_capture_flags();

        let is_local = payload.target_device_id == local_id;
        if is_local {
            // Wake cursor visibly immediately when receiving remote mouse control!
            crate::input::inject::nudge_cursor_visible();
        }
        let subtitle = if is_local {
            "本机已接管控制 · 接收远程键鼠".to_string()
        } else if rtt_ms > 0.0 {
            format!("远程转发控制 · {:.1} ms", rtt_ms)
        } else {
            "远程转发控制".to_string()
        };

        self.push_osd(OsdNotification {
            slot: payload.target_slot,
            target_name: resolved_name.clone(),
            is_local,
            subtitle,
            progress: None,
        });
        self.set_status(format!(
            "已同步切换至 [{}] {}",
            payload.target_slot, resolved_name
        ));
    }

    pub fn send_to_peer(&self, device_id: u64, msg: TcpMessage) {
        let dead_conn = {
            let peers = self.peers.read();
            if let Some(peer) = peers.get(&device_id) {
                match peer.tx.try_send(msg) {
                    Ok(()) => None,
                    Err(crossbeam_channel::TrySendError::Disconnected(_)) => Some(peer.conn_id),
                    Err(crossbeam_channel::TrySendError::Full(_)) => None,
                }
            } else {
                None
            }
        };
        if let Some(cid) = dead_conn {
            self.on_peer_disconnected(device_id, Some(cid));
        }
    }

    pub fn send_to_active_target(&self, msg: TcpMessage) {
        let target_id = self.active_target_id.load(Ordering::Relaxed);
        if target_id != self.local_device_id() {
            self.send_to_peer(target_id, msg);
        }
    }

    /// Returns `(target_id, udp_addr, udp_verified, tcp_mouse_coalescer)` for active remote target.
    pub fn active_target_mouse_route(
        &self,
    ) -> Option<(u64, SocketAddr, bool, Arc<PendingTcpMouse>)> {
        let target_id = self.active_target_id.load(Ordering::Relaxed);
        if target_id == self.local_device_id() || self.paused.load(Ordering::Relaxed) {
            return None;
        }
        self.peers.read().get(&target_id).and_then(|p| {
            if !p.alive.load(Ordering::Acquire) || p.remote_paused {
                None
            } else {
                Some((
                    target_id,
                    p.udp_addr,
                    p.is_udp_verified(),
                    Arc::clone(&p.tcp_mouse),
                ))
            }
        })
    }

    pub fn mark_peer_udp_verified(&self, peer_id: u64) {
        let mut changed = false;
        if let Some(p) = self.peers.write().get_mut(&peer_id) {
            let was = p.is_udp_verified();
            p.last_udp_ack = Some(Instant::now());
            p.last_seen = Instant::now();
            if !was {
                changed = true;
            }
        }
        if changed {
            self.request_ui_repaint();
        }
    }

    pub fn broadcast_tcp(&self, msg: TcpMessage) {
        let mut dead: Vec<(u64, u64)> = Vec::new();
        {
            let peers = self.peers.read();
            for (id, peer) in peers.iter() {
                if matches!(
                    peer.tx.try_send(msg.clone()),
                    Err(crossbeam_channel::TrySendError::Disconnected(_))
                ) {
                    dead.push((*id, peer.conn_id));
                }
            }
        }
        for (id, cid) in dead {
            self.on_peer_disconnected(id, Some(cid));
        }
    }

    pub fn send_release_all_to_peers(&self) {
        self.broadcast_tcp(TcpMessage::ReleaseAllKeys);
    }

    pub fn broadcast_local_meta(&self) {
        let cfg = self.config.read();
        let meta = UpdateMetaPayload {
            name: cfg.device_name.clone(),
            slot: cfg.slot,
            udp_port: cfg.udp_port,
        };
        let local_id = cfg.device_id;
        drop(cfg);

        {
            let mut active = self.active_target.write();
            if active.device_id == local_id {
                active.name = meta.name.clone();
                active.slot = meta.slot;
            }
        }
        self.broadcast_tcp(TcpMessage::UpdateMeta(meta));
    }

    pub fn peers_snapshot(&self) -> Vec<PeerSnapshot> {
        let mut list: Vec<PeerSnapshot> = self
            .peers
            .read()
            .values()
            .map(|p| PeerSnapshot {
                device_id: p.device_id,
                name: p.name.clone(),
                slot: p.slot,
                ip: p.ip.clone(),
                stream_addr: p.stream_addr,
                rtt_ms: p.rtt_ms,
                udp_verified: p.is_udp_verified(),
                bulk_connected: p.bulk_connected,
                remote_paused: p.remote_paused,
            })
            .collect();
        list.sort_by_key(|p| (p.slot, p.device_id));
        list
    }

    /// Generation-safe disconnect: only removes the peer if `expected_conn_id` matches the active
    /// connection (or is `None`), so a dying zombie thread can NEVER kill a newer live connection!
    pub fn on_peer_disconnected(&self, device_id: u64, expected_conn_id: Option<u64>) {
        let removed = {
            let mut peers = self.peers.write();
            let matches = match (peers.get(&device_id), expected_conn_id) {
                (Some(p), Some(cid)) => p.conn_id == cid,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if matches {
                peers.remove(&device_id)
            } else {
                None
            }
        };
        if let Some(peer) = removed {
            peer.alive.store(false, Ordering::Release);
            peer.tcp_mouse.clear();
            (peer.close_fn)();

            let active_id = self.active_target.read().device_id;
            if active_id == device_id {
                self.capture_mouse.store(false, Ordering::SeqCst);
                self.capture_keyboard.store(false, Ordering::SeqCst);
                crate::input::capture::force_release_local_hooks_immediately();
                let (slot, local_name) = self.reset_local_active_target_only();
                self.push_osd(OsdNotification {
                    slot,
                    target_name: local_name,
                    is_local: true,
                    subtitle: format!("{} 已断开 · 已自动恢复本机键鼠", peer.name),
                    progress: None,
                });
            }
            self.recompute_capture_flags();
            self.set_status(format!(
                "设备已断开：{} ({})，本机键鼠已安全恢复，后台正在自动重连...",
                peer.name, peer.ip
            ));
        }
    }
}
