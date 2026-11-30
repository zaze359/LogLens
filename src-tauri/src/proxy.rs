//! Built-in HTTP proxy for **native** (non-WebView) device traffic.
//!
//! WebView CDP sees H5 traffic but never an OkHttp call. This proxy closes that gap
//! without root, without a CA certificate and without changing the app: the desktop
//! listens on its LAN address, `settings put global http_proxy` points the device at it,
//! and every connection becomes a [`NetworkRequest`].
//!
//! What can and cannot be seen on a locked-down Android 15 device:
//!
//! * plain HTTP — full request/response: URL, headers, body, status, timing. The target
//!   apps here declare `cleartextTrafficPermitted=true`, so this is real coverage.
//! * HTTPS — the `CONNECT` target, the TLS **SNI** from the ClientHello, connection
//!   duration and byte counts. The payload stays encrypted: decrypting it would require
//!   a CA the app trusts, which a release build without `debug-overrides` will refuse.
//!
//! Deliberately dependency-free (no TLS stack, no HTTP library): this is a transport
//! relay, not a man-in-the-middle. A failed CONNECT is still recorded as evidence.
//!
//! # One proxy, many consumers
//!
//! There is exactly **one** listener in the process ([`ProxyRuntime`]). Two features use it:
//!
//! * a device capture **binds a route** (serial + source IP) and, separately, configures the
//!   phone's proxy through [`ProxyGuard`]. "Start capture" on a device is that configuration
//!   step, not a second proxy;
//! * the standalone "代理" page shows the sources that are **not** a bound device.
//!
//! Never add a second `bind`: two listeners raced for port 18999 and the loser silently fell
//! back to an ephemeral port, which showed up as "代理 18999 / 采集端点 52523" and cost a long
//! debugging session. Routing is strict — an address belongs to a device or to the unnamed
//! group, never to "whichever device happens to be attached".

use crate::adb;
use crate::cdp::hms_from_wall_time;
use crate::netcapture::{NetworkCaptureStatus, ProxyGuard};
use crate::network::{redact, split_url, HttpHeader, NetworkRequest};
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 仅为展示而保留的响应体上限；转发给设备的字节不受此限制。
/// 64 KB 装不下常见的列表接口响应，JSON 末尾被切掉后既不能格式化也不能当证据；
/// 2 MB 覆盖绝大多数排查场景，同时限制每条请求常驻 WebView 的内存。
const MAX_BODY: usize = 2 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Proxy diagnostics also go to a file: `tauri dev` relays stderr through a pipe, so a
/// session started from an IDE or another shell can hide every `[proxy]` line.
fn proxy_log_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from)?;
    #[cfg(target_os = "macos")]
    let base = std::path::PathBuf::from(std::env::var_os("HOME")?)
        .join("Library/Application Support");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("com.zaze.loglens").join("proxy.log"))
}

fn proxy_log(offset_secs: i32, message: &str) {
    let line = format!("{} {message}\n", hms_from_wall_time(now_millis(), offset_secs));
    let Some(path) = proxy_log_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyCaptureInfo {
    /// Address the device is pointed at, e.g. `172.21.33.28:8899`.
    pub endpoint: String,
    pub device_ip: String,
    pub allowed_sources: String,
}

#[derive(Default)]
struct ProxyBuffer {
    pending: Vec<NetworkRequest>,
    connections: u32,
    finished: bool,
    error: String,
}

/// Read the TLS Server Name Indication out of a ClientHello.
///
/// Layout: TLS record (5) → handshake header (4) → version (2) + random (32) +
/// session id + cipher suites + compression methods → extensions, where extension
/// `0x0000` carries the ServerNameList. Returns None for anything that is not a
/// parseable ClientHello; a proxy must never break traffic because of its own parser.
pub fn parse_sni(data: &[u8]) -> Option<String> {
    if data.len() < 43 || data[0] != 0x16 || data[5] != 0x01 {
        return None;
    }
    let mut p = 43usize; // 5 record + 4 handshake + 2 version + 32 random
    if p > data.len() {
        return None;
    }
    let sid_len = data[p] as usize;
    p += 1 + sid_len;
    if p + 2 > data.len() {
        return None;
    }
    let cipher_len = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
    p += 2 + cipher_len;
    if p >= data.len() {
        return None;
    }
    let compression_len = data[p] as usize;
    p += 1 + compression_len;
    if p + 2 > data.len() {
        return None;
    }
    let extensions_len = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
    p += 2;
    let end = (p + extensions_len).min(data.len());
    while p + 4 <= end {
        let ext_type = u16::from_be_bytes([data[p], data[p + 1]]);
        let ext_len = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
        let body = p + 4;
        if body + ext_len > end {
            break;
        }
        if ext_type == 0x0000 && ext_len >= 5 {
            let mut q = body + 2; // skip ServerNameList length
            while q + 3 <= body + ext_len {
                let name_type = data[q];
                let name_len = u16::from_be_bytes([data[q + 1], data[q + 2]]) as usize;
                q += 3;
                if q + name_len > body + ext_len {
                    break;
                }
                if name_type == 0 {
                    let name = String::from_utf8_lossy(&data[q..q + name_len]).into_owned();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
                q += name_len;
            }
        }
        p = body + ext_len;
    }
    None
}

/// UDP `connect` performs no I/O; it only asks the OS which local address would be
/// used to reach the peer. Pointing it at the device picks the right LAN interface.
///
/// With no peer the answer is *not* automatically the LAN address: a VPN / proxy in TUN
/// mode installs `1/8`, `2/7`, … `128/1` routes through its `utun` device, so "which
/// source would reach 8.8.8.8" returns the tunnel (e.g. `198.18.0.1`) — an address no
/// phone on the LAN can dial back. A tunnel address is therefore rejected and the LAN
/// interface is picked explicitly; see [`lan_address`].
pub fn local_lan_ip(peer: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
    match peer {
        Some(peer) => route_source(peer),
        // A tunnel can still be the only usable path for a peer that lives inside it, so
        // the rejection only applies when the peer is unknown.
        None => route_source(Ipv4Addr::new(8, 8, 8, 8))
            .filter(|ip| !is_tunnel_ip(*ip))
            .or_else(lan_address),
    }
}

fn route_source(peer: Ipv4Addr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    let target = SocketAddr::V4(SocketAddrV4::new(peer, 80));
    socket.connect(target).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(addr) => Some(*addr.ip()),
        _ => None,
    }
}

/// Addresses a VPN / proxy TUN device binds: `198.18.0.0/15` (benchmark range, used by
/// Clash/Surge-style TUN), `198.19.0.0/16` and the CGNAT block `100.64.0.0/10`. They are
/// legitimate local addresses but unreachable from anything outside this machine.
fn is_tunnel_ip(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        || (octets[0] == 100 && (64..128).contains(&octets[1]))
}

pub fn parse_device_ip(text: &str) -> Option<Ipv4Addr> {
    text.lines()
        .flat_map(|line| line.split_whitespace())
        .filter_map(|token| token.split('/').next())
        .find_map(|token| token.parse::<Ipv4Addr>().ok())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

/// A "LAN" address: RFC1918 private ranges only. A public or link-local address on the
/// device is never the one its traffic reaches us from.
fn is_lan_ip(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 10
        || (octets[0] == 172 && (16..32).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
}

/// Pick a LAN address without trusting the default route.
///
/// The default route is not evidence of reachability when a VPN / proxy in TUN mode owns
/// it: it installs `1/8 … 128/1` and then "reaching 8.8.8.8" answers with the tunnel's own
/// address. What a phone can actually dial back is an address in a LAN subnet on a real
/// NIC, so those are enumerated and ranked explicitly.
pub(crate) fn lan_address() -> Option<Ipv4Addr> {
    let mut candidates: Vec<(u8, Ipv4Addr)> = local_ipv4_addresses()
        .into_iter()
        .filter(|ip| is_lan_ip(*ip) && !is_tunnel_ip(*ip) && !ip.is_loopback())
        .map(|ip| (iface_rank(ip), ip))
        .collect();
    // Wi-Fi / Ethernet first, then anything else that looked like a LAN.
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.first().map(|(_, ip)| *ip)
}

/// Rank a LAN address by how likely a device on the same network can reach it.
///
/// Without the interface name (which the parsers below do keep where available) the
/// private ranges are the honest signal: `192.168/16` and `10/8` are overwhelmingly home /
/// office networks, while a host on an isolated `/30` is almost always a point-to-point
/// link or a tunnel that slipped through.
fn iface_rank(ip: Ipv4Addr) -> u8 {
    let octets = ip.octets();
    match (octets[0], octets[1]) {
        (192, 168) => 3,
        (10, _) => 2,
        (172, b) if (16..32).contains(&b) => 2,
        _ => 1,
    }
}

/// Every IPv4 address bound on this machine.
///
/// Shelling out to the platform tool keeps the app dependency-free (the crate has no
/// socket-address listing crate) and is only ever used to *suggest* an endpoint the user
/// can read and override.
fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    #[cfg(target_os = "windows")]
    let (program, args): (&str, Vec<&str>) = ("ipconfig", vec![]);
    #[cfg(target_os = "macos")]
    let (program, args): (&str, Vec<&str>) = ("ifconfig", vec![]);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let (program, args): (&str, Vec<&str>) = ("ip", vec!["-o", "-f", "inet", "addr", "show"]);

    let Ok(output) = std::process::Command::new(program).args(&args).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_local_ipv4(&text)
}

/// Pull IPv4 addresses out of `ifconfig` / `ipconfig` / `ip -o` output.
///
/// `ifconfig` writes `inet 172.21.32.185 netmask …`; `ipconfig` writes
/// `IPv4 Address. . . : 172.21.32.185`; `ip -o` keeps `inet 172.21.32.185/22`. All three
/// put the address in the token after `inet` / after a `:`.
fn parse_local_ipv4(text: &str) -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let token = if let Some(rest) = trimmed.strip_prefix("IPv4 Address") {
            rest.rsplit(':').next().map(str::trim)
        } else {
            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            tokens
                .iter()
                .position(|t| *t == "inet")
                .and_then(|at| tokens.get(at + 1).copied())
        };
        let Some(raw) = token else { continue };
        let raw = raw.trim_end_matches(|c| c == '\r');
        if let Some(ip) = raw.split('/').next().and_then(|v| v.parse::<Ipv4Addr>().ok()) {
            if !found.contains(&ip) {
                found.push(ip);
            }
        }
    }
    found
}

/// Rank every interface's IPv4 and take the most likely one.
///
/// `wlan0` is the usual name but not the only one — emulators use `eth0`, some ROMs expose
/// `wlan1` / `swlan0`, and tethering moves the address elsewhere. Betting on a single name
/// is how a capture ends up bound to the wrong network.
///
/// Handles both shapes: `ip -o` keeps the interface name on the same line as the address,
/// plain `ip addr` puts the address on an indented line of its own.
fn best_private_ip(text: &str) -> Option<Ipv4Addr> {
    let mut best: Option<(u8, Ipv4Addr)> = None;
    let mut iface = "";
    for line in text.lines() {
        let trimmed = line.trim();
        // `2: wlan0    inet 172.21.33.28/24 ...`  or  `2: wlan0: <BROADCAST,...>`
        let starts_with_index = trimmed.starts_with(|c: char| c.is_ascii_digit());
        if starts_with_index {
            if let Some(name) = trimmed.split(':').nth(1) {
                iface = name.trim();
            }
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let Some(at) = tokens.iter().position(|token| *token == "inet") else {
            continue;
        };
        let Some(addr) = tokens.get(at + 1).and_then(|raw| raw.split('/').next()) else {
            continue;
        };
        let Ok(ip) = addr.parse::<Ipv4Addr>() else {
            continue;
        };
        if ip.is_loopback() || !is_lan_ip(ip) {
            continue;
        }
        let rank = if iface.starts_with("wlan") {
            3
        } else if iface == "lo" || iface.starts_with("dummy") {
            0
        } else {
            2
        };
        if rank > 0 && best.map(|(score, _)| rank > score).unwrap_or(true) {
            best = Some((rank, ip));
        }
    }
    best.map(|(_, ip)| ip)
}

pub fn device_ip(adb_path: &Path, serial: &str) -> Option<Ipv4Addr> {
    // One round trip for every interface, then rank — see `best_private_ip`.
    let all = adb::shell_probe(adb_path, serial, "ip -o -f inet addr show 2>/dev/null");
    if let Some(ip) = best_private_ip(&all) {
        return Some(ip);
    }
    // Older shells without `-o`; the property is also stale on some ROMs, so it is only a
    // last resort and still has to look like a LAN address.
    let plain = adb::shell_probe(adb_path, serial, "ip -f inet addr show");
    if let Some(ip) = best_private_ip(&plain) {
        return Some(ip);
    }
    let prop = adb::shell_probe(adb_path, serial, "getprop dhcp.wlan0.ipaddress");
    parse_device_ip(&prop).filter(|ip| is_lan_ip(*ip))
}

fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as f64
        / 1000.0
}

fn header_pairs(lines: &[&str]) -> Vec<HttpHeader> {
    lines
        .iter()
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| HttpHeader {
            name: k.trim().to_string(),
            value: v.trim().to_string(),
        })
        .filter(|h| !h.name.is_empty())
        .collect()
}

fn header_value(headers: &[HttpHeader], name: &str) -> String {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.clone())
        .unwrap_or_default()
}

fn is_textual(mime: &str) -> bool {
    mime.contains("json") || mime.contains("text") || mime.contains("xml")
        || mime.contains("javascript") || mime.contains("urlencoded")
}

/// Strip chunk framing. Tolerant on purpose: a capture is capped at [`MAX_BODY`], so the
/// last chunk can be cut in half — the chunks that arrived intact are still worth showing.
fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while cursor < body.len() {
        let Some(rel) = body[cursor..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = String::from_utf8_lossy(&body[cursor..cursor + rel]).into_owned();
        // `1a; ext=…` — chunk extensions are legal, the size is before the semicolon.
        let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
        else {
            break;
        };
        if size == 0 {
            break;
        }
        cursor += rel + 2;
        let take = size.min(body.len().saturating_sub(cursor));
        if take == 0 {
            break;
        }
        out.extend_from_slice(&body[cursor..cursor + take]);
        if take < size {
            break;
        }
        cursor += size + 2; // trailing CRLF
    }
    out
}

/// Drain a decoder. A truncated capture makes the final block fail with `UnexpectedEof`,
/// but the plaintext decoded so far is still useful — partial output beats discarding all.
/// The bool reports that the plaintext exceeded the cap or the decoder ran out of input.
fn inflate<R: Read>(mut decoder: R) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) => return (out, false),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_BODY {
                    out.truncate(MAX_BODY);
                    return (out, true);
                }
            }
            Err(_) if !out.is_empty() => return (out, true),
            Err(_) => return (Vec::new(), true),
        }
    }
}

fn cap(data: Vec<u8>) -> (Vec<u8>, bool) {
    if data.len() > MAX_BODY {
        let mut data = data;
        data.truncate(MAX_BODY);
        (data, true)
    } else {
        (data, false)
    }
}

/// Undo the two transport layers that make a captured body unreadable.
///
/// The proxy records the exact bytes it relays: chunk sizes (`23a\r\n` …) plus whatever
/// `Content-Encoding` the server chose. Shown as text that is pure mojibake — which is what
/// a gzipped JSON reply looked like: the chunk length, then binary. Both layers are removed
/// here for display only; the bytes forwarded to the device are untouched, and a body that
/// still cannot be decoded is returned as-is instead of losing the evidence.
///
/// The bool tells the UI that the text is incomplete: a half JSON cannot be formatted, and
/// silently showing it as if complete is worse than saying so explicitly.
fn decode_body_capped(raw: &[u8], chunked: bool, content_encoding: &str) -> (Vec<u8>, bool) {
    let framed = if chunked { dechunk(raw) } else { raw.to_vec() };
    match content_encoding.trim().to_ascii_lowercase().as_str() {
        "gzip" | "x-gzip" => {
            let (out, truncated) = inflate(GzDecoder::new(&framed[..]));
            if out.is_empty() { cap(framed) } else { (out, truncated) }
        }
        // `deflate` is ambiguous in the wild: zlib-wrapped or raw. Try both.
        "deflate" => {
            let (zlib, zlib_truncated) = inflate(ZlibDecoder::new(&framed[..]));
            if !zlib.is_empty() {
                (zlib, zlib_truncated)
            } else {
                let (raw_deflate, raw_truncated) = inflate(DeflateDecoder::new(&framed[..]));
                if raw_deflate.is_empty() { cap(framed) } else { (raw_deflate, raw_truncated) }
            }
        }
        "br" => {
            let (out, truncated) = inflate(brotli::Decompressor::new(&framed[..], 4096));
            if out.is_empty() { cap(framed) } else { (out, truncated) }
        }
        _ => cap(framed),
    }
}

/// Request bodies are bounded before they are relayed, so no truncation flag is needed.
fn decode_body(raw: &[u8], chunked: bool, content_encoding: &str) -> Vec<u8> {
    decode_body_capped(raw, chunked, content_encoding).0
}

/// The listener is non-blocking so the accept loop can poll `stop`; on macOS/BSD the
/// accepted socket inherits `O_NONBLOCK`, and then the very first `read` of the request
/// head returns `WouldBlock` before the client has written anything. That was reported as
/// a 10s timeout after ~2ms, the connection was closed with zero bytes, and OkHttp showed
/// exactly the reported `unexpected end of stream … limit=0`. Linux does not inherit the
/// flag, which is why the failure only appeared on some runs. Always hand the connection
/// back to blocking mode before anything reads from it.
fn prepare_client(stream: TcpStream) -> Result<TcpStream, String> {
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("恢复阻塞模式失败: {e}"))?;
    Ok(stream)
}

/// Read exactly up to `\r\n\r\n`, one byte at a time. A BufReader would prefetch bytes
/// belonging to the TLS handshake or request body, which breaks CONNECT relaying.
///
/// The error carries how many bytes were already received: zero means a half-open or
/// idle socket that can be dropped silently, while a partial request deserves an
/// explicit answer instead of a zero-byte close.
fn read_head(stream: &mut TcpStream) -> Result<String, (usize, String)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    let mut matched = 0usize;
    const END: &[u8] = b"\r\n\r\n";
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Err((head.len(), "连接在请求头结束前关闭".to_string())),
            Ok(_) => {
                head.push(byte[0]);
                if byte[0] == END[matched] {
                    matched += 1;
                    if matched == END.len() {
                        break;
                    }
                } else {
                    matched = if byte[0] == END[0] { 1 } else { 0 };
                }
                if head.len() > 64 * 1024 {
                    return Err((head.len(), "请求头过大".to_string()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err((head.len(), "读取请求头超时".to_string()))
            }
            Err(e) => return Err((head.len(), format!("读取请求头失败: {e}"))),
        }
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn push_request(shared: &Arc<Mutex<ProxyBuffer>>, request: NetworkRequest) {
    if let Ok(mut buffer) = shared.lock() {
        buffer.pending.push(request);
        buffer.connections += 1;
    }
}

fn make_request(offset_secs: i32, started: f64) -> NetworkRequest {
    let stamp = hms_from_wall_time(started, offset_secs);
    NetworkRequest {
        started_at: stamp.clone(),
        time_key: stamp,
        source: "proxy".to_string(),
        ..Default::default()
    }
}

const MAX_HEAD: usize = 64 * 1024;
const MAX_REQUEST_BODY: usize = 4 * 1024 * 1024;

fn read_proxy_line(stream: &mut TcpStream, max: usize) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .map_err(|e| format!("读取分块行失败: {e}"))?;
        if n == 0 {
            return Err("连接在分块结束前关闭".to_string());
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            return Ok(line);
        }
        if line.len() > max {
            return Err("分块行过长".to_string());
        }
    }
}

fn parse_chunk_size(line: &[u8]) -> Result<usize, String> {
    let end = line.iter().position(|b| *b == b';').unwrap_or(line.len());
    let text = std::str::from_utf8(&line[..end])
        .map_err(|_| "分块大小不是合法 UTF-8".to_string())?
        .trim();
    usize::from_str_radix(text, 16).map_err(|_| format!("非法分块大小: {text}"))
}

/// Read a chunked request body verbatim, including chunk framing and trailers. Keeping
/// the bytes framed lets the upstream parse exactly what the client sent; the alternative
/// (forwarding the header but not the body) leaves the upstream waiting forever.
fn read_chunked_request(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    loop {
        if raw.len() > MAX_REQUEST_BODY {
            return Err("请求体过大".to_string());
        }
        let line = read_proxy_line(stream, 8192)?;
        let size = parse_chunk_size(&line)?;
        raw.extend_from_slice(&line);
        if size == 0 {
            loop {
                let trailer = read_proxy_line(stream, 8192)?;
                raw.extend_from_slice(&trailer);
                if trailer == b"\r\n" || trailer == b"\n" {
                    break;
                }
            }
            return Ok(raw);
        }
        if size > MAX_REQUEST_BODY || raw.len() + size + 2 > MAX_REQUEST_BODY {
            return Err("请求体过大".to_string());
        }
        let mut chunk = vec![0u8; size];
        stream
            .read_exact(&mut chunk)
            .map_err(|e| format!("读取请求体失败: {e}"))?;
        let mut crlf = [0u8; 2];
        stream
            .read_exact(&mut crlf)
            .map_err(|e| format!("读取请求体失败: {e}"))?;
        raw.extend_from_slice(&chunk);
        raw.extend_from_slice(&crlf);
    }
}

fn read_response_head(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .map_err(|e| format!("读取上游响应头失败: {e}"))?;
        if n == 0 {
            return Err(if head.is_empty() {
                "上游未返回任何响应".to_string()
            } else {
                "上游响应头不完整".to_string()
            });
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return Ok(head);
        }
        if head.len() > MAX_HEAD {
            return Err("上游响应头过大".to_string());
        }
    }
}

/// 仅用于展示的响应体副本。超出上限的字节照常转发给设备，只是不再留存；
/// `truncated` 一旦为真就保持为真，UI 据此把半截 JSON 标成不可格式化。
#[derive(Default)]
struct BodyCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

impl BodyCapture {
    fn append(&mut self, bytes: &[u8]) {
        if self.truncated {
            return
        }
        let room = MAX_BODY.saturating_sub(self.bytes.len());
        if bytes.len() > room {
            self.bytes.extend_from_slice(&bytes[..room]);
            self.truncated = true;
        } else {
            self.bytes.extend_from_slice(bytes);
        }
    }
}

fn relay_exact(
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    mut remaining: usize,
    captured: &mut BodyCapture,
    total: &mut u64,
) -> Result<(), String> {
    let mut buf = [0u8; 16 * 1024];
    while remaining > 0 {
        let take = remaining.min(buf.len());
        upstream
            .read_exact(&mut buf[..take])
            .map_err(|e| format!("读取上游响应体失败: {e}"))?;
        client
            .write_all(&buf[..take])
            .map_err(|e| format!("回写客户端失败: {e}"))?;
        captured.append(&buf[..take]);
        *total += take as u64;
        remaining -= take;
    }
    Ok(())
}

fn relay_chunked(
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    captured: &mut BodyCapture,
    total: &mut u64,
) -> Result<(), String> {
    loop {
        let line = read_proxy_line(upstream, 8192)?;
        let size = parse_chunk_size(&line)?;
        client
            .write_all(&line)
            .map_err(|e| format!("回写客户端失败: {e}"))?;
        captured.append(&line);
        *total += line.len() as u64;
        if size == 0 {
            loop {
                let trailer = read_proxy_line(upstream, 8192)?;
                client
                    .write_all(&trailer)
                    .map_err(|e| format!("回写客户端失败: {e}"))?;
                captured.append(&trailer);
                *total += trailer.len() as u64;
                if trailer == b"\r\n" || trailer == b"\n" {
                    return Ok(());
                }
            }
        }
        let mut remaining = size;
        let mut buf = [0u8; 16 * 1024];
        while remaining > 0 {
            let take = remaining.min(buf.len());
            upstream
                .read_exact(&mut buf[..take])
                .map_err(|e| format!("读取上游响应体失败: {e}"))?;
            client
                .write_all(&buf[..take])
                .map_err(|e| format!("回写客户端失败: {e}"))?;
            captured.append(&buf[..take]);
            *total += take as u64;
            remaining -= take;
        }
        let mut crlf = [0u8; 2];
        upstream
            .read_exact(&mut crlf)
            .map_err(|e| format!("读取上游响应体失败: {e}"))?;
        client
            .write_all(&crlf)
            .map_err(|e| format!("回写客户端失败: {e}"))?;
        captured.append(&crlf);
        *total += 2;
    }
}

fn relay_until_eof(
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    captured: &mut BodyCapture,
    total: &mut u64,
) -> Result<(), String> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match upstream.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                client
                    .write_all(&buf[..n])
                    .map_err(|e| format!("回写客户端失败: {e}"))?;
                captured.append(&buf[..n]);
                *total += n as u64;
            }
            Err(e) => return Err(format!("读取上游响应体失败: {e}")),
        }
    }
}

/// A proxy that cannot get an upstream response must say so. Closing the client socket
/// with zero bytes makes OkHttp report `unexpected end of stream`, which looks like a
/// client bug and hides the real upstream failure.
fn write_gateway_error(client: &mut TcpStream, reason: &str) {
    write_error_response(
        client,
        "502 Bad Gateway",
        &format!("代理无法从上游取得响应: {reason}"),
    );
}

/// Malformed request / unreadable request body: still answer, so the device sees the
/// proxy's reason instead of a bare EOF.
fn write_bad_request(client: &mut TcpStream, reason: &str) {
    write_error_response(
        client,
        "400 Bad Request",
        &format!("代理无法解析请求: {reason}"),
    );
}

fn write_error_response(client: &mut TcpStream, status: &str, message: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        message.len()
    );
    let _ = client.write_all(head.as_bytes());
    let _ = client.write_all(message.as_bytes());
    let _ = client.flush();
}

/// Plain HTTP: parse, forward unchanged in origin-form, return the real response to the
/// client, and record both directions. The upstream request asks for `Connection: close`,
/// but the response is framed by its own headers (`Content-Length` / chunked / EOF) instead
/// of waiting for the socket to close: a server is allowed to keep the connection alive
/// regardless of what we asked, and blocking on EOF turns that into a 20s stall.
fn handle_http(
    mut client: TcpStream,
    request_line: &str,
    head_lines: &[&str],
    shared: &Arc<Mutex<ProxyBuffer>>,
    offset_secs: i32,
) -> Result<(), String> {
    let started = now_millis();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let headers = header_pairs(head_lines);
    let transfer_encoding = header_value(&headers, "transfer-encoding").to_ascii_lowercase();
    let chunked_request = transfer_encoding.contains("chunked");
    let content_length: usize = header_value(&headers, "content-length")
        .parse()
        .unwrap_or(0)
        .min(MAX_REQUEST_BODY);
    let expects_continue = header_value(&headers, "expect")
        .to_ascii_lowercase()
        .contains("100-continue");
    if expects_continue {
        client
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|e| format!("回复 100 Continue 失败: {e}"))?;
    }
    let body = if chunked_request {
        match read_chunked_request(&mut client) {
            Ok(body) => body,
            Err(e) => {
                write_bad_request(&mut client, &e);
                return Err(e);
            }
        }
    } else {
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            if let Err(e) = client.read_exact(&mut body) {
                let reason = format!("读取请求体失败: {e}");
                write_bad_request(&mut client, &reason);
                return Err(reason);
            }
        }
        body
    };

    let (scheme, host_port, path) = if target.starts_with("http://") || target.starts_with("https://") {
        let (s, h, p) = split_url(&target);
        (s, h, p)
    } else {
        ("http".to_string(), header_value(&headers, "host"), target.clone())
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(80)),
        None => (host_port.clone(), 80),
    };
    if host.is_empty() {
        let reason = "请求缺少 Host".to_string();
        write_bad_request(&mut client, &reason);
        return Err(reason);
    }

    let mut upstream = match TcpStream::connect((host.as_str(), port)) {
        Ok(stream) => stream,
        Err(e) => {
            let reason = format!("连接 {host}:{port} 失败: {e}");
            write_gateway_error(&mut client, &reason);
            return Err(reason);
        }
    };
    upstream.set_read_timeout(Some(Duration::from_secs(20))).ok();
    upstream.set_write_timeout(Some(Duration::from_secs(10))).ok();

    let mut forward = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for h in &headers {
        let lower = h.name.to_ascii_lowercase();
        if lower == "host"
            || lower == "connection"
            || lower == "expect"
            || lower.starts_with("proxy-")
            || lower == "content-length"
        {
            continue;
        }
        forward.push_str(&format!("{}: {}\r\n", h.name, h.value));
    }
    if !chunked_request && !body.is_empty() {
        forward.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    forward.push_str("\r\n");
    if let Err(e) = upstream
        .write_all(forward.as_bytes())
        .and_then(|_| upstream.write_all(&body))
    {
        let reason = format!("转发请求失败: {e}");
        write_gateway_error(&mut client, &reason);
        return Err(reason);
    }

    let response_head = match read_response_head(&mut upstream) {
        Ok(head) => head,
        Err(e) => {
            write_gateway_error(&mut client, &e);
            return Err(e);
        }
    };
    let head_text = String::from_utf8_lossy(&response_head[..response_head.len() - 4]);
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    if !status_line.starts_with("HTTP/") {
        let reason = format!("上游返回了非法状态行: {status_line}");
        write_gateway_error(&mut client, &reason);
        return Err(reason);
    }
    let status_parts: Vec<&str> = status_line.splitn(3, ' ').collect();
    let status = status_parts.get(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let status_text = status_parts.get(2).unwrap_or(&"").to_string();
    proxy_log(offset_secs, &format!("{request_line}: 上游 {status}"));
    let response_headers = header_pairs(&lines.filter(|l| !l.is_empty()).collect::<Vec<_>>());
    let mime = header_value(&response_headers, "content-type");
    let chunked_response = header_value(&response_headers, "transfer-encoding")
        .to_ascii_lowercase()
        .contains("chunked");
    let response_length = header_value(&response_headers, "content-length")
        .parse::<usize>()
        .ok();
    let no_body = method.eq_ignore_ascii_case("HEAD")
        || status == 204
        || status == 304
        || (100..200).contains(&status);

    // Rebuild the response head: the body is framed below, and the downstream socket is
    // closed after this exchange, so the client must be told `Connection: close` even if
    // the upstream kept its own connection alive.
    let mut out = Vec::new();
    out.extend_from_slice(status_line.as_bytes());
    out.extend_from_slice(b"\r\n");
    for h in &response_headers {
        let lower = h.name.to_ascii_lowercase();
        if lower == "connection" || lower == "keep-alive" || lower == "proxy-connection" {
            continue;
        }
        out.extend_from_slice(format!("{}: {}\r\n", h.name, h.value).as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    if let Err(e) = client.write_all(&out) {
        let reason = format!("回写客户端失败: {e}");
        proxy_log(offset_secs, &format!("{request_line}: {reason}"));
        return Err(reason);
    }
    proxy_log(
        offset_secs,
        &format!("{request_line}: 已回写响应头 {} 字节", out.len()),
    );

    let mut captured = BodyCapture::default();
    let mut total = 0u64;
    if !no_body {
        if chunked_response {
            relay_chunked(&mut upstream, &mut client, &mut captured, &mut total)?;
        } else if let Some(length) = response_length {
            relay_exact(&mut upstream, &mut client, length, &mut captured, &mut total)?;
        } else {
            relay_until_eof(&mut upstream, &mut client, &mut captured, &mut total)?;
        }
    }
    let _ = client.flush();
    proxy_log(
        offset_secs,
        &format!("{request_line}: 响应体 {total} 字节，关闭连接"),
    );

    let url = if target.starts_with("http") {
        target.clone()
    } else {
        format!("http://{host_port}{path}")
    };
    let mut request = make_request(offset_secs, started);
    request.method = method;
    request.url = url;
    request.host = host;
    request.path = path;
    request.scheme = scheme;
    request.status = status;
    request.status_text = status_text;
    request.mime_type = mime.clone();
    request.request_size = body.len() as u64;
    request.response_size = total;
    request.request_headers = headers;
    request.response_headers = response_headers;
    if is_textual(&mime) {
        // Decode for display only: `Transfer-Encoding` and `Content-Encoding` are stripped
        // from the captured copy, never from the relayed stream.
        let request_encoding = header_value(&request.request_headers, "content-encoding");
        let response_encoding = header_value(&request.response_headers, "content-encoding");
        let request_body = decode_body(&body, chunked_request, &request_encoding);
        let (response_body, decode_truncated) =
            decode_body_capped(&captured.bytes, chunked_response, &response_encoding);
        request.request_body = String::from_utf8_lossy(&request_body).into_owned();
        request.response_body = String::from_utf8_lossy(&response_body).into_owned();
        request.response_truncated = captured.truncated || decode_truncated;
    }
    request.duration_ms = ((now_millis() - started).max(0.0) * 1000.0) as u32;
    redact(&mut request);
    push_request(shared, request);
    Ok(())
}

fn relay(
    mut from: TcpStream,
    mut to: TcpStream,
    counter: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    sni_slot: Option<Arc<Mutex<Option<String>>>>,
) {
    from.set_read_timeout(Some(READ_TIMEOUT)).ok();
    to.set_write_timeout(Some(Duration::from_secs(2))).ok();
    let mut buf = [0u8; 16 * 1024];
    let mut first = true;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if first {
                    if let Some(slot) = &sni_slot {
                        if let Some(name) = parse_sni(&buf[..n]) {
                            if let Ok(mut guard) = slot.lock() {
                                *guard = Some(name);
                            }
                        }
                    }
                    first = false;
                }
                counter.fetch_add(n as u64, Ordering::Relaxed);
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// HTTPS: establish the tunnel, relay bytes in both directions, and record the domain
/// from CONNECT plus the TLS SNI. Nothing here attempts to decrypt application data.
fn handle_connect(
    mut client: TcpStream,
    request_line: &str,
    head_lines: &[&str],
    shared: &Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
    offset_secs: i32,
) -> Result<(), String> {
    let started = now_millis();
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let (host, port) = match target.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(443)),
        None => (target.to_string(), 443),
    };
    if host.is_empty() {
        return Err("CONNECT 缺少目标主机".to_string());
    }
    let upstream = TcpStream::connect((host.as_str(), port))
        .map_err(|e| format!("连接 {host}:{port} 失败: {e}"))?;
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .map_err(|e| format!("回复 CONNECT 失败: {e}"))?;

    let up_bytes = Arc::new(AtomicU64::new(0));
    let down_bytes = Arc::new(AtomicU64::new(0));
    let sni_slot = Arc::new(Mutex::new(None::<String>));
    let client_read = client.try_clone().map_err(|e| e.to_string())?;
    let upstream_write = upstream.try_clone().map_err(|e| e.to_string())?;
    let upstream_read = upstream.try_clone().map_err(|e| e.to_string())?;

    let a = std::thread::spawn({
        let up = up_bytes.clone();
        let stop = stop.clone();
        let sni = sni_slot.clone();
        move || relay(client_read, upstream_write, up, stop, Some(sni))
    });
    let b = std::thread::spawn({
        let down = down_bytes.clone();
        let stop = stop.clone();
        move || relay(upstream_read, client, down, stop, None)
    });
    let _ = a.join();
    let _ = b.join();

    let sni = sni_slot.lock().ok().and_then(|v| v.clone()).unwrap_or_default();
    let mut request = make_request(offset_secs, started);
    request.method = "CONNECT".to_string();
    request.url = format!("https://{host}/");
    request.host = host.clone();
    request.path = "/".to_string();
    request.scheme = "https".to_string();
    request.status_text = if sni.is_empty() {
        "HTTPS 隧道（未解密）".to_string()
    } else {
        format!("HTTPS 隧道 · SNI {sni}")
    };
    request.mime_type = "application/octet-stream".to_string();
    request.duration_ms = ((now_millis() - started).max(0.0) * 1000.0) as u32;
    request.request_size = up_bytes.load(Ordering::Relaxed);
    request.response_size = down_bytes.load(Ordering::Relaxed);
    request.request_headers = header_pairs(head_lines);
    redact(&mut request);
    push_request(shared, request);
    Ok(())
}

fn handle_connection(
    mut client: TcpStream,
    source: &str,
    shared: Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
    offset_secs: i32,
) {
    proxy_log(offset_secs, &format!("{source}: 连接建立"));
    let head = match read_head(&mut client) {
        Ok(head) => head,
        // Nothing arrived at all: a health check, or an idle pooled socket being closed.
        // Still logged to the file — "connected but never sent a request" is exactly the
        // shape of a stale pooled connection, and it used to leave no trace anywhere.
        Err((0, reason)) => {
            proxy_log(
                offset_secs,
                &format!("{source}: 未收到请求头（0 字节）: {reason}"),
            );
            return;
        }
        // A request started and then stalled. Answer explicitly: closing with zero bytes
        // is what the device reports as `unexpected end of stream`.
        Err((read, reason)) => {
            proxy_log(
                offset_secs,
                &format!("{source}: 请求头不完整（已读 {read} 字节）: {reason}"),
            );
            crate::error_log::flow_echo(
                "proxy.request",
                "请求头不完整",
                &format!("bytes={read} reason={reason}"),
            );
            write_bad_request(&mut client, &reason);
            return;
        }
    };
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("").to_string();
    let rest: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
    if request_line.is_empty() {
        proxy_log(offset_secs, &format!("{source}: 请求行缺失"));
        write_bad_request(&mut client, "请求行缺失");
        return;
    }
    proxy_log(offset_secs, &format!("{source}: {request_line}"));
    let result = if request_line.starts_with("CONNECT ") {
        handle_connect(client, &request_line, &rest, &shared, stop, offset_secs)
    } else {
        handle_http(client, &request_line, &rest, &shared, offset_secs)
    };
    if let Err(reason) = result {
        // A failed connection is evidence, not noise: "the app tried to reach X and the
        // DNS/TLS/connect step failed" is often the whole bug. Record it as a row, and
        // also put it on stderr so a foreground `tauri dev` session shows the exact stage.
        crate::error_log::flow_echo("proxy.request", "上游请求失败", &reason);
        proxy_log(offset_secs, &format!("{request_line}: 失败 {reason}"));
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let (scheme, host, path) = if target.contains("://") {
            split_url(&target)
        } else {
            ("http".to_string(), target.clone(), target.clone())
        };
        let mut request = make_request(offset_secs, now_millis());
        request.method = method;
        request.url = target;
        request.host = host;
        request.path = path;
        request.scheme = scheme;
        request.error = reason;
        redact(&mut request);
        push_request(&shared, request);
    }
}

/// Bind the LAN-side listener, treating `port` as a *preference* rather than a demand.
///
/// A fixed port is a single global resource, but captures are per device: a capture left
/// running for a phone that was unplugged, a second phone, or any unrelated app on the
/// same number makes every later start fail with `Address already in use`. Nothing in the
/// proxy actually needs a predictable number — the device is told the real endpoint
/// afterwards through [`bound_endpoint`] — so on a conflict we let the OS pick one instead
/// of refusing to capture.
fn bind_listener(lan: Ipv4Addr, port: u16) -> Result<TcpListener, String> {
    match TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(lan, port))) {
        Ok(listener) => Ok(listener),
        Err(e) if port != 0 && e.kind() == std::io::ErrorKind::AddrInUse => {
            let listener =
                TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(lan, 0))).map_err(|fallback| {
                    format!("无法监听 {lan}:{port}（{e}），改用系统分配端口也失败: {fallback}")
                })?;
            let actual = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
            crate::error_log::flow_echo(
                "proxy.listen",
                "端口占用，改用系统分配端口",
                &format!("lan={lan} preferred={port} actual={actual} error={e}"),
            );
            Ok(listener)
        }
        Err(e) => Err(format!("无法监听 {lan}:{port}: {e}")),
    }
}

/// Translate a bound listener into the endpoint the device must be told about.
/// With `port = 0` the OS picks a free port, so using the *requested* port would point
/// the device at `:0` and black-hole every request.
fn bound_endpoint(listener: &TcpListener, lan: Ipv4Addr) -> Result<(u16, String), String> {
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取监听地址失败: {e}"))?
        .port();
    Ok((port, format!("{lan}:{port}")))
}

/// One device as seen by the shared listener: the address it connects from, the session it
/// feeds, and the flag that stops its in-flight connections.
pub(crate) struct Route {
    serial: String,
    /// `None` when adb could not tell us the address. The binding is then learned from the
    /// first connection rather than guessed — see [`route_for`].
    ip: Option<Ipv4Addr>,
    offset_secs: i32,
    shared: Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
}

/// Pick the device a connection belongs to.
///
/// Routing is deliberately **strict**: a connection belongs to a device only when its source
/// address is one that device was registered with. Anything else is an unnamed source
/// (the standalone page).
///
/// There used to be an "only one device, so claim every source" fallback, for phones whose
/// address adb could not read. It is gone on purpose: with a general proxy on the same
/// listener, that fallback would fold an unrelated client's traffic into the one attached
/// device's table. A device whose address is unknown now shows its traffic on the standalone
/// page, which is honest and visible, instead of mixing sources silently.
fn route_for(routes: &[Route], source: IpAddr) -> Option<&Route> {
    let IpAddr::V4(source) = source else {
        return None;
    };
    routes.iter().find(|r| r.ip == Some(source))
}

/// The running socket, kept apart from the routing table so the accept loop never has to
/// touch the hub's own locks.
struct Listener {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    endpoint: String,
    lan: Ipv4Addr,
}

impl Listener {
    fn shutdown(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// A client of the shared proxy that is not bound to any device.
///
/// This is what the standalone proxy page shows: every source that connects to the
/// listener without being a registered device, grouped by address.
#[derive(Default)]
pub(crate) struct UnnamedSource {
    shared: Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
}

/// The proxy: one listener, one routing table, every client.
///
/// Before this existed there were two: a per-device `ProxyHub` and a standalone
/// `ProxyServer`, each with its own `bind`. Whichever started second lost 18999 and fell
/// back to an ephemeral port, so a device was captured on `:52523` while the proxy page
/// advertised `:18999`. One listener removes that whole class of drift: a device is now a
/// *route* on this listener, and configuring a device proxy is a separate concern
/// (`ProxyGuard`).
///
/// Routing is strict: a connection belongs to a device only when its source address is an
/// address that device was registered with. Everything else is an unnamed source. There is
/// deliberately no "only one device, so claim it" fallback — it would mix a stranger's
/// traffic into a device's table.
pub struct ProxyRuntime {
    slot: Mutex<Option<Listener>>,
    /// The shared routing table. The accept thread holds a clone of this `Arc`.
    routes: Arc<Mutex<Vec<Route>>>,
    /// Sources that are not a bound device. Shared with the accept thread, which creates a
    /// buffer the first time an address connects; the UI drains it on the proxy page.
    unnamed: Arc<Mutex<HashMap<Ipv4Addr, UnnamedSource>>>,
}

impl Default for ProxyRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyRuntime {
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            routes: Arc::new(Mutex::new(Vec::new())),
            unnamed: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Ensure the one listener exists, returning the endpoint clients must be pointed at.
    ///
    /// Idempotent and long-lived: once up it stays up (manual stop or process exit only),
    /// so the address shown in the UI never drifts between captures. `preferred_port` is a
    /// preference — a taken port falls back to an OS-chosen one, exactly as before.
    pub fn ensure_listener(&mut self, preferred_port: u16) -> Result<String, String> {
        self.ensure_listener_on(preferred_port)
    }

    /// Same as [`Self::ensure_listener`] but binds a specific interface. Used by tests; the
    /// app always goes through the LAN address so a phone can dial back.
    fn ensure_listener_on(&mut self, preferred_port: u16) -> Result<String, String> {
        let lan = local_lan_ip(None).ok_or_else(|| "无法确定本机局域网地址".to_string())?;
        self.ensure_listener_at(lan, preferred_port)
    }

    fn ensure_listener_at(&mut self, lan: Ipv4Addr, preferred_port: u16) -> Result<String, String> {
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = slot.as_ref() {
            if existing.lan == lan {
                return Ok(existing.endpoint.clone());
            }
            // The LAN address changed (Wi-Fi switch, VPN, another NIC). Nobody dials the old
            // endpoint any more, so rebuild rather than keep serving an unreachable socket.
            if let Some(old) = slot.take() {
                old.shutdown();
            }
        }
        let listener = bind_listener(lan, preferred_port)?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置非阻塞失败: {e}"))?;
        let (port, endpoint) = bound_endpoint(&listener, lan)?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let routes = Arc::clone(&self.routes);
        let unnamed = Arc::clone(&self.unnamed);
        let thread =
            std::thread::spawn(move || run_listener(listener, routes, unnamed, thread_stop));
        crate::error_log::record_flow(
            "proxy.listen",
            "代理监听就绪",
            &format!("endpoint={endpoint} port={port}"),
        );
        *slot = Some(Listener {
            stop,
            thread,
            endpoint: endpoint.clone(),
            lan,
        });
        Ok(endpoint)
    }

    /// Register (or update) a device route. One address, one device: two phones behind the
    /// same NAT would otherwise interleave their rows with no way to tell them apart.
    pub fn bind_device(&self, route: Route) -> Result<(), String> {
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = routes.iter().find(|r| r.serial == route.serial) {
            return Err(format!("设备 {} 已经绑定到本代理", existing.serial));
        }
        if let Some(ip) = route.ip {
            if let Some(existing) = routes.iter().find(|r| r.ip == Some(ip)) {
                return Err(format!(
                    "{ip} 已绑定设备 {}，同一个 IP 只能对应一台设备",
                    existing.serial
                ));
            }
        }
        routes.push(route);
        Ok(())
    }

    /// Remove a device's route. The listener stays up: "stop capturing on this device" must
    /// not disconnect a phone on another device, or the standalone proxy page.
    pub fn unbind_device(&self, serial: &str) -> Option<Route> {
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let index = routes.iter().position(|r| r.serial == serial)?;
        Some(routes.remove(index))
    }

    pub fn endpoint(&self) -> Option<String> {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|listener| listener.endpoint.clone())
    }

    pub fn lan(&self) -> Option<Ipv4Addr> {
        self.slot.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|l| l.lan)
    }

    /// Devices currently bound, as `(serial, ip)`.
    pub fn devices(&self) -> Vec<(String, Option<Ipv4Addr>)> {
        self.routes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|r| (r.serial.clone(), r.ip))
            .collect()
    }

    pub fn running(&self) -> bool {
        self.slot.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }

    /// Drain everything captured by sources that are not a bound device.
    pub fn drain_unnamed(&mut self) -> Vec<NetworkRequest> {
        let mut rows = Vec::new();
        let unnamed = self.unnamed.lock().unwrap_or_else(|p| p.into_inner());
        for (ip, source) in unnamed.iter() {
            let mut buffer = match source.shared.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            for mut request in std::mem::take(&mut buffer.pending) {
                request.device = format!("proxy/{ip}");
                rows.push(request);
            }
        }
        rows.sort_by_key(|r| r.started_at.clone());
        rows
    }

    pub fn unnamed_sources(&self) -> u32 {
        self.unnamed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len() as u32
    }

    pub fn clear_unnamed(&mut self) {
        let mut unnamed = self.unnamed.lock().unwrap_or_else(|p| p.into_inner());
        for source in unnamed.values() {
            source.stop.store(true, Ordering::Relaxed);
        }
        unnamed.clear();
    }

    /// Close the listener and forget every route. Used on shutdown and by the manual stop.
    pub fn shutdown(&mut self) {
        {
            let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
            for route in routes.drain(..) {
                route.stop.store(true, Ordering::Relaxed);
            }
        }
        self.clear_unnamed();
        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(listener) = slot.take() {
            listener.shutdown();
            crate::error_log::record_flow("proxy.listen", "代理监听已关闭", "");
        }
    }
}

/// Return the buffer for an unnamed source, creating it on first contact.
///
/// One buffer per address: the proxy page groups by source, and two clients behind one NAT
/// stay distinguishable because the address they present is already the group key.
fn unnamed_source(
    unnamed: &Arc<Mutex<HashMap<Ipv4Addr, UnnamedSource>>>,
    source: IpAddr,
) -> (Arc<Mutex<ProxyBuffer>>, Arc<AtomicBool>) {
    let IpAddr::V4(ip) = source else {
        // IPv6 clients still get a buffer; they are keyed on the IPv4 form only because the
        // listener is bound to an IPv4 address in practice.
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        return (shared, Arc::new(AtomicBool::new(false)));
    };
    let mut table = unnamed.lock().unwrap_or_else(|p| p.into_inner());
    let entry = table.entry(ip).or_insert_with(|| {
        crate::error_log::record_flow(
            "proxy.route",
            "未绑定来源，归入独立代理",
            &format!("source={ip}"),
        );
        UnnamedSource::default()
    });
    (Arc::clone(&entry.shared), Arc::clone(&entry.stop))
}

/// Accept loop for the shared listener. One thread, one socket, every client.
///
/// Dispatch is strict: a bound device owns the addresses it was registered with, and every
/// other source gets an unnamed buffer created on first contact. Nothing is rejected for
/// being unknown — that is what made the old per-device hub useless for anything but an
/// adb-attached phone.
fn run_listener(
    listener: TcpListener,
    routes: Arc<Mutex<Vec<Route>>>,
    unnamed: Arc<Mutex<HashMap<Ipv4Addr, UnnamedSource>>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let source = peer.ip();
                let (shared, route_stop, offset_secs, serial) = {
                    let table = routes.lock().unwrap_or_else(|p| p.into_inner());
                    let offset = table.first().map(|r| r.offset_secs).unwrap_or(0);
                    let hit = route_for(&table, source).map(|route| {
                        (
                            Arc::clone(&route.shared),
                            Arc::clone(&route.stop),
                            route.offset_secs,
                            route.serial.clone(),
                        )
                    });
                    drop(table);
                    match hit {
                        Some(d) => d,
                        None => {
                            let (shared, flag) = unnamed_source(&unnamed, source);
                            (shared, flag, offset, format!("proxy/{source}"))
                        }
                    }
                };
                let stream = match prepare_client(stream) {
                    Ok(stream) => stream,
                    Err(reason) => {
                        proxy_log(offset_secs, &reason);
                        continue;
                    }
                };
                proxy_log(offset_secs, &format!("路由 {source} → {serial}"));
                std::thread::spawn(move || {
                    handle_connection(stream, &source.to_string(), shared, route_stop, offset_secs)
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(40));
            }
            // A client can vanish between SYN and accept(); that aborts this one
            // connection, not the capture.
            Err(e)
                if e.kind() == std::io::ErrorKind::Interrupted
                    || e.kind() == std::io::ErrorKind::ConnectionAborted
                    || e.kind() == std::io::ErrorKind::ConnectionReset =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            // The listener is gone, so every route is dead. Mark them finished so every UI
            // stops polling a table that will never fill again.
            Err(e) => {
                let table = routes.lock().unwrap_or_else(|p| p.into_inner());
                for route in table.iter() {
                    if let Ok(mut buffer) = route.shared.lock() {
                        if buffer.error.is_empty() {
                            buffer.error = format!("代理监听异常: {e}");
                        }
                        buffer.finished = true;
                    }
                }
                return;
            }
        }
    }
    let table = routes.lock().unwrap_or_else(|p| p.into_inner());
    for route in table.iter() {
        if let Ok(mut buffer) = route.shared.lock() {
            buffer.finished = true;
        }
    }
}

/// One device's membership in the shared proxy.
///
/// The socket belongs to [`ProxyRuntime`]; this handle owns two *separate* things:
///   * a [`Route`] on the shared listener, so that device's traffic is attributed to it;
///   * a [`ProxyGuard`], which writes and clears the device-side proxy setting.
///
/// They are torn down independently on purpose: stopping a capture must clear the phone's
/// proxy without disconnecting any other device, and the listener outlives every capture.
pub struct ProxyCapture {
    session_id: String,
    serial: String,
    info: ProxyCaptureInfo,
    shared: Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
    guard: Option<ProxyGuard>,
    runtime: Arc<Mutex<ProxyRuntime>>,
}

impl ProxyCapture {
    /// Ensure the shared listener exists, register this device on it, then point the device
    /// at that endpoint.
    ///
    /// Order matters twice: the route must exist before the phone is told where to send
    /// traffic, and the device proxy must never be set for an endpoint the runtime does not
    /// serve. A failure at any step leaves both sides clean.
    pub fn start(
        runtime: &Arc<Mutex<ProxyRuntime>>,
        adb_path: &Path,
        serial: &str,
        offset_secs: i32,
        session_id: String,
    ) -> Result<Self, String> {
        // Routing is by source address, but an address we cannot read is not fatal: the
        // route starts unbound and that device's traffic is served as an unnamed source
        // instead of being guessed into another device's table.
        let ip = device_ip(adb_path, serial);
        // The proxy is a feature of its own; starting a device capture only configures that
        // device on top of it. Refusing here (instead of silently opening a listener) is what
        // makes the UI guide the user to "开启代理" first, so the two features never turn into
        // two listeners again.
        let endpoint = {
            let runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
            if !runtime.running() {
                return Err(
                    "还没有开启代理。请先在顶栏点「代理」并开启，再回到这里开始原生接口采集。"
                        .to_string(),
                );
            }
            runtime
                .endpoint()
                .ok_or_else(|| "代理没有在监听，请先在顶栏「代理」里重新开启。".to_string())?
        };
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let route = Route {
            serial: serial.to_string(),
            ip,
            offset_secs,
            shared: Arc::clone(&shared),
            stop: Arc::clone(&stop),
        };
        if let Err(e) = runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .bind_device(route)
        {
            crate::error_log::record_flow(
                "capture.proxy.start",
                "设备绑定失败",
                &format!("id={session_id} serial={serial} error={e}"),
            );
            return Err(e);
        }
        let guard = match ProxyGuard::apply(adb_path, serial, &endpoint) {
            Ok(guard) => guard,
            Err(e) => {
                // The route exists but the phone was not pointed at it. Drop the route, but
                // keep the listener: it is shared and may serve other clients.
                runtime
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .unbind_device(serial);
                crate::error_log::record_flow(
                    "capture.proxy.start",
                    "设备代理设置失败",
                    &format!("id={session_id} serial={serial} endpoint={endpoint} error={e}"),
                );
                return Err(e);
            }
        };
        crate::error_log::record_flow(
            "capture.proxy.start",
            "原生采集已就绪",
            &format!(
                "id={session_id} serial={serial} endpoint={endpoint} device_ip={} source={}",
                ip.map(|v| v.to_string()).unwrap_or_default(),
                match ip {
                    Some(_) => "按来源 IP 分流到本设备",
                    None => "未识别设备 IP，请求将显示在独立代理页",
                }
            ),
        );
        Ok(Self {
            session_id,
            serial: serial.to_string(),
            info: ProxyCaptureInfo {
                endpoint,
                device_ip: ip.map(|addr| addr.to_string()).unwrap_or_default(),
                allowed_sources: match ip {
                    Some(addr) => format!("{addr}（按来源 IP 分流）"),
                    None => "未识别设备 IP：请求会显示在独立代理页".to_string(),
                },
            },
            shared,
            stop,
            guard: Some(guard),
            runtime: Arc::clone(runtime),
        })
    }

    pub fn info(&self) -> ProxyCaptureInfo {
        self.info.clone()
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Drop rows the UI has not polled yet. Without this, clearing the table would be
    /// undone by the next poll, which would push the same history right back.
    pub fn clear(&mut self) {
        if let Ok(mut buffer) = self.shared.lock() {
            buffer.pending.clear();
        }
    }

    pub fn drain(&mut self) -> (Vec<NetworkRequest>, NetworkCaptureStatus) {
        let mut buffer = match self.shared.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let pending = std::mem::take(&mut buffer.pending);
        let status = NetworkCaptureStatus {
            session_id: self.session_id.clone(),
            running: !buffer.finished,
            entry_count: 0,
            events: buffer.connections,
            target: self.info.endpoint.clone(),
            error: buffer.error.clone(),
        };
        (pending, status)
    }

    pub fn stop(&mut self) -> Result<(), String> {
        // Leave the routing table so this device's traffic is no longer attributed to a
        // session nobody polls; the shared listener itself stays up.
        self.stop.store(true, Ordering::Relaxed);
        self.runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unbind_device(&self.serial);
        // Restore unconditionally: leaving the route says nothing about whether the phone
        // still points at us.
        if let Some(mut guard) = self.guard.take() {
            return guard.restore();
        }
        Ok(())
    }
}

impl Drop for ProxyCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // A dropped capture must leave the routing table too, so a device that is no longer
        // polled cannot keep receiving attribution. ProxyGuard::drop restores the device proxy
        // even if stop() was never called.
        self.runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unbind_device(&self.serial);
    }
}

// ---------------------------------------------------------------------------
// Standalone view of the shared proxy
// ---------------------------------------------------------------------------

/// Status of the shared proxy, including the endpoint every client is pointed at.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyServerStatus {
    pub running: bool,
    /// Address clients must be pointed at, e.g. `172.21.32.185:18999`.
    pub endpoint: String,
    pub lan: String,
    pub port: u16,
    /// Distinct unbound source addresses seen (the standalone page's groups).
    pub sources: u32,
    /// Devices currently bound to the same listener.
    pub devices: u32,
    pub error: String,
}

/// Build the status the UI shows for the shared proxy.
pub fn proxy_status(runtime: &ProxyRuntime) -> ProxyServerStatus {
    let endpoint = runtime.endpoint().unwrap_or_default();
    let (lan, port) = match runtime.lan() {
        Some(lan) => (
            lan.to_string(),
            endpoint
                .rsplit_once(':')
                .and_then(|(_, p)| p.parse::<u16>().ok())
                .unwrap_or(0),
        ),
        None => (String::new(), 0),
    };
    ProxyServerStatus {
        running: runtime.running(),
        endpoint,
        lan,
        port,
        sources: runtime.unnamed_sources(),
        devices: runtime.devices().len() as u32,
        error: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_request_port_reports_the_actual_bound_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, endpoint) = bound_endpoint(&listener, Ipv4Addr::LOCALHOST).unwrap();
        assert_ne!(port, 0, "系统应分配一个真实端口");
        assert_eq!(
            endpoint.parse::<SocketAddr>().unwrap(),
            listener.local_addr().unwrap(),
            "设备必须被告知真正监听的端口，而不是 :0"
        );
    }

    /// The reported bug: a second device could not start a proxy capture because the
    /// first one still held the fixed port. The capture must move to another port instead
    /// of failing, since the device learns the real endpoint from the listener.
    #[test]
    fn a_taken_port_falls_back_instead_of_failing_the_capture() {
        let held = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let taken = held.local_addr().unwrap().port();
        let listener = bind_listener(Ipv4Addr::LOCALHOST, taken).expect("占用时应回退到系统分配端口");
        let bound = listener.local_addr().unwrap().port();
        assert_ne!(bound, taken, "回退后不能仍是那个已被占用的端口");
        assert_ne!(bound, 0, "回退端口必须是真实端口，否则设备无法连上");
        drop(held);
    }

    fn route(serial: &str, ip: [u8; 4]) -> Route {
        Route {
            serial: serial.to_string(),
            ip: Some(Ipv4Addr::from(ip)),
            offset_secs: 0,
            shared: Arc::new(Mutex::new(ProxyBuffer::default())),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A device whose address adb could not read.
    fn unbound_route(serial: &str) -> Route {
        Route {
            ip: None,
            ..route(serial, [0, 0, 0, 0])
        }
    }

    /// R4：严格分流。只有来源地址与绑定设备一致时才归给设备；其它一律是未绑定来源。
    /// 原实现有「只有一台设备就认领所有来源」的兜底，那会把陌生客户端混进设备表格，
    /// 与「设备页只显示自己的请求」直接冲突，已按 PRD 决策移除。
    #[test]
    fn routing_is_strict_so_a_stranger_never_lands_in_a_device_table() {
        let device = Route {
            serial: "07724S000011".to_string(),
            ip: Some(Ipv4Addr::new(192, 168, 1, 20)),
            offset_secs: 0,
            shared: Arc::new(Mutex::new(ProxyBuffer::default())),
            stop: Arc::new(AtomicBool::new(false)),
        };
        // 一台设备在场：只有它自己的地址命中，陌生地址不被认领。
        let only_device = vec![device];
        assert_eq!(
            route_for(&only_device, IpAddr::from([192, 168, 1, 20])).map(|r| r.serial.as_str()),
            Some("07724S000011"),
            "精确命中的设备必须归给该设备"
        );
        assert!(
            route_for(&only_device, IpAddr::from([10, 0, 0, 9])).is_none(),
            "陌生来源不能被单设备兜底认领，否则会混进设备页"
        );

        // 设备 IP 读不到（路由 ip 为 None）：它的流量同样落到未绑定来源，而不是猜给某台设备。
        let unbound = vec![unbound_route("07724S000011")];
        assert!(
            route_for(&unbound, IpAddr::from([192, 168, 1, 20])).is_none(),
            "IP 未知的设备不能认领任意来源"
        );
    }

    /// End to end: a client the hub has never seen connects to a standalone listener and its
    /// request lands in a route created on the fly, not in a 403.
    #[test]
    fn a_standalone_listener_enrolls_an_unknown_source() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });

        let mut runtime = ProxyRuntime::new();
        let endpoint = runtime
            .ensure_listener_at(Ipv4Addr::LOCALHOST, 0)
            .expect("应能开启独立代理");
        let mut client = TcpStream::connect(&endpoint).expect("应能连上独立代理");
        let request = format!(
            "GET http://127.0.0.1:{upstream_port}/standalone HTTP/1.1\r\nHost: 127.0.0.1:{upstream_port}\r\nConnection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        let _ = client.read_to_end(&mut response);
        assert!(
            String::from_utf8_lossy(&response).contains("200 OK"),
            "未绑定的来源必须被服务，而不是 403"
        );

        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = runtime.drain_unnamed();
            if !rows.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(&rows.len(), &1, "独立代理应把这个来源的请求收下来");
        assert_eq!(rows[0].path, "/standalone");
        runtime.shutdown();
        server.join().unwrap();
    }

    /// A completely external client (the system `curl`) through the shared listener: proves
    /// the unnamed-source path end to end, not just an in-process socket pair.
    #[test]
    fn a_real_curl_client_is_served_by_the_shared_proxy() {
        if std::process::Command::new("curl").arg("--version").output().is_err() {
            return;
        }
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                )
                .unwrap();
        });

        let mut runtime = ProxyRuntime::new();
        let endpoint = runtime.ensure_listener_at(Ipv4Addr::LOCALHOST, 0).unwrap();
        let output = std::process::Command::new("curl")
            .arg("-sS")
            // 清掉环境里的 NO_PROXY：CI / 开发机常把 127.0.0.1 放进去，curl 会绕过
            // 这里显式指定的 -x，请求直连上游，代理一行都收不到（与本测试目的相反）。
            .arg("--noproxy")
            .arg("")
            .arg("--max-time")
            .arg("10")
            .arg("-x")
            .arg(&endpoint)
            .arg(format!("http://127.0.0.1:{upstream_port}/via-curl"))
            .output()
            .expect("应能执行 curl");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("true"), "curl 应拿到上游响应，实际: {stdout}");

        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = runtime.drain_unnamed();
            if !rows.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(rows.len(), 1, "curl 的请求应被收下来");
        assert_eq!(rows[0].path, "/via-curl");
        runtime.shutdown();
        server.join().unwrap();
    }

    /// R1: one listener, period. A device joining does not open a second socket — it adds a
    /// route — so a device capture and the standalone page always advertise the same address.
    /// This is the regression behind "代理 18999 / 采集端点 52523".
    #[test]
    fn one_listener_is_shared_by_every_device() {
        let mut runtime = ProxyRuntime::new();
        let lan = Ipv4Addr::LOCALHOST;
        let first = runtime.ensure_listener_at(lan, 0).expect("应能开启监听");
        let second = runtime.ensure_listener_at(lan, 0).expect("应复用同一个监听");
        assert_eq!(first, second, "第二次必须返回同一个 endpoint，而不是新开一个");

        runtime.bind_device(route("SERIAL-A", [192, 168, 1, 20])).unwrap();
        runtime
            .bind_device(route("SERIAL-B", [192, 168, 1, 21]))
            .unwrap();
        assert_eq!(runtime.devices().len(), 2);
        assert_eq!(
            runtime.endpoint().as_deref(),
            Some(first.as_str()),
            "绑定设备不能改变 endpoint"
        );
        runtime.shutdown();
    }

    /// 代理是独立功能：用户还没开代理就点「开始原生采集」时，必须被挡下并引导去开，
    /// 而不是由设备采集偷偷拉起一个监听（那正是双监听/端口漂移的根源）。
    #[test]
    fn a_device_capture_is_refused_until_the_proxy_is_started() {
        let runtime = Arc::new(Mutex::new(ProxyRuntime::new()));
        let adb_path = adb::locate().unwrap_or_else(|| std::path::PathBuf::from("/nonexistent/adb"));
        let err = ProxyCapture::start(&runtime, &adb_path, "NO_SUCH_DEVICE", 0, "test".into())
            .err()
            .expect("代理未开启时必须拒绝");
        assert!(
            err.contains("代理"),
            "错误要引导用户先去开启代理，实际: {err}"
        );
        assert!(
            !runtime.lock().unwrap().running(),
            "被拒绝的尝试不能顺手把监听打开"
        );
    }

    /// R3 + PRD「监听器常驻」: closing a device's capture unbinds its route and leaves the
    /// listener — and every other route — untouched.
    #[test]
    fn unbinding_a_device_keeps_the_listener_and_other_devices() {
        let mut runtime = ProxyRuntime::new();
        let lan = Ipv4Addr::LOCALHOST;
        let endpoint = runtime.ensure_listener_at(lan, 0).unwrap();
        runtime.bind_device(route("SERIAL-A", [192, 168, 1, 20])).unwrap();
        runtime
            .bind_device(route("SERIAL-B", [192, 168, 1, 21]))
            .unwrap();

        runtime.unbind_device("SERIAL-A");
        assert!(runtime.running(), "关闭一台设备不能关掉共享监听");
        assert_eq!(runtime.devices().len(), 1, "另一台设备的绑定要保留");
        assert_eq!(runtime.endpoint().as_deref(), Some(endpoint.as_str()));

        runtime.unbind_device("SERIAL-B");
        assert!(
            runtime.running(),
            "全部设备解除绑定后监听仍然常驻，端口不会漂移"
        );
        // 用运行时状态判断，而不是重新 bind：测试并行跑时那个端口可能正被别的用例
        // 使用或处于 TIME_WAIT，bind 断言会偶发失败（曾出现过一次）。
        assert!(runtime.running(), "解绑设备后监听必须仍在");
        runtime.shutdown();
        assert!(!runtime.running(), "显式 shutdown 后监听应关闭");
        assert_eq!(runtime.endpoint(), None, "关闭后不再对外宣告端点");
    }

    #[test]
    fn one_address_belongs_to_one_device() {
        let mut runtime = ProxyRuntime::new();
        runtime
            .ensure_listener_at(Ipv4Addr::LOCALHOST, 0)
            .unwrap();
        runtime.bind_device(route("SERIAL-A", [192, 168, 1, 20])).unwrap();
        // Same IP, different serial: the second one could never tell its rows apart.
        let err = runtime
            .bind_device(route("SERIAL-B", [192, 168, 1, 20]))
            .expect_err("同一个 IP 不能绑定两台设备");
        assert!(err.contains("192.168.1.20"), "错误里应说明是哪个 IP：{err}");
        runtime.shutdown();
    }

    #[test]
    fn a_connection_is_attributed_by_its_source_address() {
        let two = vec![
            route("SERIAL-A", [192, 168, 1, 20]),
            route("SERIAL-B", [192, 168, 1, 21]),
        ];

        let hit = route_for(&two, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 21)))
            .expect("应按来源 IP 命中第二台设备");
        assert_eq!(hit.serial, "SERIAL-B");

        // An unregistered address must not be guessed at while several devices are bound.
        assert!(route_for(&two, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))).is_none());
        assert!(route_for(&two, IpAddr::V4(Ipv4Addr::LOCALHOST)).is_none());
    }

    /// 行为变更（PRD 决策）：设备地址读不到时，它的流量**不再**被兜底认领，而是归入
    /// 未绑定来源（独立代理页），由 UI 明确提示。原兜底会把陌生客户端混进设备表格。
    #[test]
    fn an_unknown_device_address_never_claims_arbitrary_sources() {
        let unbound = vec![unbound_route("SERIAL-A")];
        assert!(
            route_for(&unbound, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))).is_none(),
            "地址未知的设备不能认领任意来源，否则会串台"
        );

        // Known address but a different source: still not this device's traffic.
        let single = vec![route("SERIAL-A", [192, 168, 1, 20])];
        assert!(
            route_for(&single, IpAddr::V4(Ipv4Addr::LOCALHOST)).is_none(),
            "只有一台设备时也不能认领非本机地址，严格分流"
        );

        // Several devices behave the same way: only exact matches are attributed.
        let mixed = vec![
            route("SERIAL-A", [192, 168, 1, 20]),
            unbound_route("SERIAL-B"),
        ];
        assert!(route_for(&mixed, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))).is_none());
        assert_eq!(
            route_for(&mixed, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)))
                .map(|r| r.serial.as_str()),
            Some("SERIAL-A")
        );
    }

    #[test]
    fn the_device_address_is_read_from_any_interface_not_just_wlan0() {
        // Real output of `ip -o -f inet addr show`, plus the usual noise.
        let emulator = "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever\n\
2: eth0    inet 10.0.2.15/24 brd 10.0.2.255 scope global eth0\\       valid_lft forever\n";
        assert_eq!(best_private_ip(emulator), Some(Ipv4Addr::new(10, 0, 2, 15)));

        // A phone with both Wi-Fi and a tethered interface: Wi-Fi wins.
        let phone = "2: dummy0    inet 192.0.2.1/24 scope global dummy0\n\
3: wlan0    inet 172.21.33.28/24 brd 172.21.33.255 scope global wlan0\n\
4: rndis0    inet 192.168.42.129/24 brd 192.168.42.255 scope global rndis0\n";
        assert_eq!(best_private_ip(phone), Some(Ipv4Addr::new(172, 21, 33, 28)));

        // IPv6-only and loopback-only output must not invent an address.
        assert_eq!(best_private_ip("1: lo    inet 127.0.0.1/8 scope host lo\n"), None);
        assert_eq!(best_private_ip(""), None);
    }

    /// The ignored tests below temporarily own the device-wide proxy. If the desktop
    /// app is already capturing (or the device has a proxy for any other reason),
    /// taking it over would black-hole the user's live traffic: skip instead.
    fn device_proxy_is_free(adb_path: &Path, serial: &str) -> bool {
        let script = crate::netprobe::proxy_settings_script();
        let current = adb::shell_probe(adb_path, serial, &script);
        if crate::netprobe::proxy_from_settings(&current).is_empty() {
            return true;
        }
        eprintln!("跳过：设备已有全局代理（可能有正在进行的采集），本测试不覆盖设备设置");
        false
    }

    /// A minimal TLS ClientHello carrying `api.example.com` as SNI.
    fn client_hello(host: &str) -> Vec<u8> {
        let mut name = vec![0u8, 0, 0];
        name[1..3].copy_from_slice(&(host.len() as u16).to_be_bytes());
        name.extend_from_slice(host.as_bytes());
        let mut list = vec![0u8, 0];
        list[0..2].copy_from_slice(&(name.len() as u16).to_be_bytes());
        list.extend_from_slice(&name);
        let mut ext = vec![0u8, 0, 0, 0];
        ext[2..4].copy_from_slice(&(list.len() as u16).to_be_bytes());
        ext.extend_from_slice(&list);

        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[0u8; 32]); // random
        body.push(0); // session id length
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]); // one cipher suite
        body.extend_from_slice(&[0x01, 0x00]); // one compression method
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);

        let mut handshake = vec![0x01, 0, 0, 0];
        handshake[1..4].copy_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        handshake.extend_from_slice(&body);
        let mut record = vec![0x16, 0x03, 0x01, 0, 0];
        record[3..5].copy_from_slice(&(handshake.len() as u16).to_be_bytes());
        record.extend_from_slice(&handshake);
        record
    }

    #[test]
    fn extracts_sni_from_a_client_hello() {
        let hello = client_hello("api.example.com");
        assert_eq!(parse_sni(&hello).as_deref(), Some("api.example.com"));
    }

    #[test]
    fn sni_parser_rejects_non_tls_and_truncated_data() {
        assert_eq!(parse_sni(b"GET / HTTP/1.1\r\n\r\n"), None);
        assert_eq!(parse_sni(&[0x16, 0x03, 0x01]), None);
        let mut hello = client_hello("x.cn");
        hello.truncate(50);
        assert_eq!(parse_sni(&hello), None);
    }

    #[test]
    fn parses_device_ip_from_ip_addr_output() {
        let text = "    inet 172.21.32.224/22 brd 172.21.35.255 scope global wlan0\n";
        assert_eq!(parse_device_ip(text), Some(Ipv4Addr::new(172, 21, 32, 224)));
        assert_eq!(parse_device_ip("    inet 127.0.0.1/8 scope host lo\n"), None);
    }

    #[test]
    fn lan_ip_is_a_real_non_loopback_address() {
        let ip = local_lan_ip(Some(Ipv4Addr::new(172, 21, 32, 224))).expect("应有本机 LAN 地址");
        assert!(!ip.is_loopback(), "不能把设备代理指向 127.0.0.1");
    }

    /// The reported bug: with a VPN / proxy running in TUN mode the default route belongs
    /// to a `utun` device (`198.18.0.1`), so "the address that reaches 8.8.8.8" is a tunnel
    /// address no phone on the LAN can dial back. Asking for a LAN address must not return
    /// it.
    #[test]
    fn a_tunnel_address_is_never_handed_out_as_the_lan_address() {
        assert!(local_lan_ip(None).map(|ip| !is_tunnel_ip(ip)).unwrap_or(true));
        assert!(is_tunnel_ip(Ipv4Addr::new(198, 18, 0, 1)), "Clash / Surge TUN 网段");
        assert!(is_tunnel_ip(Ipv4Addr::new(198, 19, 0, 1)));
        assert!(is_tunnel_ip(Ipv4Addr::new(100, 100, 0, 1)), "CGNAT 网段");
        // Real LAN addresses must keep working.
        assert!(!is_tunnel_ip(Ipv4Addr::new(172, 21, 32, 185)));
        assert!(!is_tunnel_ip(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(!is_tunnel_ip(Ipv4Addr::new(10, 0, 0, 5)));
    }

    /// Parsing the real `ifconfig` / `ipconfig` / `ip -o` shapes. Without this, an interface
    /// printer that changes shape silently degrades to "no LAN address at all".
    #[test]
    fn local_addresses_are_parsed_from_every_platform_shape() {
        let macos = "en0: flags=8863<UP,BROADCAST>\n\
                     \tinet 172.21.32.185 netmask 0xfffffc00 broadcast 172.21.35.255\n\
                     utun5: flags=8051<UP,POINTOPOINT>\n\
                     \tinet 198.18.0.1 --> 198.18.0.1 netmask 0xfffffffc\n\
                     lo0: flags=8049<UP,LOOPBACK>\n\
                     \tinet 127.0.0.1 netmask 0xff000000\n";
        let addrs = parse_local_ipv4(macos);
        assert!(addrs.contains(&Ipv4Addr::new(172, 21, 32, 185)));
        assert!(addrs.contains(&Ipv4Addr::new(198, 18, 0, 1)));
        assert!(addrs.contains(&Ipv4Addr::new(127, 0, 0, 1)));

        let linux = "2: wlan0    inet 172.21.33.28/22 brd 172.21.35.255 scope global wlan0\n";
        assert_eq!(parse_local_ipv4(linux), vec![Ipv4Addr::new(172, 21, 33, 28)]);

        let windows = "   IPv4 Address. . . . . . . . . . . : 192.168.1.20\r\n\
                       \t  Subnet Mask . . . . . . . . . . . : 255.255.255.0\r\n";
        assert_eq!(parse_local_ipv4(windows), vec![Ipv4Addr::new(192, 168, 1, 20)]);
    }

    #[test]
    fn header_helpers_ignore_case_and_proxy_headers() {
        let headers = header_pairs(&["Host: api.example.com", "Authorization: Bearer x", "Content-Length: 3"]);
        assert_eq!(header_value(&headers, "HOST"), "api.example.com");
        assert_eq!(header_value(&headers, "content-length"), "3");
        assert_eq!(headers.len(), 3);
    }

    /// A half-finished request must be distinguishable from an idle socket: the caller
    /// answers the former with a 400, so the device never sees a bare EOF.
    #[test]
    fn a_truncated_request_head_reports_the_bytes_it_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut socket = TcpStream::connect(addr).unwrap();
            socket.write_all(b"GET / HTTP/1.1\r\n").unwrap();
            // Drop without the terminating blank line, exactly like a client that died
            // mid-request.
        });
        let (mut server, _) = listener.accept().unwrap();
        let (read, reason) = read_head(&mut server).unwrap_err();
        client.join().unwrap();
        assert!(read > 0, "已收到部分请求头，不能被当成空闲连接静默丢弃");
        assert!(!reason.is_empty());
    }

    /// The real accept loop listens non-blocking, and on macOS/BSD the accepted socket
    /// inherits that flag: reading before the client wrote anything returned
    /// `WouldBlock` at once, the socket was closed with zero bytes, and OkHttp reported
    /// `unexpected end of stream … limit=0`. A client that connects first and sends its
    /// headers a moment later must still be served.
    #[test]
    fn a_client_that_sends_its_request_late_is_not_dropped_after_accept() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut socket = TcpStream::connect(addr).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            socket
                .write_all(b"POST /v1/late HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        let (stream, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("accept 失败: {e}"),
            }
        };
        let mut server = prepare_client(stream).unwrap();
        let head = read_head(&mut server).expect("连接先建立、请求头稍后到达时不能被丢弃");
        client.join().unwrap();
        assert!(head.starts_with("POST /v1/late"), "实际读到: {head}");
    }

    #[test]
    fn a_plain_http_request_is_forwarded_and_recorded() {
        // Spin up a tiny upstream HTTP server, then drive `handle_http` with a client
        // socket. This is the core path for cleartext traffic, end to end.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = upstream.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = socket.read(&mut buf).unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("POST /v1/homework HTTP/1.1"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"code\":0}")
                .unwrap();
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let (client, _) = listener.accept().unwrap();
                let line = format!("POST http://127.0.0.1:{}/v1/homework HTTP/1.1", addr.port());
                handle_http(client, &line, &["Content-Type: application/json"], &shared, 0).unwrap();
            }
        });
        let mut client = TcpStream::connect(client_addr).unwrap();
        handle.join().unwrap();
        server.join().unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(String::from_utf8_lossy(&response).contains("200 OK"));

        let rows = &shared.lock().unwrap().pending;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].method, "POST");
        assert_eq!(rows[0].status, 200);
        assert_eq!(rows[0].path, "/v1/homework");
        assert_eq!(rows[0].mime_type, "application/json");
        assert_eq!(rows[0].source, "proxy");
    }

    /// R4 隔离：一台设备只能看到自己 IP 的流量，同网段的另一台设备不能被并入。
    #[test]
    fn a_device_attached_on_one_ip_never_sees_another_clients_traffic() {
        let routes = vec![Route {
            serial: "07724S000011".to_string(),
            ip: Some(Ipv4Addr::new(172, 21, 33, 12)),
            offset_secs: 0,
            shared: Arc::new(Mutex::new(ProxyBuffer::default())),
            stop: Arc::new(AtomicBool::new(false)),
        }];
        assert!(
            route_for(&routes, IpAddr::V4(Ipv4Addr::new(172, 21, 33, 100))).is_none(),
            "同网段的另一台设备不能并入已绑定设备的表格"
        );
        assert_eq!(
            route_for(&routes, IpAddr::V4(Ipv4Addr::new(172, 21, 33, 12)))
                .map(|r| r.serial.as_str()),
            Some("07724S000011")
        );
    }

    /// The path a real device takes: shared listener → strict route lookup → per-device buffer.
    #[test]
    fn a_request_through_the_shared_listener_lands_in_its_device_buffer() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });

        let mut runtime = ProxyRuntime::new();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        // Bound to the address the test client actually connects from: routing is strict, so
        // a route without an address would (correctly) receive nothing.
        let route = Route {
            serial: "SERIAL-A".to_string(),
            ip: Some(Ipv4Addr::LOCALHOST),
            offset_secs: 0,
            shared: Arc::clone(&shared),
            stop: Arc::new(AtomicBool::new(false)),
        };
        let endpoint = runtime
            .ensure_listener_at(Ipv4Addr::LOCALHOST, 0)
            .expect("应能启动监听");
        runtime.bind_device(route).expect("设备应能绑定到共享监听");

        let mut client = TcpStream::connect(&endpoint).expect("应能连上共享监听");
        let request = format!(
            "GET http://127.0.0.1:{upstream_port}/hub-probe HTTP/1.1\r\nHost: 127.0.0.1:{upstream_port}\r\nConnection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        let _ = client.read_to_end(&mut response);
        assert!(String::from_utf8_lossy(&response).contains("200 OK"), "客户端应收到真实响应");

        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = shared.lock().unwrap().pending.clone();
            if !rows.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(rows.len(), 1, "经共享监听进来的请求必须落到这台设备的 buffer");
        assert_eq!(rows[0].path, "/hub-probe");
        assert_eq!(rows[0].status, 200);
        server.join().unwrap();
        runtime.shutdown();
    }

    /// The mojibake in the detail panel: a gzipped, chunked JSON reply was stored with its
    /// transport framing, so the text began with `23a` and continued with binary bytes.
    #[test]
    fn decodes_chunked_gzip_bodies_for_display() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        let json = br#"{"code":0,"data":{"name":"work"}}"#;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(json).unwrap();
        let gz = encoder.finish().unwrap();

        // Frame the gzip stream the way an HTTP/1.1 server would, in several chunks.
        let mut chunked = Vec::new();
        for part in gz.chunks(17) {
            chunked.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            chunked.extend_from_slice(part);
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"0\r\n\r\n");

        assert_eq!(decode_body(&chunked, true, "gzip"), json.to_vec());
        // Plain bodies must survive untouched.
        assert_eq!(
            decode_body(br#"{"code":0}"#, false, ""),
            br#"{"code":0}"#.to_vec()
        );
        // A truncated capture still yields the plaintext decoded so far.
        let truncated = &chunked[..chunked.len() / 2];
        assert!(!decode_body(truncated, true, "gzip").is_empty());
    }

    #[test]
    fn large_bodies_are_capped_and_flagged_instead_of_silently_truncated() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        // 展示副本按上限截断，但标记一旦为真就保持为真；转发字节不受影响。
        let mut capture = BodyCapture::default();
        let chunk = vec![b'x'; 8 * 1024];
        for _ in 0..(MAX_BODY / chunk.len() + 2) {
            capture.append(&chunk);
        }
        assert_eq!(capture.bytes.len(), MAX_BODY);
        assert!(capture.truncated);
        capture.append(b"more");
        assert_eq!(capture.bytes.len(), MAX_BODY);

        // 恰好等于上限是完整的，不能误报。
        let mut exact = BodyCapture::default();
        exact.append(&vec![b'x'; MAX_BODY]);
        assert!(!exact.truncated);

        // gzip 压缩比高：原始字节未超限，解压后的 JSON 也可能超限，必须同样标记。
        let json = format!(r#"{{"code":0,"data":"{}"}}"#, "a".repeat(MAX_BODY));
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(json.as_bytes()).unwrap();
        let gz = encoder.finish().unwrap();
        assert!(gz.len() < MAX_BODY);
        let (out, truncated) = decode_body_capped(&gz, false, "gzip");
        assert!(truncated);
        assert_eq!(out.len(), MAX_BODY);

        // 短响应照常完整返回，不标记。
        let (out, truncated) = decode_body_capped(br#"{"code":0}"#, false, "");
        assert!(!truncated);
        assert_eq!(out, br#"{"code":0}"#);
    }

    #[test]
    fn a_chunked_response_is_forwarded_without_waiting_for_eof() {
        // A server may ignore `Connection: close`. Framing by chunk boundaries must not
        // depend on the socket closing, or every response stalls until the 20s timeout.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = upstream.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n")
                .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let (client, _) = listener.accept().unwrap();
                let line = format!("GET http://127.0.0.1:{}/v1/chunked HTTP/1.1", addr.port());
                handle_http(client, &line, &["Host: 127.0.0.1"], &shared, 0).unwrap();
            }
        });
        let started = std::time::Instant::now();
        let mut client = TcpStream::connect(client_addr).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let elapsed = started.elapsed();
        assert!(String::from_utf8_lossy(&response).contains("hello"));
        assert!(
            elapsed < Duration::from_millis(800),
            "chunked 响应不应等上游关闭: {elapsed:?}"
        );
        handle.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn a_content_length_response_does_not_wait_for_upstream_close() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = upstream.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let (client, _) = listener.accept().unwrap();
                let line = format!("GET http://127.0.0.1:{}/v1/length HTTP/1.1", addr.port());
                handle_http(client, &line, &["Host: 127.0.0.1"], &shared, 0).unwrap();
            }
        });
        let started = std::time::Instant::now();
        let mut client = TcpStream::connect(client_addr).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let elapsed = started.elapsed();
        assert!(String::from_utf8_lossy(&response).contains("ok"));
        assert!(
            elapsed < Duration::from_millis(800),
            "Content-Length 响应不应等上游关闭: {elapsed:?}"
        );
        handle.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn a_zero_byte_upstream_close_returns_502() {
        // This was the `unexpected end of stream`: the proxy forwarded zero bytes and
        // closed, leaving the client with no status line at all.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = upstream.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = upstream.accept().unwrap();
            drop(socket);
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let (client, _) = listener.accept().unwrap();
                let line = format!("POST http://127.0.0.1:{}/v1/empty HTTP/1.1", addr.port());
                let _ = handle_http(client, &line, &["Host: 127.0.0.1"], &shared, 0);
            }
        });
        let mut client = TcpStream::connect(client_addr).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 502 Bad Gateway"), "{text}");
        assert!(text.contains("代理无法从上游取得响应"), "{text}");
        handle.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn an_upstream_connect_failure_returns_502() {
        // Connect failures used to return before any response was written, which looked
        // exactly like an empty upstream response: zero bytes and EOF on the client.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = upstream.local_addr().unwrap();
        drop(upstream);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let (client, _) = listener.accept().unwrap();
                let line = format!("GET http://127.0.0.1:{}/v1/down HTTP/1.1", addr.port());
                let _ = handle_http(client, &line, &["Host: 127.0.0.1"], &shared, 0);
            }
        });
        let mut client = TcpStream::connect(client_addr).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 502 Bad Gateway"), "{text}");
        assert!(text.contains("连接 127.0.0.1"), "{text}");
        handle.join().unwrap();
    }

    #[test]
    fn a_chunked_request_body_is_forwarded() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = upstream.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .ok();
            let mut received = Vec::new();
            let mut buf = [0u8; 1024];
            while !received.windows(5).any(|w| w == b"0\r\n\r\n") {
                match socket.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&received).into_owned());
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client_addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let handle = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                let (client, _) = listener.accept().unwrap();
                let line = format!("POST http://127.0.0.1:{}/v1/chunked-request HTTP/1.1", addr.port());
                handle_http(
                    client,
                    &line,
                    &[
                        "Host: 127.0.0.1",
                        "Transfer-Encoding: chunked",
                        "Content-Type: application/json",
                    ],
                    &shared,
                    0,
                )
                .unwrap();
            }
        });
        let mut client = TcpStream::connect(client_addr).unwrap();
        // `handle_http` receives the parsed head from its caller; only the body is left
        // on the socket, exactly like the real `handle_connection` path.
        client.write_all(b"2\r\n{}\r\n0\r\n\r\n").unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(String::from_utf8_lossy(&response).contains("200 OK"));

        let seen = rx.recv().unwrap();
        assert!(seen.contains("Transfer-Encoding: chunked"), "{seen}");
        assert!(seen.contains("2\r\n{}\r\n0\r\n\r\n"), "{seen}");
        handle.join().unwrap();
        server.join().unwrap();
    }

    // This is the only ignored proxy test on purpose: the device has a single global
    // proxy, so two such tests running in parallel would fight over it and make the
    // read-back verification fail. A deterministic local request replaces the old
    // 6-second "wait for whatever traffic the device happens to send" test.
    #[test]
    #[ignore = "需要连接设备并临时独占其全局代理设置"]
    fn native_proxy_forwards_a_request_and_restores_every_key() {
        let adb_path = adb::locate().expect("应找到 adb");
        let serial = adb::devices()
            .expect("adb devices 应成功")
            .into_iter()
            .find(|d| d.is_ready())
            .expect("需要已授权设备")
            .serial;
        if !device_proxy_is_free(&adb_path, &serial) {
            return;
        }
        let script = crate::netprobe::proxy_settings_script();

        // A local upstream keeps the test offline and deterministic.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = socket.read(&mut buf).unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).contains("/native-probe"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });

        let runtime = Arc::new(Mutex::new(ProxyRuntime::new()));
        // 先按「代理」功能的路径开监听：设备采集不再自己拉起监听。
        runtime
            .lock()
            .unwrap()
            .ensure_listener_at(Ipv4Addr::LOCALHOST, 0)
            .expect("应能开启代理");
        let mut capture = ProxyCapture::start(&runtime, &adb_path, &serial, 0, "test".into())
            .expect("应能启动原生接口采集");
        let endpoint = capture.info().endpoint.clone();
        let mut client = TcpStream::connect(&endpoint).expect("应能连上内建代理");
        let request = format!(
            "GET http://127.0.0.1:{upstream_port}/native-probe HTTP/1.1\r\nHost: 127.0.0.1:{upstream_port}\r\nConnection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        let _ = client.read_to_end(&mut response);
        assert!(String::from_utf8_lossy(&response).contains("200 OK"), "客户端应收到真实响应");
        server.join().unwrap();

        let mut rows = Vec::new();
        for _ in 0..20 {
            let (drained, _) = capture.drain();
            rows.extend(drained);
            if !rows.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        capture
            .stop()
            .expect("停止采集时应能清空设备代理");
        let after = crate::netprobe::proxy_from_settings(&adb::shell_probe(
            &adb_path,
            &serial,
            &script,
        ));
        assert!(
            after.is_empty(),
            "停止采集必须回到直连，AOSP 拆出的 host/port 也要清掉: {after}"
        );
        assert!(
            rows.iter().any(|r| r.method == "GET"
                && r.path == "/native-probe"
                && r.status == 200
                && r.source == "proxy"),
            "代理应记录到明文 HTTP 请求: {rows:?}"
        );
        eprintln!("记录到 {} 条请求，设备代理已完整还原", rows.len());
    }
}
