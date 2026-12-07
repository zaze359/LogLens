//! Android 设备实时镜像与操控。
//!
//! `screenrecord --output-format=h264 -` 把 H264 Annex-B 裸流直接写到 stdout：不落设备文件，
//! 也不需要 scrcpy / ffmpeg。本模块拥有三个东西：adb 子进程、有界 stdout 读取线程、以及
//! 把 Annex-B 换成 WebCodecs 可解码的 AVCC 帧的纯函数。所有停止路径都经过 [`LiveMirror::stop`]，
//! 保证设备侧不会留下 screenrecord，旋转设置也会回到启动前的值。

use crate::adb;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

/// 帧事件名。载荷是 [`LiveFrame`]，前端按 serial 过滤。
pub const FRAME_EVENT: &str = "device-live-frame";
/// 起停 / 错误事件名。载荷是 [`LiveMirrorStatus`]。
pub const STATUS_EVENT: &str = "device-live-status";

const NAL_BUFFER_MAX: usize = 2 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 512 * 1024;
const STDERR_MAX_BYTES: usize = 16 * 1024;
const START_PROBE: Duration = Duration::from_millis(700);
const STOP_GRACE: Duration = Duration::from_secs(3);

/// 一帧 H264。WebCodecs 默认吃 AVCC 长度前缀，所以 `data` 不是原始 Annex-B。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveFrame {
    pub serial: String,
    /// `avc1.PPCCLL`，从 SPS 的前三个字节取。
    pub codec: String,
    /// base64 AVCDecoderConfigurationRecord（SPS/PPS）。
    pub description: String,
    /// base64 AVCC access unit。
    pub data: String,
    /// 进程内单调时钟偏移（微秒），不能换成系统时间。
    pub timestamp_us: u64,
    /// 含 IDR，WebCodecs 的 `type: "key"`。
    pub key: bool,
    /// SPS/PPS 变化，前端需要重新 configure 解码器。
    pub config_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveMirrorStatus {
    pub serial: String,
    pub running: bool,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub error: String,
}

/// 前端发来的操控动作。`kind` 是内部标签，TS 侧是同名联合类型。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum LiveInputAction {
    Tap {
        x: i32,
        y: i32,
    },
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    },
    /// Android KeyEvent 的 KEYCODE_* 数值。
    Key {
        code: u32,
    },
    Text {
        value: String,
    },
    /// 0 / 90 / 180 / 270。
    Rotate {
        rotation: u32,
    },
}

/// 画质档位只接受前端已知的三档，避免 `--size 1x1` 这类设备侧报错。
pub fn validate_quality(max_dimension: u32, bitrate_bps: u32) -> Result<(u32, u32), String> {
    let expected = match max_dimension {
        480 => 1_200_000,
        720 => 2_000_000,
        1080 => 4_000_000,
        _ => {
            return Err("画质只支持 480 / 720 / 1080 三档".to_string());
        }
    };
    if !(200_000..=8_000_000).contains(&bitrate_bps) {
        return Err("码率需在 200000 ~ 8000000 之间".to_string());
    }
    // 前端从固定档位表取值；后端仍按档位纠正，避免 UI 与设备侧参数悄悄分叉。
    Ok((max_dimension, bitrate_bps.clamp(expected / 2, expected * 2)))
}

/// `wm size` 的原始尺寸按最长边缩小，各维取偶数（screenrecord 对奇数尺寸会报错）。
pub fn scaled_size(width: u32, height: u32, max_dimension: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_dimension == 0 {
        return (720, 1280);
    }
    let longest = width.max(height);
    let scale = if longest > max_dimension {
        max_dimension as f32 / longest as f32
    } else {
        1.0
    };
    let even = |v: f32| -> u32 { ((v * scale).round() as u32 / 2 * 2).max(2) };
    (even(width as f32), even(height as f32))
}

/// 从 `adb shell wm size` 的输出里取 `Physical size: WxH`。
pub fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    let line = text.lines().find(|l| l.contains("Physical size:"))?;
    let size = line.split("Physical size:").nth(1)?.trim();
    let mut parts = size.split('x');
    let width = parts.next()?.trim().parse::<u32>().ok()?;
    let height = parts.next()?.trim().parse::<u32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// `dumpsys display` 里的当前显示尺寸。`wm size` 只报物理竖屏尺寸，设备横屏时
/// 会拿它去算 `--size`，结果 screenrecord 把横屏内容塞进竖屏画布，画面只剩中间一小条。
/// 优先取 `mOverrideDisplayInfo`（当前旋转后的尺寸），再退回 `mBaseDisplayInfo`。
fn parse_display_info_size(text: &str, marker: &str) -> Option<(u32, u32)> {
    let pos = text.find(marker)?;
    let tail = &text[pos..];
    let line_end = tail.find('\n').unwrap_or(tail.len());
    let line = &tail[..line_end];
    let real_pos = line.find("real ")?;
    let mut parts = line[real_pos + 5..].split_whitespace();
    // dumpsys 里是 `real 1920 x 1200,`，高度后面带逗号，得先剥掉。
    let width = parts.next()?.trim_end_matches(',').parse::<u32>().ok()?;
    if parts.next()? != "x" {
        return None;
    }
    let height = parts.next()?.trim_end_matches(',').parse::<u32>().ok()?;
    if width > 0 && height > 0 {
        Some((width, height))
    } else {
        None
    }
}

pub fn parse_display_size(text: &str) -> Option<(u32, u32)> {
    [
        "mOverrideDisplayInfo=DisplayInfo{",
        "mBaseDisplayInfo=DisplayInfo{",
    ]
    .iter()
    .find_map(|marker| parse_display_info_size(text, marker))
}

/// 找下一个 `00 00 01` 起始码，返回其第一个字节的下标。
fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    if from + 2 > data.len() {
        return None;
    }
    (from..=data.len() - 3).find(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)
}

/// 起始码前的零属于 4 字节起始码，不属于 NAL。
fn trim_trailing_zeros(nal: &[u8]) -> &[u8] {
    let mut end = nal.len();
    while end > 0 && nal[end - 1] == 0 {
        end -= 1;
    }
    &nal[..end]
}

/// 把完整 Annex-B 流切成 NAL（不含起始码）。跨 chunk 的 NAL 留给增量解析器。
pub fn split_annexb_units(data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut cursor = 0;
    while let Some(idx) = find_start_code(data, cursor) {
        let start = idx + 3;
        cursor = start;
        let end = find_start_code(data, cursor).unwrap_or(data.len());
        let nal = trim_trailing_zeros(&data[start..end]);
        if !nal.is_empty() {
            units.push(nal);
        }
        cursor = end;
    }
    units
}

/// `avc1.PPCCLL`：SPS 的第 2/3/4 字节分别是 profile / constraints / level。
pub fn codec_string(sps: &[u8]) -> String {
    if sps.len() < 4 {
        return "avc1.42E01E".to_string();
    }
    format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3])
}

/// AVCDecoderConfigurationRecord：WebCodecs 用它配置解码器，SPS/PPS 不必塞进每个 chunk。
pub fn avcc_description(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sps.len() + pps.len() + 11);
    out.extend_from_slice(&[
        1,
        *sps.get(1).unwrap_or(&0x42),
        *sps.get(2).unwrap_or(&0),
        *sps.get(3).unwrap_or(&0x1e),
        0xff,
        0xe1,
        (sps.len() >> 8) as u8,
        sps.len() as u8,
    ]);
    out.extend_from_slice(sps);
    out.extend_from_slice(&[1, (pps.len() >> 8) as u8, pps.len() as u8]);
    out.extend_from_slice(pps);
    out
}

/// 每个 NAL 前面加 4 字节大端长度，得到 WebCodecs `EncodedVideoChunk` 的 AVCC 数据。
pub fn build_avcc_frame(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let len = nal.len() as u32;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// 增量 Annex-B → AVCC 帧组装。真机抓到的流每个 VCL NAL 就是一帧（2s/166 帧），
/// 所以按 VCL 边界切帧；多 slice 帧的 ROM 会在下次 SPS 变化时重新同步。
struct AnnexBParser {
    serial: String,
    buf: Vec<u8>,
    nal_start: Option<usize>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    description: Option<Vec<u8>>,
    codec: String,
    config_changed: bool,
    frame: Vec<Vec<u8>>,
    frame_has_vcl: bool,
    frame_key: bool,
    /// WebCodecs 在 configure / 换配置后必须先收到 IDR，否则画面一直是空的。
    waiting_for_key: bool,
}

impl AnnexBParser {
    fn new(serial: String) -> Self {
        Self {
            serial,
            buf: Vec::new(),
            nal_start: None,
            sps: None,
            pps: None,
            description: None,
            codec: String::new(),
            config_changed: false,
            frame: Vec::new(),
            frame_has_vcl: false,
            frame_key: false,
            waiting_for_key: true,
        }
    }

    fn rebuild_description(&mut self) {
        let (Some(sps), Some(pps)) = (self.sps.as_deref(), self.pps.as_deref()) else {
            return;
        };
        let next = avcc_description(sps, pps);
        if self.description.as_deref() != Some(next.as_slice()) {
            self.description = Some(next);
            self.codec = codec_string(sps);
            self.config_changed = true;
            // 新 description 要重新 configure 解码器；同样必须先等一个 IDR。
            self.waiting_for_key = true;
        }
    }

    fn process_nal(&mut self, nal: &[u8], started: Instant) -> Option<LiveFrame> {
        match nal[0] & 0x1f {
            7 => {
                if self.sps.as_deref() != Some(nal) {
                    self.sps = Some(nal.to_vec());
                    self.rebuild_description();
                }
                None
            }
            8 => {
                if self.pps.as_deref() != Some(nal) {
                    self.pps = Some(nal.to_vec());
                    self.rebuild_description();
                }
                None
            }
            1 | 5 => {
                let previous = if self.frame_has_vcl {
                    self.flush(started)
                } else {
                    None
                };
                self.frame_key |= nal[0] & 0x1f == 5;
                self.frame_has_vcl = true;
                self.frame.push(nal.to_vec());
                previous
            }
            // SEI / AUD 等辅助 NAL 跟着当前帧走；没有 description 时还不能发帧。
            _ => {
                if self.description.is_some() {
                    self.frame.push(nal.to_vec());
                }
                None
            }
        }
    }

    fn flush(&mut self, started: Instant) -> Option<LiveFrame> {
        if !self.frame_has_vcl || self.description.is_none() {
            self.frame.clear();
            self.frame_has_vcl = false;
            self.frame_key = false;
            return None;
        }
        let avcc = build_avcc_frame(&self.frame);
        self.frame.clear();
        self.frame_has_vcl = false;
        let key = self.frame_key;
        self.frame_key = false;
        if avcc.is_empty() || avcc.len() > MAX_FRAME_BYTES {
            return None;
        }
        if self.waiting_for_key && !key {
            // 设备刚启动时可能先吐几帧 P 帧。发给刚 configure 的解码器只会被丢弃，
            // 用户看到的就是「一直没画面，操作一下才出现」，所以这里直接等 IDR。
            return None;
        }
        if key {
            self.waiting_for_key = false;
        }
        let engine = base64::engine::general_purpose::STANDARD;
        Some(LiveFrame {
            serial: self.serial.clone(),
            codec: self.codec.clone(),
            description: engine.encode(self.description.as_deref().unwrap_or_default()),
            data: engine.encode(avcc),
            timestamp_us: started.elapsed().as_micros() as u64,
            key,
            config_changed: std::mem::take(&mut self.config_changed),
        })
    }

    fn push(&mut self, chunk: &[u8], started: Instant) -> Vec<LiveFrame> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let Some(idx) = find_start_code(&self.buf, self.nal_start.unwrap_or(0)) else {
                break;
            };
            if let Some(prev) = self.nal_start {
                let nal = trim_trailing_zeros(&self.buf[prev..idx]).to_vec();
                if !nal.is_empty() {
                    // 旋转时新的 SPS/PPS 可能夹在两帧之间。先把上一帧发出去再换配置，
                    // 否则新 codec 会错误地标到用旧参数编码的那一帧上。
                    if matches!(nal[0] & 0x1f, 7 | 8) && self.frame_has_vcl {
                        if let Some(frame) = self.flush(started) {
                            out.push(frame);
                        }
                    }
                    if let Some(frame) = self.process_nal(&nal, started) {
                        out.push(frame);
                    }
                }
            }
            self.nal_start = Some(idx + 3);
        }
        // 已处理的 NAL 前缀定期丢掉，避免长会话无界增长。
        if let Some(start) = self.nal_start {
            if start > 64 * 1024 {
                self.buf.drain(..start);
                self.nal_start = Some(0);
            }
        }
        if self.buf.len() > NAL_BUFFER_MAX {
            self.buf.clear();
            self.nal_start = None;
            self.frame.clear();
            self.frame_has_vcl = false;
            self.frame_key = false;
            self.waiting_for_key = true;
        }
        // 只处理已被下一个起始码封口的 NAL：chunk 里最后那个 NAL 可能还没写完，
        // 提前发会送出半帧。代价是画面始终落后约一帧（25fps 下约 40ms）。
        out
    }
}

/// 前端按视频帧坐标（如 720×450）上报点击，而 `input tap/swipe` 用的是设备当前
/// 显示坐标（如 1920×1200）。不换算就会「点得越靠边偏得越多」；中心点偏差最小。
/// 只有坐标类动作需要换算，按键 / 文本 / 旋转原样透传。
pub fn scale_input_action(
    action: &LiveInputAction,
    frame_width: u32,
    frame_height: u32,
    device_width: u32,
    device_height: u32,
) -> LiveInputAction {
    let map = |v: i32, from: u32, to: u32| -> i32 {
        if from == 0 {
            return v;
        }
        ((v as f64 * to as f64 / from as f64).round() as i32).clamp(0, to as i32)
    };
    match action {
        LiveInputAction::Tap { x, y } => LiveInputAction::Tap {
            x: map(*x, frame_width, device_width),
            y: map(*y, frame_height, device_height),
        },
        LiveInputAction::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => LiveInputAction::Swipe {
            x1: map(*x1, frame_width, device_width),
            y1: map(*y1, frame_height, device_height),
            x2: map(*x2, frame_width, device_width),
            y2: map(*y2, frame_height, device_height),
            duration_ms: *duration_ms,
        },
        other => other.clone(),
    }
}

/// 设备 shell 脚本只由校验过的数字和转义后的文本拼成，不经本地 shell。
pub fn input_script(action: &LiveInputAction) -> Result<String, String> {
    let clamped = |v: i32| -> i32 { v.clamp(0, 4096) };
    match action {
        LiveInputAction::Tap { x, y } => Ok(format!("input tap {} {}", clamped(*x), clamped(*y))),
        LiveInputAction::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => Ok(format!(
            "input swipe {} {} {} {} {}",
            clamped(*x1),
            clamped(*y1),
            clamped(*x2),
            clamped(*y2),
            (*duration_ms).clamp(1, 10_000)
        )),
        LiveInputAction::Key { code } => {
            if *code == 0 || *code > 300 {
                return Err("无效的按键编码".to_string());
            }
            Ok(format!("input keyevent {code}"))
        }
        LiveInputAction::Text { value } => {
            let escaped = escape_input_text(value)?;
            Ok(format!("input text {}", adb::shell_quote(&escaped)))
        }
        LiveInputAction::Rotate { rotation } => {
            let step = match rotation {
                0 => 0,
                90 => 1,
                180 => 2,
                270 => 3,
                _ => return Err("旋转角度只能是 0 / 90 / 180 / 270".to_string()),
            };
            Ok(format!(
                "settings put system accelerometer_rotation 0; settings put system user_rotation {step}"
            ))
        }
    }
}

/// `input text` 用 `%s` 表示空格；shell 特殊字符先反斜杠转义，再交给 `shell_quote`。
/// 中文/emoji 走不到这里——`input text` 的 KeyCharacterMap 不支持，前端也会提示。
pub fn escape_input_text(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("请输入要发送的文本".to_string());
    }
    if value.chars().count() > 256 {
        return Err("文本最多 256 个字符".to_string());
    }
    if value.chars().any(|c| c.is_control()) {
        return Err("文本不能包含换行或控制字符".to_string());
    }
    if !value.is_ascii() {
        return Err("当前只支持英文、数字和空格，暂不支持中文输入".to_string());
    }
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            '\\' | '%' | '\'' | '&' | ';' | '$' | '"' | '(' | ')' | '<' | '>' | '|' | '*' | '?'
            | '[' | ']' | '{' | '}' | '`' | '#' | '~' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    Ok(out)
}

fn drain_stderr<R: Read>(mut reader: R, sink: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let mut buf = sink.lock().unwrap_or_else(|p| p.into_inner());
                if buf.len() < STDERR_MAX_BYTES {
                    let room = STDERR_MAX_BYTES - buf.len();
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
}

fn stderr_text(sink: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = sink.lock().unwrap_or_else(|p| p.into_inner()).clone();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn explain_start_error(detail: String) -> String {
    if detail.contains("INVALID_LAYER_STACK") {
        format!("{detail}。请先点亮并解锁设备屏幕再试")
    } else if detail.contains("unknown option") || detail.contains("Unrecognized") {
        format!("{detail}。该设备的 screenrecord 不支持 H264 裸流输出")
    } else {
        detail
    }
}

fn emit_status(app: &AppHandle, status: &LiveMirrorStatus) {
    let _ = app.emit(STATUS_EVENT, status);
}

/// 一台设备上的一段实时镜像。只在 AppState 的 map 里存一个；`stop` 幂等，`Drop` 兜底。
pub struct LiveMirror {
    serial: String,
    adb: PathBuf,
    child: Child,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    codec: Arc<Mutex<String>>,
    /// 视频帧尺寸（`screenrecord --size` 缩放后），前端 canvas 的坐标域。
    width: u32,
    height: u32,
    /// 设备当前显示尺寸，`input tap/swipe` 用的物理坐标域。
    device_width: u32,
    device_height: u32,
    original_rotation: Option<(String, String)>,
    app: AppHandle,
    started_at: Instant,
    stopped: bool,
}

impl LiveMirror {
    /// 启动 adb 子进程与读取线程，并给设备一个短探针窗口：熄屏 / 不支持裸流时
    /// 在 `start` 就返回中文错误，而不是让面板一直等不到第一帧。
    pub fn start(
        app: AppHandle,
        serial: &str,
        max_dimension: u32,
        bitrate_bps: u32,
    ) -> Result<Self, String> {
        let serial = serial.trim();
        if serial.is_empty() {
            return Err("未指定设备，请先在设备栏连接".to_string());
        }
        let (max_dimension, bitrate) = validate_quality(max_dimension, bitrate_bps)?;
        let adb = adb::locate().ok_or_else(|| adb::NOT_FOUND.to_string())?;
        let wm_out =
            adb::run(&adb, &adb::control_shell_args(serial, "wm size")).unwrap_or_default();
        let display_out =
            adb::run(&adb, &adb::control_shell_args(serial, "dumpsys display")).unwrap_or_default();
        // 设备物理尺寸和视频帧尺寸分开记：前者用于 input 坐标换算，后者用于录屏。
        let (device_width, device_height) = parse_display_size(&display_out)
            .or_else(|| parse_wm_size(&wm_out))
            .unwrap_or((720, 1280));
        let (width, height) = scaled_size(device_width, device_height, max_dimension);
        let args = adb::control_args(
            serial,
            &[
                "exec-out".to_string(),
                "screenrecord".to_string(),
                "--output-format=h264".to_string(),
                "--size".to_string(),
                format!("{width}x{height}"),
                "--bit-rate".to_string(),
                bitrate.to_string(),
                "-".to_string(),
            ],
        );
        let original_rotation = read_rotation(&adb, serial);
        let mut child = adb::command(&adb)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("无法启动实时镜像: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "无法读取设备屏幕流".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "无法读取屏幕流错误输出".to_string())?;
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_reader = Arc::clone(&stderr_buf);
        let stderr_thread = std::thread::spawn(move || drain_stderr(stderr, stderr_reader));

        let stop = Arc::new(AtomicBool::new(false));
        let codec = Arc::new(Mutex::new(String::new()));
        let reader_stop = Arc::clone(&stop);
        let reader_codec = Arc::clone(&codec);
        let reader_stderr = Arc::clone(&stderr_buf);
        let app_reader = app.clone();
        let serial_reader = serial.to_string();
        let started_at = Instant::now();
        let reader = std::thread::spawn(move || {
            read_frames(
                stdout,
                app_reader,
                serial_reader,
                reader_stop,
                reader_codec,
                reader_stderr,
                started_at,
            )
        });

        let probe = Instant::now();
        while probe.elapsed() < START_PROBE {
            match child.try_wait() {
                Ok(Some(_)) => {
                    stop.store(true, Ordering::Relaxed);
                    let _ = reader.join();
                    let _ = stderr_thread.join();
                    let detail = stderr_text(&stderr_buf);
                    let _ = child.wait();
                    return Err(format!(
                        "无法开始实时镜像: {}",
                        explain_start_error(if detail.is_empty() {
                            "screenrecord 提前退出".to_string()
                        } else {
                            detail
                        })
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    let _ = reader.join();
                    let _ = stderr_thread.join();
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("等待屏幕流启动失败: {e}"));
                }
            }
        }

        Ok(Self {
            serial: serial.to_string(),
            adb,
            child,
            stop,
            reader: Some(reader),
            stderr_reader: Some(stderr_thread),
            codec,
            width,
            height,
            device_width,
            device_height,
            original_rotation,
            app,
            started_at,
            stopped: false,
        })
    }

    pub fn status(&self) -> LiveMirrorStatus {
        LiveMirrorStatus {
            serial: self.serial.clone(),
            running: !self.stopped,
            codec: self.codec.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            width: self.width,
            height: self.height,
            error: String::new(),
        }
    }

    /// 操控指令不依赖画面线程：点击立刻发到设备，不等下一帧。
    pub fn input(&self, action: &LiveInputAction) -> Result<(), String> {
        // 前端坐标是在缩放后的视频帧里量的，这里换算回设备物理坐标。
        let scaled = scale_input_action(
            action,
            self.width,
            self.height,
            self.device_width,
            self.device_height,
        );
        let script = input_script(&scaled)?;
        let output = adb::exec(
            &self.adb,
            &adb::control_shell_args(&self.serial, &script),
            Duration::from_secs(10),
        )?;
        if output.exit_code != 0 {
            let detail = if output.stderr.trim().is_empty() {
                output.stdout.trim().to_string()
            } else {
                output.stderr.trim().to_string()
            };
            return Err(format!(
                "设备操作失败: {}",
                if detail.is_empty() {
                    format!("退出码 {}", output.exit_code)
                } else {
                    detail
                }
            ));
        }
        Ok(())
    }

    /// 远端 SIGINT 让 H264 流自然收尾，随后回收本地 adb 与读取线程；所有入口共用这里。
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop.store(true, Ordering::Relaxed);
        let pattern = adb::shell_quote("screenrecord --output-format=h264");
        let script = format!("pkill -INT -f {pattern} 2>/dev/null || true");
        let _ = adb::run(&self.adb, &adb::control_shell_args(&self.serial, &script));

        let wait_until = Instant::now() + STOP_GRACE;
        while Instant::now() < wait_until {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr_reader) = self.stderr_reader.take() {
            let _ = stderr_reader.join();
        }
        restore_rotation(&self.adb, &self.serial, self.original_rotation.as_ref());
        let _ = self.started_at.elapsed();
        emit_status(&self.app, &self.status());
    }
}

impl Drop for LiveMirror {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_rotation(adb: &Path, serial: &str) -> Option<(String, String)> {
    let script = "settings get system accelerometer_rotation; settings get system user_rotation";
    let output = adb::run(adb, &adb::control_shell_args(serial, script)).ok()?;
    let mut lines = output.lines().map(str::trim);
    let auto = lines.next()?.to_string();
    let rotation = lines.next()?.to_string();
    if auto.is_empty() || rotation.is_empty() {
        return None;
    }
    Some((auto, rotation))
}

fn restore_rotation(adb: &Path, serial: &str, original: Option<&(String, String)>) {
    let Some((auto, rotation)) = original else {
        return;
    };
    let script = format!(
        "settings put system accelerometer_rotation {}; settings put system user_rotation {}",
        adb::shell_quote(auto),
        adb::shell_quote(rotation)
    );
    let _ = adb::run(adb, &adb::control_shell_args(serial, &script));
}

fn read_frames<R: Read>(
    mut stdout: R,
    app: AppHandle,
    serial: String,
    stop: Arc<AtomicBool>,
    codec: Arc<Mutex<String>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    started: Instant,
) {
    let mut parser = AnnexBParser::new(serial.clone());
    let mut chunk = [0u8; 8192];
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for frame in parser.push(&chunk[..n], started) {
                    if !frame.codec.is_empty() {
                        let mut shared = codec.lock().unwrap_or_else(|p| p.into_inner());
                        if shared.as_str() != frame.codec {
                            *shared = frame.codec.clone();
                        }
                    }
                    let _ = app.emit(FRAME_EVENT, frame);
                }
            }
            Err(_) => break,
        }
    }
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let detail = stderr_text(&stderr);
    emit_status(
        &app,
        &LiveMirrorStatus {
            serial,
            running: false,
            error: explain_start_error(if detail.is_empty() {
                "设备屏幕流已中断".to_string()
            } else {
                detail
            }),
            ..Default::default()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x29, 0xac, 0x1b];
    const PPS: &[u8] = &[0x68, 0xea, 0x43];

    #[test]
    fn split_annexb_units_accepts_three_and_four_byte_start_codes() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x00, 0x00, 0x01, 0x68, 0xea, 0x00,
        ];
        let units = split_annexb_units(&bytes);
        assert_eq!(units, vec![&[0x67, 0x64][..], &[0x68, 0xea][..]]);
    }

    #[test]
    fn avcc_description_encodes_sps_and_pps_with_length_prefixes() {
        let desc = avcc_description(SPS, PPS);
        assert_eq!(desc[0], 1);
        assert_eq!(&desc[1..4], &[0x64, 0x00, 0x29]);
        assert_eq!(desc[4], 0xff);
        assert_eq!(desc[5], 0xe1);
        assert_eq!(desc[7] as usize, SPS.len());
        assert_eq!(codec_string(SPS), "avc1.640029");
        assert_eq!(&desc[8..8 + SPS.len()], SPS);
        assert_eq!(desc[8 + SPS.len()], 1);
    }

    #[test]
    fn build_avcc_frame_prefixes_each_nal_with_big_endian_length() {
        let frame = build_avcc_frame(&[vec![1, 2], vec![3, 4, 5]]);
        assert_eq!(frame, vec![0, 0, 0, 2, 1, 2, 0, 0, 0, 3, 3, 4, 5]);
    }

    #[test]
    fn incremental_parser_emits_key_frame_then_regular_frame() {
        let mut parser = AnnexBParser::new("serial-1".to_string());
        let started = Instant::now();
        let first = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0x00, 0x00, 0x00, 0x01, 0x68, 0xea,
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x80,
        ];
        let frames = parser.push(&first[..12], started);
        assert!(frames.is_empty(), "SPS 还没收全时不应发帧");
        let frames = parser.push(&first[12..], started);
        assert!(frames.is_empty(), "未封口的 IDR 不能当完整帧发出去");
        let second = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x00, 0x02];
        let frames = parser.push(&second, started);
        assert!(frames.is_empty(), "未封口的 P 帧同样不能提前发出");
        let third = [0x00, 0x00, 0x01, 0x41, 0x9b];
        let frames = parser.push(&third, started);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].key);
        assert!(frames[0].config_changed);
        assert_eq!(frames[0].codec, "avc1.640029");
        let first_ts = frames[0].timestamp_us;
        let fourth = [0x00, 0x00, 0x01, 0x41, 0x9c];
        let frames = parser.push(&fourth, started);
        assert_eq!(frames.len(), 1);
        assert!(!frames[0].key);
        assert!(!frames[0].config_changed);
        assert!(frames[0].timestamp_us >= first_ts);
    }

    #[test]
    fn changed_sps_marks_the_next_frame_for_reconfiguration() {
        let mut parser = AnnexBParser::new("serial-1".to_string());
        let started = Instant::now();
        let stream = [
            0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0x00, 0x00, 0x01, 0x68, 0xea, 0x00, 0x00,
            0x01, 0x65, 0x80, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f, 0x00, 0x00, 0x01, 0x65,
            0x9a, 0x00, 0x00, 0x01, 0x65, 0x9b, 0x00, 0x00, 0x01, 0x65, 0x9c,
        ];
        let frames = parser.push(&stream, started);
        assert_eq!(frames.len(), 2);
        assert!(frames[0].config_changed);
        assert!(frames[1].config_changed);
        assert_eq!(frames[1].codec, "avc1.64001f");
    }

    #[test]
    fn drops_delta_frames_before_the_first_idr() {
        let mut parser = AnnexBParser::new("serial-1".to_string());
        let stream = [
            0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0x00, 0x00, 0x01, 0x68, 0xea, 0x00, 0x00,
            0x01, 0x41, 0x9a, 0x00, 0x00, 0x01, 0x41, 0x9b, 0x00, 0x00, 0x01, 0x65, 0x80, 0x00,
            0x00, 0x01, 0x41, 0x9c, 0x00, 0x00, 0x01, 0x41, 0x9d,
        ];
        let frames = parser.push(&stream, Instant::now());
        assert_eq!(frames.len(), 1, "P 帧不能发给刚 configure 的解码器");
        assert!(frames[0].key);
    }

    #[test]
    fn scaled_size_keeps_even_dimensions_and_never_upscales() {
        assert_eq!(scaled_size(1200, 1920, 720), (450, 720));
        assert_eq!(scaled_size(1200, 1920, 1080), (674, 1080));
        assert_eq!(scaled_size(720, 1280, 1080), (608, 1080));
        assert_eq!(scaled_size(0, 0, 720), (720, 1280));
    }

    #[test]
    fn parse_wm_size_reads_physical_size_only() {
        let text = "Physical size: 1200x1920\nOverride size: 720x1280";
        assert_eq!(parse_wm_size(text), Some((1200, 1920)));
        assert_eq!(parse_wm_size("bad output"), None);
    }

    #[test]
    fn parse_display_size_uses_current_rotation_instead_of_physical_size() {
        let text = concat!(
            "mBaseDisplayInfo=DisplayInfo{\"内置屏幕\", displayId 0, real 1200 x 1920, rotation 0, state ON}\n",
            "mOverrideDisplayInfo=DisplayInfo{\"内置屏幕\", displayId 0, real 1920 x 1200, rotation 1, state ON}\n"
        );
        assert_eq!(parse_display_size(text), Some((1920, 1200)));
        assert_eq!(
            scaled_size(
                parse_display_size(text).unwrap().0,
                parse_display_size(text).unwrap().1,
                720
            ),
            (720, 450)
        );
        assert_eq!(parse_display_size("no display info"), None);
    }

    #[test]
    fn validate_quality_accepts_known_presets_and_rejects_unknown() {
        assert_eq!(validate_quality(720, 2_000_000).unwrap(), (720, 2_000_000));
        assert!(validate_quality(360, 2_000_000).is_err());
        assert!(validate_quality(720, 1).is_err());
    }

    #[test]
    fn input_coordinates_are_scaled_from_frame_to_device_space() {
        // 720x450 的视频帧对应 1920x1200 的设备：右下角要点到设备右下角。
        let tap = LiveInputAction::Tap { x: 720, y: 450 };
        let scaled = scale_input_action(&tap, 720, 450, 1920, 1200);
        assert_eq!(input_script(&scaled).unwrap(), "input tap 1920 1200");

        let half = LiveInputAction::Tap { x: 360, y: 225 };
        assert_eq!(
            input_script(&scale_input_action(&half, 720, 450, 1920, 1200)).unwrap(),
            "input tap 960 600"
        );

        let swipe = LiveInputAction::Swipe {
            x1: 0,
            y1: 0,
            x2: 360,
            y2: 225,
            duration_ms: 300,
        };
        assert_eq!(
            input_script(&scale_input_action(&swipe, 720, 450, 1920, 1200)).unwrap(),
            "input swipe 0 0 960 600 300"
        );

        // 非坐标动作不受影响。
        let key = LiveInputAction::Key { code: 4 };
        assert_eq!(
            input_script(&scale_input_action(&key, 720, 450, 1920, 1200)).unwrap(),
            "input keyevent 4"
        );
    }

    #[test]
    fn input_action_deserializes_frontend_camel_case_fields() {
        // Tauri 收到的是前端原样发的 JSON；字段名必须和 TS 联合类型一致。
        let json = r#"{"kind":"swipe","x1":1,"y1":2,"x2":3,"y2":4,"durationMs":300}"#;
        let action: LiveInputAction = serde_json::from_str(json).unwrap();
        assert_eq!(input_script(&action).unwrap(), "input swipe 1 2 3 4 300");
    }

    #[test]
    fn input_script_builds_numeric_commands_without_local_shell() {
        assert_eq!(
            input_script(&LiveInputAction::Tap { x: 12, y: 34 }).unwrap(),
            "input tap 12 34"
        );
        assert_eq!(
            input_script(&LiveInputAction::Swipe {
                x1: 1,
                y1: 2,
                x2: 3,
                y2: 4,
                duration_ms: 300
            })
            .unwrap(),
            "input swipe 1 2 3 4 300"
        );
        assert_eq!(
            input_script(&LiveInputAction::Key { code: 4 }).unwrap(),
            "input keyevent 4"
        );
        assert_eq!(
            input_script(&LiveInputAction::Rotate { rotation: 270 }).unwrap(),
            "settings put system accelerometer_rotation 0; settings put system user_rotation 3"
        );
    }

    #[test]
    fn escape_input_text_handles_spaces_and_rejects_non_ascii() {
        assert_eq!(escape_input_text("hello world").unwrap(), "hello%sworld");
        assert_eq!(escape_input_text("a&b").unwrap(), "a\\&b");
        assert!(escape_input_text("你好").is_err());
        assert!(escape_input_text("a\nb").is_err());
        assert!(escape_input_text("").is_err());
    }
}
