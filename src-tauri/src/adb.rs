//! `adb` discovery, device listing and logcat command construction.
//!
//! The app shells out to the platform `adb` binary instead of linking a USB library, so
//! no extra native dependency is needed and users keep whatever adb / device setup they
//! already have. Notes:
//!
//! - Discovery order matters: an explicit `ADB_PATH` wins, then the Android SDK
//!   variables, then `PATH`, then the usual install locations. Users who installed
//!   Platform-Tools but never touched their shell environment still get a hit.
//! - Every short-lived call is bounded by [`ADB_TIMEOUT`]. `adb devices` can block for
//!   seconds while it starts the local server, and a wedged server must not freeze the UI.
//! - On Windows the child is created with `CREATE_NO_WINDOW`, otherwise every command
//!   flashes a console window on top of the app.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ADB_TIMEOUT: Duration = Duration::from_secs(10);
/// 单次控制命令回传的上限。目录/属性输出可能很大，不能让整份塞进 webview 内存。
const EXEC_MAX_BYTES: usize = 1024 * 1024;

/// Reasons are written for the person in front of the screen, not for a log file.
pub const NOT_FOUND: &str = "未找到 adb。请安装 Android SDK Platform-Tools，\
并确保 adb 在 PATH 中，或设置 ANDROID_HOME / ANDROID_SDK_ROOT / ADB_PATH 指向它。";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AdbStatus {
    pub available: bool,
    pub path: String,
    /// First line of `adb version`, e.g. `Android Debug Bridge version 1.0.41`.
    pub version: String,
    /// Non-empty when adb is missing or `adb version` failed.
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AdbDevice {
    pub serial: String,
    /// `device` (ready) | `unauthorized` | `offline` | `no permissions` | ...
    pub state: String,
    pub model: String,
    pub product: String,
    pub device: String,
    pub transport_id: String,
}

impl AdbDevice {
    pub fn is_ready(&self) -> bool {
        self.state == "device"
    }

    /// `SM_G9730 (R58M12ABCDE)` — what the device picker shows.
    pub fn label(&self) -> String {
        let name = if self.model.is_empty() { &self.serial } else { &self.model };
        format!("{name} ({})", self.serial)
    }
}

fn exe(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Absolute paths that cover the default SDK install per platform.
fn common_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            out.push(Path::new(&home).join("Library/Android/sdk/platform-tools").join(exe("adb")));
        }
        out.push(PathBuf::from("/opt/homebrew/bin").join(exe("adb")));
        out.push(PathBuf::from("/usr/local/bin").join(exe("adb")));
    } else if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            out.push(Path::new(&local).join("Android/Sdk/platform-tools").join(exe("adb")));
        }
        out.push(PathBuf::from(r"C:\Android\platform-tools").join(exe("adb")));
    } else {
        if let Some(home) = std::env::var_os("HOME") {
            out.push(Path::new(&home).join("Android/Sdk/platform-tools").join(exe("adb")));
        }
        out.push(PathBuf::from("/usr/bin").join(exe("adb")));
    }
    out
}

pub fn locate() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("ADB_PATH") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return Some(path);
        }
    }
    for var in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Ok(root) = std::env::var(var) {
            let path = Path::new(root.trim()).join("platform-tools").join(exe("adb"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let path = dir.join(exe("adb"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    common_paths().into_iter().find(|path| path.is_file())
}

/// A `Command` for adb with the platform quirks already applied.
pub fn command(adb: &Path) -> Command {
    let mut cmd = Command::new(adb);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// Run a short adb subcommand and return stdout. Bounded by [`ADB_TIMEOUT`].
///
/// Only use this for commands with small output (`version`, `devices`, `logcat -c`).
/// Anything that can produce a full log buffer must be streamed (see `stream.rs`) — piping
/// it here without draining while waiting would deadlock.
pub(crate) fn run(adb: &Path, args: &[String]) -> Result<String, String> {
    let mut cmd = command(adb);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 adb: {e}"))?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > ADB_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "adb {} 超时（{} 秒无响应）",
                        args.join(" "),
                        ADB_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("等待 adb 结束失败: {e}")),
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("读取 adb 输出失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let text = stderr.trim();
        if !text.is_empty() {
            return Err(text.to_string());
        }
        return Err(format!("adb {} 失败（退出码 {:?}）", args.join(" "), output.status.code()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn status() -> AdbStatus {
    let Some(adb) = locate() else {
        return AdbStatus {
            available: false,
            error: NOT_FOUND.to_string(),
            ..Default::default()
        };
    };
    match run(&adb, &["version".to_string()]) {
        Ok(text) => AdbStatus {
            available: true,
            path: adb.display().to_string(),
            version: text.lines().next().unwrap_or("").trim().to_string(),
            error: String::new(),
        },
        Err(e) => AdbStatus {
            available: false,
            path: adb.display().to_string(),
            version: String::new(),
            error: e,
        },
    }
}

pub fn devices() -> Result<Vec<AdbDevice>, String> {
    let adb = locate().ok_or_else(|| NOT_FOUND.to_string())?;
    let text = run(&adb, &["devices".to_string(), "-l".to_string()])?;
    Ok(parse_devices(&text))
}

/// Parse `adb devices -l`. Kept pure so the format quirks are unit-testable:
///
/// ```text
/// List of devices attached
/// R58M12ABCDE   device product:beyond1q model:SM_G9730 device:beyond1q transport_id:3
/// 0123456789AB  unauthorized usb:1-1 transport_id:2
/// 9A1B2C3D      no permissions (user in plugdev group; are your udev rules wrong?)
/// ```
pub fn parse_devices(text: &str) -> Vec<AdbDevice> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("List of devices")
            || line.starts_with("adb server")
            || line.starts_with('*')
        {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else { continue };
        let Some(state) = parts.next() else { continue };
        let rest: Vec<&str> = parts.collect();

        let mut device = AdbDevice {
            serial: serial.to_string(),
            state: state.to_string(),
            ..Default::default()
        };
        // `no permissions (...)` is split into two tokens by whitespace.
        if state == "no" && rest.first().map(|t| t.starts_with("permissions")).unwrap_or(false) {
            device.state = "no permissions".to_string();
        }
        for token in rest {
            let Some((key, value)) = token.split_once(':') else { continue };
            match key {
                "model" => device.model = value.to_string(),
                "product" => device.product = value.to_string(),
                "device" => device.device = value.to_string(),
                "transport_id" => device.transport_id = value.to_string(),
                _ => {}
            }
        }
        out.push(device);
    }
    out
}

/// `adb -s <serial> logcat ...` argument list for a live capture.
///
/// `-v threadtime` is mandatory: it is the only format carrying pid/tid/tag/level in a
/// shape the parser understands. No `-d`, no `-t` — the process stays attached and a plain
/// `adb logcat` already replays the existing ring buffer before following new lines, so the
/// live capture covers the "what already happened" case too.
pub fn logcat_args(serial: &str, buffers: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-s".into(),
        serial.to_string(),
        "logcat".into(),
        "-v".into(),
        "threadtime".into(),
    ];
    for buffer in buffers {
        let buffer = buffer.trim();
        if buffer.is_empty() {
            continue;
        }
        args.push("-b".into());
        args.push(buffer.to_string());
    }
    args
}

pub fn clear_args(serial: &str, buffers: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["-s".into(), serial.to_string(), "logcat".into(), "-c".into()];
    for buffer in buffers {
        let buffer = buffer.trim();
        if buffer.is_empty() {
            continue;
        }
        args.push("-b".into());
        args.push(buffer.to_string());
    }
    args
}

pub fn clear_logcat(adb: &Path, serial: &str, buffers: &[String]) -> Result<(), String> {
    run(adb, &clear_args(serial, buffers)).map(|_| ())
}

/// `adb -s <serial> shell ps -A -o PID,NAME` — one row per running process.
///
/// This is how a package is recovered for log lines: `-v threadtime` has no package column,
/// but an app process is named after its package. Measured at ~120ms for ~480 rows on a
/// real phone, so a live capture can afford to refresh it every few seconds.
pub fn ps_args(serial: &str) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "shell".to_string(),
        "ps".to_string(),
        "-A".to_string(),
        "-o".to_string(),
        "PID,NAME".to_string(),
    ]
}

/// Best-effort process snapshot. An empty string means "no mapping this round" — a missing
/// package is a degraded label, never a reason to fail the capture.
pub fn process_snapshot(adb: &Path, serial: &str) -> String {
    run(adb, &ps_args(serial)).unwrap_or_default()
}

/// `adb -s <serial> shell "<script>"` — one device round trip per probe question.
pub fn shell_args(serial: &str, script: &str) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "shell".to_string(),
        script.to_string(),
    ]
}

/// Run a read-only probe script. Failure is *data*, not an error: an absent `su`, a
/// non-debuggable package or a missing property all say something about which capture
/// routes are open. The wrapper swallows stderr and forces a zero exit status so
/// [`run`] returns stdout instead of turning it into an error string, while still
/// keeping its 10s timeout so a wedged adb server cannot freeze the UI.
pub fn shell_probe(adb: &Path, serial: &str, script: &str) -> String {
    let wrapped = format!("{{ {script} ; }} 2>/dev/null; true");
    run(adb, &shell_args(serial, &wrapped)).unwrap_or_default()
}

/// `adb -s <serial> forward tcp:<port> localabstract:<socket>`.
pub fn forward_args(serial: &str, port: u16, socket: &str) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "forward".to_string(),
        format!("tcp:{port}"),
        format!("localabstract:{socket}"),
    ]
}

/// `adb -s <serial> forward --remove tcp:<port>` — always paired with a successful
/// forward, otherwise the PC port stays occupied after the capture ends.
pub fn forward_remove_args(serial: &str, port: u16) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "forward".to_string(),
        "--remove".to_string(),
        format!("tcp:{port}"),
    ]
}

// ---------------------------------------------------------------------------
// 设备控制：通用命令执行 + 结构化读取
// ---------------------------------------------------------------------------

/// 一次 adb 调用的输出。stdout / stderr 分开保留：shell 命令常把进度写进 stderr，
/// 合并后既不好读也无法区分「命令失败」和「只是有提示」。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AdbExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub elapsed_ms: u64,
}

/// 把读取线程的输出限制在 [`EXEC_MAX_BYTES`] 内。超限后仍继续 drain，否则管道写满会
/// 让 adb 子进程卡死，超时只能靠 kill 收场。
fn drain_limited<R: Read>(mut reader: R, sink: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let mut buf = sink.lock().unwrap_or_else(|p| p.into_inner());
                if buf.len() < EXEC_MAX_BYTES {
                    let room = EXEC_MAX_BYTES - buf.len();
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
}

/// 执行任意 adb 参数，超时可配。调用方负责把 `-s <serial>` 放进 `args`（见
/// [`control_args`]），这样所有控制命令都锁在同一台设备上。
pub fn exec(adb: &Path, args: &[String], timeout: Duration) -> Result<AdbExecOutput, String> {
    let mut cmd = command(adb);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 adb: {e}"))?;
    let started = Instant::now();

    let stdout = child.stdout.take().expect("stdout 已设为 piped");
    let stderr = child.stderr.take().expect("stderr 已设为 piped");
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let out_reader = Arc::clone(&out_buf);
    let err_reader = Arc::clone(&err_buf);
    let out_thread = std::thread::spawn(move || drain_limited(stdout, out_reader));
    let err_thread = std::thread::spawn(move || drain_limited(stderr, err_reader));

    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(format!(
                        "adb {} 超时（{} 秒无响应）",
                        args.join(" "),
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(format!("等待 adb 结束失败: {e}"));
            }
        }
    };
    let _ = out_thread.join();
    let _ = err_thread.join();

    let out_bytes = out_buf.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let err_bytes = err_buf.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Ok(AdbExecOutput {
        stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
        exit_code,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// `-s <serial>` + 子命令。device 控制命令统一从这里构造，serial 永远排在最前，
/// 用户输入的参数只在后面追加，避免漏绑设备跑到别的手机上。
pub fn control_args(serial: &str, tail: &[String]) -> Vec<String> {
    let mut args = vec!["-s".to_string(), serial.to_string()];
    args.extend_from_slice(tail);
    args
}

/// 设备 shell 的参数（同样绑定 serial）。
pub fn control_shell_args(serial: &str, script: &str) -> Vec<String> {
    control_args(serial, &["shell".to_string(), script.to_string()])
}

/// 截图经 IPC 传给界面的数据。`data` 是不带前缀的 base64 PNG，前端直接拼进 `<img src>`。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceScreenshot {
    pub data: String,
    pub width: u32,
    pub height: u32,
    /// 原始 PNG 字节数，不是 base64 的长度。
    pub bytes: usize,
}

pub const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// 截图上限：4K 屏的 PNG 也远小于这个值；再大基本是设备返回了异常数据。
const SCREENSHOT_MAX_BYTES: usize = 32 * 1024 * 1024;

/// 老版本 adb 在 Windows 上会把 stdout 的 LF 改写成 CRLF，连 PNG 头都会坏掉。
/// 只在签名不合法时还原一遍，正常数据一个字节都不动。
fn undo_crlf(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'\r' && i + 1 < input.len() && input[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

/// 正常 PNG 原样返回；只有签名坏掉时才尝试还原被 adb 改写的 CRLF。
fn normalize_png(data: Vec<u8>) -> Result<Vec<u8>, String> {
    if data.starts_with(PNG_SIGNATURE) {
        return Ok(data);
    }
    let fixed = undo_crlf(&data);
    if fixed.starts_with(PNG_SIGNATURE) {
        Ok(fixed)
    } else {
        Err("设备返回的数据不是 PNG，截图失败".to_string())
    }
}

fn png_size(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 24 {
        return Err("截图数据不完整，不是有效的 PNG".to_string());
    }
    Ok((
        u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
    ))
}

/// `adb -s <serial> exec-out screencap -p`：直接取设备的 PNG 字节，不在设备上落临时文件。
///
/// stdout 可能有几 MB，不能像 `run()` 那样等进程退出再读 —— 管道缓冲区会被写满而死锁。
/// 读取放进线程，主线程只负责超时轮询；超时就杀掉 adb，让读取线程随管道关闭自然结束。
pub fn screenshot(adb: &Path, serial: &str) -> Result<DeviceScreenshot, String> {
    let args = control_args(
        serial,
        &[
            "exec-out".to_string(),
            "screencap".to_string(),
            "-p".to_string(),
        ],
    );
    let mut child = command(adb)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("无法启动 adb: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法读取 adb 输出".to_string())?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > ADB_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("截图超时（{} 秒无响应）", ADB_TIMEOUT.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待截图命令结束失败: {e}"));
            }
        }
    }

    let data = reader
        .join()
        .map_err(|_| "读取截图数据失败".to_string())?
        .map_err(|e| format!("读取截图数据失败: {e}"))?;
    let output = child
        .wait_with_output()
        .map_err(|e| format!("读取 adb 输出失败: {e}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            format!("截图失败（退出码 {:?}）", output.status.code())
        } else {
            detail
        });
    }

    let data = normalize_png(data)?;
    if data.len() > SCREENSHOT_MAX_BYTES {
        return Err(format!(
            "截图数据超过 {} MB，已拒绝展示",
            SCREENSHOT_MAX_BYTES / 1024 / 1024
        ));
    }
    let (width, height) = png_size(&data)?;
    Ok(DeviceScreenshot {
        data: base64::engine::general_purpose::STANDARD.encode(&data),
        width,
        height,
        bytes: data.len(),
    })
}

/// POSIX 单引号转义，用于把用户输入的路径塞进 shell 脚本。
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 把用户输入的 adb 参数行切成 argv（支持单双引号与反斜杠转义）。
/// 不用本地 shell 转发：那样用户输入的 `;` / `$(...)` 会在电脑上执行，而不是设备上。
pub fn split_command_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;

    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    escaped = true;
                    started = true;
                }
                c if c.is_whitespace() => {
                    if started {
                        out.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                c => {
                    current.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        out.push(current);
    }
    out
}

/// 目录条目。`kind` 为 `d` / `f` / `l`（目录 / 文件 / 符号链接）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceFile {
    pub name: String,
    pub path: String,
    pub kind: String,
    pub size: u64,
}

/// 列设备目录。用一段 shell 脚本一次输出 TSV，而不是 `ls -l` 再解析——Android 各版本
/// 的 toybox / busybox `ls -l` 列宽与日期格式都不一致，TSV 由我们自己定义。
pub fn list_dir(adb: &Path, serial: &str, path: &str) -> Result<Vec<DeviceFile>, String> {
    let normalized = if path.is_empty() { "/" } else { path };
    let script = format!(
        "cd {} 2>/dev/null || exit 1; \
         for f in * .[!.]* ..?*; do \
           [ -e \"$f\" ] || continue; \
           if [ -d \"$f\" ]; then t=d; s=0; \
           elif [ -L \"$f\" ]; then t=l; s=0; \
           else t=f; s=$(wc -c < \"$f\" 2>/dev/null || echo 0); fi; \
           printf '%s\\t%s\\t%s\\n' \"$t\" \"$s\" \"$f\"; \
         done",
        shell_quote(normalized)
    );
    let output = exec(
        adb,
        &control_shell_args(serial, &script),
        Duration::from_secs(20),
    )?;
    if output.exit_code != 0 {
        return Err(format!(
            "读取设备目录失败: {}",
            first_error(&output.stderr, &format!("退出码 {}", output.exit_code))
        ));
    }
    Ok(parse_dir_listing(&output.stdout, normalized))
}

/// 纯解析函数，便于用样例输出测试而不依赖真实设备。
pub fn parse_dir_listing(text: &str, dir: &str) -> Vec<DeviceFile> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut parts = raw.splitn(3, '\t');
        let (Some(kind), Some(size), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if name.is_empty() || (kind != "d" && kind != "f" && kind != "l") {
            continue;
        }
        let size = size.trim().parse::<u64>().unwrap_or(0);
        let path = if dir.ends_with('/') {
            format!("{dir}{name}")
        } else {
            format!("{dir}/{name}")
        };
        out.push(DeviceFile { name: name.to_string(), path, kind: kind.to_string(), size });
    }
    out.sort_by(|a, b| {
        (a.kind != "d")
            .cmp(&(b.kind != "d"))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// 已安装包。只取包名和版本名——完整的 `dumpsys package` 在几十上百个包时太慢，
/// 版本详情由界面按需单独查询。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct InstalledApp {
    pub package: String,
    pub version: String,
    pub system: bool,
}

/// `pm list packages` 输出解析。每行形如 `package:com.example.app`。
pub fn parse_package_list(text: &str, system: bool) -> Vec<InstalledApp> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        let Some(package) = line.strip_prefix("package:") else { continue };
        if package.is_empty() {
            continue;
        }
        out.push(InstalledApp { package: package.to_string(), version: String::new(), system });
    }
    out.sort_by(|a, b| a.package.cmp(&b.package));
    out
}

/// 列出应用。`system=false` 时只列第三方应用（`-3`），通常这才是用户关心的。
pub fn list_apps(adb: &Path, serial: &str, system: bool) -> Result<Vec<InstalledApp>, String> {
    let flag = if system { "-s" } else { "-3" };
    let output = exec(
        adb,
        &control_shell_args(serial, &format!("pm list packages {flag}")),
        Duration::from_secs(20),
    )?;
    if output.exit_code != 0 {
        return Err(format!(
            "读取应用列表失败: {}",
            first_error(&output.stderr, &format!("退出码 {}", output.exit_code))
        ));
    }
    Ok(parse_package_list(&output.stdout, system))
}

/// 从属性文本解析版本名。`dumpsys package <pkg>` 里有多个 versionName，取第一个即可。
pub fn parse_version_name(text: &str) -> String {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("versionName=") {
            if !rest.is_empty() {
                return rest.trim().to_string();
            }
        }
    }
    String::new()
}

/// 设备概览的键值项。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceProp {
    pub key: String,
    pub value: String,
}

/// 概览：常用属性 + 存储 / 内存 / 电池 / 屏幕。原始 getprop 全部保留，界面可折叠查看。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceOverview {
    pub props: Vec<DeviceProp>,
    pub storage: String,
    pub memory: String,
    pub battery: String,
    pub display: String,
}

/// `getprop` 的 `[key]: [value]` 行解析。
pub fn parse_props(text: &str) -> Vec<DeviceProp> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix('[') else { continue };
        let Some((key, rest)) = rest.split_once("]: [") else { continue };
        let value = rest.strip_suffix(']').unwrap_or(rest).trim();
        if key.is_empty() {
            continue;
        }
        out.push(DeviceProp { key: key.to_string(), value: value.to_string() });
    }
    out
}

/// 一次把所有概览数据取回来。每一项单独容错：某条命令失败只让对应卡片显示错误，
/// 不能因此丢掉整个概览。
pub fn device_overview(adb: &Path, serial: &str) -> Result<DeviceOverview, String> {
    let read = |script: &str| -> String {
        exec(
            adb,
            &control_shell_args(serial, script),
            Duration::from_secs(10),
        )
        .map(|o| {
            if o.exit_code == 0 {
                o.stdout
            } else {
                format!("命令失败: {}", first_error(&o.stderr, "无错误输出"))
            }
        })
        .unwrap_or_else(|e| format!("命令失败: {e}"))
    };

    Ok(DeviceOverview {
        props: parse_props(&read("getprop")),
        storage: read("df -h /data /sdcard 2>/dev/null || df -h /data"),
        memory: read("cat /proc/meminfo 2>/dev/null | head -n 8"),
        battery: read("dumpsys battery 2>/dev/null"),
        display: read("wm size 2>/dev/null; wm density 2>/dev/null"),
    })
}

/// 优先展示 stderr 的首行有意义内容；adb 的失败原因几乎都只写在 stderr。
fn first_error(stderr: &str, fallback: &str) -> String {
    for line in stderr.lines() {
        let text = line.trim();
        if !text.is_empty() {
            return text.to_string();
        }
    }
    fallback.to_string()
}

/// 一条 ActivityRecord（栈内的页面或前台页面）。`component` 形如 `com.foo/.MainActivity`。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ActivityRecordInfo {
    pub component: String,
    pub package: String,
    pub task_id: String,
}

/// 一个任务栈。`activities` 按栈顶 → 栈底排列，`resumed` 表示栈顶是否就是当前前台页面。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ActivityTask {
    pub id: String,
    pub package: String,
    pub display: String,
    pub activities: Vec<ActivityRecordInfo>,
    pub resumed: bool,
}

/// `dumpsys activity activities` 的结构化结果。`raw` 保留原文供折叠查看，
/// 解析失败时界面仍能看到设备实际说了什么。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ActivityDump {
    pub foreground: ActivityRecordInfo,
    pub tasks: Vec<ActivityTask>,
    pub warning: String,
    pub raw: String,
}

/// 取 `#123` 里的任务号。dumpsys 老版写 `#15`，新版也写 `#3998`。
fn activity_hash_task_id(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                return text[i + 1..j].to_string();
            }
        }
        i += 1;
    }
    String::new()
}

/// 从 `ActivityRecord{...}` 的叙述里取 `t1234`。新版把 `t1234}` 写在右括号之后，
/// 老版写在里面；两种都要认。用「t 前不是字母数字 + 后面全是数字」避免误取类名里的 t。
fn activity_record_task_id(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut best = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b't' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j - i > best.len() {
                best = text[i + 1..j].to_string();
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    best
}

fn is_component_char(c: char, class: bool) -> bool {
    c.is_ascii_alphanumeric() || c == '.' || c == '_' || (class && c == '$')
}

/// 在 `ActivityRecord{...}` / `HistoryRecord{...}` 的括号内找 `包名/.类名`。
/// 只认形如 `com.foo/.Activity` 的 token，避免把 Intent 里的 act / flg 混进来。
fn component_from_record(line: &str) -> String {
    let body = ["ActivityRecord{", "HistoryRecord{"]
        .iter()
        .find_map(|marker| {
            line.find(marker).map(|at| {
                let rest = &line[at + marker.len()..];
                let end = rest.find('}').unwrap_or(rest.len());
                &rest[..end]
            })
        })
        .unwrap_or("");
    for token in body.split(|c: char| {
        c.is_whitespace() || matches!(c, '{' | '}' | ',' | '(' | ')' | '=')
    }) {
        if let Some((pkg, class)) = token.split_once('/') {
            if !pkg.is_empty()
                && !class.is_empty()
                && pkg.chars().all(|c| is_component_char(c, false))
                && class.chars().all(|c| is_component_char(c, true))
            {
                return format!("{pkg}/{class}");
            }
        }
    }
    String::new()
}

fn package_of_component(component: &str) -> String {
    component.split_once('/').map(|(p, _)| p.to_string()).unwrap_or_default()
}

/// 任务行的 `A=com.foo` / 老版 `A com.foo` / 新版 `A=10695:com.foo`（带 uid 前缀）。
fn task_package(line: &str) -> String {
    let mut parts = line.split(|c: char| c.is_whitespace() || c == '{' || c == '}');
    while let Some(part) = parts.next() {
        let value = if let Some(v) = part.strip_prefix("A=") {
            v
        } else if part == "A" {
            parts.next().unwrap_or("")
        } else {
            continue;
        };
        let value = value.trim_end_matches(|c: char| c == ',' || c == '}' || c == '{');
        if value.is_empty() {
            continue;
        }
        return match value.split_once(':') {
            Some((uid, pkg)) if !uid.is_empty() && uid.chars().all(|c| c.is_ascii_digit()) => {
                pkg.to_string()
            }
            _ => value.to_string(),
        };
    }
    String::new()
}

/// 解析 `dumpsys activity activities`。老版用 `TaskRecord{...}` + `Hist #N: ActivityRecord{u0 pkg/.Act tN}`，
/// 新版用 `Task{... A=uid:pkg}` + `topResumedActivity=ActivityRecord{...} tN`。
/// `Running activities (most recent first)` 段会把同一批 Activity 再用 `Run #N` 列一遍，
/// 这里只把它当作没有 `Hist` 时的兜底，避免任务栈里的页面翻倍。
pub fn parse_activity_dump(text: &str) -> ActivityDump {
    let mut tasks: Vec<ActivityTask> = Vec::new();
    let mut foreground = ActivityRecordInfo::default();
    let mut display = String::new();
    let mut in_running = false;
    let mut pending_task_id = String::new();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with("Display #") {
            display = line.split(':').next().unwrap_or(line).trim().to_string();
            continue;
        }
        if line.contains("Running activities (most recent first)")
            || line.contains("Recent tasks:")
        {
            in_running = true;
            continue;
        }

        // 前台标记：topResumedActivity / ResumedActivity 比 mResumedActivity / mFocusedApp 更强。
        let is_focus_marker = line.contains("ResumedActivity:")
            || line.contains("ResumedActivity=")
            || line.contains("topResumedActivity")
            || line.contains("mFocusedApp=");
        if is_focus_marker && line.contains("ActivityRecord{") {
            let component = component_from_record(line);
            if !component.is_empty() {
                let candidate = ActivityRecordInfo {
                    component: component.clone(),
                    package: package_of_component(&component),
                    task_id: activity_record_task_id(raw),
                };
                let strong = line.contains("topResumedActivity") || line.contains("ResumedActivity:");
                if strong || foreground.component.is_empty() {
                    foreground = candidate;
                }
            }
        }

        let trimmed = line.trim_start_matches('*').trim();
        if trimmed.starts_with("Task id #") {
            pending_task_id = activity_hash_task_id(trimmed);
            continue;
        }
        if (trimmed.starts_with("TaskRecord{") || trimmed.starts_with("Task{")) && !in_running {
            let mut id = activity_hash_task_id(trimmed);
            if id.is_empty() {
                id = std::mem::take(&mut pending_task_id);
            }
            tasks.push(ActivityTask {
                id,
                package: task_package(trimmed),
                display: display.clone(),
                ..Default::default()
            });
            continue;
        }

        let is_hist = line.contains("Hist #");
        let is_run = line.contains("Run #");
        if !is_hist && !is_run {
            continue;
        }
        let component = component_from_record(line);
        if component.is_empty() {
            continue;
        }
        let record = ActivityRecordInfo {
            component: component.clone(),
            package: package_of_component(&component),
            task_id: activity_record_task_id(raw),
        };
        if tasks.is_empty() {
            tasks.push(ActivityTask {
                id: record.task_id.clone(),
                package: record.package.clone(),
                display: display.clone(),
                ..Default::default()
            });
        }
        let index = tasks
            .iter()
            .rposition(|task| !task.id.is_empty() && task.id == record.task_id)
            .unwrap_or(tasks.len() - 1);
        // Run 段是同一批页面的重复展示；只有对应任务还没从 Hist 拿到页面时才兜底。
        if !is_run || tasks[index].activities.is_empty() {
            tasks[index].activities.push(record);
        }
    }

    for task in &mut tasks {
        task.resumed = task.id == foreground.task_id;
    }

    let mut warning = String::new();
    if tasks.is_empty() {
        warning = "未识别到任务栈，可展开下方原始输出查看".to_string();
    } else if foreground.component.is_empty() {
        warning = "未识别到前台 Activity，可展开下方原始输出查看".to_string();
    }

    ActivityDump {
        foreground,
        tasks,
        warning,
        raw: text.trim_end().to_string(),
    }
}

/// 抓一次前台 Activity 与任务栈。输出上限沿用控制命令的 1 MiB，
/// 20 秒超时：dumpsys 在忙碌设备上偶尔会慢，但不能让界面一直转。
pub fn activity_dump(adb: &Path, serial: &str) -> Result<ActivityDump, String> {
    let output = exec(
        adb,
        &control_shell_args(serial, "dumpsys activity activities"),
        Duration::from_secs(20),
    )?;
    if output.exit_code != 0 && output.stdout.is_empty() {
        return Err(format!(
            "dumpsys activity 失败: {}",
            first_error(&output.stderr, "无错误输出")
        ));
    }
    Ok(parse_activity_dump(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn screenshot_normalizes_crlf_without_touching_a_valid_png() {
        let valid = [PNG_SIGNATURE, b"rest"].concat();
        assert_eq!(normalize_png(valid.clone()).unwrap(), valid);

        // 老 adb 在 Windows 上把每个 `\n` 都写成 `\r\n`，连签名里的 CR 都跟着多了一个。
        let broken = [&b"\x89PNG\r\r\n\x1a\r\n"[..], &b"rest"[..]].concat();
        assert_eq!(normalize_png(broken).unwrap(), valid);
        assert!(normalize_png(b"not a png".to_vec()).is_err());
    }

    #[test]
    fn screenshot_reads_png_dimensions_from_ihdr() {
        let mut bytes = [PNG_SIGNATURE, &[0u8; 16]].concat();
        bytes[16..24].copy_from_slice(&[0, 0, 7, 128, 0, 0, 4, 176]);
        assert_eq!(png_size(&bytes).unwrap(), (1920, 1200));
        assert!(png_size(&bytes[..20]).is_err());
    }

    #[test]
    fn parses_legacy_task_record_stack_and_resumed_activity() {
        let text = "ACTIVITY MANAGER ACTIVITIES (dumpsys activity activities)\n\
Display #0 (activities from top to bottom):\n\
  Stack #1: type=standard mode=fullscreen\n\
    Task id #15\n\
    TaskRecord{abc123 #15 A=com.example.app U=0 StackId=1 sz=2}\n\
      Hist #1: ActivityRecord{def456 u0 com.example.app/.DetailActivity t15}\n\
        Intent { cmp=com.example.app/.DetailActivity }\n\
      Hist #0: ActivityRecord{789abc u0 com.example.app/.MainActivity t15}\n\
    ResumedActivity: ActivityRecord{def456 u0 com.example.app/.DetailActivity t15}\n\
";
        let dump = parse_activity_dump(text);
        assert_eq!(dump.tasks.len(), 1);
        let task = &dump.tasks[0];
        assert_eq!(task.id, "15");
        assert_eq!(task.package, "com.example.app");
        assert_eq!(task.activities.len(), 2);
        assert_eq!(task.activities[0].component, "com.example.app/.DetailActivity");
        assert_eq!(task.activities[1].component, "com.example.app/.MainActivity");
        assert!(task.resumed);
        assert_eq!(dump.foreground.component, "com.example.app/.DetailActivity");
        assert_eq!(dump.foreground.task_id, "15");
        assert_eq!(dump.warning, "");
    }

    #[test]
    fn parses_modern_task_with_uid_prefix_and_top_resumed() {
        let text = "ACTIVITY MANAGER ACTIVITIES (dumpsys activity activities)\n\
Display #0 (activities from top to bottom):\n\
  Task{39ce36e #3998 type=standard A=10695:com.bps.Demo U=0 visible=true sz=1}\n\
    topResumedActivity=ActivityRecord{6f56770 u0 com.bps.Demo/com.unity3d.player.UnityPlayerActivity} t3998}\n\
    Hist #0: ActivityRecord{6f56770 u0 com.bps.Demo/com.unity3d.player.UnityPlayerActivity} t3998}\n\
";
        let dump = parse_activity_dump(text);
        assert_eq!(dump.tasks.len(), 1);
        assert_eq!(dump.tasks[0].package, "com.bps.Demo");
        assert_eq!(dump.tasks[0].activities.len(), 1);
        assert_eq!(
            dump.foreground.component,
            "com.bps.Demo/com.unity3d.player.UnityPlayerActivity"
        );
        assert_eq!(dump.foreground.task_id, "3998");
        assert!(dump.tasks[0].resumed);
    }

    #[test]
    fn run_section_does_not_duplicate_hist_activities() {
        let text = "Display #0 (activities from top to bottom):\n\
  TaskRecord{aaf7e47 #346 A=com.sahooz.singleapp U=0 StackId=93 sz=2}\n\
    Hist #1: ActivityRecord{cafb8f6 u0 com.sahooz.singleapp/.Detail t346}\n\
    Hist #0: ActivityRecord{8778098 u0 com.sahooz.singleapp/.Main t346}\n\
    mResumedActivity: ActivityRecord{cafb8f6 u0 com.sahooz.singleapp/.Detail t346}\n\
Running activities (most recent first):\n\
  TaskRecord{aaf7e47 #346 A=com.sahooz.singleapp U=0 StackId=93 sz=2}\n\
    Run #1: ActivityRecord{cafb8f6 u0 com.sahooz.singleapp/.Detail t346}\n\
    Run #0: ActivityRecord{8778098 u0 com.sahooz.singleapp/.Main t346}\n";
        let dump = parse_activity_dump(text);
        assert_eq!(dump.tasks.len(), 1, "Run 段不应再建一个任务");
        assert_eq!(dump.tasks[0].activities.len(), 2, "Run 段不应重复入栈");
        assert_eq!(dump.foreground.component, "com.sahooz.singleapp/.Detail");
        assert!(dump.warning.is_empty());
    }

    #[test]
    fn run_section_fallback_when_no_hist_lines() {
        let text = "Display #0 (activities from top to bottom):\n\
  TaskRecord{abc #7 A=com.foo U=0 sz=1}\n\
Running activities (most recent first):\n\
  TaskRecord{abc #7 A=com.foo U=0 sz=1}\n\
    Run #0: ActivityRecord{def u0 com.foo/.Main t7}\n";
        let dump = parse_activity_dump(text);
        assert_eq!(dump.tasks.len(), 1);
        assert_eq!(dump.tasks[0].activities.len(), 1);
        assert_eq!(dump.tasks[0].activities[0].component, "com.foo/.Main");
    }

    #[test]
    fn empty_dump_keeps_raw_and_warns() {
        let text = "ACTIVITY MANAGER ACTIVITIES (dumpsys activity activities)\nno activities\n";
        let dump = parse_activity_dump(text);
        assert!(dump.tasks.is_empty());
        assert!(dump.foreground.component.is_empty());
        assert!(!dump.warning.is_empty());
        assert_eq!(dump.raw, text.trim_end());
    }

    #[test]
    fn parses_ready_unauthorized_and_offline_devices() {
        let text = "List of devices attached\n\
                    R58M12ABCDE\tdevice product:beyond1q model:SM_G9730 device:beyond1q transport_id:3\n\
                    0123456789AB\tunauthorized usb:1-1 transport_id:2\n\
                    emulator-5554\toffline transport_id:1\n";
        let devices = parse_devices(text);
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].serial, "R58M12ABCDE");
        assert_eq!(devices[0].state, "device");
        assert_eq!(devices[0].model, "SM_G9730");
        assert_eq!(devices[0].transport_id, "3");
        assert!(devices[0].is_ready());
        assert_eq!(devices[1].state, "unauthorized");
        assert!(!devices[1].is_ready());
        assert_eq!(devices[2].state, "offline");
        assert!(devices[2].model.is_empty());
    }

    #[test]
    fn collapses_two_token_no_permissions_state() {
        let text = "List of devices attached\n\
                    9A1B2C3D\tno permissions (user in plugdev group; are your udev rules wrong?)\n";
        let devices = parse_devices(text);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].state, "no permissions");
    }

    #[test]
    fn ignores_empty_output() {
        assert!(parse_devices("List of devices attached\n\n").is_empty());
    }

    #[test]
    fn builds_live_threadtime_and_clear_args() {
        let stream = logcat_args("S1", &["main".into(), "crash".into()]);
        assert_eq!(
            stream,
            vec!["-s", "S1", "logcat", "-v", "threadtime", "-b", "main", "-b", "crash"]
        );
        // A live capture must never carry `-d`/`-t`: those would exit instead of following.
        assert!(!logcat_args("S1", &[]).iter().any(|a| a == "-d" || a == "-t"));
        let clear = clear_args("S1", &["system".into()]);
        assert_eq!(clear, vec!["-s", "S1", "logcat", "-c", "-b", "system"]);
    }

    #[test]
    fn builds_the_process_snapshot_args() {
        // `ps -A -o PID,NAME` is what makes `pid → package` possible: the parser relies on
        // the one-row-per-process shape it produces.
        assert_eq!(
            ps_args("S1"),
            vec!["-s", "S1", "shell", "ps", "-A", "-o", "PID,NAME"]
        );
    }

    #[test]
    fn device_label_falls_back_to_serial() {
        let mut device = AdbDevice { serial: "ABC".into(), ..Default::default() };
        assert_eq!(device.label(), "ABC (ABC)");
        device.model = "Test_Device".into();
        assert_eq!(device.label(), "Test_Device (ABC)");
    }

    #[test]
    fn control_args_bind_serial_before_user_arguments() {
        let args = control_args(
            "SER",
            &["shell".to_string(), "pm list packages".to_string()],
        );
        assert_eq!(args, vec!["-s", "SER", "shell", "pm list packages"]);
    }

    #[test]
    fn shell_quote_keeps_paths_with_spaces_and_quotes_intact() {
        assert_eq!(shell_quote("/sdcard/My Files"), "'/sdcard/My Files'");
        assert_eq!(shell_quote("/sdcard/it's"), "'/sdcard/it'\\''s'");
    }

    #[test]
    fn splits_command_line_without_letting_a_local_shell_interpret_it() {
        assert_eq!(
            split_command_line("install -r \"/tmp/My App.apk\""),
            vec!["install", "-r", "/tmp/My App.apk"]
        );
        assert_eq!(split_command_line("shell 'echo a b'"), vec!["shell", "echo a b"]);
        assert!(split_command_line("   ").is_empty());
    }

    #[test]
    fn parses_device_dir_listing_and_sorts_folders_first() {
        let text = "f\t1234\tapp.apk\nd\t0\tMovies\nf\t12\tnote.txt\nd\t0\tDCIM\n";
        let files = parse_dir_listing(text, "/sdcard");
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].name, "DCIM");
        assert_eq!(files[1].name, "Movies");
        assert_eq!(files[2].kind, "f");
        assert_eq!(files[2].path, "/sdcard/app.apk");
        assert_eq!(files[2].size, 1234);
    }

    #[test]
    fn parses_package_list_and_version_name() {
        let text = "package:com.example.app\npackage:com.foo.bar\npackage:\n";
        let apps = parse_package_list(text, false);
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].package, "com.example.app");
        assert!(!apps[0].system);
        let dumpsys = "  versionName=3.2.1\n  versionCode=32\n";
        assert_eq!(parse_version_name(dumpsys), "3.2.1");
        assert!(parse_version_name("").is_empty());
    }

    #[test]
    fn parses_getprop_lines() {
        let text = "[ro.build.version.release]: [13]\n[ro.product.model]: [Pixel 7]\ninvalid\n";
        let props = parse_props(text);
        assert_eq!(props.len(), 2);
        assert_eq!(props[0].key, "ro.build.version.release");
        assert_eq!(props[0].value, "13");
        assert_eq!(props[1].value, "Pixel 7");
    }

    // The two tests below touch a real phone, so they stay opt-in:
    //   cd src-tauri && cargo test --lib -- --ignored
    // They are the only way to prove that discovery, `adb devices -l` parsing and a real
    // `logcat -d` dump line up with the parser on an actual device.

    #[test]
    #[ignore = "需要本机安装 adb 并连接设备"]
    fn locates_adb_and_lists_real_devices() {
        let status = status();
        assert!(status.available, "adb 未就绪: {}", status.error);
        assert!(status.version.contains("Android Debug Bridge"), "{}", status.version);
        assert!(!status.path.is_empty());

        let devices = devices().expect("adb devices 应成功");
        assert!(!devices.is_empty(), "没有检测到设备，先连接一台再跑");
        assert!(devices.iter().any(AdbDevice::is_ready), "没有已授权的设备");
    }

    #[test]
    #[ignore = "需要本机安装 adb 并连接设备"]
    fn real_device_threadtime_output_parses() {
        let adb_path = locate().expect("应找到 adb");
        let serial = devices()
            .expect("adb devices 应成功")
            .into_iter()
            .find(AdbDevice::is_ready)
            .expect("需要一台已授权设备")
            .serial;

        // One-shot `-d` lives only here: it is the cheapest way to grab real threadtime
        // output for the parser. The app itself only streams.
        let temp = std::env::temp_dir().join("loglens-adb-test.log");
        let file = fs::File::create(&temp).expect("应能创建临时文件");
        let status = command(&adb_path)
            .args(["-s", &serial, "logcat", "-v", "threadtime", "-d", "-t", "300"])
            .stdout(Stdio::from(file))
            .stderr(Stdio::piped())
            .output()
            .expect("adb logcat -d 应能执行");
        assert!(status.status.success(), "adb logcat -d 失败");
        let bytes = fs::metadata(&temp).map(|m| m.len()).unwrap_or(0);
        assert!(bytes > 0, "adb logcat -d 输出为空");

        let parsed = crate::logcat::LogcatParser::parse_file(&temp).expect("解析应成功");
        let _ = fs::remove_file(&temp);
        assert!(parsed.entries.len() > 1, "应解析出多条日志: {parsed:?}");
        // `-v threadtime` always carries a level, so nearly every line must be recognised.
        let unknown = parsed
            .entries
            .iter()
            .filter(|e| e.level == "?")
            .count();
        assert!(
            unknown * 4 < parsed.entries.len(),
            "未识别行过多（{unknown}/{}），threadtime 解析可能失配",
            parsed.entries.len()
        );
    }
}
