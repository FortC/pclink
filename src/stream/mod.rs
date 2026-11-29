//! Low-Latency Game & Desktop Streaming Engine (TCP 45682)
//!
//! On-demand architecture:
//! - 0% GPU / 0% CPU when idle (host only starts DXGI + H.264 when a viewer connects!)
//! - Completely isolated from keyboard/mouse (`45679`/`45680`) and clipboard/file (`45681`) channels.

pub mod capture;
pub mod codec;
pub mod viewer;

use crate::protocol::{hello_auth_tag, PROTOCOL_VERSION};
use crate::state::AppState;
use crate::sysutil::HighResSleeper;
use crossbeam_channel::bounded;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STREAM_TAG_REQ: u8 = 1;
const STREAM_TAG_META: u8 = 2;
const STREAM_TAG_FRAME: u8 = 3;
const STREAM_TAG_ERROR: u8 = 4;

#[derive(Debug, Serialize, Deserialize)]
struct StreamRequest {
    version: u16,
    viewer_id: u64,
    viewer_name: String,
    auth_tag: u32,
    target_height: u16,
    fps: u8,
    bitrate_mbps: u8,
}

#[derive(Debug, Serialize, Deserialize)]
struct StreamMeta {
    width: u16,
    height: u16,
    fps: u8,
    encoder_name: String,
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

pub struct StreamEngine {
    state: Arc<AppState>,
    viewer_stop: Mutex<Option<Arc<AtomicBool>>>,
    host_stop: Mutex<Option<Arc<AtomicBool>>>,
    /// Serializes DXGI host sessions so an evicted session fully releases DuplicateOutput before the next starts
    host_session_lock: Mutex<()>,
}

impl StreamEngine {
    pub fn start(state: Arc<AppState>) -> Arc<Self> {
        let engine = Arc::new(Self {
            state,
            viewer_stop: Mutex::new(None),
            host_stop: Mutex::new(None),
            host_session_lock: Mutex::new(()),
        });
        engine.spawn_host_listener();
        engine
    }

    /// Stops any active viewer window gracefully.
    pub fn stop_viewing(&self) {
        if let Some(flag) = self.viewer_stop.lock().take() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Stops any active outgoing host stream gracefully.
    pub fn stop_hosting(&self) {
        if let Some(flag) = self.host_stop.lock().take() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Connects to a peer's streaming port (`TCP 45682`) and opens the native D3D11 GPU viewer window!
    pub fn start_viewing(self: &Arc<Self>, peer_id: u64, peer_name: String, stream_addr: SocketAddr) {
        self.stop_viewing();
        let stop_flag = Arc::new(AtomicBool::new(false));
        *self.viewer_stop.lock() = Some(Arc::clone(&stop_flag));

        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-stream-viewer-net".into())
            .spawn(move || {
                let res = engine.run_viewer_session(peer_id, &peer_name, stream_addr, Arc::clone(&stop_flag));
                {
                    let mut st = engine.state.stream_status.write();
                    st.viewing = false;
                    st.view_fps = 0.0;
                    st.view_mbps = 0.0;
                    if let Err(e) = res {
                        st.last_error = e.clone();
                        engine.state.set_status(format!("串流已停止：{}", e));
                    } else {
                        engine.state.set_status("已关闭串流画面");
                    }
                }
                engine.state.request_ui_repaint();
            })
            .expect("spawn stream viewer net");
    }

    fn spawn_host_listener(self: &Arc<Self>) {
        let engine = Arc::clone(self);
        thread::Builder::new()
            .name("pclink-stream-listen".into())
            .spawn(move || {
                let port = engine.state.config.read().stream_port;
                let listener = match TcpListener::bind(("0.0.0.0", port)) {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!("Stream port {} bind failed: {}", port, e);
                        return;
                    }
                };
                tracing::info!("Game Stream TCP listener active on 0.0.0.0:{}", port);

                for stream in listener.incoming() {
                    if let Ok(s) = stream {
                        let eng = Arc::clone(&engine);
                        thread::spawn(move || eng.handle_host_client(s));
                    }
                }
            })
            .expect("spawn stream listener");
    }

    fn handle_host_client(self: Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let Ok(mut reader) = stream.try_clone().map(|s| BufReader::new(s)) else {
            return;
        };
        let mut writer = BufWriter::with_capacity(256 * 1024, stream);

        let req: StreamRequest = match read_tag_json(&mut reader, STREAM_TAG_REQ) {
            Ok(r) => r,
            Err(_) => return,
        };

        let key = self.state.current_group_key();
        if req.version != PROTOCOL_VERSION
            || req.auth_tag != hello_auth_tag(key, req.viewer_id)
        {
            let _ = write_json(&mut writer, STREAM_TAG_ERROR, &"配对口令校验失败");
            let _ = writer.flush();
            return;
        }

        if !self.state.config.read().stream.allow_host {
            let _ = write_json(&mut writer, STREAM_TAG_ERROR, &"对方未开启「允许画面串流」");
            let _ = writer.flush();
            return;
        }

        // Signal any previous active host session to stop, then wait for its DXGI capture to drop cleanly!
        self.stop_hosting();
        let _host_guard = self.host_session_lock.lock();
        let stop_flag = Arc::new(AtomicBool::new(false));
        *self.host_stop.lock() = Some(Arc::clone(&stop_flag));

        let host_res = self.run_host_capture_encode_loop(&req, &mut writer, Arc::clone(&stop_flag));
        if let Err(err) = host_res {
            tracing::warn!("Host stream ended: {}", err);
            let _ = write_json(&mut writer, STREAM_TAG_ERROR, &err);
            let _ = writer.flush();
        }

        {
            let mut st = self.state.stream_status.write();
            st.hosting = false;
            st.host_fps = 0.0;
        }
        self.state.request_ui_repaint();
    }

    #[cfg(windows)]
    fn run_host_capture_encode_loop<W: Write>(
        &self,
        req: &StreamRequest,
        writer: &mut W,
        stop_flag: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let mut cap = capture::DxgiScreenCapturer::new(req.target_height)?;
        let w = cap.dst_width;
        let h = cap.dst_height;
        let fps = (req.fps as u32).clamp(15, 60);
        let bitrate = (req.bitrate_mbps as u32).clamp(4, 50);

        let mut enc = codec::H264Encoder::new(w, h, fps, bitrate)?;
        let enc_name = enc.encoder_name.clone();

        let meta = StreamMeta {
            width: w as u16,
            height: h as u16,
            fps: fps as u8,
            encoder_name: enc_name.clone(),
        };
        write_json(writer, STREAM_TAG_META, &meta).map_err(|e| format!("发送元数据失败: {}", e))?;
        writer.flush().map_err(|e| format!("Flush 失败: {}", e))?;

        {
            let mut st = self.state.stream_status.write();
            st.hosting = true;
            st.host_viewer_name = req.viewer_name.clone();
            st.host_encoder = enc_name;
            st.last_error.clear();
        }
        self.state.set_status(format!(
            "正在向 {} 串流画面 ({}x{} @ {}fps)",
            req.viewer_name, w, h, fps
        ));

        let sleeper = HighResSleeper::new();
        let frame_interval_us = 1_000_000u64 / fps as u64;
        let mut nv12_buf = Vec::new();
        let mut has_first_frame = false;
        let mut frames_in_sec = 0u32;
        let mut fps_timer = Instant::now();
        let mut last_sent_at = Instant::now();

        enc.force_keyframe();

        while !stop_flag.load(Ordering::Relaxed) {
            let loop_start = Instant::now();

            match cap.capture_nv12(16, &mut nv12_buf) {
                Ok(capture::CaptureFrame::Updated) => {
                    has_first_frame = true;
                }
                Ok(capture::CaptureFrame::NoChange) => {
                    // On static desktop, re-send gentle keepalive frame every 500ms so viewer stays crisp
                    if !has_first_frame || last_sent_at.elapsed() < Duration::from_millis(500) {
                        continue;
                    }
                }
                Ok(capture::CaptureFrame::AccessLost) => {
                    // Alt-Tab fullscreen game or UAC screen -> recreate DXGI duplication seamlessly!
                    thread::sleep(Duration::from_millis(120));
                    if let Ok(new_cap) = capture::DxgiScreenCapturer::new(req.target_height) {
                        if new_cap.dst_width == w && new_cap.dst_height == h {
                            cap = new_cap;
                            enc.force_keyframe();
                        }
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }

            if !has_first_frame {
                continue;
            }

            let ts = now_us();
            if let Some((nal, is_key)) = enc.encode(&nv12_buf)? {
                let mut hdr = [0u8; 14];
                hdr[0] = STREAM_TAG_FRAME;
                hdr[1..9].copy_from_slice(&ts.to_le_bytes());
                hdr[9] = if is_key { 1 } else { 0 };
                hdr[10..14].copy_from_slice(&(nal.len() as u32).to_le_bytes());

                writer
                    .write_all(&hdr)
                    .and_then(|_| writer.write_all(&nal))
                    .and_then(|_| writer.flush())
                    .map_err(|_| "观看端已断开连接".to_string())?;

                last_sent_at = Instant::now();
                frames_in_sec += 1;
            }

            if fps_timer.elapsed() >= Duration::from_secs(1) {
                let real_fps = frames_in_sec as f32 / fps_timer.elapsed().as_secs_f32();
                self.state.stream_status.write().host_fps = real_fps;
                self.state.request_ui_repaint();
                frames_in_sec = 0;
                fps_timer = Instant::now();
            }

            let elapsed_us = loop_start.elapsed().as_micros() as u64;
            if elapsed_us < frame_interval_us {
                sleeper.sleep_us(frame_interval_us - elapsed_us);
            }
        }

        Ok(())
    }

    #[cfg(windows)]
    fn run_viewer_session(
        &self,
        peer_id: u64,
        peer_name: &str,
        stream_addr: SocketAddr,
        stop_flag: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let cfg = self.state.config.read().clone();
        let stream = TcpStream::connect_timeout(&stream_addr, Duration::from_secs(3))
            .map_err(|e| format!("连接 {} 串流端口 {} 失败：{}", peer_name, stream_addr, e))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(6)));

        let mut writer = BufWriter::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut reader = BufReader::with_capacity(256 * 1024, stream);

        let req = StreamRequest {
            version: PROTOCOL_VERSION,
            viewer_id: cfg.device_id,
            viewer_name: cfg.device_name.clone(),
            auth_tag: hello_auth_tag(self.state.current_group_key(), cfg.device_id),
            target_height: cfg.stream.target_height,
            fps: cfg.stream.fps,
            bitrate_mbps: cfg.stream.bitrate_mbps,
        };
        write_json(&mut writer, STREAM_TAG_REQ, &req).map_err(|e| format!("发送串流请求失败: {}", e))?;
        writer.flush().map_err(|e| e.to_string())?;

        // Read StreamMeta or StreamError
        let mut tag = [0u8; 1];
        reader
            .read_exact(&mut tag)
            .map_err(|e| format!("读取串流响应失败: {}", e))?;
        if tag[0] == STREAM_TAG_ERROR {
            let err_msg: String = read_json_body(&mut reader).unwrap_or_else(|_| "对方拒绝串流".into());
            return Err(err_msg);
        }
        if tag[0] != STREAM_TAG_META {
            return Err("无效的串流握手包".to_string());
        }
        let meta: StreamMeta = read_json_body(&mut reader).map_err(|e| format!("解析元数据失败: {}", e))?;

        let mut decoder = codec::H264Decoder::new(meta.width as u32, meta.height as u32)?;

        // Auto-switch active keyboard/mouse control to the game host if enabled!
        if cfg.stream.auto_switch_control {
            self.state.switch_to_device(peer_id);
        }

        {
            let mut st = self.state.stream_status.write();
            st.viewing = true;
            st.view_peer_name = peer_name.to_string();
            st.view_resolution = format!("{}x{} ({})", meta.width, meta.height, meta.encoder_name);
            st.last_error.clear();
        }
        self.state.request_ui_repaint();

        // Spawn native D3D11 GPU viewer window on its own dedicated UI thread
        let (frame_tx, frame_rx) = bounded::<viewer::ViewerFrame>(3);
        let stop_win = Arc::clone(&stop_flag);
        let host_label = peer_name.to_string();
        let win_handle = thread::Builder::new()
            .name("pclink-stream-window".into())
            .spawn(move || {
                let _ = viewer::run_viewer_window(host_label, frame_rx, stop_win);
            })
            .expect("spawn stream window");

        let mut nal_buf = Vec::with_capacity(256 * 1024);
        let mut nv12_buf = Vec::new();
        let mut frames_sec = 0u32;
        let mut bytes_sec = 0u64;
        let mut stat_timer = Instant::now();
        let mut decode_ms_ema = 0.0f32;

        while !stop_flag.load(Ordering::Relaxed) {
            let mut hdr = [0u8; 14];
            match reader.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            }

            if hdr[0] == STREAM_TAG_ERROR {
                break;
            }
            if hdr[0] != STREAM_TAG_FRAME {
                break;
            }

            let nal_len = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]) as usize;
            if nal_len == 0 || nal_len > 16 * 1024 * 1024 {
                break;
            }
            nal_buf.resize(nal_len, 0);
            if reader.read_exact(&mut nal_buf).is_err() {
                break;
            }
            bytes_sec += nal_len as u64;

            let dec_start = Instant::now();
            if let Ok(Some((dw, dh))) = decoder.decode(&nal_buf, &mut nv12_buf) {
                let dec_ms = dec_start.elapsed().as_secs_f32() * 1000.0;
                decode_ms_ema = if decode_ms_ema <= 0.01 {
                    dec_ms
                } else {
                    decode_ms_ema * 0.8 + dec_ms * 0.2
                };
                frames_sec += 1;

                let mut title_hint = None;
                if stat_timer.elapsed() >= Duration::from_secs(1) {
                    let dt = stat_timer.elapsed().as_secs_f32().max(0.1);
                    let fps = frames_sec as f32 / dt;
                    let mbps = (bytes_sec as f32 * 8.0) / (dt * 1_000_000.0);
                    let rtt = self
                        .state
                        .peers
                        .read()
                        .get(&peer_id)
                        .map(|p| p.rtt_ms)
                        .unwrap_or(1.0);
                    let est_lat = rtt * 0.5 + decode_ms_ema + 4.0;
                    {
                        let mut st = self.state.stream_status.write();
                        st.view_fps = fps;
                        st.view_mbps = mbps;
                        st.view_latency_ms = est_lat;
                    }
                    self.state.request_ui_repaint();
                    title_hint = Some(format!(
                        "PCLink 串流 · {} [{}x{} · {:.0} FPS · {:.1} Mbps · ~{:.0}ms] (双击/F11全屏)",
                        peer_name, dw, dh, fps, mbps, est_lat
                    ));
                    frames_sec = 0;
                    bytes_sec = 0;
                    stat_timer = Instant::now();
                }

                // Non-blocking send: if GPU viewer is busy, drop oldest frame to keep latency minimal
                let _ = frame_tx.try_send(viewer::ViewerFrame {
                    width: dw,
                    height: dh,
                    display_width: meta.width as u32,
                    display_height: meta.height as u32,
                    nv12: nv12_buf.clone(),
                    title_hint,
                });
            }
        }

        decoder.flush();
        stop_flag.store(true, Ordering::SeqCst);
        drop(frame_tx);
        let _ = win_handle.join();

        // When viewer closes, return BOTH sides safely to local control (never locking the host's mouse!)
        if cfg.stream.auto_switch_control {
            self.state.emergency_reset_local();
        }

        Ok(())
    }
}

fn write_json<W: Write, T: Serialize>(w: &mut W, tag: u8, val: &T) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    w.write_all(&bytes)
}

fn read_json_body<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> io::Result<T> {
    let mut len_b = [0u8; 4];
    r.read_exact(&mut len_b)?;
    let len = u32::from_le_bytes(len_b) as usize;
    if len > 256 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "stream header too large"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_tag_json<R: Read, T: for<'de> Deserialize<'de>>(
    r: &mut R,
    expected_tag: u8,
) -> io::Result<T> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)?;
    if tag[0] != expected_tag {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected stream tag"));
    }
    read_json_body(r)
}
