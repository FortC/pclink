//! Native Windows gray-rollout & FastCDC block-level incremental auto-updater.
//!
//! Talks exclusively to the public read-only HTTPS DownloadCenter API
//! (`https://www.clblog.online/dl`), requiring zero credentials or tokens in the binary.
//!
//! Protocol parity with `downloadcenter/protocol.py` + `downloadcenter/client.py`:
//! - Deterministic anonymous gray-rollout bucket: `u32::from_be_bytes(sha256("pclink:<client_id>")[..4]) % 100`
//! - Lightweight check: `GET /v1/check/pclink/windows-x64/{channel}?current_version={ver}&cohort={0..99}`
//! - Manifest fetch: `GET /v1/releases/pclink/windows-x64/{channel}/latest`
//! - FastCDC Gear chunking (`min=64KiB`, `max=1MiB`, `mask=0x3ffff`) reuses unchanged chunks locally
//! - Missing chunk fetch: `GET /v1/blobs/{sha256}` over Keep-Alive WinHTTP HTTPS with strict NoRedirect
//!   and per-chunk + full-file SHA-256 verification
//! - Atomic self-replacement via the staged binary itself (`--apply-update-job`), automatically
//!   elevating via UAC only when the install folder (e.g. `Program Files`) is not user-writable.

use crate::state::{AppState, OsdNotification};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

pub const UPDATE_SERVER_BASE_URL: &str = "https://www.clblog.online/dl";
pub const UPDATE_APP_NAME: &str = "pclink";
pub const UPDATE_PLATFORM: &str = "windows-x64";

const MIN_CHUNK_SIZE: usize = 65_536;
const MAX_CHUNK_SIZE: usize = 1024 * 1024;
const CDC_MASK: u64 = 0x3ffff;
const MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RELEASE_TOTAL_BYTES: u64 = 50 * 1024 * 1024 * 1024;
const AUTO_CHECK_INITIAL_DELAY_SECS: u64 = 4;
const AUTO_CHECK_INTERVAL_SECS: u64 = 6 * 3600;

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate bloat)
// ============================================================================

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    #[inline]
    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

pub fn to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    to_lower_hex(&sha256_bytes(data))
}

// ============================================================================
// DownloadCenter Protocol Parity (Cohort, Version, FastCDC, Manifest Validation)
// ============================================================================

/// Deterministic anonymous gray-rollout bucket in `0..=99`, byte-identical to
/// `downloadcenter.protocol.cohort_bucket(app, client_id)`.
pub fn cohort_bucket(app: &str, client_id: &str) -> u8 {
    let input = format!("{}:{}", app, client_id);
    let digest = sha256_bytes(input.as_bytes());
    let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    (num % 100) as u8
}

/// Parses SemVer and major/minor/fix strings (e.g. `1.6.1`, `v1.6.0`, `1.2fix3`)
/// identically to `downloadcenter.protocol.version_key`.
pub fn parse_version_key(raw: &str) -> (u32, u32, u32, u32) {
    let s = raw.trim();
    let s = s
        .strip_prefix('v')
        .or_else(|| s.strip_prefix('V'))
        .unwrap_or(s);
    // Strip optional SemVer pre-release/build suffix (`-rc.1`, `+meta`)
    let core = s.split(['-', '+']).next().unwrap_or("");
    if core.is_empty() {
        return (0, 0, 0, 0);
    }

    // Split optional case-insensitive `fix[N]` suffix
    let lower = core.to_ascii_lowercase();
    let (nums_part, fix_part) = if let Some(idx) = lower.find("fix") {
        (&core[..idx], Some(&core[idx + 3..]))
    } else {
        (core, None)
    };

    let parts: Vec<&str> = nums_part.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return (0, 0, 0, 0);
    }
    let mut nums = [0u32; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return (0, 0, 0, 0);
        }
        nums[i] = match p.parse::<u32>() {
            Ok(v) => v,
            Err(_) => return (0, 0, 0, 0),
        };
    }

    let fix = match fix_part {
        None => 0,
        Some("") => 1,
        Some(f) => {
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return (0, 0, 0, 0);
            }
            match f.parse::<u32>() {
                Ok(v) => v,
                Err(_) => return (0, 0, 0, 0),
            }
        }
    };

    (nums[0], nums[1], nums[2], fix)
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    parse_version_key(candidate) > parse_version_key(current)
}

pub fn is_valid_name(value: &str) -> bool {
    if value.is_empty() || value.len() > 80 || value == "." || value == ".." {
        return false;
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

pub fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn validate_safe_rel_path(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 240 || value.contains('\\') || value.starts_with('/') {
        return Err(format!("非法文件路径：{}", value));
    }
    if value.ends_with('/') || value.contains("//") {
        return Err(format!("非规范文件路径：{}", value));
    }
    for part in value.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with(' ')
            || part.ends_with('.')
            || part
                .chars()
                .any(|c| (c as u32) < 32 || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(format!("不安全的文件路径：{}", value));
        }
        let stem_upper = part
            .split('.')
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        let is_reserved = matches!(
            stem_upper.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        );
        if is_reserved || part.to_ascii_lowercase().starts_with(".update-") {
            return Err(format!("保留文件路径：{}", value));
        }
    }
    Ok(())
}

fn gear_table() -> &'static [u64; 256] {
    static GEAR: OnceLock<[u64; 256]> = OnceLock::new();
    GEAR.get_or_init(|| {
        let mut tbl = [0u64; 256];
        for i in 0..256 {
            let h = sha256_bytes(&[i as u8]);
            tbl[i] = u64::from_be_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]]);
        }
        tbl
    })
}

/// Content-defined FastCDC chunking identical to `downloadcenter.protocol.chunks`.
pub fn fastcdc_chunks<R: Read, F: FnMut(&[u8]) -> Result<(), String>>(
    reader: &mut R,
    mut on_chunk: F,
) -> Result<(), String> {
    let gear = gear_table();
    let mut read_buf = vec![0u8; 256 * 1024];
    let mut chunk_buf = Vec::with_capacity(MAX_CHUNK_SIZE);
    let mut rolling: u64 = 0;

    loop {
        let n = reader
            .read(&mut read_buf)
            .map_err(|e| format!("读取本地文件失败：{}", e))?;
        if n == 0 {
            break;
        }
        for &byte in &read_buf[..n] {
            chunk_buf.push(byte);
            rolling = (rolling.wrapping_shl(1)).wrapping_add(gear[byte as usize]);
            if chunk_buf.len() >= MIN_CHUNK_SIZE
                && ((rolling & CDC_MASK) == 0 || chunk_buf.len() >= MAX_CHUNK_SIZE)
            {
                on_chunk(&chunk_buf)?;
                chunk_buf.clear();
                rolling = 0;
            }
        }
    }
    if !chunk_buf.is_empty() {
        on_chunk(&chunk_buf)?;
    }
    Ok(())
}

// ============================================================================
// Wire Schemas & UI State Models
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub struct CheckResponse {
    pub app: String,
    pub platform: String,
    pub channel: String,
    pub latest_version: String,
    #[serde(default)]
    pub rollout_percent: u8,
    #[serde(default)]
    pub bucket: Option<u8>,
    #[serde(default)]
    pub eligible: bool,
    #[serde(default)]
    pub has_update: bool,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub total_size: u64,
    #[serde(default)]
    pub manifest_path: String,
    #[serde(default)]
    pub installer_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestChunk {
    pub sha256: String,
    pub size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub chunks: Vec<ManifestChunk>,
    #[serde(default)]
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema: u32,
    pub app: String,
    pub platform: String,
    pub channel: String,
    pub version: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub rollout_percent: u8,
    pub files: Vec<ManifestFile>,
}

pub fn validate_manifest(
    m: &ReleaseManifest,
    expected_app: &str,
    expected_platform: &str,
    expected_channel: &str,
) -> Result<HashMap<String, usize>, String> {
    if m.schema != 1 {
        return Err(format!("不支持的更新清单格式 schema={}", m.schema));
    }
    if m.app != expected_app || m.platform != expected_platform || m.channel != expected_channel {
        return Err("服务端返回了与应用或轨道不匹配的更新清单".to_string());
    }
    if !is_valid_name(&m.version) || m.version.eq_ignore_ascii_case("latest") {
        return Err(format!("无效的版本号：{}", m.version));
    }
    if m.rollout_percent > 100 {
        return Err("无效的灰度放量比例".to_string());
    }
    if m.files.is_empty() || m.files.len() > 50_000 {
        return Err("更新清单文件数量异常".to_string());
    }

    let mut seen: HashSet<String> = HashSet::with_capacity(m.files.len());
    let mut refs: HashMap<String, usize> = HashMap::new();
    let mut total_size: u64 = 0;

    for f in &m.files {
        validate_safe_rel_path(&f.path)?;
        let folded = f.path.to_ascii_lowercase();
        if !seen.insert(folded) {
            return Err(format!("更新清单包含重复路径：{}", f.path));
        }
        if !is_valid_sha256(&f.sha256) {
            return Err(format!("文件校验值格式非法：{}", f.path));
        }
        let mut sum: u64 = 0;
        for ch in &f.chunks {
            if !is_valid_sha256(&ch.sha256) || ch.size == 0 || ch.size > MAX_CHUNK_SIZE {
                return Err(format!("块元数据非法：{}", f.path));
            }
            if let Some(&prev) = refs.get(&ch.sha256) {
                if prev != ch.size {
                    return Err("更新清单存在冲突的块大小".to_string());
                }
            } else {
                refs.insert(ch.sha256.clone(), ch.size);
            }
            sum = sum.saturating_add(ch.size as u64);
        }
        if sum != f.size {
            return Err(format!("文件块总大小与声明不符：{}", f.path));
        }
        total_size = total_size.saturating_add(f.size);
    }

    // Reject file-also-used-as-directory conflicts
    for path_lower in &seen {
        let mut cur = path_lower.as_str();
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            if seen.contains(cur) {
                return Err(format!("更新清单存在文件与目录路径冲突：{}", cur));
            }
        }
    }

    if total_size > MAX_RELEASE_TOTAL_BYTES {
        return Err("更新包体积超出安全上限".to_string());
    }

    Ok(refs)
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    pub channel: String,
    pub notes: String,
    pub published_at: String,
    pub rollout_percent: u8,
    pub bucket: u8,
    pub total_size: u64,
    pub manifest_path: String,
    pub installer_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StagedUpdate {
    pub version: String,
    pub stage_dir: PathBuf,
    pub files: Vec<String>,
    pub downloaded_bytes: u64,
    pub reused_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate {
        latest_version: String,
        rollout_percent: u8,
        bucket: u8,
        held_back_by_rollout: bool,
    },
    Available(UpdateInfo),
    Downloading {
        version: String,
        done_chunks: usize,
        total_chunks: usize,
        downloaded_bytes: u64,
        reused_bytes: u64,
        total_bytes: u64,
    },
    ReadyToInstall(StagedUpdate),
    Installing {
        version: String,
    },
    Error(String),
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self::Idle
    }
}

impl UpdateStatus {
    pub fn available_version(&self) -> Option<&str> {
        match self {
            UpdateStatus::Available(info) => Some(&info.version),
            UpdateStatus::ReadyToInstall(staged) => Some(&staged.version),
            _ => None,
        }
    }
}

// ============================================================================
// Native WinHTTP HTTPS Client (Zero-Bloat, Keep-Alive, NoRedirect, Proxy Fallback)
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedEndpoint {
    https: bool,
    host: String,
    port: u16,
    base_path: String,
}

fn parse_endpoint(base_url: &str) -> Result<ParsedEndpoint, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        if r.starts_with("127.0.0.1:") || r.starts_with("localhost:") {
            (false, r)
        } else {
            return Err("更新源仅允许使用 HTTPS 加密连接".to_string());
        }
    } else {
        return Err("无效的更新服务器地址".to_string());
    };

    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, String::new()),
    };

    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => {
            let port_num = p
                .parse::<u16>()
                .map_err(|_| "更新服务器端口格式无效".to_string())?;
            (h.to_string(), port_num)
        }
        _ => (authority.to_string(), if https { 443 } else { 80 }),
    };

    if host.is_empty() {
        return Err("更新服务器主机名为空".to_string());
    }

    Ok(ParsedEndpoint {
        https,
        host,
        port,
        base_path,
    })
}

#[cfg(windows)]
struct WinHttpHandle(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = windows::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct HttpClient {
    endpoint: ParsedEndpoint,
    _session: WinHttpHandle,
    connect: WinHttpHandle,
    no_proxy: bool,
}

#[cfg(windows)]
impl HttpClient {
    fn open(base_url: &str, no_proxy: bool) -> Result<Self, String> {
        use windows::core::PCWSTR;
        use windows::Win32::Networking::WinHttp::{
            WinHttpConnect, WinHttpOpen, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            WINHTTP_ACCESS_TYPE_NO_PROXY,
        };

        let endpoint = parse_endpoint(base_url)?;
        let ua: Vec<u16> = format!("PCLink/{} (Windows x64)\0", env!("CARGO_PKG_VERSION"))
            .encode_utf16()
            .collect();
        let access = if no_proxy {
            WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        };

        let session_raw = unsafe {
            WinHttpOpen(
                PCWSTR(ua.as_ptr()),
                access,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        if session_raw.is_null() {
            return Err("初始化 WinHTTP 网络会话失败".to_string());
        }
        let session = WinHttpHandle(session_raw);
        unsafe {
            let _ = WinHttpSetTimeouts(session.0, 8_000, 10_000, 15_000, 30_000);
        }

        let host_w: Vec<u16> = endpoint
            .host
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let conn_raw = unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), endpoint.port, 0) };
        if conn_raw.is_null() {
            return Err(format!("无法连接更新服务器 {}", endpoint.host));
        }

        Ok(Self {
            endpoint,
            _session: session,
            connect: WinHttpHandle(conn_raw),
            no_proxy,
        })
    }

    fn get_once(&self, api_path: &str, max_bytes: usize) -> Result<(u32, Vec<u8>), String> {
        use windows::core::PCWSTR;
        use windows::Win32::Networking::WinHttp::{
            WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData,
            WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WINHTTP_FLAG_SECURE,
            WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_REDIRECT_POLICY,
            WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER,
            WINHTTP_QUERY_STATUS_CODE,
        };

        let full_path = if api_path.starts_with('/') {
            format!("{}{}", self.endpoint.base_path, api_path)
        } else {
            format!("{}/{}", self.endpoint.base_path, api_path)
        };

        let verb_w: Vec<u16> = "GET\0".encode_utf16().collect();
        let path_w: Vec<u16> = full_path
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let flags = if self.endpoint.https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };

        let req_raw = unsafe {
            WinHttpOpenRequest(
                self.connect.0,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            )
        };
        if req_raw.is_null() {
            return Err("创建更新请求失败".to_string());
        }
        let req = WinHttpHandle(req_raw);

        // Enforce strict NoRedirect (prevents MITM/open-redirect downgrade)
        let policy_bytes = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        unsafe {
            let _ = WinHttpSetOption(
                Some(req.0 as *const _),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy_bytes),
            );
        }

        unsafe {
            WinHttpSendRequest(req.0, None, None, 0, 0, 0)
                .map_err(|e| format!("连接更新服务器失败：{}", e))?;
            WinHttpReceiveResponse(req.0, std::ptr::null_mut())
                .map_err(|e| format!("接收更新响应失败：{}", e))?;
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let mut header_index: u32 = 0;
        unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status_code as *mut u32 as *mut core::ffi::c_void),
                &mut status_len,
                &mut header_index,
            )
            .map_err(|e| format!("读取响应状态码失败：{}", e))?;
        }

        if (300..400).contains(&status_code) {
            return Err(format!("更新地址发生未授权重定向 (HTTP {})", status_code));
        }

        let mut body = Vec::new();
        loop {
            let mut avail: u32 = 0;
            unsafe {
                WinHttpQueryDataAvailable(req.0, &mut avail)
                    .map_err(|e| format!("读取更新数据流失败：{}", e))?;
            }
            if avail == 0 {
                break;
            }
            if body.len().saturating_add(avail as usize) > max_bytes {
                return Err("更新服务端响应体超过安全大小限制".to_string());
            }
            let start = body.len();
            body.resize(start + avail as usize, 0);
            let mut read_now: u32 = 0;
            unsafe {
                WinHttpReadData(
                    req.0,
                    body[start..].as_mut_ptr() as *mut core::ffi::c_void,
                    avail,
                    &mut read_now,
                )
                .map_err(|e| format!("下载更新数据中断：{}", e))?;
            }
            body.truncate(start + read_now as usize);
            if read_now == 0 {
                break;
            }
        }

        Ok((status_code, body))
    }

    /// Performs GET and transparently falls back to direct connection (`NO_PROXY`)
    /// if the Windows system proxy points to a dead local port.
    fn get_bytes(&mut self, api_path: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let res = match self.get_once(api_path, max_bytes) {
            Ok(v) => v,
            Err(first_err) if !self.no_proxy => {
                let fallback_url = if self.endpoint.https {
                    format!(
                        "https://{}:{}{}",
                        self.endpoint.host, self.endpoint.port, self.endpoint.base_path
                    )
                } else {
                    format!(
                        "http://{}:{}{}",
                        self.endpoint.host, self.endpoint.port, self.endpoint.base_path
                    )
                };
                if let Ok(direct) = HttpClient::open(&fallback_url, true) {
                    if let Ok(v) = direct.get_once(api_path, max_bytes) {
                        *self = direct;
                        v
                    } else {
                        return Err(first_err);
                    }
                } else {
                    return Err(first_err);
                }
            }
            Err(e) => return Err(e),
        };

        let (status, body) = res;
        match status {
            200 => Ok(body),
            404 => Err("当前更新轨道尚无已发布版本 (HTTP 404)".to_string()),
            other => Err(format!("更新服务器返回异常状态 HTTP {}", other)),
        }
    }
}

#[cfg(not(windows))]
struct HttpClient;

#[cfg(not(windows))]
impl HttpClient {
    fn open(_base_url: &str, _no_proxy: bool) -> Result<Self, String> {
        Err("仅支持 Windows 平台自动更新".to_string())
    }
    fn get_bytes(&mut self, _api_path: &str, _max_bytes: usize) -> Result<Vec<u8>, String> {
        Err("仅支持 Windows 平台自动更新".to_string())
    }
}

// ============================================================================
// High-Level Check, FastCDC Incremental Staging, and Atomic Self-Apply
// ============================================================================

pub fn check_for_update_sync(
    base_url: &str,
    channel: &str,
    current_version: &str,
    client_id: &str,
) -> Result<UpdateStatus, String> {
    let ch = if is_valid_name(channel) {
        channel
    } else {
        "stable"
    };
    let bucket = cohort_bucket(UPDATE_APP_NAME, client_id);
    let path = format!(
        "/v1/check/{}/{}/{}?current_version={}&cohort={}",
        UPDATE_APP_NAME, UPDATE_PLATFORM, ch, current_version, bucket
    );
    let mut client = HttpClient::open(base_url, false)?;
    let bytes = client.get_bytes(&path, 512 * 1024)?;
    let resp: CheckResponse =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析更新检查结果失败：{}", e))?;

    if resp.app != UPDATE_APP_NAME || resp.platform != UPDATE_PLATFORM {
        return Err("服务端返回了不匹配的应用信息".to_string());
    }

    let newer = is_newer_version(&resp.latest_version, current_version);
    if resp.has_update && resp.eligible && newer {
        let manifest_path = if resp.manifest_path.starts_with('/') {
            resp.manifest_path
        } else {
            format!(
                "/v1/releases/{}/{}/{}/latest",
                UPDATE_APP_NAME, UPDATE_PLATFORM, ch
            )
        };
        let installer_url = resp.installer_path.map(|p| {
            format!(
                "{}{}",
                base_url.trim_end_matches('/'),
                if p.starts_with('/') {
                    p
                } else {
                    format!("/{}", p)
                }
            )
        });
        Ok(UpdateStatus::Available(UpdateInfo {
            version: resp.latest_version,
            channel: resp.channel,
            notes: resp.notes,
            published_at: resp.published_at,
            rollout_percent: resp.rollout_percent,
            bucket: resp.bucket.unwrap_or(bucket),
            total_size: resp.total_size,
            manifest_path,
            installer_url,
        }))
    } else {
        Ok(UpdateStatus::UpToDate {
            latest_version: resp.latest_version,
            rollout_percent: resp.rollout_percent,
            bucket: resp.bucket.unwrap_or(bucket),
            held_back_by_rollout: newer && !resp.eligible,
        })
    }
}

fn staging_root() -> PathBuf {
    let base = dirs::data_local_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir);
    base.join("PCLink").join("update-staging")
}

fn atomic_write_file(dest: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建更新目录失败：{}", e))?;
    }
    let tmp_name = format!(
        "{}.{}.tmp",
        dest.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("blob"),
        rand::random::<u32>()
    );
    let tmp = dest.with_file_name(tmp_name);
    {
        let mut f = File::create(&tmp).map_err(|e| format!("写入临时文件失败：{}", e))?;
        f.write_all(data)
            .map_err(|e| format!("写入更新块失败：{}", e))?;
        f.sync_all().ok();
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("原子落盘失败：{}", e)
    })
}

fn rel_path_to_local(root: &Path, rel: &str) -> Result<PathBuf, String> {
    validate_safe_rel_path(rel)?;
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        p.push(seg);
    }
    Ok(p)
}

/// Downloads & reconstructs a verified incremental update into `staging_root()/stage-*`.
/// Reuses identical FastCDC blocks from `install_dir` so only changed binary chunks are fetched.
pub fn stage_update_sync<F>(
    base_url: &str,
    info: &UpdateInfo,
    install_dir: &Path,
    mut on_progress: F,
) -> Result<StagedUpdate, String>
where
    F: FnMut(usize, usize, u64, u64, u64),
{
    let mut client = HttpClient::open(base_url, false)?;
    let manifest_bytes = client.get_bytes(&info.manifest_path, MAX_HTTP_RESPONSE_BYTES)?;
    let manifest: ReleaseManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| format!("解析更新清单失败：{}", e))?;

    let refs = validate_manifest(&manifest, UPDATE_APP_NAME, UPDATE_PLATFORM, &info.channel)?;
    let total_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();

    let root = staging_root();
    let cache_dir = root.join("cache");
    fs::create_dir_all(&cache_dir).map_err(|e| format!("创建增量缓存目录失败：{}", e))?;

    // 1. Seed chunk cache from existing installed files via identical FastCDC chunking
    for f in &manifest.files {
        if let Ok(local_path) = rel_path_to_local(install_dir, &f.path) {
            if local_path.is_file() {
                if let Ok(file) = File::open(&local_path) {
                    let mut reader = BufReader::new(file);
                    let _ = fastcdc_chunks(&mut reader, |chunk| {
                        let h = sha256_hex(chunk);
                        if let Some(&expected_size) = refs.get(&h) {
                            if chunk.len() == expected_size {
                                let dest = cache_dir.join(&h);
                                if !dest.is_file() {
                                    let _ = atomic_write_file(&dest, chunk);
                                }
                            }
                        }
                        Ok(())
                    });
                }
            }
        }
    }

    // 2. Verify cached chunks or fetch missing blobs over persistent Keep-Alive HTTPS
    let total_chunks = refs.len();
    let mut done_chunks = 0usize;
    let mut downloaded_bytes = 0u64;
    let mut reused_bytes = 0u64;
    on_progress(0, total_chunks, 0, 0, total_bytes);

    let mut ordered_refs: Vec<(&String, &usize)> = refs.iter().collect();
    ordered_refs.sort_by(|a, b| a.0.cmp(b.0));

    for (hash, &expected_len) in ordered_refs {
        let cache_file = cache_dir.join(hash);
        let cache_valid = if let Ok(meta) = fs::metadata(&cache_file) {
            if meta.is_file() && meta.len() == expected_len as u64 {
                fs::read(&cache_file)
                    .map(|b| b.len() == expected_len && sha256_hex(&b) == *hash)
                    .unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };

        if cache_valid {
            reused_bytes = reused_bytes.saturating_add(expected_len as u64);
        } else {
            let blob_path = format!("/v1/blobs/{}", hash);
            let block = client.get_bytes(&blob_path, MAX_CHUNK_SIZE + 64)?;
            if block.len() != expected_len || sha256_hex(&block) != *hash {
                return Err(format!("下载数据块 {} 校验失败，已中止更新", &hash[..12]));
            }
            atomic_write_file(&cache_file, &block)?;
            downloaded_bytes = downloaded_bytes.saturating_add(expected_len as u64);
        }

        done_chunks += 1;
        on_progress(
            done_chunks,
            total_chunks,
            downloaded_bytes,
            reused_bytes,
            total_bytes,
        );
    }

    // 3. Reconstruct every release file in an isolated staging folder and verify full SHA-256
    let stage_dir = root.join(format!(
        "stage-{}-{:08x}",
        manifest.version,
        rand::random::<u32>()
    ));
    fs::create_dir_all(&stage_dir).map_err(|e| format!("创建暂存目录失败：{}", e))?;

    let reconstruct_res: Result<Vec<String>, String> = (|| {
        let mut rel_files = Vec::with_capacity(manifest.files.len());
        for f in &manifest.files {
            let dest = rel_path_to_local(&stage_dir, &f.path)?;
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建子目录失败：{}", e))?;
            }
            let mut out = File::create(&dest).map_err(|e| format!("创建目标文件失败：{}", e))?;
            let mut hasher = Sha256::new();
            let mut written: u64 = 0;
            for part in &f.chunks {
                let block = fs::read(cache_dir.join(&part.sha256))
                    .map_err(|e| format!("读取缓存块失败：{}", e))?;
                if block.len() != part.size {
                    return Err("缓存块大小异常".to_string());
                }
                out.write_all(&block)
                    .map_err(|e| format!("拼装更新文件失败：{}", e))?;
                hasher.update(&block);
                written = written.saturating_add(block.len() as u64);
            }
            out.sync_all().ok();
            let digest = to_lower_hex(&hasher.finalize());
            if written != f.size || digest != f.sha256 {
                return Err(format!("文件 {} 拼装后 SHA-256 校验不匹配", f.path));
            }
            rel_files.push(f.path.clone());
        }
        Ok(rel_files)
    })();

    let files = match reconstruct_res {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(e);
        }
    };

    Ok(StagedUpdate {
        version: manifest.version,
        stage_dir,
        files,
        downloaded_bytes,
        reused_bytes,
        total_bytes,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateApplyJob {
    parent_pid: u32,
    stage_dir: PathBuf,
    install_dir: PathBuf,
    exe_name: String,
    target_version: String,
    files: Vec<String>,
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".pclink_write_probe_{}.tmp", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn find_staged_executable(staged: &StagedUpdate, preferred_exe_name: &str) -> Option<(PathBuf, String)> {
    for rel in &staged.files {
        if let Some(name) = Path::new(rel).file_name().and_then(|n| n.to_str()) {
            if name.eq_ignore_ascii_case(preferred_exe_name) {
                if let Ok(p) = rel_path_to_local(&staged.stage_dir, rel) {
                    if p.is_file() {
                        return Some((p, rel.clone()));
                    }
                }
            }
        }
    }
    for rel in &staged.files {
        if rel.to_ascii_lowercase().ends_with(".exe") {
            if let Ok(p) = rel_path_to_local(&staged.stage_dir, rel) {
                if p.is_file() {
                    return Some((p, rel.clone()));
                }
            }
        }
    }
    None
}

/// Launches the verified staged binary in `--apply-update-job` mode (auto-elevating via UAC
/// only if `install_dir` is protected such as `C:\Program Files\PCLink`), then cleanly exits.
pub fn apply_staged_update_and_exit(
    staged: &StagedUpdate,
    state: &Arc<AppState>,
) -> Result<(), String> {
    let cur_exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{}", e))?;
    let install_dir = cur_exe
        .parent()
        .ok_or_else(|| "无法定位安装目录".to_string())?
        .to_path_buf();
    let cur_exe_name = cur_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pclink.exe")
        .to_string();

    let (staged_exe, relaunch_rel) = find_staged_executable(staged, &cur_exe_name)
        .ok_or_else(|| "更新包中未找到可执行的 pclink.exe".to_string())?;

    let job = UpdateApplyJob {
        parent_pid: std::process::id(),
        stage_dir: staged.stage_dir.clone(),
        install_dir: install_dir.clone(),
        exe_name: relaunch_rel,
        target_version: staged.version.clone(),
        files: staged.files.clone(),
    };

    let job_path = staging_root().join("update-job.json");
    let job_bytes =
        serde_json::to_vec_pretty(&job).map_err(|e| format!("生成更新任务单失败：{}", e))?;
    atomic_write_file(&job_path, &job_bytes)?;

    let writable = dir_is_writable(&install_dir);
    tracing::info!(
        "Launching staged updater {} (writable={}, target=v{})",
        staged_exe.display(),
        writable,
        staged.version
    );

    if writable {
        std::process::Command::new(&staged_exe)
            .arg("--apply-update-job")
            .arg(&job_path)
            .spawn()
            .map_err(|e| format!("启动更新程序失败：{}", e))?;
    } else {
        #[cfg(windows)]
        {
            launch_elevated_updater(&staged_exe, &job_path)?;
        }
        #[cfg(not(windows))]
        {
            return Err("安装目录无写入权限".to_string());
        }
    }

    // Staged helper is running and waiting for our PID; release all hooks & exit cleanly!
    state.request_clean_exit();
    Ok(())
}

#[cfg(windows)]
fn launch_elevated_updater(staged_exe: &Path, job_path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = staged_exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let param_str = format!("--apply-update-job \"{}\"", job_path.display());
    let params: Vec<u16> = std::ffi::OsStr::new(&param_str)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let ok = unsafe {
        let res = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        );
        (res.0 as isize) > 32
    };
    if ok {
        Ok(())
    } else {
        Err("已取消管理员授权，暂未安装更新（点击按钮可重试）".to_string())
    }
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    if pid == 0 || pid == std::process::id() {
        return;
    }
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            if !handle.is_invalid() {
                let _ = WaitForSingleObject(handle, timeout_ms);
                let _ = CloseHandle(handle);
            }
        }
    }
}

#[cfg(not(windows))]
fn wait_for_pid_exit(_pid: u32, _timeout_ms: u32) {}

fn execute_apply_job(job_path: &Path) -> Result<(), String> {
    let raw = fs::read(job_path).map_err(|e| format!("read job: {}", e))?;
    let job: UpdateApplyJob = serde_json::from_slice(&raw).map_err(|e| format!("parse job: {}", e))?;

    // 1. Wait for old PCLink process to exit cleanly and unlock `pclink.exe`
    wait_for_pid_exit(job.parent_pid, 15_000);
    std::thread::sleep(Duration::from_millis(180));

    // 2. Atomically backup & replace all manifest files with retry tolerance (AV scan lock)
    let mut swapped: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let swap_result: Result<(), String> = (|| {
        for rel in &job.files {
            let src = rel_path_to_local(&job.stage_dir, rel)?;
            let dst = rel_path_to_local(&job.install_dir, rel)?;
            if !src.is_file() {
                return Err(format!("missing staged file {}", rel));
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("mkdir: {}", e))?;
            }

            let bak = dst.with_extension(format!(
                "{}.pclink_bak",
                dst.extension().and_then(|s| s.to_str()).unwrap_or("bin")
            ));
            let tmp_new = dst.with_extension(format!(
                "{}.pclink_new",
                dst.extension().and_then(|s| s.to_str()).unwrap_or("bin")
            ));

            let mut last_err = String::new();
            let mut ok = false;
            for _ in 0..40 {
                let _ = fs::remove_file(&tmp_new);
                if let Err(e) = fs::copy(&src, &tmp_new) {
                    last_err = e.to_string();
                    std::thread::sleep(Duration::from_millis(150));
                    continue;
                }

                let mut had_backup = None;
                if dst.exists() {
                    let _ = fs::remove_file(&bak);
                    if let Err(e) = fs::rename(&dst, &bak) {
                        last_err = e.to_string();
                        let _ = fs::remove_file(&tmp_new);
                        std::thread::sleep(Duration::from_millis(150));
                        continue;
                    }
                    had_backup = Some(bak.clone());
                }

                match fs::rename(&tmp_new, &dst) {
                    Ok(()) => {
                        swapped.push((dst.clone(), had_backup));
                        ok = true;
                        break;
                    }
                    Err(e) => {
                        last_err = e.to_string();
                        let _ = fs::remove_file(&tmp_new);
                        if let Some(b) = had_backup {
                            let _ = fs::rename(&b, &dst);
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
            }

            if !ok {
                return Err(format!("replace {} failed: {}", rel, last_err));
            }
        }
        Ok(())
    })();

    if let Err(err) = swap_result {
        // Roll back every replaced file so installation is never left half-updated
        for (dst, maybe_bak) in swapped.into_iter().rev() {
            let _ = fs::remove_file(&dst);
            if let Some(bak) = maybe_bak {
                let _ = fs::rename(&bak, &dst);
            }
        }
        return Err(err);
    }

    // 3. Relaunch updated PCLink cleanly from install_dir with post-update cleanup args
    let target_exe = rel_path_to_local(&job.install_dir, &job.exe_name)?;
    let _ = std::process::Command::new(&target_exe)
        .arg("--allow-relaunch")
        .arg("--updated-from-stage")
        .arg(&job.stage_dir)
        .arg("--updated-version")
        .arg(&job.target_version)
        .spawn();

    Ok(())
}

/// Called at the very beginning of `main()` before single-instance locking or UI startup.
/// Returns `Some(exit_code)` when invoked as the staged self-updater helper.
pub fn maybe_handle_cli_update_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--apply-update-job") {
        let job_path = args.get(pos + 1)?;
        match execute_apply_job(Path::new(job_path)) {
            Ok(()) => return Some(0),
            Err(e) => {
                // Best-effort log to %APPDATA%\PCLink\update-apply-error.log
                if let Some(cfg_dir) = dirs::config_dir() {
                    let _ = fs::write(
                        cfg_dir.join("PCLink").join("update-apply-error.log"),
                        format!("PCLink apply-update failed: {}\n", e),
                    );
                }
                return Some(1);
            }
        }
    }
    None
}

/// Runs post-update cleanup asynchronously when newly launched after an automatic upgrade.
pub fn handle_post_update_cleanup(state: Arc<AppState>) {
    let args: Vec<String> = std::env::args().collect();
    let stage_arg = args
        .iter()
        .position(|a| a == "--updated-from-stage")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let version_arg = args
        .iter()
        .position(|a| a == "--updated-version")
        .and_then(|i| args.get(i + 1))
        .cloned();

    if stage_arg.is_none() && version_arg.is_none() {
        return;
    }

    std::thread::spawn(move || {
        // Give the staged helper process a moment to exit before deleting its executable & folder
        std::thread::sleep(Duration::from_millis(1200));

        if let Some(stage_str) = stage_arg {
            let stage_path = PathBuf::from(&stage_str);
            let expected_root = staging_root();
            if stage_path.starts_with(&expected_root) {
                for _ in 0..8 {
                    if fs::remove_dir_all(&stage_path).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }

        let _ = fs::remove_file(staging_root().join("update-job.json"));

        // Remove leftover `.pclink_bak` backups from install directory
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.file_name()
                            .and_then(|s| s.to_str())
                            .map(|s| s.ends_with(".pclink_bak") || s.ends_with(".pclink_new"))
                            .unwrap_or(false)
                        {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }

        // Prune old cache blobs (> 14 days) to keep AppData clean
        let cache_dir = staging_root().join("cache");
        if let Ok(entries) = fs::read_dir(&cache_dir) {
            let now = SystemTime::now();
            for entry in entries.flatten() {
                let p = entry.path();
                if let Ok(meta) = entry.metadata() {
                    if let Ok(modified) = meta.modified() {
                        if now.duration_since(modified).unwrap_or_default()
                            > Duration::from_secs(14 * 86_400)
                        {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }

        let ver = version_arg.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        state.set_status(format!("PCLink 已自动更新至 v{}", ver));
        state.push_osd(OsdNotification {
            slot: state.config.read().slot,
            target_name: format!("PCLink v{}", ver),
            is_local: true,
            subtitle: "已通过灰度增量更新完成升级".to_string(),
            progress: None,
        });
    });
}

// ============================================================================
// Background UpdateEngine Controller
// ============================================================================

pub struct UpdateEngine {
    state: Arc<AppState>,
    busy: AtomicBool,
}

impl UpdateEngine {
    pub fn start(state: Arc<AppState>) -> Arc<Self> {
        let engine = Arc::new(Self {
            state: Arc::clone(&state),
            busy: AtomicBool::new(false),
        });

        handle_post_update_cleanup(Arc::clone(&state));

        let bg = Arc::clone(&engine);
        std::thread::Builder::new()
            .name("pclink-updater".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(AUTO_CHECK_INITIAL_DELAY_SECS));
                loop {
                    if bg.state.config.read().update.auto_check {
                        bg.check_now(false);
                    }
                    std::thread::sleep(Duration::from_secs(AUTO_CHECK_INTERVAL_SECS));
                }
            })
            .ok();

        engine
    }

    pub fn current_bucket(&self) -> u8 {
        let client_id = self.state.config.read().update.client_id.clone();
        cohort_bucket(UPDATE_APP_NAME, &client_id)
    }

    pub fn check_now(self: &Arc<Self>, manual: bool) {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let this = Arc::clone(self);
        if manual {
            *this.state.update_status.write() = UpdateStatus::Checking;
            this.state.request_ui_repaint();
        }

        std::thread::Builder::new()
            .name("pclink-update-check".into())
            .spawn(move || {
                let (channel, client_id) = {
                    let cfg = this.state.config.read();
                    (cfg.update.channel.clone(), cfg.update.client_id.clone())
                };
                let cur_ver = env!("CARGO_PKG_VERSION");

                match check_for_update_sync(UPDATE_SERVER_BASE_URL, &channel, cur_ver, &client_id) {
                    Ok(status) => {
                        match &status {
                            UpdateStatus::Available(info) => {
                                tracing::info!(
                                    "Gray rollout update available: v{} (channel={}, rollout={}%, bucket={})",
                                    info.version,
                                    info.channel,
                                    info.rollout_percent,
                                    info.bucket
                                );
                                this.state.set_status(format!(
                                    "发现新版本 v{}（灰度 {}%），前往「通用设置」一键增量升级",
                                    info.version, info.rollout_percent
                                ));
                            }
                            UpdateStatus::UpToDate {
                                latest_version,
                                rollout_percent,
                                held_back_by_rollout,
                                ..
                            } if manual => {
                                if *held_back_by_rollout {
                                    this.state.set_status(format!(
                                        "当前已是可用最新版（v{} 正在 {}% 灰度放量中）",
                                        latest_version, rollout_percent
                                    ));
                                } else {
                                    this.state
                                        .set_status(format!("当前 v{} 已是最新版本", cur_ver));
                                }
                            }
                            _ => {}
                        }
                        if manual || matches!(status, UpdateStatus::Available(_)) {
                            *this.state.update_status.write() = status;
                            this.state.request_ui_repaint();
                        }
                    }
                    Err(err) => {
                        tracing::warn!("Update check failed: {}", err);
                        if manual {
                            *this.state.update_status.write() = UpdateStatus::Error(err.clone());
                            this.state.set_status(format!("检查更新失败：{}", err));
                            this.state.request_ui_repaint();
                        }
                    }
                }

                this.busy.store(false, Ordering::SeqCst);
            })
            .ok();
    }

    pub fn download_and_install(self: &Arc<Self>) {
        let current = self.state.update_status.read().clone();
        match current {
            UpdateStatus::ReadyToInstall(staged) => {
                self.trigger_apply(staged);
                return;
            }
            UpdateStatus::Available(info) => {
                if self
                    .busy
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return;
                }
                let this = Arc::clone(self);
                *this.state.update_status.write() = UpdateStatus::Downloading {
                    version: info.version.clone(),
                    done_chunks: 0,
                    total_chunks: 1,
                    downloaded_bytes: 0,
                    reused_bytes: 0,
                    total_bytes: info.total_size,
                };
                this.state.request_ui_repaint();

                std::thread::Builder::new()
                    .name("pclink-update-dl".into())
                    .spawn(move || {
                        let install_dir = std::env::current_exe()
                            .ok()
                            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                            .unwrap_or_else(|| PathBuf::from("."));

                        let ver = info.version.clone();
                        let st_prog = Arc::clone(&this.state);
                        let staged_res = stage_update_sync(
                            UPDATE_SERVER_BASE_URL,
                            &info,
                            &install_dir,
                            |done, total, dl, reused, full| {
                                *st_prog.update_status.write() = UpdateStatus::Downloading {
                                    version: ver.clone(),
                                    done_chunks: done,
                                    total_chunks: total.max(1),
                                    downloaded_bytes: dl,
                                    reused_bytes: reused,
                                    total_bytes: full,
                                };
                                st_prog.request_ui_repaint();
                            },
                        );

                        match staged_res {
                            Ok(staged) => {
                                tracing::info!(
                                    "Staged PCLink v{} (downloaded={}B, reused={}B, full={}B)",
                                    staged.version,
                                    staged.downloaded_bytes,
                                    staged.reused_bytes,
                                    staged.total_bytes
                                );
                                *this.state.update_status.write() =
                                    UpdateStatus::ReadyToInstall(staged.clone());
                                this.state.request_ui_repaint();
                                this.busy.store(false, Ordering::SeqCst);
                                this.trigger_apply(staged);
                            }
                            Err(err) => {
                                tracing::error!("Update staging failed: {}", err);
                                *this.state.update_status.write() =
                                    UpdateStatus::Error(err.clone());
                                this.state.set_status(format!("下载更新失败：{}", err));
                                this.state.request_ui_repaint();
                                this.busy.store(false, Ordering::SeqCst);
                            }
                        }
                    })
                    .ok();
            }
            _ => {}
        }
    }

    fn trigger_apply(&self, staged: StagedUpdate) {
        *self.state.update_status.write() = UpdateStatus::Installing {
            version: staged.version.clone(),
        };
        self.state.set_status(format!("正在安装 PCLink v{} 并重启...", staged.version));
        self.state.request_ui_repaint();

        if let Err(err) = apply_staged_update_and_exit(&staged, &self.state) {
            tracing::warn!("Apply update deferred/failed: {}", err);
            // Keep ReadyToInstall so user never needs to re-download if UAC was cancelled
            *self.state.update_status.write() = UpdateStatus::ReadyToInstall(staged);
            self.state.set_status(err);
            self.state.request_ui_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha256_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Verify streaming update produces identical digest to single-shot
        let mut s = Sha256::new();
        s.update(b"abcdbcdecdef");
        s.update(b"defgefghfghighijhijk");
        s.update(b"ijkljklmklmnlmnomnopnopq");
        assert_eq!(
            to_lower_hex(&s.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn test_cohort_bucket_deterministic_and_range() {
        // Exact golden vectors cross-checked against Python `downloadcenter.protocol.cohort_bucket`
        assert_eq!(cohort_bucket("pclink", "test-client-001"), 36);
        assert_eq!(
            cohort_bucket("pclink", "deadbeef0123456789abcdef01234567"),
            35
        );
    }

    #[test]
    fn test_version_comparison_parity() {
        assert!(is_newer_version("1.6.1", "1.6.0"));
        assert!(is_newer_version("v1.6.10", "1.6.2"));
        assert!(is_newer_version("2.0.0", "1.99.99"));
        assert!(is_newer_version("1.6fix2", "1.6fix"));
        assert!(is_newer_version("1.6fix", "1.6.0"));
        assert!(!is_newer_version("1.6.0", "1.6.0"));
        assert!(!is_newer_version("1.5.9", "1.6.0"));
        assert_eq!(parse_version_key("v1.6.1-beta.1"), (1, 6, 1, 0));
    }

    #[test]
    fn test_safe_path_validation() {
        assert!(validate_safe_rel_path("pclink.exe").is_ok());
        assert!(validate_safe_rel_path("sub/README.md").is_ok());
        assert!(validate_safe_rel_path("../evil.exe").is_err());
        assert!(validate_safe_rel_path("a\\b.exe").is_err());
        assert!(validate_safe_rel_path("/etc/passwd").is_err());
        assert!(validate_safe_rel_path("CON.exe").is_err());
        assert!(validate_safe_rel_path(".update-cache/x").is_err());
    }

    #[test]
    fn test_fastcdc_roundtrip_and_python_parity() {
        // Deterministic 1.5 MiB pseudo-random buffer verified byte-for-byte against Python `downloadcenter.protocol.chunks`
        let mut data = Vec::with_capacity(1_500_000);
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..1_500_000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            data.push((x >> 33) as u8);
        }
        let mut reconstructed = Vec::new();
        let mut sizes = Vec::new();
        let mut hashes = Vec::new();
        let mut cursor = std::io::Cursor::new(&data);
        fastcdc_chunks(&mut cursor, |chunk| {
            assert!(chunk.len() <= MAX_CHUNK_SIZE);
            sizes.push(chunk.len());
            hashes.push(sha256_hex(chunk));
            reconstructed.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert_eq!(reconstructed, data);
        assert_eq!(sizes, vec![175399, 890302, 195142, 239157]);
        assert_eq!(
            hashes,
            vec![
                "6e18062ade294711d0ef84ed6555d91da89533edbbcd6b33866cfeac87b9110a",
                "9342fc1ea17ba81893dc99837f18e6047f574a47ef5e62c5a553b740ba1a9fcd",
                "0be7520f7696fe63958837415cb4bdf609925fc7ab0bafe22325b85a30c6fcac",
                "00642c9c2ff60e4bc86d33bf7a8ba7a1f1053c4e8fee317f25b715e231d90a40",
            ]
        );
    }

    #[test]
    fn test_end_to_end_winhttp_check_and_incremental_stage_reuse() {
        use std::io::BufRead;
        use std::net::TcpListener;
        use std::sync::atomic::AtomicU8;

        // 1. Build v1.6.0 binary (1.5 MiB) and v1.6.1 binary (only tail 64 bytes modified -> 3/4 chunks reused!)
        let mut old_bin = Vec::with_capacity(1_500_000);
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..1_500_000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            old_bin.push((x >> 33) as u8);
        }
        let mut new_bin = old_bin.clone();
        for b in new_bin.iter_mut().rev().take(64) {
            *b ^= 0x5A;
        }

        // Chunk v1.6.1 into blobs + manifest
        let mut blobs: HashMap<String, Vec<u8>> = HashMap::new();
        let mut chunks_meta = Vec::new();
        fastcdc_chunks(&mut std::io::Cursor::new(&new_bin), |c| {
            let h = sha256_hex(c);
            chunks_meta.push(ManifestChunk {
                sha256: h.clone(),
                size: c.len(),
            });
            blobs.insert(h, c.to_vec());
            Ok(())
        })
        .unwrap();

        let manifest = ReleaseManifest {
            schema: 1,
            app: "pclink".into(),
            platform: "windows-x64".into(),
            channel: "stable".into(),
            version: "1.6.1".into(),
            sequence: 2,
            notes: "Gray rollout test release".into(),
            rollout_percent: 50,
            files: vec![ManifestFile {
                path: "pclink.exe".into(),
                size: new_bin.len() as u64,
                sha256: sha256_hex(&new_bin),
                chunks: chunks_meta,
                mode: Some(493),
            }],
        };
        let manifest_json = serde_json::to_vec(&manifest).unwrap();
        let total_size = new_bin.len() as u64;

        // Seed simulated install dir with v1.6.0
        let tmp_install = std::env::temp_dir().join(format!("pclink_upd_test_{}", rand::random::<u32>()));
        fs::create_dir_all(&tmp_install).unwrap();
        fs::write(tmp_install.join("pclink.exe"), &old_bin).unwrap();

        // Spin up local HTTP mock DownloadCenter server
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let rollout_pct = Arc::new(AtomicU8::new(10));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let rollout_srv = Arc::clone(&rollout_pct);
        let stop_srv = Arc::clone(&stop_flag);
        let blobs_srv = Arc::new(blobs);
        let manifest_srv = Arc::new(manifest_json);

        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        loop {
                            let mut reader = BufReader::new(&stream);
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                                break;
                            }
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" {
                                    break;
                                }
                            }
                            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                            let (status, ctype, body): (&str, &str, Vec<u8>) =
                                if path.starts_with("/dl/v1/check/pclink/windows-x64/stable") {
                                    let pct = rollout_srv.load(Ordering::Relaxed);
                                    let bucket = 36u8;
                                    let eligible = bucket < pct;
                                    let j = serde_json::json!({
                                        "app": "pclink",
                                        "platform": "windows-x64",
                                        "channel": "stable",
                                        "latest_version": "1.6.1",
                                        "sequence": 2,
                                        "rollout_percent": pct,
                                        "bucket": bucket,
                                        "eligible": eligible,
                                        "has_update": eligible,
                                        "notes": "Gray rollout test release",
                                        "published_at": "2026-11-30T06:00:00Z",
                                        "total_size": total_size,
                                        "files_count": 1,
                                        "manifest_path": "/v1/releases/pclink/windows-x64/stable/latest",
                                        "installer_path": "/v1/installer/pclink/windows-x64/latest"
                                    });
                                    ("200 OK", "application/json", serde_json::to_vec(&j).unwrap())
                                } else if path == "/dl/v1/releases/pclink/windows-x64/stable/latest" {
                                    ("200 OK", "application/json", manifest_srv.as_ref().clone())
                                } else if let Some(hash) = path.strip_prefix("/dl/v1/blobs/") {
                                    if let Some(b) = blobs_srv.get(hash) {
                                        ("200 OK", "application/octet-stream", b.clone())
                                    } else {
                                        ("404 Not Found", "application/json", b"{}".to_vec())
                                    }
                                } else {
                                    ("404 Not Found", "application/json", b"{}".to_vec())
                                };

                            let resp = format!(
                                "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                status,
                                ctype,
                                body.len()
                            );
                            if stream.write_all(resp.as_bytes()).is_err()
                                || stream.write_all(&body).is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let base_url = format!("http://127.0.0.1:{}/dl", port);

        // Case A: 10% rollout -> client bucket #36 MUST be held back cleanly
        let st_hold = check_for_update_sync(&base_url, "stable", "1.6.0", "test-client-001").unwrap();
        match st_hold {
            UpdateStatus::UpToDate {
                held_back_by_rollout,
                rollout_percent,
                bucket,
                ..
            } => {
                assert!(held_back_by_rollout);
                assert_eq!(rollout_percent, 10);
                assert_eq!(bucket, 36);
            }
            other => panic!("Expected held-back UpToDate, got {:?}", other),
        }

        // Case B: Rollout raised to 50% -> client bucket #36 MUST match!
        rollout_pct.store(50, Ordering::Relaxed);
        let st_hit = check_for_update_sync(&base_url, "stable", "1.6.0", "test-client-001").unwrap();
        let info = match st_hit {
            UpdateStatus::Available(i) => i,
            other => panic!("Expected Available, got {:?}", other),
        };
        assert_eq!(info.version, "1.6.1");
        assert_eq!(info.rollout_percent, 50);

        // Case C: Stage incremental update -> verify >= 80% FastCDC local chunk reuse & byte-perfect output!
        let staged = stage_update_sync(&base_url, &info, &tmp_install, |_, _, _, _, _| {}).unwrap();
        assert_eq!(staged.total_bytes, new_bin.len() as u64);
        assert!(
            staged.reused_bytes > 1_200_000,
            "Expected >=1.2MB FastCDC local reuse, got reused={}B downloaded={}B",
            staged.reused_bytes,
            staged.downloaded_bytes
        );
        assert!(
            staged.downloaded_bytes < 300_000,
            "Expected <300KB incremental download, got downloaded={}B",
            staged.downloaded_bytes
        );
        let reconstructed = fs::read(staged.stage_dir.join("pclink.exe")).unwrap();
        assert_eq!(reconstructed, new_bin);

        // Cleanup
        stop_flag.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&staged.stage_dir);
        let _ = fs::remove_dir_all(&tmp_install);
    }

    #[test]
    fn test_manifest_validation_rejects_tampering() {
        let payload = b"hello pclink update";
        let h = sha256_hex(payload);
        let good = ReleaseManifest {
            schema: 1,
            app: "pclink".into(),
            platform: "windows-x64".into(),
            channel: "stable".into(),
            version: "1.6.1".into(),
            sequence: 1,
            notes: "test".into(),
            rollout_percent: 25,
            files: vec![ManifestFile {
                path: "pclink.exe".into(),
                size: payload.len() as u64,
                sha256: h.clone(),
                chunks: vec![ManifestChunk {
                    sha256: h.clone(),
                    size: payload.len(),
                }],
                mode: Some(493),
            }],
        };
        assert!(validate_manifest(&good, "pclink", "windows-x64", "stable").is_ok());

        let mut bad_app = good.clone();
        bad_app.app = "other".into();
        assert!(validate_manifest(&bad_app, "pclink", "windows-x64", "stable").is_err());

        let mut bad_sum = good.clone();
        bad_sum.files[0].size += 1;
        assert!(validate_manifest(&bad_sum, "pclink", "windows-x64", "stable").is_err());
    }
}
