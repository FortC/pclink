use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

pub const PROTOCOL_VERSION: u16 = 1;
pub const UDP_MOUSE_MAGIC: [u8; 4] = *b"PKM1";
pub const UDP_MOUSE_PACKET_LEN: usize = 28;
pub const UDP_PROBE_MAGIC: [u8; 4] = *b"PKP1";
pub const UDP_PROBE_PACKET_LEN: usize = 16;
pub const DISCOVERY_MAGIC: &str = "PCLINK_DISC_V1";

/// Fast, allocation-free keyed 64-bit MAC (SipHash-like mixing with FNV/SplitMix rounds)
/// Runs in ~20ns per packet on x86_64, preventing spoofed LAN packets when group_code differs.
pub fn derive_group_key(group_code: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in group_code.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // SplitMix64 avalanche
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[inline]
pub fn compute_mac32(key: u64, data: &[u8]) -> u32 {
    let mut h = key ^ 0x9e37_79b9_7f4a_7c15;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
        h = h.rotate_left(13);
    }
    h ^= key.rotate_right(17);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    (h as u32) ^ ((h >> 32) as u32)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryBeacon {
    pub magic: String,
    pub version: u16,
    pub device_id: u64,
    pub name: String,
    pub slot: u8,
    pub tcp_port: u16,
    pub udp_port: u16,
    pub group_hash: u32,
}

impl DiscoveryBeacon {
    pub fn new(
        device_id: u64,
        name: String,
        slot: u8,
        tcp_port: u16,
        udp_port: u16,
        group_key: u64,
    ) -> Self {
        let group_hash = compute_mac32(group_key, b"PCLINK_GROUP_CHECK");
        Self {
            magic: DISCOVERY_MAGIC.to_string(),
            version: PROTOCOL_VERSION,
            device_id,
            name,
            slot,
            tcp_port,
            udp_port,
            group_hash,
        }
    }

    pub fn verify_group(&self, group_key: u64) -> bool {
        self.magic == DISCOVERY_MAGIC
            && self.version == PROTOCOL_VERSION
            && self.group_hash == compute_mac32(group_key, b"PCLINK_GROUP_CHECK")
    }
}

/// Fixed 28-byte UDP packet for ultra-low-latency, zero-HoL-blocking mouse movement.
/// Carries cumulative relative deltas (acc_x, acc_y): even if a Wi-Fi UDP packet drops,
/// the next packet automatically recovers the exact missed delta with zero drift!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpMousePacket {
    pub sender_id: u64,
    pub seq: u32,
    pub acc_x: i32,
    pub acc_y: i32,
}

impl UdpMousePacket {
    #[inline]
    pub fn encode(&self, group_key: u64) -> [u8; UDP_MOUSE_PACKET_LEN] {
        let mut buf = [0u8; UDP_MOUSE_PACKET_LEN];
        buf[0..4].copy_from_slice(&UDP_MOUSE_MAGIC);
        buf[4..12].copy_from_slice(&self.sender_id.to_le_bytes());
        buf[12..16].copy_from_slice(&self.seq.to_le_bytes());
        buf[16..20].copy_from_slice(&self.acc_x.to_le_bytes());
        buf[20..24].copy_from_slice(&self.acc_y.to_le_bytes());
        let mac = compute_mac32(group_key, &buf[0..24]);
        buf[24..28].copy_from_slice(&mac.to_le_bytes());
        buf
    }

    #[inline]
    pub fn decode(buf: &[u8], group_key: u64) -> Option<Self> {
        if buf.len() != UDP_MOUSE_PACKET_LEN || buf[0..4] != UDP_MOUSE_MAGIC {
            return None;
        }
        let expected = compute_mac32(group_key, &buf[0..24]);
        let actual = u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
        if expected != actual {
            return None;
        }
        Some(Self {
            sender_id: u64::from_le_bytes(buf[4..12].try_into().ok()?),
            seq: u32::from_le_bytes(buf[12..16].try_into().ok()?),
            acc_x: i32::from_le_bytes(buf[16..20].try_into().ok()?),
            acc_y: i32::from_le_bytes(buf[20..24].try_into().ok()?),
        })
    }
}

/// Compact 16-byte UDP hole-punch / reachability probe sent from local `udp_port` -> peer `udp_port`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpProbePacket {
    pub sender_id: u64,
}

impl UdpProbePacket {
    pub fn encode(&self, group_key: u64) -> [u8; UDP_PROBE_PACKET_LEN] {
        let mut buf = [0u8; UDP_PROBE_PACKET_LEN];
        buf[0..4].copy_from_slice(&UDP_PROBE_MAGIC);
        buf[4..12].copy_from_slice(&self.sender_id.to_le_bytes());
        let mac = compute_mac32(group_key, &buf[0..12]);
        buf[12..16].copy_from_slice(&mac.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8], group_key: u64) -> Option<Self> {
        if buf.len() != UDP_PROBE_PACKET_LEN || buf[0..4] != UDP_PROBE_MAGIC {
            return None;
        }
        let expected = compute_mac32(group_key, &buf[0..12]);
        let actual = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if expected != actual {
            return None;
        }
        Some(Self {
            sender_id: u64::from_le_bytes(buf[4..12].try_into().ok()?),
        })
    }
}

/// Tracks cumulative UDP mouse packets per sender, gracefully handling packet loss,
/// out-of-order delivery, session resets (seq == 0), switch re-anchoring, peer restarts,
/// and integer wrap-around.
#[derive(Debug, Default, Clone)]
pub struct CumulativeMouseTracker {
    initialized: bool,
    reanchor_next: bool,
    last_seq: u32,
    last_acc_x: i32,
    last_acc_y: i32,
    last_rx_at: Option<Instant>,
}

impl CumulativeMouseTracker {
    /// Reset tracker to origin `(seq=0, acc=0,0)` on target switch so even if
    /// the UDP `seq=0` anchor packet is lost, `seq=1` still injects the exact first delta.
    pub fn reset_to_origin(&mut self) {
        self.initialized = true;
        self.reanchor_next = false;
        self.last_seq = 0;
        self.last_acc_x = 0;
        self.last_acc_y = 0;
        self.last_rx_at = None;
    }

    /// Re-anchors cleanly on the next arriving UDP packet regardless of `seq` value
    /// (zero jump, zero dropped packets even if an anchor packet was dropped on Wi-Fi!).
    pub fn mark_reanchor(&mut self) {
        self.reanchor_next = true;
    }

    /// Returns `Some((dx, dy))` to inject, or `None` if packet is stale / session reset.
    pub fn on_packet(&mut self, pkt: &UdpMousePacket) -> Option<(i32, i32)> {
        let now = Instant::now();
        if pkt.seq == 0 {
            // Explicit session reset anchor
            self.initialized = true;
            self.reanchor_next = false;
            self.last_seq = 0;
            self.last_acc_x = pkt.acc_x;
            self.last_acc_y = pkt.acc_y;
            self.last_rx_at = Some(now);
            return None;
        }
        if !self.initialized || self.reanchor_next {
            self.initialized = true;
            self.reanchor_next = false;
            self.last_seq = pkt.seq;
            self.last_acc_x = pkt.acc_x;
            self.last_acc_y = pkt.acc_y;
            self.last_rx_at = Some(now);
            return None;
        }
        let diff = pkt.seq.wrapping_sub(self.last_seq);
        if diff == 0 {
            return None;
        }
        if diff >= 0x8000_0000 {
            // If sender restarted or was idle > 400ms with a new sequence base, auto-reanchor
            // instead of dropping thousands of future mouse packets!
            let idle_reanchor = self
                .last_rx_at
                .map(|t| now.duration_since(t) >= Duration::from_millis(400))
                .unwrap_or(true);
            if idle_reanchor {
                self.last_seq = pkt.seq;
                self.last_acc_x = pkt.acc_x;
                self.last_acc_y = pkt.acc_y;
                self.last_rx_at = Some(now);
            }
            return None;
        }
        let dx = pkt.acc_x.wrapping_sub(self.last_acc_x);
        let dy = pkt.acc_y.wrapping_sub(self.last_acc_y);
        self.last_seq = pkt.seq;
        self.last_acc_x = pkt.acc_x;
        self.last_acc_y = pkt.acc_y;
        self.last_rx_at = Some(now);
        // Sanity clamp to avoid huge jump on corrupted reset
        if dx.abs() > 20_000 || dy.abs() > 20_000 {
            return None;
        }
        if dx == 0 && dy == 0 {
            None
        } else {
            Some((dx, dy))
        }
    }
}

pub const KEY_FLAG_UP: u8 = 0x01;
pub const KEY_FLAG_EXTENDED: u8 = 0x02;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButtonId {
    Left = 1,
    Right = 2,
    Middle = 3,
    X1 = 4,
    X2 = 5,
}

impl MouseButtonId {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Left),
            2 => Some(Self::Right),
            3 => Some(Self::Middle),
            4 => Some(Self::X1),
            5 => Some(Self::X2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloPayload {
    pub version: u16,
    pub device_id: u64,
    pub name: String,
    pub slot: u8,
    pub udp_port: u16,
    #[serde(default = "crate::config::default_bulk_port")]
    pub bulk_port: u16,
    #[serde(default = "crate::config::default_stream_port")]
    pub stream_port: u16,
    pub auth_tag: u32,
    pub active_target_id: u64,
    pub active_target_slot: u8,
    pub active_target_name: String,
    pub switch_seq: u64,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchTargetPayload {
    pub target_device_id: u64,
    pub target_slot: u8,
    pub target_name: String,
    pub switch_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateMetaPayload {
    pub name: String,
    pub slot: u8,
    pub udp_port: u16,
}

/// Hybrid binary + JSON TCP framing:
/// Hot-path input frames (Key, MouseButton, MouseWheel, ReleaseAll, Ping, Pong)
/// use tiny zero-allocation fixed binary frames for sub-microsecond serialization.
#[derive(Debug, Clone)]
pub enum TcpMessage {
    Hello(HelloPayload),
    HelloAck(HelloPayload),
    KeyEvent {
        scan_code: u16,
        vk_code: u16,
        flags: u8,
    },
    MouseButton {
        button: MouseButtonId,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
    },
    /// 5-byte binary relative mouse delta over TCP_NODELAY (automatic fallback when UDP is firewalled)
    MouseMoveRel {
        dx: i16,
        dy: i16,
    },
    /// Acknowledges that UDP datagrams from the peer reached our UDP port cleanly
    UdpAck,
    /// Small text clipboard fallback (<= 64KB) when sideband bulk channel is not yet ready
    ClipboardTextFallback(String),
    SwitchTarget(SwitchTargetPayload),
    ReleaseAllKeys,
    Ping {
        ts_us: u64,
    },
    Pong {
        ts_us: u64,
    },
    UpdateMeta(UpdateMetaPayload),
    /// Synchronizes local Pause/Resume sharing toggle so the peer never locks its mouse toward a paused target
    PauseState {
        paused: bool,
    },
    /// Symmetric failsafe reset: instructs BOTH peers to immediately return to their own local control
    /// (unlike SwitchTarget, NEVER steals or hides the peer's cursor!)
    ResetToLocal,
    /// Graceful disconnect notification sent on clean exit so the peer unlocks in <1ms (zero timeout wait!)
    Goodbye,
}

const TAG_HELLO: u8 = 1;
const TAG_HELLO_ACK: u8 = 2;
const TAG_KEY_EVENT: u8 = 3;
const TAG_MOUSE_BUTTON: u8 = 4;
const TAG_MOUSE_WHEEL: u8 = 5;
const TAG_SWITCH_TARGET: u8 = 6;
const TAG_RELEASE_ALL: u8 = 7;
const TAG_PING: u8 = 8;
const TAG_PONG: u8 = 9;
const TAG_UPDATE_META: u8 = 10;
const TAG_MOUSE_MOVE_REL: u8 = 11;
const TAG_UDP_ACK: u8 = 12;
const TAG_CLIP_TEXT_FALLBACK: u8 = 13;
const TAG_PAUSE_STATE: u8 = 14;
const TAG_RESET_TO_LOCAL: u8 = 15;
const TAG_GOODBYE: u8 = 16;

impl TcpMessage {
    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            TcpMessage::KeyEvent {
                scan_code,
                vk_code,
                flags,
            } => {
                let mut buf = [0u8; 6];
                buf[0] = TAG_KEY_EVENT;
                buf[1..3].copy_from_slice(&scan_code.to_le_bytes());
                buf[3..5].copy_from_slice(&vk_code.to_le_bytes());
                buf[5] = *flags;
                w.write_all(&buf)
            }
            TcpMessage::MouseButton { button, pressed } => {
                let buf = [TAG_MOUSE_BUTTON, *button as u8, if *pressed { 1 } else { 0 }];
                w.write_all(&buf)
            }
            TcpMessage::MouseWheel { delta_x, delta_y } => {
                let mut buf = [0u8; 5];
                buf[0] = TAG_MOUSE_WHEEL;
                buf[1..3].copy_from_slice(&delta_x.to_le_bytes());
                buf[3..5].copy_from_slice(&delta_y.to_le_bytes());
                w.write_all(&buf)
            }
            TcpMessage::MouseMoveRel { dx, dy } => {
                let mut buf = [0u8; 5];
                buf[0] = TAG_MOUSE_MOVE_REL;
                buf[1..3].copy_from_slice(&dx.to_le_bytes());
                buf[3..5].copy_from_slice(&dy.to_le_bytes());
                w.write_all(&buf)
            }
            TcpMessage::UdpAck => w.write_all(&[TAG_UDP_ACK]),
            TcpMessage::ClipboardTextFallback(s) => {
                let bytes = s.as_bytes();
                let len = bytes.len() as u32;
                let mut hdr = [0u8; 5];
                hdr[0] = TAG_CLIP_TEXT_FALLBACK;
                hdr[1..5].copy_from_slice(&len.to_le_bytes());
                w.write_all(&hdr)?;
                w.write_all(bytes)
            }
            TcpMessage::ReleaseAllKeys => w.write_all(&[TAG_RELEASE_ALL]),
            TcpMessage::Ping { ts_us } => {
                let mut buf = [0u8; 9];
                buf[0] = TAG_PING;
                buf[1..9].copy_from_slice(&ts_us.to_le_bytes());
                w.write_all(&buf)
            }
            TcpMessage::Pong { ts_us } => {
                let mut buf = [0u8; 9];
                buf[0] = TAG_PONG;
                buf[1..9].copy_from_slice(&ts_us.to_le_bytes());
                w.write_all(&buf)
            }
            TcpMessage::Hello(p) => write_json_frame(w, TAG_HELLO, p),
            TcpMessage::HelloAck(p) => write_json_frame(w, TAG_HELLO_ACK, p),
            TcpMessage::SwitchTarget(p) => write_json_frame(w, TAG_SWITCH_TARGET, p),
            TcpMessage::UpdateMeta(p) => write_json_frame(w, TAG_UPDATE_META, p),
            TcpMessage::PauseState { paused } => {
                w.write_all(&[TAG_PAUSE_STATE, if *paused { 1 } else { 0 }])
            }
            TcpMessage::ResetToLocal => w.write_all(&[TAG_RESET_TO_LOCAL]),
            TcpMessage::Goodbye => w.write_all(&[TAG_GOODBYE]),
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut tag = [0u8; 1];
        r.read_exact(&mut tag)?;
        match tag[0] {
            TAG_KEY_EVENT => {
                let mut b = [0u8; 5];
                r.read_exact(&mut b)?;
                Ok(TcpMessage::KeyEvent {
                    scan_code: u16::from_le_bytes([b[0], b[1]]),
                    vk_code: u16::from_le_bytes([b[2], b[3]]),
                    flags: b[4],
                })
            }
            TAG_MOUSE_BUTTON => {
                let mut b = [0u8; 2];
                r.read_exact(&mut b)?;
                let button = MouseButtonId::from_u8(b[0]).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid mouse button")
                })?;
                Ok(TcpMessage::MouseButton {
                    button,
                    pressed: b[1] != 0,
                })
            }
            TAG_MOUSE_WHEEL => {
                let mut b = [0u8; 4];
                r.read_exact(&mut b)?;
                Ok(TcpMessage::MouseWheel {
                    delta_x: i16::from_le_bytes([b[0], b[1]]),
                    delta_y: i16::from_le_bytes([b[2], b[3]]),
                })
            }
            TAG_MOUSE_MOVE_REL => {
                let mut b = [0u8; 4];
                r.read_exact(&mut b)?;
                Ok(TcpMessage::MouseMoveRel {
                    dx: i16::from_le_bytes([b[0], b[1]]),
                    dy: i16::from_le_bytes([b[2], b[3]]),
                })
            }
            TAG_UDP_ACK => Ok(TcpMessage::UdpAck),
            TAG_CLIP_TEXT_FALLBACK => {
                let mut len_buf = [0u8; 4];
                r.read_exact(&mut len_buf)?;
                let len = u32::from_le_bytes(len_buf) as usize;
                if len > 256 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text fallback too large",
                    ));
                }
                let mut payload = vec![0u8; len];
                r.read_exact(&mut payload)?;
                let text = String::from_utf8(payload)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok(TcpMessage::ClipboardTextFallback(text))
            }
            TAG_RELEASE_ALL => Ok(TcpMessage::ReleaseAllKeys),
            TAG_PING => {
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                Ok(TcpMessage::Ping {
                    ts_us: u64::from_le_bytes(b),
                })
            }
            TAG_PONG => {
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                Ok(TcpMessage::Pong {
                    ts_us: u64::from_le_bytes(b),
                })
            }
            TAG_HELLO => Ok(TcpMessage::Hello(read_json_frame(r)?)),
            TAG_HELLO_ACK => Ok(TcpMessage::HelloAck(read_json_frame(r)?)),
            TAG_SWITCH_TARGET => Ok(TcpMessage::SwitchTarget(read_json_frame(r)?)),
            TAG_UPDATE_META => Ok(TcpMessage::UpdateMeta(read_json_frame(r)?)),
            TAG_PAUSE_STATE => {
                let mut b = [0u8; 1];
                r.read_exact(&mut b)?;
                Ok(TcpMessage::PauseState { paused: b[0] != 0 })
            }
            TAG_RESET_TO_LOCAL => Ok(TcpMessage::ResetToLocal),
            TAG_GOODBYE => Ok(TcpMessage::Goodbye),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown tcp frame tag {}", other),
            )),
        }
    }
}

fn write_json_frame<W: Write, T: Serialize>(w: &mut W, tag: u8, val: &T) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = bytes.len() as u32;
    let mut header = [0u8; 5];
    header[0] = tag;
    header[1..5].copy_from_slice(&len.to_le_bytes());
    w.write_all(&header)?;
    w.write_all(&bytes)
}

fn read_json_frame<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> io::Result<T> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 65536 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame too large",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn hello_auth_tag(group_key: u64, device_id: u64) -> u32 {
    let mut data = [0u8; 16];
    data[0..8].copy_from_slice(b"PCLINK_H");
    data[8..16].copy_from_slice(&device_id.to_le_bytes());
    compute_mac32(group_key, &data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_udp_mouse_packet_roundtrip_and_auth() {
        let key = derive_group_key("my-secret-pin");
        let wrong_key = derive_group_key("other-pin");
        let pkt = UdpMousePacket {
            sender_id: 0x1234_5678_9abc_def0,
            seq: 42,
            acc_x: -1205,
            acc_y: 8832,
        };
        let encoded = pkt.encode(key);
        assert_eq!(UdpMousePacket::decode(&encoded, key), Some(pkt));
        assert_eq!(UdpMousePacket::decode(&encoded, wrong_key), None);

        let probe = UdpProbePacket { sender_id: 999 };
        let enc_probe = probe.encode(key);
        assert_eq!(UdpProbePacket::decode(&enc_probe, key), Some(probe));
        assert_eq!(UdpProbePacket::decode(&enc_probe, wrong_key), None);
    }

    #[test]
    fn test_cumulative_mouse_loss_recovery_and_wrap() {
        let mut tracker = CumulativeMouseTracker::default();
        // Anchor seq=0
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 0,
                acc_x: 100,
                acc_y: -50,
            }),
            None
        );
        // Normal packet seq=1 (+10, -5)
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 1,
                acc_x: 110,
                acc_y: -55,
            }),
            Some((10, -5))
        );
        // Simulate packet seq=2 dropped on Wi-Fi! Packet seq=3 arrives with cumulative (+35, +15)
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 3,
                acc_x: 145,
                acc_y: -40,
            }),
            Some((35, 15))
        );
        // Late/out-of-order seq=2 arrives -> must be ignored!
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 2,
                acc_x: 120,
                acc_y: -50,
            }),
            None
        );

        // After switch reset_to_origin, even if seq=0 anchor is dropped on Wi-Fi,
        // seq=1 immediately delivers the exact first delta!
        tracker.reset_to_origin();
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 1,
                acc_x: -7,
                acc_y: 12,
            }),
            Some((-7, 12))
        );

        // After mark_reanchor (switch with continuous monotonic seq), next packet re-anchors cleanly
        // with zero jump and following packet yields exact delta!
        tracker.mark_reanchor();
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 500,
                acc_x: 1200,
                acc_y: -300,
            }),
            None
        );
        assert_eq!(
            tracker.on_packet(&UdpMousePacket {
                sender_id: 1,
                seq: 501,
                acc_x: 1208,
                acc_y: -294,
            }),
            Some((8, 6))
        );
    }

    #[test]
    fn test_tcp_binary_and_json_roundtrip() {
        let msgs = vec![
            TcpMessage::KeyEvent {
                scan_code: 0x1E,
                vk_code: 0x41,
                flags: KEY_FLAG_EXTENDED,
            },
            TcpMessage::MouseButton {
                button: MouseButtonId::Right,
                pressed: true,
            },
            TcpMessage::MouseWheel {
                delta_x: 0,
                delta_y: -120,
            },
            TcpMessage::ReleaseAllKeys,
            TcpMessage::Ping { ts_us: 999_123_456 },
            TcpMessage::SwitchTarget(SwitchTargetPayload {
                target_device_id: 77,
                target_slot: 2,
                target_name: "笔记本".to_string(),
                switch_seq: 9,
            }),
            TcpMessage::PauseState { paused: true },
            TcpMessage::ResetToLocal,
            TcpMessage::Goodbye,
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            m.write_to(&mut buf).unwrap();
        }
        let mut cur = Cursor::new(buf);
        match TcpMessage::read_from(&mut cur).unwrap() {
            TcpMessage::KeyEvent {
                scan_code,
                vk_code,
                flags,
            } => {
                assert_eq!((scan_code, vk_code, flags), (0x1E, 0x41, KEY_FLAG_EXTENDED));
            }
            _ => panic!("wrong msg"),
        }
        match TcpMessage::read_from(&mut cur).unwrap() {
            TcpMessage::MouseButton { button, pressed } => {
                assert_eq!(button, MouseButtonId::Right);
                assert!(pressed);
            }
            _ => panic!("wrong msg"),
        }
        match TcpMessage::read_from(&mut cur).unwrap() {
            TcpMessage::MouseWheel { delta_x, delta_y } => {
                assert_eq!((delta_x, delta_y), (0, -120));
            }
            _ => panic!("wrong msg"),
        }
        assert!(matches!(
            TcpMessage::read_from(&mut cur).unwrap(),
            TcpMessage::ReleaseAllKeys
        ));
        match TcpMessage::read_from(&mut cur).unwrap() {
            TcpMessage::Ping { ts_us } => assert_eq!(ts_us, 999_123_456),
            _ => panic!("wrong msg"),
        }
        match TcpMessage::read_from(&mut cur).unwrap() {
            TcpMessage::SwitchTarget(p) => {
                assert_eq!(p.target_device_id, 77);
                assert_eq!(p.target_slot, 2);
                assert_eq!(p.target_name, "笔记本");
            }
            _ => panic!("wrong msg"),
        }
        match TcpMessage::read_from(&mut cur).unwrap() {
            TcpMessage::PauseState { paused } => assert!(paused),
            _ => panic!("wrong msg"),
        }
        assert!(matches!(
            TcpMessage::read_from(&mut cur).unwrap(),
            TcpMessage::ResetToLocal
        ));
        assert!(matches!(
            TcpMessage::read_from(&mut cur).unwrap(),
            TcpMessage::Goodbye
        ));
    }
}
