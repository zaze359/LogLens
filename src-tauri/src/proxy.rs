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
use crate::tls;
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

/// 超大响应体的展示副本目录。落盘的是解码后的文本，只给前端按需查看，不参与转发。
fn bodies_dir() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    // 测试走真实 serve_http，全落盘会写用户数据目录；隔离到 temp，不污染真实目录。
    {
        return Some(std::env::temp_dir().join(format!(
            "loglens-test-bodies-{}",
            std::process::id()
        )))
    }
    #[cfg(not(test))]
    Some(proxy_log_path()?.parent()?.join("network-bodies"))
}

/// `id` 是本地生成的纯 ASCII token，绝不接受前端传入的路径片段。
fn body_path(id: &str) -> Option<std::path::PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(bodies_dir()?.join(format!("{id}.txt")))
}

static BODY_SEQ: AtomicU64 = AtomicU64::new(0);

fn new_body_id() -> String {
    let seq = BODY_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{}", now_millis() as i64, std::process::id(), seq)
}

/// 启动兜底：会话没走正常 close 就退出时留下的落盘副本，超过一天即为孤儿。
pub fn cleanup_stale_bodies() {
    let Some(dir) = bodies_dir() else { return };
    let cutoff = now_millis() as i64 - 24 * 60 * 60 * 1000;
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else { continue };
        let age = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if age < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 供命令层读取指定落盘副本；`id` 非法时返回空路径，命令层据此报错。
pub fn body_file_path(id: &str) -> Option<std::path::PathBuf> {
    body_path(id)
}

/// 在系统文件管理器里定位并选中指定响应体文件，而不是只打开目录——
/// 文件名是匿名 token，用户在一堆文件里根本对不上是哪条请求。
pub fn reveal_body_file(id: &str) -> Result<(), String> {
    let path = body_path(id).ok_or_else(|| format!("无效的响应体编号: {id}"))?;
    if !path.is_file() {
        return Err(format!("响应体文件不存在: {}", path.display()))
    }
    let target = path.to_string_lossy().into_owned();
    #[cfg(target_os = "macos")]
    let (program, args) = ("open", vec!["-R".to_string(), target]);
    #[cfg(target_os = "windows")]
    let (program, args) = ("explorer", vec![format!("/select,{}", target)]);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let (program, args) = {
        // Linux 没有统一的 reveal 参数：退而求其次打开所在目录。
        let dir = path.parent().map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| "无法确定响应体目录".to_string())?;
        ("xdg-open", vec![dir])
    };
    std::process::Command::new(program)
        .args(&args)
        .spawn()
        .map_err(|e| format!("定位响应体文件失败: {e}"))?;
    Ok(())
}

/// 供命令层删除指定落盘副本；`id` 非法时静默忽略，不让清理失败冒泡成用户错误。
pub fn remove_body(id: &str) {
    if let Some(path) = body_path(id) {
        let _ = std::fs::remove_file(path);
    }
}

/// 落盘目录的展示路径，供代理面板只读展示。
pub fn body_dir_location() -> String {
    bodies_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 在系统文件管理器里打开落盘目录，供「接口详情 / 代理面板」的快捷入口调用。
/// 目录不存在时先创建，避免首次使用（还没溢出落盘过）点了没反应。
pub fn open_body_dir() -> Result<(), String> {
    let dir = bodies_dir().ok_or_else(|| "无法确定响应体目录位置".to_string())?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建响应体目录失败: {e}"))?;
    #[cfg(target_os = "macos")]
    let (program, args) = ("open", vec![dir.to_string_lossy().into_owned()]);
    #[cfg(target_os = "windows")]
    let (program, args) = ("explorer", vec![dir.to_string_lossy().into_owned()]);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let (program, args) = ("xdg-open", vec![dir.to_string_lossy().into_owned()]);
    std::process::Command::new(program)
        .args(&args)
        .spawn()
        .map_err(|e| format!("打开响应体目录失败: {e}"))?;
    Ok(())
}
/// A TLS handshake arrives as several round trips; the 500ms relay timeout would cut it.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a decrypted connection may sit idle between two requests before we close it.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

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

/// Locate the extensions block of a ClientHello, or `None` if this is not one.
///
/// Layout: TLS record (5) → handshake header (4) → version (2) + random (32) +
/// session id + cipher suites + compression methods → extensions.
fn client_hello_extensions(data: &[u8]) -> Option<&[u8]> {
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
    if p >= end {
        return None;
    }
    Some(&data[p..end])
}

/// Read the TLS Server Name Indication out of a ClientHello.
///
/// Returns None for anything that is not a parseable ClientHello; a proxy must never break
/// traffic because of its own parser.
pub fn parse_sni(data: &[u8]) -> Option<String> {
    let ext = client_hello_extensions(data)?;
    let mut p = 0usize;
    while p + 4 <= ext.len() {
        let ext_type = u16::from_be_bytes([ext[p], ext[p + 1]]);
        let ext_len = u16::from_be_bytes([ext[p + 2], ext[p + 3]]) as usize;
        let body = &ext[p + 4..(p + 4 + ext_len).min(ext.len())];
        if ext_type == 0x0000 && body.len() >= 5 {
            let mut q = 2; // skip ServerNameList length
            while q + 3 <= body.len() {
                let name_type = body[q];
                let name_len = u16::from_be_bytes([body[q + 1], body[q + 2]]) as usize;
                q += 3;
                if q + name_len > body.len() {
                    break;
                }
                if name_type == 0 {
                    let name = String::from_utf8_lossy(&body[q..q + name_len]).into_owned();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
                q += name_len;
            }
        }
        p = p + 4 + ext_len;
    }
    None
}

/// Protocol names the client offered in ALPN (extension `0x0010`), e.g. `["h2", "http/1.1"]`.
///
/// Empty means "no ALPN at all", which is the interesting case: MQTT, custom binary
/// protocols and most non-HTTP TLS clients do not advertise one.
pub fn parse_alpn(data: &[u8]) -> Vec<String> {
    let Some(ext) = client_hello_extensions(data) else {
        return Vec::new();
    };
    let mut p = 0usize;
    let mut out = Vec::new();
    while p + 4 <= ext.len() {
        let ext_type = u16::from_be_bytes([ext[p], ext[p + 1]]);
        let ext_len = u16::from_be_bytes([ext[p + 2], ext[p + 3]]) as usize;
        let body = &ext[p + 4..(p + 4 + ext_len).min(ext.len())];
        if ext_type == 0x0010 && body.len() >= 2 {
            let mut q = 2; // skip the protocol list length
            while q < body.len() {
                let name_len = body[q] as usize;
                q += 1;
                if q + name_len > body.len() {
                    break;
                }
                out.push(String::from_utf8_lossy(&body[q..q + name_len]).into_owned());
                q += name_len;
            }
        }
        p = p + 4 + ext_len;
    }
    out
}

/// Whether this tunnel may be decrypted.
#[derive(Debug, PartialEq, Eq)]
enum DecryptDecision {
    /// The client itself said it speaks HTTP/1.1 — safe to terminate.
    Http1,
    /// Anything else must stay encrypted; the reason goes into the request table.
    Passthrough(&'static str),
}

/// Gate decryption on the client's own ALPN offer.
///
/// This is what makes a catch-all whitelist (`*`) safe: the built-in terminator only speaks
/// HTTP/1.1, so it may only terminate connections whose client advertised HTTP/1.1. A
/// client that offered only `h2`, or none at all (MQTT, private protocols), is relayed
/// byte-for-byte — those would otherwise be cut off, not merely left undecrypted.
fn decrypt_decision(hello: &[u8]) -> DecryptDecision {
    if client_hello_extensions(hello).is_none() {
        return DecryptDecision::Passthrough("非 TLS 握手，未解密");
    }
    let alpn = parse_alpn(hello);
    if alpn.is_empty() {
        return DecryptDecision::Passthrough("客户端未声明 ALPN，按非 HTTP 透传");
    }
    if alpn.iter().any(|proto| proto == "http/1.1") {
        return DecryptDecision::Http1;
    }
    DecryptDecision::Passthrough("仅支持 HTTP/2，内建解密不解 h2，已透传")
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
fn inflate<R: Read>(decoder: R, cap: usize) -> (Vec<u8>, bool) {
    let mut decoder = decoder;
    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) => return (out, false),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > cap {
                    out.truncate(cap);
                    return (out, true);
                }
            }
            Err(_) if !out.is_empty() => return (out, true),
            Err(_) => return (Vec::new(), true),
        }
    }
}

fn cap_to(mut data: Vec<u8>, cap: usize) -> (Vec<u8>, bool) {
    if data.len() > cap {
        data.truncate(cap);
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
    decode_body_capped_inner(raw, chunked, content_encoding, MAX_BODY)
}

fn decode_body_capped_inner(
    raw: &[u8],
    chunked: bool,
    content_encoding: &str,
    cap: usize,
) -> (Vec<u8>, bool) {
    let framed = if chunked { dechunk(raw) } else { raw.to_vec() };
    match content_encoding.trim().to_ascii_lowercase().as_str() {
        "gzip" | "x-gzip" => {
            let (out, truncated) = inflate(GzDecoder::new(&framed[..]), cap);
            if out.is_empty() { cap_to(framed, cap) } else { (out, truncated) }
        }
        // `deflate` is ambiguous in the wild: zlib-wrapped or raw. Try both.
        "deflate" => {
            let (zlib, zlib_truncated) = inflate(ZlibDecoder::new(&framed[..]), cap);
            if !zlib.is_empty() {
                (zlib, zlib_truncated)
            } else {
                let (raw_deflate, raw_truncated) = inflate(DeflateDecoder::new(&framed[..]), cap);
                if raw_deflate.is_empty() { cap_to(framed, cap) } else { (raw_deflate, raw_truncated) }
            }
        }
        "br" => {
            let (out, truncated) = inflate(brotli::Decompressor::new(&framed[..], 4096), cap);
            if out.is_empty() { cap_to(framed, cap) } else { (out, truncated) }
        }
        _ => cap_to(framed, cap),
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
///
/// Timeouts are the caller's business: a plain socket wants 10s for the head, while a
/// stream already wrapped in TLS inherits whatever the handshake set.
fn read_head<S: Read>(stream: &mut S) -> Result<String, (usize, String)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    let mut matched = 0usize;
    const END: &[u8] = b"\r\n\r\n";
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

fn read_proxy_line<S: Read>(stream: &mut S, max: usize) -> Result<Vec<u8>, String> {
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
fn read_chunked_request<S: Read>(stream: &mut S) -> Result<Vec<u8>, String> {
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

fn read_response_head<S: Read>(stream: &mut S) -> Result<Vec<u8>, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream
            .read(&mut byte)
            .map_err(|e| format!("读取上游响应头失败: {e}（已收 {} 字节）", head.len()))?;
        if n == 0 {
            return Err(if head.is_empty() {
                "上游未返回任何响应（连接关闭，0 字节）".to_string()
            } else {
                format!("上游响应头不完整（连接关闭，已收 {} 字节）", head.len())
            });
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return Ok(head);
        }
        if head.len() > MAX_HEAD {
            return Err(format!("上游响应头过大（已收 {} 字节）", head.len()));
        }
    }
}

/// 响应体展示副本：文本响应**全部**落盘（不论大小），磁盘副本保留完整正文供按需读取；
/// 内存里只留前 2MB 供 800ms 全量 poll，`truncated` 仅表示内存预览被截断（半截 JSON
/// 不能格式化），此时前端用「查看完整」从磁盘拿全文。
///
/// 落盘是尽力而为：目录创建/写入失败时退回旧的「只留 2MB」行为，不影响转发。
#[derive(Default)]
struct BodyCapture {
    bytes: Vec<u8>,
    truncated: bool,
    /// 落盘副本的 token；文本响应且写盘成功即有值。
    body_id: String,
    /// 承接完整字节的文件；None 表示尚未收到字节或落盘不可用。
    sink: Option<std::fs::File>,
    /// 仅文本响应开启；二进制响应不落盘，测试用 default() 也不产生真实文件。
    spill_allowed: bool,
}

impl BodyCapture {
    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return
        }
        // 首个字节就建文件：全落盘，不再等溢出。建失败则关闭开关，不再重试。
        if self.spill_allowed && self.sink.is_none() && !self.start_sink() {
            self.spill_allowed = false;
        }
        if let Some(sink) = &mut self.sink {
            use std::io::Write;
            let _ = sink.write_all(bytes);
        }
        // 内存预览仍封顶 2MB，避免 800ms 全量 poll 被大响应撑爆。
        let room = MAX_BODY.saturating_sub(self.bytes.len());
        if bytes.len() > room {
            self.bytes.extend_from_slice(&bytes[..room]);
            self.truncated = true;
        } else {
            self.bytes.extend_from_slice(bytes);
        }
    }

    fn start_sink(&mut self) -> bool {
        let Some(dir) = bodies_dir() else { return false };
        if std::fs::create_dir_all(&dir).is_err() {
            return false
        }
        let id = new_body_id();
        let Some(path) = body_path(&id) else { return false };
        let Ok(file) = std::fs::File::create(&path) else { return false };
        self.body_id = id;
        self.sink = Some(file);
        true
    }

    /// 响应收尾时落盘完整文本：把原始字节解码后覆盖回同一个文件，
    /// 让前端读到的直接是可展示文本，不必在读取命令里再解一层压缩。
    fn finish(mut self, chunked: bool, encoding: &str) -> String {
        use std::io::Write;
        let Some(mut sink) = self.sink.take() else {
            return String::new()
        };
        let _ = sink.flush();
        drop(sink); // Windows 上必须关闭句柄才能覆盖读回
        let Some(path) = body_path(&self.body_id) else {
            return String::new()
        };
        let Ok(raw) = std::fs::read(&path) else {
            let _ = std::fs::remove_file(&path);
            return String::new()
        };
        // 完整解码不再设上限：落盘文件本身就是给「看全文」用的。
        let (decoded, _) = decode_body_capped_inner(&raw, chunked, encoding, usize::MAX);
        if std::fs::write(&path, &decoded).is_err() {
            let _ = std::fs::remove_file(&path);
            return String::new()
        }
        std::mem::take(&mut self.body_id)
    }
}

fn relay_exact<R: Read, W: Write>(
    upstream: &mut R,
    client: &mut W,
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

fn relay_chunked<R: Read, W: Write>(
    upstream: &mut R,
    client: &mut W,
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

fn relay_until_eof<R: Read, W: Write>(
    upstream: &mut R,
    client: &mut W,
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
fn write_gateway_error<W: Write>(client: &mut W, reason: &str) {
    write_error_response(
        client,
        "502 Bad Gateway",
        &format!("代理无法从上游取得响应: {reason}"),
    );
}

/// Malformed request / unreadable request body: still answer, so the device sees the
/// proxy's reason instead of a bare EOF.
fn write_bad_request<W: Write>(client: &mut W, reason: &str) {
    write_error_response(
        client,
        "400 Bad Request",
        &format!("代理无法解析请求: {reason}"),
    );
}

fn write_error_response<W: Write>(client: &mut W, status: &str, message: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        message.len()
    );
    let _ = client.write_all(head.as_bytes());
    let _ = client.write_all(message.as_bytes());
    let _ = client.flush();
}

/// 给上游失败原因补上定位信息：目标和等待时长。
/// 光说「上游未返回任何响应」无法区分「服务挂了」和「代理自己等超时」，
/// 表格一行塞不下完整上下文，就把关键数字挤进 reason，由 title 与详情面板承载全文。
/// `bytes` 为 Some 时追加已读字节数（响应头阶段自己已写进 reason，这里传 None 避免重复）。
fn failure_detail(started: f64, host: &str, port: u16, bytes: Option<u64>, reason: &str) -> String {
    let waited = ((now_millis() - started).max(0.0) * 1000.0) as u32;
    let mut out = format!("{reason} | 目标 {host}:{port} | 等待 {waited}ms");
    if let Some(bytes) = bytes {
        out.push_str(&format!(" | 已发 {bytes} 字节"));
    }
    out
}

/// Where one HTTP exchange leaves a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exchange {
    /// The client may send another request on this connection.
    KeepAlive,
    /// Framing (EOF/chunked-close) or an explicit `Connection: close` ends it here.
    Close,
}

/// Serves exactly one request/response pair over any byte stream pair.
///
/// The streams are generic on purpose: plain sockets and TLS-terminated sockets share this
/// function, so a decrypted request is recorded by the same code that records cleartext HTTP.
/// `open_upstream` is a closure because the two callers differ — plain HTTP dials TCP, the
/// MITM path wraps its own TLS client — and because each exchange gets a fresh upstream
/// connection (see `mitm_tunnel` for why connection reuse is not worth the state machine).
///
/// The upstream request asks for `Connection: close`, but the response is framed by its own
/// headers (`Content-Length` / chunked / EOF) instead of waiting for the socket to close: a
/// server is allowed to keep the connection alive regardless of what we asked, and blocking
/// on EOF turns that into a 20s stall.
fn serve_http<C, U, F>(
    client: &mut C,
    open_upstream: F,
    request_line: &str,
    head_lines: &[&str],
    shared: &Arc<Mutex<ProxyBuffer>>,
    offset_secs: i32,
    scheme_hint: &str,
    keep_alive: bool,
) -> Result<Exchange, String>
where
    C: Read + Write,
    U: Read + Write,
    F: Fn(&str, u16) -> Result<U, String>,
{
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
        match read_chunked_request(client) {
            Ok(body) => body,
            Err(e) => {
                write_bad_request(client, &e);
                return Err(e);
            }
        }
    } else {
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            if let Err(e) = client.read_exact(&mut body) {
                let reason = format!("读取请求体失败: {e}");
                write_bad_request(client, &reason);
                return Err(reason);
            }
        }
        body
    };

    let (scheme, host_port, path) = if target.starts_with("http://") || target.starts_with("https://") {
        let (s, h, p) = split_url(&target);
        (s, h, p)
    } else {
        // Origin-form (after TLS termination) has no scheme; the caller knows which one it
        // terminated, and the `Host` header carries the authority.
        (
            scheme_hint.to_string(),
            header_value(&headers, "host"),
            target.clone(),
        )
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(default_port)),
        None => (host_port.clone(), default_port),
    };
    if host.is_empty() {
        let reason = "请求缺少 Host".to_string();
        write_bad_request(client, &reason);
        return Err(reason);
    }

    let mut upstream = match open_upstream(&host, port) {
        Ok(stream) => stream,
        Err(e) => {
            let reason = failure_detail(started, &host, port, None, &e);
            write_gateway_error(client, &reason);
            return Err(reason);
        }
    };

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
        let reason = failure_detail(
            started,
            &host,
            port,
            Some((forward.len() + body.len()) as u64),
            &format!("转发请求失败: {e}"),
        );
        write_gateway_error(client, &reason);
        return Err(reason);
    }

    let response_head = match read_response_head(&mut upstream) {
        Ok(head) => head,
        Err(e) => {
            let reason = failure_detail(started, &host, port, None, &e);
            write_gateway_error(client, &reason);
            return Err(reason);
        }
    };
    let head_text = String::from_utf8_lossy(&response_head[..response_head.len() - 4]);
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    if !status_line.starts_with("HTTP/") {
        let reason = failure_detail(
            started,
            &host,
            port,
            Some(response_head.len() as u64),
            &format!("上游返回了非法状态行: {status_line}"),
        );
        write_gateway_error(client, &reason);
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

    // Rebuild the response head: the body is framed below. `Connection` is decided by the
    // caller — plain HTTP always closes after one exchange, while a TLS-terminated stream can
    // keep the client connected and serve the next request on the same handshake.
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
    if keep_alive {
        out.extend_from_slice(b"\r\n");
    } else {
        out.extend_from_slice(b"Connection: close\r\n\r\n");
    }
    if let Err(e) = client.write_all(&out) {
        let reason = format!("回写客户端失败: {e}");
        proxy_log(offset_secs, &format!("{request_line}: {reason}"));
        return Err(reason);
    }
    proxy_log(
        offset_secs,
        &format!("{request_line}: 已回写响应头 {} 字节", out.len()),
    );

    let mut captured = BodyCapture {
        spill_allowed: is_textual(&mime),
        ..Default::default()
    };
    let mut total = 0u64;
    if !no_body {
        // The head is already on the wire, so a body failure cannot become a 502 — it is
        // recorded as a failed row instead. Still carry the same context as every other
        // upstream failure, otherwise the reader only sees a bare read error.
        let relayed = if chunked_response {
            relay_chunked(&mut upstream, client, &mut captured, &mut total)
        } else if let Some(length) = response_length {
            relay_exact(&mut upstream, client, length, &mut captured, &mut total)
        } else {
            relay_until_eof(&mut upstream, client, &mut captured, &mut total)
        };
        if let Err(e) = relayed {
            return Err(failure_detail(
                started,
                &host,
                port,
                None,
                &format!("读取上游响应体失败（已转给客户端 {total} 字节）: {e}"),
            ));
        }
    }
    let _ = client.flush();

    // Can the client send another request on this stream? HTTP/1.1 defaults to keep-alive,
    // but EOF-framed bodies and `101` upgrades cannot be followed by another request here:
    // an upgrade would need duplex relaying of decrypted bytes (two directions on one TLS
    // stream), which this single-threaded exchange cannot do. Such connections close.
    let client_close = header_value(&headers, "connection")
        .to_ascii_lowercase()
        .contains("close");
    let eof_framed = !no_body && !chunked_response && response_length.is_none();
    let upgraded = status == 101;
    let next = if upgraded || !keep_alive || client_close || eof_framed {
        if upgraded {
            proxy_log(
                offset_secs,
                &format!("{request_line}: 101 协议升级，内建 MITM 不解密升级后的帧，连接关闭"),
            );
        }
        Exchange::Close
    } else {
        Exchange::KeepAlive
    };
    proxy_log(
        offset_secs,
        &format!(
            "{request_line}: 响应体 {total} 字节，{}",
            if next == Exchange::Close { "关闭连接" } else { "保持连接" }
        ),
    );

    let url = if target.starts_with("http") {
        target.clone()
    } else {
        format!("http://{host_port}{path}")
    };
    let mut request = make_request(offset_secs, started);
    // A decrypted exchange is MITM traffic, not cleartext native traffic: the table's 来源
    // column is what tells a reader which path produced the row.
    if scheme_hint == "https" {
        request.source = "mitm".to_string();
    }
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
        // 落盘副本落定：完整原始字节解码成可读文本写回磁盘，前端凭 body_id 按需读取。
        request.body_id = captured.finish(chunked_response, &response_encoding);
    }
    request.duration_ms = ((now_millis() - started).max(0.0) * 1000.0) as u32;
    redact(&mut request);
    push_request(shared, request);
    Ok(next)
}

/// Plain HTTP: one exchange per connection, then close (the device reconnects).
fn handle_http(
    mut client: TcpStream,
    request_line: &str,
    head_lines: &[&str],
    shared: &Arc<Mutex<ProxyBuffer>>,
    offset_secs: i32,
) -> Result<(), String> {
    serve_http(
        &mut client,
        |host, port| {
            let stream = TcpStream::connect((host, port))
                .map_err(|e| format!("连接 {host}:{port} 失败: {e}"))?;
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .ok();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .ok();
            Ok(stream)
        },
        request_line,
        head_lines,
        shared,
        offset_secs,
        "http",
        false,
    )
    .map(|_| ())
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
    decrypt: Option<Arc<Decrypt>>,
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
    // Two routes out of this function: whitelisted hosts get probed first (their ALPN
    // decides terminate vs relay), everything else keeps the byte-for-byte relay below.
    if let Some(decrypt) = decrypt.as_ref() {
        if tls::decrypt_for(&host, &decrypt.hosts) {
            return mitm_or_relay(
                client,
                &host,
                port,
                request_line,
                head_lines,
                shared,
                stop,
                offset_secs,
                decrypt,
            );
        }
    }
    let upstream = TcpStream::connect((host.as_str(), port))
        .map_err(|e| format!("连接 {host}:{port} 失败: {e}"))?;
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .map_err(|e| format!("回复 CONNECT 失败: {e}"))?;
    relay_tunnel(
        client,
        upstream,
        &host,
        head_lines,
        started,
        shared,
        &stop,
        offset_secs,
        None,
        None,
    )
}

/// Relay a tunnel byte-for-byte and record it as one CONNECT row.
///
/// `sni_hint` short-circuits SNI sniffing when the ClientHello was already read (the
/// passthrough path after an ALPN probe); `note` explains *why* a whitelisted tunnel was not
/// decrypted, so the table never looks like the feature silently did nothing.
#[allow(clippy::too_many_arguments)]
fn relay_tunnel(
    client: TcpStream,
    upstream: TcpStream,
    host: &str,
    head_lines: &[&str],
    started: f64,
    shared: &Arc<Mutex<ProxyBuffer>>,
    stop: &Arc<AtomicBool>,
    offset_secs: i32,
    sni_hint: Option<String>,
    note: Option<&str>,
) -> Result<(), String> {
    let up_bytes = Arc::new(AtomicU64::new(0));
    let down_bytes = Arc::new(AtomicU64::new(0));
    let sni_slot = Arc::new(Mutex::new(sni_hint));
    let watch_sni = match sni_slot.lock() {
        Ok(value) if value.is_none() => Some(Arc::clone(&sni_slot)),
        _ => None,
    };
    let client_read = client.try_clone().map_err(|e| e.to_string())?;
    let upstream_write = upstream.try_clone().map_err(|e| e.to_string())?;
    let upstream_read = upstream.try_clone().map_err(|e| e.to_string())?;

    let a = std::thread::spawn({
        let up = up_bytes.clone();
        let stop = stop.clone();
        move || relay(client_read, upstream_write, up, stop, watch_sni)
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
    request.host = host.to_string();
    request.path = "/".to_string();
    request.scheme = "https".to_string();
    request.status_text = match (note, sni.is_empty()) {
        (Some(note), _) => format!("HTTPS 隧道 · {note}"),
        (None, true) => "HTTPS 隧道（未解密）".to_string(),
        (None, false) => format!("HTTPS 隧道 · SNI {sni}"),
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

/// Upper bound for one TLS record we are willing to buffer while sniffing the ClientHello.
const MAX_TLS_RECORD: usize = 18 * 1024;

/// Peek `buf.len()` bytes without consuming them.
///
/// A single `peek` may return less than asked for (TCP segments arrive separately), and it
/// never removes what it returned — so looping accumulates until the window is full or the
/// socket times out.
fn peek_exact(sock: &TcpStream, buf: &mut [u8]) -> Result<(), String> {
    let mut have = 0usize;
    while have < buf.len() {
        match sock.peek(&mut buf[have..]) {
            Ok(0) => return Err("客户端在握手前关闭了连接".to_string()),
            Ok(n) => have += n,
            Err(e) => return Err(format!("读取 ClientHello 失败: {e}")),
        }
        if have < buf.len() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    Ok(())
}

/// What the first bytes of a tunnel turned out to be.
enum Sniffed {
    /// A complete ClientHello, consumed from the socket and ready to replay into rustls.
    Hello(Vec<u8>),
    /// Not TLS, or not a record we are willing to buffer — **nothing was consumed**, so the
    /// tunnel can still be relayed byte-for-byte.
    NotTls(&'static str),
}

/// Look at the first TLS record without committing to it.
///
/// Peeking instead of reading is what keeps a mis-typed whitelist harmless: if the tunnel is
/// not TLS at all, zero bytes have left the socket and a plain relay picks up exactly where
/// the client left off.
fn sniff_hello(sock: &mut TcpStream) -> Result<Sniffed, String> {
    let mut head = [0u8; 5];
    peek_exact(sock, &mut head)?;
    if head[0] != 0x16 || head[1] != 0x03 {
        return Ok(Sniffed::NotTls("非 TLS 流量，已透传"));
    }
    let len = u16::from_be_bytes([head[3], head[4]]) as usize;
    if len == 0 || len + 5 > MAX_TLS_RECORD {
        return Ok(Sniffed::NotTls("TLS 记录长度超出预期，已透传"));
    }
    let mut hello = vec![0u8; len + 5];
    hello[..5].copy_from_slice(&head);
    peek_exact(sock, &mut hello[5..])?;
    // Everything is known to be in the buffer, so this cannot block.
    sock.read_exact(&mut hello)
        .map_err(|e| format!("读取 ClientHello 失败: {e}"))?;
    Ok(Sniffed::Hello(hello))
}

/// A socket whose first bytes were already consumed while sniffing the ClientHello.
///
/// rustls must see those bytes again (they are the handshake), so they are replayed from
/// memory before the socket is read.
struct Prefixed<T> {
    head: Vec<u8>,
    pos: usize,
    inner: T,
}

impl<T> Prefixed<T> {
    fn new(head: Vec<u8>, inner: T) -> Self {
        Self {
            head,
            pos: 0,
            inner,
        }
    }
}

impl<T: Read> Read for Prefixed<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos < self.head.len() {
            let take = (self.head.len() - self.pos).min(buf.len());
            buf[..take].copy_from_slice(&self.head[self.pos..self.pos + take]);
            self.pos += take;
            return Ok(take);
        }
        self.inner.read(buf)
    }
}

impl<T: Write> Write for Prefixed<T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Prefixed<TcpStream> {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }
}

/// A whitelisted CONNECT: acknowledge it, sniff the ClientHello, then either terminate TLS
/// or hand the already-read record back to a plain relay.
fn mitm_or_relay(
    mut client: TcpStream,
    host: &str,
    port: u16,
    request_line: &str,
    head_lines: &[&str],
    shared: &Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
    offset_secs: i32,
    decrypt: &Arc<Decrypt>,
) -> Result<(), String> {
    let started = now_millis();
    // 200 first: the client is blocked waiting for the tunnel before it sends its ClientHello.
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .map_err(|e| format!("回复 CONNECT 失败: {e}"))?;
    // The relay's 500ms read timeout would cut the handshake short.
    client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
    client.set_write_timeout(Some(Duration::from_secs(10))).ok();

    // Either a decidable ClientHello, or a reason to stay encrypted. A client that offered
    // HTTP/1.1 is terminated here; everything else is relayed with the reason on the row.
    let (hello, note) = match sniff_hello(&mut client) {
        Ok(Sniffed::Hello(hello)) => match decrypt_decision(&hello) {
            DecryptDecision::Http1 => {
                return mitm_tunnel(
                    client,
                    &hello,
                    host,
                    request_line,
                    head_lines,
                    shared,
                    stop,
                    offset_secs,
                    decrypt,
                )
            }
            DecryptDecision::Passthrough(reason) => (Some(hello), reason),
        },
        Ok(Sniffed::NotTls(reason)) => (None, reason),
        Err(reason) => {
            push_connect_failure(shared, offset_secs, started, host, head_lines, &reason);
            proxy_log(offset_secs, &format!("{request_line}: {reason}"));
            return Ok(());
        }
    };

    // A client that already got its 200 cannot be told about a dial failure: the most useful
    // thing left is the row explaining why the tunnel went quiet.
    let mut upstream = match TcpStream::connect((host, port)) {
        Ok(sock) => sock,
        Err(e) => {
            let reason = format!("连接 {host}:{port} 失败: {e}");
            push_connect_failure(shared, offset_secs, started, host, head_lines, &reason);
            proxy_log(offset_secs, &format!("{request_line}: {reason}"));
            return Ok(());
        }
    };
    upstream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok();
    upstream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .ok();
    // Whatever was sniffed never reached the upstream: send it before relaying.
    if let Some(bytes) = hello.as_ref() {
        upstream
            .write_all(bytes)
            .map_err(|e| format!("转发 ClientHello 失败: {e}"))?;
    }
    let sni = hello.as_ref().and_then(|bytes| parse_sni(bytes));
    proxy_log(offset_secs, &format!("{request_line}: {note}"));
    relay_tunnel(
        client,
        upstream,
        host,
        head_lines,
        started,
        shared,
        &stop,
        offset_secs,
        sni,
        Some(note),
    )
}

/// Turn the client's own refusal alert into the fix it implies.
///
/// "握手失败" alone leaves the reader guessing between three very different problems: the CA is
/// not installed, the app refuses user CAs by policy, or the certificate itself is wrong. The
/// alert the client sent already distinguishes them, so it is worth translating once here
/// instead of making every reader know TLS alert codes.
fn tls_refusal_hint(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if lower.contains("certificateunknown") || lower.contains("unknownca") {
        "设备不信任这张证书：CA 未装，或该 App 只信系统 CA（Android 7+ 默认不把用户 CA 当信任锚）"
    } else if lower.contains("badcertificate") {
        "客户端判定证书无效：域名与 SNI 不匹配或证书链损坏"
    } else if lower.contains("certificateexpired") {
        "证书已过期：检查设备时间是否准确"
    } else if lower.contains("unsupportedcertificate") {
        "客户端不支持该证书的类型或签名算法"
    } else if lower.contains("handshakefailure") || lower.contains("accessdenied") {
        "客户端直接终止握手：常见于证书固定（CertificatePinner）"
    } else if lower.contains("decrypt") || lower.contains("decode") {
        "客户端发来的握手数据无法解析：可能不是标准 TLS"
    } else {
        "握手被客户端终止，未说明原因"
    }
}

/// A CONNECT the user whitelisted: terminate TLS instead of relaying bytes.
///
/// Failure policy: a handshake the device refuses (CA not installed, `CertificatePinner`)
/// becomes one CONNECT row carrying the reason — "the phone said no" is the answer to "why is
/// the table empty". Failures *inside* the tunnel are recorded per request with the real
/// method and URL, because that is the row a reader will look for.
fn mitm_tunnel(
    client: TcpStream,
    hello: &[u8],
    host: &str,
    request_line: &str,
    head_lines: &[&str],
    shared: &Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
    offset_secs: i32,
    decrypt: &Arc<Decrypt>,
) -> Result<(), String> {
    let started = now_millis();
    // A client that dials an IP sends no SNI; sign for the CONNECT host in that case.
    let server_config = decrypt.ca.server_config_for(Some(host));
    // The ClientHello was already pulled off the socket for the ALPN check; replay it into
    // rustls before anything else, or the handshake starts mid-record and fails.
    let mut stream = tls::accept(Prefixed::new(hello.to_vec(), client), &server_config)?;
    {
        // Drive the handshake now so a refusal is reported here, not as an empty table later.
        let rustls::StreamOwned { conn, sock } = &mut stream;
        if let Err(e) = conn.complete_io(sock) {
            let text = e.to_string();
            let reason = format!("TLS 握手失败: {text}（{}）", tls_refusal_hint(&text));
            push_connect_failure(shared, offset_secs, started, host, head_lines, &reason);
            proxy_log(offset_secs, &format!("{request_line}: {reason}"));
            return Ok(());
        }
    }
    stream.sock.set_read_timeout(Some(IDLE_TIMEOUT)).ok();

    let client_config = tls::client_config();
    let mut head = match read_head(&mut stream) {
        Ok(head) => head,
        Err((0, reason)) => {
            proxy_log(offset_secs, &format!("{request_line}: 握手后未收到请求: {reason}"));
            return Ok(());
        }
        Err((read, reason)) => {
            let reason = format!("读取请求头失败（已读 {read} 字节）: {reason}");
            push_connect_failure(shared, offset_secs, started, host, head_lines, &reason);
            return Ok(());
        }
    };

    loop {
        if stop.load(Ordering::Relaxed) {
            break
        }
        let mut lines = head.split("\r\n");
        let line = lines.next().unwrap_or("").to_string();
        let rest: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
        if line.is_empty() {
            break
        }
        match serve_http(
            &mut stream,
            |h, p| tls::connect(h, p, &client_config),
            &line,
            &rest,
            shared,
            offset_secs,
            "https",
            true,
        ) {
            Ok(Exchange::KeepAlive) => {}
            Ok(Exchange::Close) => break,
            Err(reason) => {
                push_request_failure(shared, offset_secs, host, &line, &reason);
                crate::error_log::flow_echo("proxy.request", "内建 TLS 请求失败", &reason);
                return Ok(());
            }
        }
        match read_head(&mut stream) {
            Ok(next) => head = next,
            // Zero bytes here is the ordinary end of a keep-alive connection.
            Err((0, _)) => break,
            Err((read, reason)) => {
                proxy_log(
                    offset_secs,
                    &format!("{line}: 后续请求头读取失败（已读 {read} 字节）: {reason}"),
                );
                break
            }
        }
    }
    Ok(())
}

/// One row for "the CONNECT never became a tunnel".
fn push_connect_failure(
    shared: &Arc<Mutex<ProxyBuffer>>,
    offset_secs: i32,
    started: f64,
    host: &str,
    head_lines: &[&str],
    reason: &str,
) {
    let mut request = make_request(offset_secs, started);
    request.source = "mitm".to_string();
    request.method = "CONNECT".to_string();
    request.url = format!("https://{host}/");
    request.host = host.to_string();
    request.path = "/".to_string();
    request.scheme = "https".to_string();
    request.status_text = "HTTPS 隧道 · 内建 MITM 握手失败".to_string();
    request.mime_type = "application/octet-stream".to_string();
    request.duration_ms = ((now_millis() - started).max(0.0) * 1000.0) as u32;
    request.request_headers = header_pairs(head_lines);
    request.error = reason.to_string();
    redact(&mut request);
    push_request(shared, request);
}

/// One row for a decrypted request whose upstream leg failed.
fn push_request_failure(
    shared: &Arc<Mutex<ProxyBuffer>>,
    offset_secs: i32,
    host: &str,
    request_line: &str,
    reason: &str,
) {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut request = make_request(offset_secs, now_millis());
    request.source = "mitm".to_string();
    request.method = method;
    request.url = format!("https://{host}{path}");
    request.host = host.to_string();
    request.path = path;
    request.scheme = "https".to_string();
    request.error = reason.to_string();
    redact(&mut request);
    push_request(shared, request);
}

fn handle_connection(
    mut client: TcpStream,
    source: &str,
    shared: Arc<Mutex<ProxyBuffer>>,
    stop: Arc<AtomicBool>,
    offset_secs: i32,
    decrypt: Option<Arc<Decrypt>>,
) {
    let connected = now_millis();
    proxy_log(offset_secs, &format!("{source}: 连接建立"));
    // `read_head` no longer owns the timeout policy: the plain socket needs a 10s budget for
    // the request head, while a TLS-terminated stream keeps whatever its handshake set.
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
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
        handle_connect(
            client,
            &request_line,
            &rest,
            &shared,
            stop,
            offset_secs,
            decrypt,
        )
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
        // Use the connection start (not the failure moment) so a 5s upstream wait shows
        // 5000ms here too, matching the "等待 Nms" in the reason. A failed row with 0ms
        // used to make the table contradict its own error text.
        let mut request = make_request(offset_secs, connected);
        request.method = method;
        request.url = target;
        request.host = host;
        request.path = path;
        request.scheme = scheme;
        request.duration_ms = ((now_millis() - connected).max(0.0) * 1000.0) as u32;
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
    /// `None` = metadata only, which is the default and the only honest answer on a device
    /// that does not trust our CA.
    decrypt: Option<Arc<Decrypt>>,
}

/// Which domains this capture is allowed to terminate TLS for.
///
/// The whitelist is per capture, not global: decryption is a deliberate act on specific
/// hosts, never "everything this phone does". An empty list therefore means metadata only.
pub(crate) struct Decrypt {
    hosts: Vec<String>,
    ca: Arc<tls::CertAuthority>,
}

impl Decrypt {
    pub(crate) fn new(hosts: Vec<String>, ca: Arc<tls::CertAuthority>) -> Arc<Self> {
        Arc::new(Self { hosts, ca })
    }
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
            "未绑定来源，归入网络代理",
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
                let (shared, route_stop, offset_secs, serial, decrypt) = {
                    let table = routes.lock().unwrap_or_else(|p| p.into_inner());
                    let offset = table.first().map(|r| r.offset_secs).unwrap_or(0);
                    let hit = route_for(&table, source).map(|route| {
                        (
                            Arc::clone(&route.shared),
                            Arc::clone(&route.stop),
                            route.offset_secs,
                            route.serial.clone(),
                            route.decrypt.clone(),
                        )
                    });
                    drop(table);
                    match hit {
                        Some(d) => d,
                        None => {
                            let (shared, flag) = unnamed_source(&unnamed, source);
                            (shared, flag, offset, format!("proxy/{source}"), None)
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
                    handle_connection(
                        stream,
                        &source.to_string(),
                        shared,
                        route_stop,
                        offset_secs,
                        decrypt,
                    )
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
        decrypt: Option<Arc<Decrypt>>,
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
                    "还没有开启代理。请先在左侧「网络代理」里开启，再回到这里开始原生接口采集。"
                        .to_string(),
                );
            }
            runtime
                .endpoint()
                .ok_or_else(|| "代理没有在监听，请先在左侧「网络代理」里重新开启。".to_string())?
        };
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let route = Route {
            serial: serial.to_string(),
            ip,
            offset_secs,
            shared: Arc::clone(&shared),
            stop: Arc::clone(&stop),
            decrypt,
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
                    None => "未识别设备 IP，请求将显示在网络代理页",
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
                    None => "未识别设备 IP：请求会显示在网络代理页".to_string(),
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
            decrypt: None,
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
        let device = route("07724S000011", [192, 168, 1, 20]);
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
            .expect("应能开启网络代理");
        let mut client = TcpStream::connect(&endpoint).expect("应能连上网络代理");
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
        assert_eq!(&rows.len(), &1, "网络代理应把这个来源的请求收下来");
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
        let err = ProxyCapture::start(&runtime, &adb_path, "NO_SUCH_DEVICE", 0, "test".into(), None)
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
    /// 未绑定来源（网络代理页），由 UI 明确提示。原兜底会把陌生客户端混进设备表格。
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
        client_hello_with(host, &[])
    }

    /// Same, plus an ALPN extension listing `alpns` (empty means "no ALPN extension").
    fn client_hello_with(host: &str, alpns: &[&str]) -> Vec<u8> {
        let mut exts: Vec<u8> = Vec::new();
        // SNI: type 0x0000, body = ServerNameList { len, [ type, len, name ] }
        let mut name = vec![0u8, 0, 0];
        name[1..3].copy_from_slice(&(host.len() as u16).to_be_bytes());
        name.extend_from_slice(host.as_bytes());
        let mut list = vec![0u8, 0];
        list[0..2].copy_from_slice(&(name.len() as u16).to_be_bytes());
        list.extend_from_slice(&name);
        exts.extend_from_slice(&[0x00, 0x00]);
        exts.extend_from_slice(&(list.len() as u16).to_be_bytes());
        exts.extend_from_slice(&list);
        // ALPN: type 0x0010, body = ProtocolNameList { len, [ len, name ]... }
        if !alpns.is_empty() {
            let mut protos = Vec::new();
            for proto in alpns {
                protos.push(proto.len() as u8);
                protos.extend_from_slice(proto.as_bytes());
            }
            let mut body = Vec::with_capacity(protos.len() + 2);
            body.extend_from_slice(&(protos.len() as u16).to_be_bytes());
            body.extend_from_slice(&protos);
            exts.extend_from_slice(&[0x00, 0x10]);
            exts.extend_from_slice(&(body.len() as u16).to_be_bytes());
            exts.extend_from_slice(&body);
        }

        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[0u8; 32]); // random
        body.push(0); // session id length
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]); // one cipher suite
        body.extend_from_slice(&[0x01, 0x00]); // one compression method
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);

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
    fn reads_the_alpn_list_the_client_offered() {
        assert_eq!(
            parse_alpn(&client_hello_with("a.cn", &["h2", "http/1.1"])),
            vec!["h2".to_string(), "http/1.1".to_string()]
        );
        assert_eq!(
            parse_alpn(&client_hello_with("a.cn", &["h2"])),
            vec!["h2".to_string()],
            "只有 h2 时也要如实读出来"
        );
        assert!(
            parse_alpn(&client_hello("a.cn")).is_empty(),
            "没有 ALPN 扩展时返回空列表，而不是瞎猜"
        );
        assert!(parse_alpn(b"not tls at all").is_empty());
    }

    /// The gate that makes a catch-all whitelist safe: terminate only what said HTTP/1.1.
    #[test]
    fn only_http1_clients_get_their_tls_terminated() {
        assert_eq!(
            decrypt_decision(&client_hello_with("a.cn", &["h2", "http/1.1"])),
            DecryptDecision::Http1
        );
        assert_eq!(
            decrypt_decision(&client_hello_with("a.cn", &["http/1.1"])),
            DecryptDecision::Http1
        );
        assert!(matches!(
            decrypt_decision(&client_hello_with("a.cn", &["h2"])),
            DecryptDecision::Passthrough(reason) if reason.contains("HTTP/2")
        ));
        assert!(matches!(
            decrypt_decision(&client_hello("a.cn")),
            DecryptDecision::Passthrough(reason) if reason.contains("ALPN")
        ));
        // 非 TLS（比如用户把白名单填成了明文端口）：透传，不能当握手失败丢掉。
        assert!(matches!(
            decrypt_decision(b"GET / HTTP/1.1\r\n\r\n"),
            DecryptDecision::Passthrough(_)
        ));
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
        let routes = vec![route("07724S000011", [172, 21, 33, 12])];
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
            decrypt: None,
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
    fn overflowing_text_is_spilled_to_disk_and_decoded_in_full() {
        // 溢出时开启落盘：内存仍只留 2MB，但磁盘副本持有完整字节，
        // finish 后文件里是可读文本（含中文），长度等于原始完整响应。
        let mut capture = BodyCapture {
            spill_allowed: true,
            ..Default::default()
        };
        let tail = "尾部完整内容——中文不能被截断";
        let full = format!("{}{}", "a".repeat(MAX_BODY + 64), tail);
        for chunk in full.as_bytes().chunks(9 * 1024) {
            capture.append(chunk);
        }
        assert!(capture.truncated);
        assert_eq!(capture.bytes.len(), MAX_BODY, "内存副本仍封顶 2MB");

        let id = capture.finish(false, "");
        assert!(!id.is_empty(), "溢出文本应生成落盘 token");
        let path = body_file_path(&id).expect("合法 token 应有路径");
        let decoded = std::fs::read_to_string(&path).unwrap();
        remove_body(&id);
        assert!(!path.exists(), "remove_body 应删掉副本");
        assert_eq!(decoded, full, "落盘文本必须与完整响一一字不差");
        assert!(decoded.ends_with(tail), "末尾中文必须完整");

        // 小响应也全量落盘：不再等 2MB 溢出，几 KB 的文本同样有完整副本。
        let mut small = BodyCapture {
            spill_allowed: true,
            ..Default::default()
        };
        let tiny = r#"{"code":0,"msg":"小响应也要落盘"}"#;
        small.append(tiny.as_bytes());
        assert!(!small.truncated, "小响应不应标记内存预览截断");
        let small_id = small.finish(false, "");
        assert!(!small_id.is_empty(), "小响应也应生成落盘 token");
        let small_path = body_file_path(&small_id).unwrap();
        assert_eq!(std::fs::read_to_string(&small_path).unwrap(), tiny);
        remove_body(&small_id);

        // 未开启落盘时（二进制响应 / 测试 default）不产生文件。
        let mut plain = BodyCapture::default();
        plain.append(&vec![b'x'; MAX_BODY + 16]);
        assert!(plain.finish(false, "").is_empty());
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
        // A bare "上游未返回任何响应" told the reader nothing. The 502 body must carry
        // the target, the wait and the byte count so the failure is diagnosable. Dropping
        // the socket can surface as either EOF or RST, so assert the shared context only.
        assert!(text.contains(&format!("目标 127.0.0.1:{}", addr.port())), "{text}");
        assert!(text.contains("等待 "), "{text}");
        assert!(text.contains("0 字节"), "{text}");
        handle.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn failure_detail_carries_target_wait_and_bytes() {
        let detail = failure_detail(
            now_millis() - 250.0,
            "jzjx-api-test.hailiangjy.com",
            80,
            Some(12),
            "上游未返回任何响应",
        );
        assert!(detail.starts_with("上游未返回任何响应"), "{detail}");
        assert!(detail.contains("目标 jzjx-api-test.hailiangjy.com:80"), "{detail}");
        assert!(detail.contains("等待 "), "{detail}");
        assert!(detail.contains("已发 12 字节"), "{detail}");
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
        let mut capture = ProxyCapture::start(&runtime, &adb_path, &serial, 0, "test".into(), None)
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

    /// 内建 MITM 的骨架验证：200 先回 → 用自家 CA 完成握手 → 解密后的请求被解析入库 →
    /// 上游不可达时既回 502 又在行上留原因。不依赖真机与外网。
    #[test]
    fn mitm_tunnel_terminates_tls_and_records_a_readable_failure() {
        use rustls::pki_types::ServerName;
        use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

        let dir = std::env::temp_dir().join(format!("loglens-mitm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ca = Arc::new(tls::CertAuthority::load_or_create(&dir).unwrap());

        // Bind then drop: the port is known-closed when the tunnel dials its upstream.
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = probe.local_addr().unwrap().port();
        drop(probe);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));

        let server_shared = Arc::clone(&shared);
        let server_ca = Arc::clone(&ca);
        let tunnel = std::thread::spawn(move || {
            let (client, _) = listener.accept().unwrap();
            let decrypt = Decrypt::new(vec!["localhost".to_string()], server_ca);
            // 走真实的入口：先读走 CONNECT 头，再进内建 MITM —— 直接调 handle_connect 会把
            // 客户端已经发来的 CONNECT 字节留在 TLS 流里，握手必然 decode_error。
            handle_connection(
                client,
                "test",
                server_shared,
                Arc::new(AtomicBool::new(false)),
                0,
                Some(decrypt),
            );
        });

        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(b"CONNECT localhost:443 HTTP/1.1\r\n\r\n").unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(
            String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"),
            "CONNECT 必须先被确认，否则客户端不会开始握手"
        );

        let mut roots = RootCertStore::empty();
        roots.add(ca.ca_der()).unwrap();
        let mut config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let conn = ClientConnection::new(
            Arc::new(config),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut tls = StreamOwned::new(conn, sock);
        tls.write_all(
            format!("GET /probe HTTP/1.1\r\nHost: localhost:{dead_port}\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut response = Vec::new();
        let _ = tls.read_to_end(&mut response);
        assert!(
            String::from_utf8_lossy(&response).contains("502"),
            "上游连不上必须给客户端一个 502，而不是静默断开: {}",
            String::from_utf8_lossy(&response)
        );

        tunnel.join().unwrap();

        let buffer = shared.lock().unwrap();
        let row = buffer
            .pending
            .iter()
            .find(|r| r.path == "/probe")
            .expect("解密后的请求必须入库");
        assert_eq!(row.scheme, "https");
        assert!(!row.error.is_empty(), "上游失败要写在行上");
        drop(buffer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用 IP 直连的客户端不发 SNI（RFC 6066）。此时选证要回落到 CONNECT 的 host，否则
    /// 握手直接失败 —— 一条本来能走通（只记元数据）的隧道就被解密器「弄断」了。
    #[test]
    fn a_client_without_sni_still_gets_a_leaf_for_the_connect_host() {
        use rustls::pki_types::ServerName;
        use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
        use std::net::IpAddr;

        let dir = std::env::temp_dir().join(format!("loglens-mitm-nosni-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ca = Arc::new(tls::CertAuthority::load_or_create(&dir).unwrap());

        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = probe.local_addr().unwrap().port();
        drop(probe);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let server_ca = Arc::clone(&ca);
        let server_shared = Arc::clone(&shared);
        let tunnel = std::thread::spawn(move || {
            let (client, _) = listener.accept().unwrap();
            let decrypt = Decrypt::new(vec!["*".to_string()], server_ca);
            handle_connection(
                client,
                "test",
                server_shared,
                Arc::new(AtomicBool::new(false)),
                0,
                Some(decrypt),
            );
        });

        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(format!("CONNECT 127.0.0.1:{dead_port} HTTP/1.1\r\n\r\n").as_bytes())
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }

        let mut roots = RootCertStore::empty();
        roots.add(ca.ca_der()).unwrap();
        let mut config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        // IpAddress 作为 ServerName 时 rustls 不会发 SNI。
        let conn = ClientConnection::new(
            Arc::new(config),
            ServerName::from(IpAddr::from([127, 0, 0, 1])),
        )
        .unwrap();
        let mut tls = StreamOwned::new(conn, sock);
        tls.write_all(
            format!("GET /probe HTTP/1.1\r\nHost: 127.0.0.1:{dead_port}\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut response = Vec::new();
        let _ = tls.read_to_end(&mut response);
        assert!(
            String::from_utf8_lossy(&response).contains("502"),
            "无 SNI 也要能握手：{}",
            String::from_utf8_lossy(&response)
        );

        tunnel.join().unwrap();
        let buffer = shared.lock().unwrap();
        assert!(
            buffer.pending.iter().any(|r| r.path == "/probe"),
            "无 SNI 的请求也要入库"
        );
        drop(buffer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 客户端拒绝证书时给的建议必须区分「没装 CA」和「装了但 App 不认」——
    /// 两者的修法完全不同，而 alert 本身已经能区分。
    #[test]
    fn a_refusal_alert_tells_the_reader_what_to_fix() {
        assert!(tls_refusal_hint("received fatal alert: CertificateUnknown").contains("不信任"));
        assert!(tls_refusal_hint("received fatal alert: UnknownCA").contains("不信任"));
        assert!(tls_refusal_hint("received fatal alert: BadCertificate").contains("无效"));
        assert!(tls_refusal_hint("received fatal alert: CertificateExpired").contains("过期"));
        assert!(tls_refusal_hint("received fatal alert: HandshakeFailure").contains("固定"));
        assert!(tls_refusal_hint("received fatal alert: DecryptError").contains("无法解析"));
        assert!(tls_refusal_hint("connection reset by peer").contains("未说明原因"));
    }

    /// `*` 的安全性承诺：非 HTTP 的隧道不能因为「填了全解密」而被切断。
    ///
    /// 用一个只认 6 个原始字节的上游冒充 MQTT 之类的私有协议，验证字节原样到达、回包
    /// 原样带回，并且表里那行写清了为什么没解密。
    #[test]
    fn a_wildcard_whitelist_relays_non_http_tunnels_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("loglens-mitm-star-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ca = Arc::new(tls::CertAuthority::load_or_create(&dir).unwrap());

        const FRAME: [u8; 6] = [0x10, 0x04, b'M', b'Q', b'T', b'T'];
        const REPLY: [u8; 4] = [0x20, 0x02, 0x00, 0x00];

        let upstream_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        let upstream = std::thread::spawn(move || {
            let (mut sock, _) = upstream_listener.accept().unwrap();
            let mut got = [0u8; 6];
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.read_exact(&mut got).unwrap();
            sock.write_all(&REPLY).unwrap();
            got
        });

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(ProxyBuffer::default()));
        let server_shared = Arc::clone(&shared);
        let tunnel = std::thread::spawn(move || {
            let (client, _) = listener.accept().unwrap();
            let decrypt = Decrypt::new(vec!["*".to_string()], ca);
            handle_connection(
                client,
                "test",
                server_shared,
                Arc::new(AtomicBool::new(false)),
                0,
                Some(decrypt),
            );
        });

        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sock.write_all(format!("CONNECT 127.0.0.1:{upstream_port} HTTP/1.1\r\n\r\n").as_bytes())
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));

        sock.write_all(&FRAME).unwrap();
        let mut reply = [0u8; 4];
        sock.read_exact(&mut reply).unwrap();
        assert_eq!(reply, REPLY, "非 HTTP 隧道必须双向原样透传");
        drop(sock);

        assert_eq!(upstream.join().unwrap(), FRAME, "上游收到的字节不能被动过");
        tunnel.join().unwrap();

        let buffer = shared.lock().unwrap();
        let row = buffer
            .pending
            .iter()
            .find(|r| r.method == "CONNECT")
            .expect("透传的隧道也要在表里留一行");
        assert!(
            row.status_text.contains("非 TLS"),
            "行上要写清为什么没解密，实际是：{}",
            row.status_text
        );
        // `mitm` 专指解密后的明文请求；这一行只有隧道元数据，仍是代理层的记录。
        assert_eq!(row.source, "proxy");
        drop(buffer);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
