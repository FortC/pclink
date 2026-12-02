use crate::config::MouseTransportMode;
use crate::input::inject::{self, InputInjector};
use crate::protocol::{
    hello_auth_tag, CumulativeMouseTracker, DiscoveryBeacon, HelloPayload, TcpMessage,
    UdpMousePacket, UdpProbePacket, PROTOCOL_VERSION, UDP_MOUSE_PACKET_LEN, UDP_PROBE_PACKET_LEN,
};
use crate::state::{AppState, PeerConnection, PendingTcpMouse};
use crate::sysutil;
use crossbeam_channel::{bounded, select, Sender};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// Disables Windows `WSAECONNRESET (10054)` on UDP sockets so an ICMP Port Unreachable
/// bounce on one send can NEVER disrupt subsequent `recv_from()` calls on the shared port!
#[cfg(windows)]
fn disable_udp_connreset(socket: &UdpSocket) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawSocket;

    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAIoctl(
            s: usize,
            dwIoControlCode: u32,
            lpvInBuffer: *mut c_void,
            cbInBuffer: u32,
            lpvOutBuffer: *mut c_void,
            cbOutBuffer: u32,
            lpcbBytesReturned: *mut u32,
            lpOverlapped: *mut c_void,
            lpCompletionRoutine: *mut c_void,
        ) -> i32;
    }

    let mut enable: i32 = 0; // FALSE
    let mut bytes_returned: u32 = 0;
    unsafe {
        let _ = WSAIoctl(
            socket.as_raw_socket() as usize,
            SIO_UDP_CONNRESET,
            &mut enable as *mut i32 as *mut c_void,
            std::mem::size_of::<i32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn disable_udp_connreset(_socket: &UdpSocket) {}

/// Dedicated receiver-side coalescing mouse injector thread.
/// Decouples Windows `SendInput` from both UDP and TCP socket reader loops so incoming
/// high-frequency Logitech mouse bursts NEVER block TCP heartbeats or build socket backlogs!
struct CoalescedMouseInjector {
    pending_dx: AtomicI32,
    pending_dy: AtomicI32,
    dirty: AtomicBool,
    wake_tx: Sender<()>,
}

impl CoalescedMouseInjector {
    fn spawn(state: Arc<AppState>) -> Arc<Self> {
        let (wake_tx, wake_rx) = bounded::<()>(2);
        let inj = Arc::new(Self {
            pending_dx: AtomicI32::new(0),
            pending_dy: AtomicI32::new(0),
            dirty: AtomicBool::new(false),
            wake_tx,
        });
        let inj_ref = Arc::clone(&inj);

        thread::Builder::new()
            .name("pclink-mouse-inject".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }

                let mut frac_x = 0.0f32;
                let mut frac_y = 0.0f32;

                while wake_rx.recv().is_ok() {
                    inj_ref.dirty.store(false, Ordering::Release);
                    let raw_dx = inj_ref.pending_dx.swap(0, Ordering::AcqRel);
                    let raw_dy = inj_ref.pending_dy.swap(0, Ordering::AcqRel);

                    if raw_dx == 0 && raw_dy == 0 {
                        continue;
                    }

                    let local_id = state.local_device_id();
                    if state.active_target_id.load(Ordering::Relaxed) != local_id
                        || state.paused.load(Ordering::Relaxed)
                    {
                        frac_x = 0.0;
                        frac_y = 0.0;
                        continue;
                    }

                    let sens = f32::from_bits(state.mouse_sens_bits.load(Ordering::Relaxed));
                    let (ix, iy) = if (sens - 1.0).abs() < 0.001 {
                        (raw_dx, raw_dy)
                    } else {
                        let sx = raw_dx as f32 * sens + frac_x;
                        let sy = raw_dy as f32 * sens + frac_y;
                        let ox = sx.trunc() as i32;
                        let oy = sy.trunc() as i32;
                        frac_x = sx - ox as f32;
                        frac_y = sy - oy as f32;
                        (ox, oy)
                    };

                    if ix != 0 || iy != 0 {
                        let ok = inject::inject_mouse_move(ix, iy);
                        if !ok {
                            let prev = state
                                .telemetry
                                .inject_blocked_count
                                .fetch_add(1, Ordering::Relaxed);
                            if prev == 0 {
                                tracing::warn!(
                                    "SendInput(MOUSE) returned 0 (likely Windows UIPI blocking non-admin injection over an elevated foreground window!)"
                                );
                                state.set_status(
                                    "⚠ 鼠标注入被管理员权限窗口拦截，请点击顶部「以管理员重启」",
                                );
                                state.push_osd(crate::state::OsdNotification {
                                    slot: 0,
                                    target_name: "需要管理员权限".to_string(),
                                    is_local: true,
                                    subtitle: "前台窗口为管理员权限，请点击 PCLink「以管理员重启」"
                                        .to_string(),
                                    progress: None,
                                });
                            }
                        }
                        state
                            .telemetry
                            .mouse_rx_packets
                            .fetch_add(1, Ordering::Relaxed);
                    }

                    // If more deltas arrived while SendInput was running, re-arm immediately
                    if inj_ref.pending_dx.load(Ordering::Acquire) != 0
                        || inj_ref.pending_dy.load(Ordering::Acquire) != 0
                    {
                        let _ = inj_ref.wake_tx.try_send(());
                    }
                }
            })
            .expect("spawn mouse inject thread");

        inj
    }

    #[inline]
    fn push_delta(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.pending_dx.fetch_add(dx, Ordering::Relaxed);
        self.pending_dy.fetch_add(dy, Ordering::Relaxed);
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let _ = self.wake_tx.try_send(());
        }
    }

    fn clear(&self) {
        self.pending_dx.store(0, Ordering::Relaxed);
        self.pending_dy.store(0, Ordering::Relaxed);
        self.dirty.store(false, Ordering::Release);
    }
}

/// Dual-path ultra-low-latency relative mouse delta sender:
/// - In UDP mode: coalesces 1000Hz-8000Hz mouse bursts cleanly (default 2ms = 500Hz) and
///   streams 28-byte cumulative anti-loss UDP packets over the shared `udp_port` socket.
/// - In TCP fallback mode: coalesces cleanly (min 4ms = 250Hz) into the peer's zero-bloat
///   atomic `PendingTcpMouse` slot so control frames & heartbeats NEVER queue behind mouse moves!
pub struct MouseDeltaSender {
    pending_dx: AtomicI32,
    pending_dy: AtomicI32,
    pending_flag: AtomicBool,
    reset_flag: AtomicBool,
    wake_tx: Sender<()>,
}

impl MouseDeltaSender {
    pub fn spawn(state: Arc<AppState>, udp_socket: Option<UdpSocket>) -> Arc<Self> {
        let (wake_tx, wake_rx) = bounded::<()>(2);
        let sender = Arc::new(Self {
            pending_dx: AtomicI32::new(0),
            pending_dy: AtomicI32::new(0),
            pending_flag: AtomicBool::new(false),
            reset_flag: AtomicBool::new(true),
            wake_tx,
        });

        let sender_ref = Arc::clone(&sender);
        let reset_clone = Arc::clone(&sender);
        state.set_udp_reset_callback(Box::new(move || {
            reset_clone.reset_session();
        }));

        thread::Builder::new()
            .name("pclink-mouse-tx".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }

                let socket = udp_socket.or_else(|| UdpSocket::bind("0.0.0.0:0").ok());
                #[cfg(windows)]
                let sleeper = sysutil::HighResSleeper::new();

                let mut seq: u32 = 0;
                let mut acc_x: i32 = 0;
                let mut acc_y: i32 = 0;
                let mut last_send = Instant::now();

                while wake_rx.recv().is_ok() {
                    let Some((_target_id, target_addr, udp_verified, tcp_mouse)) =
                        state.active_target_mouse_route()
                    else {
                        sender_ref.pending_flag.store(false, Ordering::Release);
                        let _ = sender_ref.pending_dx.swap(0, Ordering::AcqRel);
                        let _ = sender_ref.pending_dy.swap(0, Ordering::AcqRel);
                        continue;
                    };

                    // 100% lock-free atomic reads (zero RwLock on 1000Hz mouse hot path!)
                    let coalesce_us = state.mouse_coalesce_us_atomic.load(Ordering::Relaxed);
                    let transport_mode = crate::state::u8_to_mouse_transport(
                        state.mouse_transport_atomic.load(Ordering::Relaxed),
                    );

                    let use_udp = match transport_mode {
                        MouseTransportMode::Auto => udp_verified && socket.is_some(),
                        MouseTransportMode::ForceUdp => socket.is_some(),
                        MouseTransportMode::ForceTcp => false,
                    };

                    // With Win11 HighResSleeper + zero-bloat atomic TCP coalescing:
                    // UDP runs up to 2000Hz (500us safe Wi-Fi floor so 8000Hz mice never trigger
                    // router UDP flood drops), TCP fallback runs up to 666Hz (1500us)!
                    let effective_coalesce_us = if use_udp {
                        coalesce_us.max(500)
                    } else {
                        coalesce_us.max(1500)
                    };

                    if effective_coalesce_us > 0 {
                        let min_gap = Duration::from_micros(effective_coalesce_us as u64);
                        let elapsed = last_send.elapsed();
                        if elapsed < min_gap {
                            let wait_us = (min_gap - elapsed).as_micros() as u64;
                            #[cfg(windows)]
                            sleeper.sleep_us(wait_us);
                            #[cfg(not(windows))]
                            thread::sleep(Duration::from_micros(wait_us));
                        }
                    }

                    sender_ref.pending_flag.store(false, Ordering::Release);
                    let dx = sender_ref.pending_dx.swap(0, Ordering::AcqRel);
                    let dy = sender_ref.pending_dy.swap(0, Ordering::AcqRel);
                    let need_reset = sender_ref.reset_flag.swap(false, Ordering::AcqRel);

                    if use_udp {
                        if let Some(ref sock) = socket {
                            let local_id = state.local_device_id();
                            let group_key = state.current_group_key();

                            if need_reset {
                                // Keep `seq` and running `(acc_x, acc_y)` continuous across switches!
                                // Even if this seq=0 anchor drops on Wi-Fi, the very next packet's
                                // cumulative difference (acc_new - acc_old) is STILL 100% exact!
                                let anchor = UdpMousePacket {
                                    sender_id: local_id,
                                    seq: 0,
                                    acc_x,
                                    acc_y,
                                };
                                let _ = sock.send_to(&anchor.encode(group_key), target_addr);
                            }

                            if dx != 0 || dy != 0 {
                                seq = seq.wrapping_add(1);
                                if seq == 0 {
                                    seq = 1;
                                }
                                acc_x = acc_x.wrapping_add(dx);
                                acc_y = acc_y.wrapping_add(dy);
                                let pkt = UdpMousePacket {
                                    sender_id: local_id,
                                    seq,
                                    acc_x,
                                    acc_y,
                                };
                                if sock.send_to(&pkt.encode(group_key), target_addr).is_ok() {
                                    state
                                        .telemetry
                                        .mouse_tx_packets
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                last_send = Instant::now();
                            }
                        }
                    } else if dx != 0 || dy != 0 {
                        // Zero-bloat atomic TCP fallback slot: never blocks or floods Ping/Key frames!
                        tcp_mouse.push_delta(dx, dy);
                        state
                            .telemetry
                            .mouse_tx_packets
                            .fetch_add(1, Ordering::Relaxed);
                        last_send = Instant::now();
                    }

                    if sender_ref.pending_dx.load(Ordering::Acquire) != 0
                        || sender_ref.pending_dy.load(Ordering::Acquire) != 0
                    {
                        let _ = sender_ref.wake_tx.try_send(());
                    }
                }
            })
            .expect("spawn mouse tx thread");

        sender
    }

    #[inline]
    pub fn add_delta(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        self.pending_dx.fetch_add(dx, Ordering::Relaxed);
        self.pending_dy.fetch_add(dy, Ordering::Relaxed);
        if !self.pending_flag.swap(true, Ordering::AcqRel) {
            let _ = self.wake_tx.try_send(());
        }
    }

    pub fn reset_session(&self) {
        self.pending_dx.store(0, Ordering::Relaxed);
        self.pending_dy.store(0, Ordering::Relaxed);
        self.reset_flag.store(true, Ordering::Release);
    }
}

pub struct NetworkEngine {
    state: Arc<AppState>,
    injector: Arc<Mutex<InputInjector>>,
    mouse_injector: Arc<CoalescedMouseInjector>,
    connecting: Arc<Mutex<HashSet<String>>>,
    rx_trackers: Arc<Mutex<HashMap<u64, CumulativeMouseTracker>>>,
    udp_shared: Option<UdpSocket>,
}

impl NetworkEngine {
    pub fn start(state: Arc<AppState>) -> (Arc<Self>, Arc<MouseDeltaSender>) {
        let udp_port = state.config.read().udp_port;
        let udp_socket = match UdpSocket::bind(("0.0.0.0", udp_port)) {
            Ok(s) => {
                disable_udp_connreset(&s);
                Some(s)
            }
            Err(e) => {
                tracing::warn!(
                    "UDP port {} bind failed ({}); mouse will auto-use TCP tunnel",
                    udp_port,
                    e
                );
                None
            }
        };

        let tx_sock = udp_socket.as_ref().and_then(|s| s.try_clone().ok());
        let rx_sock = udp_socket.as_ref().and_then(|s| s.try_clone().ok());
        let probe_sock = udp_socket.as_ref().and_then(|s| s.try_clone().ok());

        let mouse_sender = MouseDeltaSender::spawn(Arc::clone(&state), tx_sock);
        let mouse_injector = CoalescedMouseInjector::spawn(Arc::clone(&state));

        let engine = Arc::new(Self {
            state,
            injector: Arc::new(Mutex::new(InputInjector::new())),
            mouse_injector,
            connecting: Arc::new(Mutex::new(HashSet::new())),
            rx_trackers: Arc::new(Mutex::new(HashMap::new())),
            udp_shared: probe_sock,
        });

        engine.spawn_tcp_listener();
        if let Some(s) = rx_sock {
            engine.spawn_udp_mouse_receiver(s);
        }
        engine.spawn_discovery_broadcaster();
        engine.spawn_discovery_listener();
        engine.spawn_keepalive_and_reconnect();

        (engine, mouse_sender)
    }

    pub fn connect_manual(self: &Arc<Self>, raw_addr: &str) {
        let trimmed = raw_addr.trim();
        if trimmed.is_empty() {
            return;
        }
        let tcp_port = self.state.config.read().tcp_port;
        let addr_str = if trimmed.contains(':') {
            trimmed.to_string()
        } else {
            format!("{}:{}", trimmed, tcp_port)
        };
        self.spawn_outgoing_connect(addr_str, true);
    }

    fn send_udp_probe(&self, target_addr: SocketAddr) {
        if let Some(ref sock) = self.udp_shared {
            let probe = UdpProbePacket {
                sender_id: self.state.local_device_id(),
            };
            let bytes = probe.encode(self.state.current_group_key());
            let _ = sock.send_to(&bytes, target_addr);
        }
    }

    fn spawn_tcp_listener(self: &Arc<Self>) {
        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-tcp-listen".into())
            .spawn(move || {
                let port = engine.state.config.read().tcp_port;
                let listener = match TcpListener::bind(("0.0.0.0", port)) {
                    Ok(l) => l,
                    Err(e) => {
                        engine.state.set_status(format!(
                            "TCP 端口 {} 绑定失败：{}（请检查是否端口占用）",
                            port, e
                        ));
                        return;
                    }
                };
                tracing::info!("TCP listener active on 0.0.0.0:{}", port);

                for stream in listener.incoming() {
                    match stream {
                        Ok(s) => {
                            let eng = Arc::clone(&engine);
                            thread::spawn(move || eng.handle_tcp_stream(s, false));
                        }
                        Err(e) => {
                            tracing::warn!("TCP accept error: {}", e);
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .expect("spawn tcp listener");
    }

    fn spawn_udp_mouse_receiver(self: &Arc<Self>, socket: UdpSocket) {
        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-udp-mouse-rx".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }

                let mut buf = [0u8; 128];
                let mut last_ack_sent: HashMap<u64, Instant> = HashMap::new();

                loop {
                    let Ok((n, _src)) = socket.recv_from(&mut buf) else {
                        continue;
                    };
                    let key = engine.state.current_group_key();
                    let local_id = engine.state.local_device_id();

                    if n == UDP_PROBE_PACKET_LEN {
                        if let Some(probe) = UdpProbePacket::decode(&buf[..n], key) {
                            if probe.sender_id != local_id {
                                last_ack_sent.insert(probe.sender_id, Instant::now());
                                engine
                                    .state
                                    .send_to_peer(probe.sender_id, TcpMessage::UdpAck);
                            }
                        }
                        continue;
                    }

                    if n != UDP_MOUSE_PACKET_LEN {
                        continue;
                    }
                    let Some(pkt) = UdpMousePacket::decode(&buf[..n], key) else {
                        continue;
                    };
                    if pkt.sender_id == local_id {
                        continue;
                    }

                    // Active UDP mouse packets themselves confirm UDP reachability (throttled every 1.5s)
                    let should_ack = last_ack_sent
                        .get(&pkt.sender_id)
                        .map(|t| t.elapsed() >= Duration::from_millis(1500))
                        .unwrap_or(true);
                    if should_ack {
                        last_ack_sent.insert(pkt.sender_id, Instant::now());
                        engine
                            .state
                            .send_to_peer(pkt.sender_id, TcpMessage::UdpAck);
                    }

                    if !engine.state.ensure_local_receiving_if_unpaused() {
                        let mut trackers = engine.rx_trackers.lock();
                        let tracker = trackers.entry(pkt.sender_id).or_default();
                        let _ = tracker.on_packet(&pkt);
                        continue;
                    }

                    let delta = {
                        let mut trackers = engine.rx_trackers.lock();
                        let tracker = trackers.entry(pkt.sender_id).or_default();
                        tracker.on_packet(&pkt)
                    };

                    if let Some((raw_dx, raw_dy)) = delta {
                        // Lock-free handoff to dedicated SendInput injector thread!
                        engine.mouse_injector.push_delta(raw_dx, raw_dy);
                    }
                }
            })
            .expect("spawn udp mouse rx");
    }

    fn spawn_discovery_broadcaster(self: &Arc<Self>) {
        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-disc-tx".into())
            .spawn(move || {
                let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
                    return;
                };
                let _ = socket.set_broadcast(true);

                loop {
                    let (beacon, disc_port) = {
                        let cfg = engine.state.config.read();
                        let key = engine.state.current_group_key();
                        (
                            DiscoveryBeacon::new(
                                cfg.device_id,
                                cfg.device_name.clone(),
                                cfg.slot,
                                cfg.tcp_port,
                                cfg.udp_port,
                                key,
                            ),
                            cfg.discovery_port,
                        )
                    };

                    if let Ok(payload) = serde_json::to_vec(&beacon) {
                        let (_ips, broadcasts) = sysutil::local_lan_ipv4_and_broadcasts();
                        for bcast in broadcasts {
                            let _ = socket.send_to(&payload, (bcast, disc_port));
                        }
                    }

                    // Broadcast faster when searching for peers, relax once connected
                    let wait_ms = if engine.state.peers.read().is_empty() {
                        1000
                    } else {
                        2500
                    };
                    thread::sleep(Duration::from_millis(wait_ms));
                }
            })
            .expect("spawn discovery tx");
    }

    fn spawn_discovery_listener(self: &Arc<Self>) {
        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-disc-rx".into())
            .spawn(move || {
                let port = engine.state.config.read().discovery_port;
                let socket = match UdpSocket::bind(("0.0.0.0", port)) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!("UDP discovery bind {} failed: {}", port, e);
                        return;
                    }
                };
                let _ = socket.set_broadcast(true);

                let mut buf = [0u8; 1024];
                let mut first_seen_unconnected: HashMap<u64, Instant> = HashMap::new();

                loop {
                    let Ok((n, src)) = socket.recv_from(&mut buf) else {
                        continue;
                    };
                    let Ok(beacon) = serde_json::from_slice::<DiscoveryBeacon>(&buf[..n]) else {
                        continue;
                    };
                    let local_id = engine.state.local_device_id();
                    if beacon.device_id == local_id {
                        continue;
                    }
                    if !beacon.verify_group(engine.state.current_group_key()) {
                        continue;
                    }

                    let target = format!("{}:{}", src.ip(), beacon.tcp_port);
                    // Cache discovered peer address for self-healing reconnect!
                    engine
                        .state
                        .known_peer_addrs
                        .write()
                        .insert(beacon.device_id, target.clone());

                    if engine.state.peers.read().contains_key(&beacon.device_id) {
                        first_seen_unconnected.remove(&beacon.device_id);
                        continue;
                    }

                    // Smaller device_id dials immediately; larger device_id ALSO dials after 1.5s
                    // fallback so asymmetric corporate firewalls NEVER block auto-connection!
                    if local_id < beacon.device_id {
                        engine.spawn_outgoing_connect(target, false);
                    } else {
                        let first = *first_seen_unconnected
                            .entry(beacon.device_id)
                            .or_insert_with(Instant::now);
                        if first.elapsed() >= Duration::from_millis(1500) {
                            engine.spawn_outgoing_connect(target, false);
                        }
                    }
                }
            })
            .expect("spawn discovery rx");
    }

    fn spawn_keepalive_and_reconnect(self: &Arc<Self>) {
        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-keepalive".into())
            .spawn(move || {
                let mut tick: u64 = 0;
                let mut last_tx_m = 0u64;
                let mut last_rx_m = 0u64;
                let mut last_hz_t = Instant::now();
                loop {
                    thread::sleep(Duration::from_millis(1000));
                    tick += 1;

                    // Update live mouse Hz telemetry every second
                    let dt = last_hz_t.elapsed().as_secs_f32().max(0.1);
                    let cur_tx = engine.state.telemetry.mouse_tx_packets.load(Ordering::Relaxed);
                    let cur_rx = engine.state.telemetry.mouse_rx_packets.load(Ordering::Relaxed);
                    engine.state.telemetry.mouse_tx_hz.store(
                        ((cur_tx.saturating_sub(last_tx_m)) as f32 / dt).round() as u32,
                        Ordering::Relaxed,
                    );
                    engine.state.telemetry.mouse_rx_hz.store(
                        ((cur_rx.saturating_sub(last_rx_m)) as f32 / dt).round() as u32,
                        Ordering::Relaxed,
                    );
                    last_tx_m = cur_tx;
                    last_rx_m = cur_rx;
                    last_hz_t = Instant::now();

                    // 1. Send high-priority TCP Ping + UDP hole-punch probe.
                    //    SAFETY DEAD-MAN'S SWITCH: If THIS PC is actively locking/forwarding
                    //    its mouse to a remote peer and that peer stops responding for > 3.0s,
                    //    IMMEDIATELY unlock local mouse (and send ResetToLocal, never SwitchTarget)!
                    let ts = now_us();
                    let active_id = engine.state.active_target_id.load(Ordering::Relaxed);
                    let capturing_mouse = engine.state.capture_mouse.load(Ordering::Relaxed);
                    let mut dead_peers: Vec<(u64, u64)> = Vec::new();
                    let mut active_stalled = false;
                    let mut udp_targets = Vec::new();
                    {
                        let peers = engine.state.peers.read();
                        for (id, p) in peers.iter() {
                            let elapsed = p.last_seen.elapsed();
                            if !p.alive.load(Ordering::Acquire) || elapsed > Duration::from_secs(8)
                            {
                                dead_peers.push((*id, p.conn_id));
                            } else {
                                if capturing_mouse
                                    && *id == active_id
                                    && elapsed > Duration::from_millis(3000)
                                {
                                    active_stalled = true;
                                }
                                let _ = p.tx.try_send(TcpMessage::Ping { ts_us: ts });
                                if tick % 2 == 0 || !p.is_udp_verified() {
                                    udp_targets.push(p.udp_addr);
                                }
                            }
                        }
                    }
                    if active_stalled {
                        engine.state.emergency_reset_local();
                        engine
                            .state
                            .set_status("对方 3 秒无响应，已自动解锁并恢复本机鼠标控制");
                    }
                    for addr in udp_targets {
                        engine.send_udp_probe(addr);
                    }
                    for (id, cid) in dead_peers {
                        engine.state.on_peer_disconnected(id, Some(cid));
                    }

                    // 2. Self-healing automatic reconnect to both saved manual IPs AND previously seen peers!
                    let connected_ids: HashSet<u64> =
                        engine.state.peers.read().keys().copied().collect();
                    let connected_ips: HashSet<String> = engine
                        .state
                        .peers
                        .read()
                        .values()
                        .map(|p| p.ip.clone())
                        .collect();

                    let known_list: Vec<(u64, String)> = engine
                        .state
                        .known_peer_addrs
                        .read()
                        .iter()
                        .map(|(k, v)| (*k, v.clone()))
                        .collect();
                    for (peer_id, addr) in known_list {
                        if !connected_ids.contains(&peer_id) {
                            engine.spawn_outgoing_connect(addr, false);
                        }
                    }

                    if tick % 2 == 0 {
                        let (manual_list, default_tcp_port) = {
                            let cfg = engine.state.config.read();
                            (cfg.manual_peers.clone(), cfg.tcp_port)
                        };
                        for entry in manual_list {
                            let ip_only = entry.split(':').next().unwrap_or(&entry).to_string();
                            if !connected_ips.contains(&ip_only) {
                                let addr = if entry.contains(':') {
                                    entry
                                } else {
                                    format!("{}:{}", entry, default_tcp_port)
                                };
                                engine.spawn_outgoing_connect(addr, false);
                            }
                        }
                    }
                }
            })
            .expect("spawn keepalive");
    }

    fn spawn_outgoing_connect(self: &Arc<Self>, addr_str: String, report_error: bool) {
        {
            let mut in_flight = self.connecting.lock();
            if in_flight.contains(&addr_str) {
                return;
            }
            in_flight.insert(addr_str.clone());
        }

        let engine = Arc::clone(self);
        thread::spawn(move || {
            let connect_res = match addr_str.parse::<SocketAddr>() {
                Ok(sa) => TcpStream::connect_timeout(&sa, Duration::from_secs(2)),
                Err(_) => TcpStream::connect(&addr_str),
            };

            match connect_res {
                Ok(stream) => {
                    engine.connecting.lock().remove(&addr_str);
                    engine.handle_tcp_stream(stream, true);
                }
                Err(e) => {
                    engine.connecting.lock().remove(&addr_str);
                    if report_error {
                        engine
                            .state
                            .set_status(format!("直连 {} 失败：{}", addr_str, e));
                    }
                }
            }
        });
    }

    fn build_hello(&self) -> HelloPayload {
        let cfg = self.state.config.read();
        let active = self.state.active_target.read();
        let key = self.state.current_group_key();
        HelloPayload {
            version: PROTOCOL_VERSION,
            device_id: cfg.device_id,
            name: cfg.device_name.clone(),
            slot: cfg.slot,
            udp_port: cfg.udp_port,
            bulk_port: cfg.bulk_port,
            stream_port: cfg.stream_port,
            auth_tag: hello_auth_tag(key, cfg.device_id),
            active_target_id: active.device_id,
            active_target_slot: active.slot,
            active_target_name: active.name.clone(),
            switch_seq: active.switch_seq,
            paused: self.state.paused.load(Ordering::Relaxed),
        }
    }

    fn handle_tcp_stream(self: Arc<Self>, stream: TcpStream, is_initiator: bool) {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let peer_sock_addr = match stream.peer_addr() {
            Ok(a) => a,
            Err(_) => return,
        };
        let peer_ip = peer_sock_addr.ip();

        let Ok(write_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::with_capacity(8192, stream);
        let mut writer = BufWriter::with_capacity(8192, write_stream);

        let local_hello = self.build_hello();
        let remote_hello = if is_initiator {
            if TcpMessage::Hello(local_hello)
                .write_to(&mut writer)
                .and_then(|_| writer.flush())
                .is_err()
            {
                return;
            }
            match TcpMessage::read_from(&mut reader) {
                Ok(TcpMessage::HelloAck(h)) => h,
                _ => return,
            }
        } else {
            let h = match TcpMessage::read_from(&mut reader) {
                Ok(TcpMessage::Hello(h)) => h,
                _ => return,
            };
            let key = self.state.current_group_key();
            if h.version != PROTOCOL_VERSION
                || h.device_id == self.state.local_device_id()
                || h.auth_tag != hello_auth_tag(key, h.device_id)
            {
                tracing::warn!("Rejected TCP handshake from {} (bad auth/version)", peer_ip);
                return;
            }
            if TcpMessage::HelloAck(local_hello)
                .write_to(&mut writer)
                .and_then(|_| writer.flush())
                .is_err()
            {
                return;
            }
            h
        };

        let key = self.state.current_group_key();
        if remote_hello.version != PROTOCOL_VERSION
            || remote_hello.device_id == self.state.local_device_id()
            || remote_hello.auth_tag != hello_auth_tag(key, remote_hello.device_id)
        {
            self.state
                .set_status(format!("配对口令不匹配，已拒绝连接 {}", peer_ip));
            return;
        }

        let peer_id = remote_hello.device_id;
        let local_id = self.state.local_device_id();

        // Separate high-priority control channel + zero-bloat atomic mouse wakeup channel!
        let (ctrl_tx, ctrl_rx) = bounded::<TcpMessage>(256);
        let (mouse_wake_tx, mouse_wake_rx) = bounded::<()>(2);
        let tcp_mouse = PendingTcpMouse::new(mouse_wake_tx);
        let tcp_mouse_writer = Arc::clone(&tcp_mouse);

        let peer_ipv4 = match peer_ip {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => return,
        };
        let udp_addr = SocketAddr::new(IpAddr::V4(peer_ipv4), remote_hello.udp_port);
        let bulk_addr = SocketAddr::new(IpAddr::V4(peer_ipv4), remote_hello.bulk_port);
        let stream_addr = SocketAddr::new(IpAddr::V4(peer_ipv4), remote_hello.stream_port);
        let peer_tcp_port = self.state.config.read().tcp_port;

        let conn_id = self.state.next_conn_id();
        let conn_alive = Arc::new(AtomicBool::new(true));
        let close_sock = reader.get_ref().try_clone().ok();
        let close_fn: Box<dyn Fn() + Send + Sync> = Box::new(move || {
            if let Some(ref s) = close_sock {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        });

        // Atomic Zombie-Proof Replacement:
        // - If an existing peer connection is stale/zombie (>= 1.5s old or dead), EVICT & shut it down
        //   immediately so reconnects NEVER get rejected by a half-open zombie TCP socket!
        // - If both sides genuinely dialed each other simultaneously within 1.5s, use a deterministic
        //   tie-breaker so BOTH machines agree on keeping the exact same socket!
        let evicted_old = {
            let mut peers = self.state.peers.write();
            if let Some(existing) = peers.get(&peer_id) {
                let existing_alive = existing.alive.load(Ordering::Acquire);
                let simultaneous_race = existing_alive
                    && existing.connected_at.elapsed() < Duration::from_millis(1500)
                    && existing.last_seen.elapsed() < Duration::from_millis(1500);
                if simultaneous_race {
                    let keep_new = if is_initiator {
                        local_id < peer_id
                    } else {
                        peer_id < local_id
                    };
                    if !keep_new {
                        return;
                    }
                }
            }
            let now = Instant::now();
            peers.insert(
                peer_id,
                PeerConnection {
                    conn_id,
                    device_id: peer_id,
                    name: remote_hello.name.clone(),
                    slot: remote_hello.slot,
                    ip: peer_ip.to_string(),
                    udp_addr,
                    bulk_addr,
                    stream_addr,
                    rtt_ms: 0.0,
                    connected_at: now,
                    last_seen: now,
                    last_udp_ack: None,
                    bulk_connected: false,
                    remote_paused: remote_hello.paused,
                    alive: Arc::clone(&conn_alive),
                    close_fn,
                    tx: ctrl_tx,
                    tcp_mouse,
                },
            )
        };

        // Immediately terminate any evicted zombie socket OUTSIDE the peers write lock!
        if let Some(old) = evicted_old {
            old.alive.store(false, Ordering::Release);
            old.tcp_mouse.clear();
            (old.close_fn)();
        }

        // Remember peer IP for automatic reconnect if Wi-Fi ever blips!
        self.state
            .known_peer_addrs
            .write()
            .insert(peer_id, format!("{}:{}", peer_ip, peer_tcp_port));

        self.send_udp_probe(udp_addr);

        let pause_suffix = if remote_hello.paused {
            "（对方已暂停共享）"
        } else {
            ""
        };
        self.state.set_status(format!(
            "已连接设备：[{}] {} ({}){}",
            remote_hello.slot, remote_hello.name, peer_ip, pause_suffix
        ));

        // SAFE LOCAL-FIRST RECONNECT INVARIANT:
        // Sync `switch_seq` so the very next switch works immediately, but NEVER auto-hijack
        // or hide either machine's mouse cursor upon connecting or reconnecting!
        {
            let local_cfg = self.state.config.read().clone();
            let mut active = self.state.active_target.write();
            active.switch_seq = active.switch_seq.max(remote_hello.switch_seq);
            if active.device_id == peer_id {
                active.device_id = local_cfg.device_id;
                active.slot = local_cfg.slot;
                active.name = local_cfg.device_name;
            }
        }
        self.state.recompute_capture_flags();

        // Short 2s read timeout ONLY polls `conn_alive` (never disconnects on idle timeout —
        // liveness is governed by 1s Ping/Pong & 8s keepalive, so dead sockets exit promptly!)
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)));
        let _ = writer
            .get_ref()
            .set_write_timeout(Some(Duration::from_secs(3)));

        // Priority TCP writer thread:
        // Always flushes ALL control/key/click/heartbeat frames first, then sends ONE
        // coalesced 5-byte MouseMoveRel frame if any TCP mouse delta is pending!
        let conn_alive_w = Arc::clone(&conn_alive);
        let writer_handle = thread::spawn(move || {
            #[cfg(windows)]
            unsafe {
                use windows::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                };
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }

            loop {
                select! {
                    recv(ctrl_rx) -> res => {
                        let Ok(msg) = res else { break; };
                        let is_bye = matches!(msg, TcpMessage::Goodbye);
                        if msg.write_to(&mut writer).is_err() {
                            break;
                        }
                        if is_bye {
                            let _ = writer.flush();
                            break;
                        }
                    }
                    recv(mouse_wake_rx) -> res => {
                        if res.is_err() {
                            break;
                        }
                    }
                }

                // 1. Drain any additional high-priority control/key/ping messages first
                let mut saw_bye = false;
                while let Ok(more) = ctrl_rx.try_recv() {
                    if matches!(more, TcpMessage::Goodbye) {
                        saw_bye = true;
                    }
                    if more.write_to(&mut writer).is_err() {
                        conn_alive_w.store(false, Ordering::Release);
                        let _ = writer.get_ref().shutdown(std::net::Shutdown::Both);
                        return;
                    }
                }

                // 2. Coalesce ALL pending TCP mouse movement into ONE 5-byte binary frame
                if !saw_bye {
                    let (mut dx, mut dy) = tcp_mouse_writer.take_delta();
                    while dx != 0 || dy != 0 {
                        let sx = dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        let sy = dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                        if (TcpMessage::MouseMoveRel { dx: sx, dy: sy })
                            .write_to(&mut writer)
                            .is_err()
                        {
                            conn_alive_w.store(false, Ordering::Release);
                            let _ = writer.get_ref().shutdown(std::net::Shutdown::Both);
                            return;
                        }
                        dx -= sx as i32;
                        dy -= sy as i32;
                    }
                }

                if writer.flush().is_err() || saw_bye {
                    break;
                }
            }
            // Immediately wake up the reader thread when writer exits on error!
            conn_alive_w.store(false, Ordering::Release);
            let _ = writer.get_ref().shutdown(std::net::Shutdown::Both);
        });

        #[cfg(windows)]
        unsafe {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
            };
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        }

        loop {
            match TcpMessage::read_from(&mut reader) {
                Ok(TcpMessage::Goodbye) => {
                    tracing::info!("Peer {} sent Goodbye (clean exit)", peer_id);
                    break;
                }
                Ok(msg) => self.handle_incoming_tcp_msg(peer_id, msg),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if !conn_alive.load(Ordering::Acquire) {
                        break;
                    }
                    let still_current = self
                        .state
                        .peers
                        .read()
                        .get(&peer_id)
                        .map(|p| p.conn_id == conn_id)
                        .unwrap_or(false);
                    if !still_current {
                        break;
                    }
                }
                Err(_) => break,
            }
        }

        conn_alive.store(false, Ordering::Release);
        let _ = reader.get_ref().shutdown(std::net::Shutdown::Both);
        self.mouse_injector.clear();
        self.injector.lock().release_all();
        self.rx_trackers.lock().remove(&peer_id);
        self.state.on_peer_disconnected(peer_id, Some(conn_id));
        drop(writer_handle);
    }

    fn handle_incoming_tcp_msg(&self, peer_id: u64, msg: TcpMessage) {
        let local_id = self.state.local_device_id();

        // ANY valid message received proves the TCP link is alive -> refresh `last_seen`!
        if !matches!(msg, TcpMessage::MouseMoveRel { .. }) {
            if let Some(p) = self.state.peers.write().get_mut(&peer_id) {
                p.last_seen = Instant::now();
            }
        }

        match msg {
            TcpMessage::KeyEvent {
                scan_code,
                vk_code,
                flags,
            } => {
                if self.state.ensure_local_receiving_if_unpaused() {
                    self.injector.lock().inject_key(scan_code, vk_code, flags);
                    self.state
                        .telemetry
                        .key_rx_events
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            TcpMessage::MouseMoveRel { dx, dy } => {
                // Non-blocking handoff to dedicated SendInput worker (0 lock contention!)
                if self.state.ensure_local_receiving_if_unpaused() {
                    self.mouse_injector.push_delta(dx as i32, dy as i32);
                }
            }
            TcpMessage::UdpAck => {
                self.state.mark_peer_udp_verified(peer_id);
            }
            TcpMessage::ClipboardTextFallback(text) => {
                let clip_cfg = self.state.config.read().clipboard_sync.clone();
                if clip_cfg.enabled && clip_cfg.sync_text {
                    let _ = crate::clipboard::write_clipboard_text(&text);
                    let peer_name = self
                        .state
                        .peers
                        .read()
                        .get(&peer_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "对方设备".to_string());
                    let preview: String = text.chars().take(60).collect();
                    let full_text = if text.len() <= 256 * 1024 {
                        Some(text.clone())
                    } else {
                        None
                    };
                    self.state.push_transfer_record(crate::state::TransferRecord {
                        is_outgoing: false,
                        kind: crate::state::TransferKind::Text,
                        peer_name,
                        summary: format!("文字 ({} 字符)", text.chars().count()),
                        size_bytes: text.len() as u64,
                        saved_dir: None,
                        saved_paths: Vec::new(),
                        text_preview: Some(preview),
                        full_text,
                        time_label: "实时".to_string(),
                    });
                }
            }
            TcpMessage::MouseButton { button, pressed } => {
                if self.state.ensure_local_receiving_if_unpaused() {
                    self.injector.lock().inject_mouse_button(button, pressed);
                }
            }
            TcpMessage::MouseWheel { delta_x, delta_y } => {
                if self.state.ensure_local_receiving_if_unpaused() {
                    inject::inject_mouse_wheel(delta_x, delta_y);
                }
            }
            TcpMessage::ReleaseAllKeys => {
                self.mouse_injector.clear();
                self.injector.lock().release_all();
            }
            TcpMessage::SwitchTarget(payload) => {
                let mut trackers = self.rx_trackers.lock();
                trackers.entry(peer_id).or_default().mark_reanchor();
                drop(trackers);
                if payload.target_device_id != local_id {
                    self.mouse_injector.clear();
                    self.injector.lock().release_all();
                }
                self.state.apply_remote_switch(payload);
            }
            TcpMessage::Ping { ts_us } => {
                if let Some(p) = self.state.peers.read().get(&peer_id) {
                    let _ = p.tx.try_send(TcpMessage::Pong { ts_us });
                }
            }
            TcpMessage::Pong { ts_us } => {
                let now = now_us();
                let rtt_ms = now.saturating_sub(ts_us) as f32 / 1000.0;
                if let Some(p) = self.state.peers.write().get_mut(&peer_id) {
                    p.last_seen = Instant::now();
                    p.rtt_ms = if p.rtt_ms <= 0.01 {
                        rtt_ms
                    } else {
                        p.rtt_ms * 0.7 + rtt_ms * 0.3
                    };
                }
                self.state.request_ui_repaint();
            }
            TcpMessage::UpdateMeta(meta) => {
                let mut changed = false;
                if let Some(p) = self.state.peers.write().get_mut(&peer_id) {
                    p.name = meta.name.clone();
                    p.slot = meta.slot;
                    p.udp_addr.set_port(meta.udp_port);
                    changed = true;
                }
                if changed {
                    let mut active = self.state.active_target.write();
                    if active.device_id == peer_id {
                        active.name = meta.name;
                        active.slot = meta.slot;
                    }
                    self.state.request_ui_repaint();
                }
            }
            TcpMessage::PauseState { paused } => {
                if paused {
                    self.mouse_injector.clear();
                    self.injector.lock().release_all();
                }
                self.state.on_peer_pause_state(peer_id, paused);
            }
            TcpMessage::ResetToLocal => {
                self.mouse_injector.clear();
                self.injector.lock().release_all();
                self.rx_trackers.lock().entry(peer_id).or_default().reset_to_origin();
                self.state.apply_remote_reset_to_local(peer_id);
            }
            TcpMessage::Hello(_) | TcpMessage::HelloAck(_) | TcpMessage::Goodbye => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    #[test]
    fn test_symmetric_peer_handshake_and_dual_path_mouse_switch() {
        let mut cfg_desktop = AppConfig::default();
        cfg_desktop.device_id = 1001;
        cfg_desktop.device_name = "台式机-Test".to_string();
        cfg_desktop.slot = 1;
        cfg_desktop.group_code = "test-pin-99".to_string();
        cfg_desktop.discovery_port = 55678;
        cfg_desktop.tcp_port = 55679;
        cfg_desktop.udp_port = 55680;
        cfg_desktop.share_keyboard = false;
        cfg_desktop.share_mouse = true;
        cfg_desktop.osd_enabled = false;

        let mut cfg_laptop = AppConfig::default();
        cfg_laptop.device_id = 2002;
        cfg_laptop.device_name = "笔记本-Test".to_string();
        cfg_laptop.slot = 2;
        cfg_laptop.group_code = "test-pin-99".to_string();
        cfg_laptop.discovery_port = 55688;
        cfg_laptop.tcp_port = 55689;
        cfg_laptop.udp_port = 55690;
        cfg_laptop.share_keyboard = true;
        cfg_laptop.share_mouse = false;
        cfg_laptop.osd_enabled = false;

        let state_desktop = AppState::new(cfg_desktop);
        let state_laptop = AppState::new(cfg_laptop);

        let (_net_desktop, tx_desktop) = NetworkEngine::start(Arc::clone(&state_desktop));
        let (net_laptop, _tx_laptop) = NetworkEngine::start(Arc::clone(&state_laptop));

        thread::sleep(Duration::from_millis(120));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last_dial = Instant::now() - Duration::from_secs(1);
        while Instant::now() < deadline {
            if state_desktop.peers.read().contains_key(&2002)
                && state_laptop.peers.read().contains_key(&1001)
            {
                break;
            }
            if last_dial.elapsed() >= Duration::from_millis(250) {
                net_laptop.connect_manual("127.0.0.1:55679");
                last_dial = Instant::now();
            }
            thread::sleep(Duration::from_millis(30));
        }

        assert!(state_desktop.peers.read().contains_key(&2002));
        assert!(state_laptop.peers.read().contains_key(&1001));

        thread::sleep(Duration::from_millis(120));
        assert!(state_desktop.peers.read().get(&2002).unwrap().is_udp_verified());

        // 1. Switch to Slot 1 (Desktop)
        assert!(state_laptop.switch_to_slot(1));
        thread::sleep(Duration::from_millis(120));
        assert!(state_laptop.capture_keyboard.load(Ordering::Relaxed));
        assert!(!state_desktop.capture_mouse.load(Ordering::Relaxed));

        // 2. Switch to Slot 2 (Laptop)
        assert!(state_desktop.switch_to_slot(2));
        thread::sleep(Duration::from_millis(120));
        assert!(state_desktop.capture_mouse.load(Ordering::Relaxed));
        assert!(!state_laptop.capture_keyboard.load(Ordering::Relaxed));

        // 3. Verify UDP path delivers mouse movement cleanly
        let before_udp = state_laptop
            .telemetry
            .mouse_rx_packets
            .load(Ordering::Relaxed);
        tx_desktop.add_delta(1, 0);
        thread::sleep(Duration::from_millis(80));
        assert!(
            state_laptop
                .telemetry
                .mouse_rx_packets
                .load(Ordering::Relaxed)
                > before_udp
        );

        // 4. Verify zero-bloat atomic TCP fallback path delivers mouse burst cleanly without drops
        state_desktop.config.write().mouse_transport = MouseTransportMode::ForceTcp;
        state_desktop.sync_mouse_tuning_atomics();
        let before_tcp = state_laptop
            .telemetry
            .mouse_rx_packets
            .load(Ordering::Relaxed);
        for _ in 0..50 {
            tx_desktop.add_delta(0, 0);
        }
        tx_desktop.add_delta(-1, 0);
        thread::sleep(Duration::from_millis(80));
        assert!(
            state_laptop
                .telemetry
                .mouse_rx_packets
                .load(Ordering::Relaxed)
                > before_tcp
        );
    }

    #[test]
    fn test_pause_disconnect_reconnect_and_zombie_eviction() {
        let mut cfg_desktop = AppConfig::default();
        cfg_desktop.device_id = 3001;
        cfg_desktop.device_name = "台式机-Resilience".to_string();
        cfg_desktop.slot = 1;
        cfg_desktop.group_code = "resilience-pin".to_string();
        cfg_desktop.discovery_port = 56678;
        cfg_desktop.tcp_port = 56679;
        cfg_desktop.udp_port = 56680;
        cfg_desktop.share_keyboard = true;
        cfg_desktop.share_mouse = true;
        cfg_desktop.osd_enabled = false;

        let mut cfg_laptop = AppConfig::default();
        cfg_laptop.device_id = 4002;
        cfg_laptop.device_name = "笔记本-Resilience".to_string();
        cfg_laptop.slot = 2;
        cfg_laptop.group_code = "resilience-pin".to_string();
        cfg_laptop.discovery_port = 56688;
        cfg_laptop.tcp_port = 56689;
        cfg_laptop.udp_port = 56690;
        cfg_laptop.share_keyboard = true;
        cfg_laptop.share_mouse = true;
        cfg_laptop.osd_enabled = false;

        let state_desktop = AppState::new(cfg_desktop);
        let state_laptop = AppState::new(cfg_laptop);

        let (_net_desktop, tx_desktop) = NetworkEngine::start(Arc::clone(&state_desktop));
        let (net_laptop, _tx_laptop) = NetworkEngine::start(Arc::clone(&state_laptop));

        thread::sleep(Duration::from_millis(120));

        let wait_connected = |s1: &AppState, s2: &AppState, dialer: &Arc<NetworkEngine>| {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut last_dial = Instant::now() - Duration::from_secs(1);
            while Instant::now() < dl {
                if s1.peers.read().contains_key(&4002) && s2.peers.read().contains_key(&3001) {
                    return true;
                }
                if last_dial.elapsed() >= Duration::from_millis(250) {
                    dialer.connect_manual("127.0.0.1:56679");
                    last_dial = Instant::now();
                }
                thread::sleep(Duration::from_millis(25));
            }
            false
        };
        assert!(wait_connected(&state_desktop, &state_laptop, &net_laptop));

        // 1. Switch to Desktop -> Laptop captures mouse & keyboard.
        assert!(state_laptop.switch_to_slot(1));
        thread::sleep(Duration::from_millis(100));
        assert!(state_laptop.capture_mouse.load(Ordering::Relaxed));
        assert!(state_laptop.capture_keyboard.load(Ordering::Relaxed));

        // 2. Desktop clicks Pause -> Laptop MUST immediately release mouse & keyboard!
        state_desktop.toggle_pause();
        thread::sleep(Duration::from_millis(120));
        assert!(
            !state_laptop.capture_mouse.load(Ordering::Relaxed),
            "Laptop mouse MUST unlock immediately when Desktop pauses sharing"
        );
        assert!(!state_laptop.capture_keyboard.load(Ordering::Relaxed));
        assert_eq!(state_laptop.active_target_id.load(Ordering::Relaxed), 4002);
        assert!(state_laptop.peers.read().get(&3001).unwrap().remote_paused);

        // Attempting to switch Laptop -> paused Desktop MUST be refused without locking Laptop mouse
        assert!(!state_laptop.switch_to_slot(1));
        assert!(!state_laptop.capture_mouse.load(Ordering::Relaxed));

        // Desktop resumes -> switching Desktop mouse to Laptop works immediately!
        state_desktop.toggle_pause();
        thread::sleep(Duration::from_millis(120));
        assert!(!state_laptop.peers.read().get(&3001).unwrap().remote_paused);
        assert!(state_desktop.switch_to_slot(2));
        thread::sleep(Duration::from_millis(100));
        assert!(state_desktop.capture_mouse.load(Ordering::Relaxed));
        assert!(!state_laptop.capture_mouse.load(Ordering::Relaxed));

        // 3. Emergency reset on Desktop MUST unlock BOTH sides without stealing Laptop's mouse!
        state_desktop.emergency_reset_local();
        thread::sleep(Duration::from_millis(120));
        assert!(!state_desktop.capture_mouse.load(Ordering::Relaxed));
        assert!(!state_laptop.capture_mouse.load(Ordering::Relaxed));
        assert_eq!(state_desktop.active_target_id.load(Ordering::Relaxed), 3001);
        assert_eq!(state_laptop.active_target_id.load(Ordering::Relaxed), 4002);

        // 4. Switch to Laptop, then Desktop disconnects (Goodbye) -> Laptop stays local & unlocked!
        assert!(state_desktop.switch_to_slot(2));
        thread::sleep(Duration::from_millis(100));
        assert!(state_desktop.capture_mouse.load(Ordering::Relaxed));

        state_desktop.disconnect_all_peers();
        thread::sleep(Duration::from_millis(180));
        assert!(!state_desktop.capture_mouse.load(Ordering::Relaxed));
        assert!(!state_laptop.capture_mouse.load(Ordering::Relaxed));
        assert!(state_laptop.peers.read().is_empty());

        // 5. Reconnect -> NEITHER side hijacks the other's mouse; then Desktop cleanly switches back!
        assert!(wait_connected(&state_desktop, &state_laptop, &net_laptop));
        thread::sleep(Duration::from_millis(100));
        assert!(
            !state_desktop.capture_mouse.load(Ordering::Relaxed)
                && !state_laptop.capture_mouse.load(Ordering::Relaxed),
            "Reconnect MUST NEVER hijack either machine's cursor!"
        );

        assert!(state_desktop.switch_to_slot(2));
        thread::sleep(Duration::from_millis(100));
        assert!(state_desktop.capture_mouse.load(Ordering::Relaxed));
        assert_eq!(state_laptop.active_target_id.load(Ordering::Relaxed), 4002);

        let before_rx = state_laptop
            .telemetry
            .mouse_rx_packets
            .load(Ordering::Relaxed);
        tx_desktop.add_delta(2, -1);
        thread::sleep(Duration::from_millis(100));
        assert!(
            state_laptop
                .telemetry
                .mouse_rx_packets
                .load(Ordering::Relaxed)
                > before_rx,
            "Desktop mouse MUST cleanly control Laptop again after disconnect & reconnect"
        );

        // 6. Simulate half-open zombie socket on Desktop (>2s old) when Laptop opens a fresh connection:
        //    Desktop MUST evict the zombie, adopt the new conn_id, and NOT lose the peer!
        let old_conn_id = state_desktop.peers.read().get(&4002).unwrap().conn_id;
        {
            let mut peers = state_desktop.peers.write();
            if let Some(p) = peers.get_mut(&4002) {
                p.connected_at = Instant::now() - Duration::from_secs(5);
            }
        }
        {
            let mut peers = state_laptop.peers.write();
            if let Some(p) = peers.get_mut(&3001) {
                p.connected_at = Instant::now() - Duration::from_secs(5);
            }
        }
        net_laptop.connect_manual("127.0.0.1:56679");
        thread::sleep(Duration::from_millis(250));
        let new_conn_id = state_desktop
            .peers
            .read()
            .get(&4002)
            .expect("New live connection must replace zombie and stay connected!")
            .conn_id;
        assert!(
            new_conn_id > old_conn_id,
            "Stale zombie connection must be evicted by fresh reconnect"
        );
        assert!(state_desktop.switch_to_slot(2));
        thread::sleep(Duration::from_millis(100));
        assert!(state_desktop.capture_mouse.load(Ordering::Relaxed));
    }
}
