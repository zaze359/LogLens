//! 外部 mitmdump 的生命周期编排：环境检测、CA 状态、进程托管、临时文件清理。
//!
//! 边界（见 design.md）：mitmproxy 负责 TLS 终止，本模块只管进程与环境——
//! 不解析网络请求（`network::parse_capture_file` 负责），不直接写设备代理
//! （`ProxyGuard` 负责）。所有失败路径都必须完整回滚，绝不留下设备代理或进程。

use crate::netcapture::ProxyGuard;
use crate::network::NetworkRequest;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use std::fs::{self, File};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// mitmdump 默认端口，与内建代理的 `PROXY_PORT = 18999` 错开。
pub const MITM_PORT: u16 = 19099;

/// 端口监听的最长等待时间：mitmdump 启动后通常几百毫秒内就绪，5 秒足够区分
/// "还在初始化"与"启动失败 / 端口被占"。
const LISTEN_TIMEOUT: Duration = Duration::from_secs(5);

/// 编译期打包 add-on，运行时释放到临时目录，不依赖用户机器上有仓库路径。
const ADDON_SOURCE: &str = include_str!("../../scripts/mitmproxy_jsonl.py");

/// 本机环境检测结果。
#[derive(Debug, Clone, Default)]
pub struct MitmDetection {
    pub available: bool,
    pub executable: String,
    pub version: String,
}

/// 面板展示的 mitmproxy 环境状态（camelCase，与 `src/types.ts` 镜像）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MitmStatus {
    pub available: bool,
    pub executable: String,
    pub version: String,
    pub install_hint: String,
    pub ca_path: String,
    pub ca_exists: bool,
    pub running: bool,
    pub endpoint: String,
}

/// 启动参数（camelCase，与 `src/types.ts` 镜像）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MitmStartOptions {
    pub serial: String,
    /// 0 = 使用默认端口 [`MITM_PORT`]。
    pub port: u16,
}

/// 一个由本应用管理的 mitmdump 会话。持有子进程、设备代理 guard 与临时目录。
///
/// 字段声明顺序即 `[Drop]` 的默认顺序，但这里显式在 `drop` 中控制：
/// 1. 先 drop `ProxyGuard`（撤设备代理，恢复 AOSP 拆键 + journal）；
/// 2. 再 kill + wait 子进程（不留僵尸进程）；
/// 3. 最后删临时目录（内含明文 JSONL）。
pub struct MitmProcess {
    pub id: String,
    pub serial: String,
    pub endpoint: String,
    pub jsonl_path: PathBuf,
    temp_dir: PathBuf,
    /// `Mutex` 让 `running()` 可以调用 `try_wait()` 检测异常退出。
    child: Mutex<Option<Child>>,
    guard: Option<ProxyGuard>,
    /// 解析失败时保留临时文件供用户排查（明文凭据，UI 会提示删除）。
    keep_temp: bool,
}

impl Drop for MitmProcess {
    fn drop(&mut self) {
        // 顺序不可颠倒：代理必须先撤，否则手机会继续指向已关闭的端口。
        self.guard = None;
        if let Ok(mut child) = self.child.lock() {
            if let Some(mut process) = child.take() {
                let _ = process.kill();
                let _ = process.wait();
            }
        }
        if !self.keep_temp {
            let _ = fs::remove_dir_all(&self.temp_dir);
        }
    }
}

impl MitmProcess {
    /// 子进程是否仍在运行。`try_wait` 会顺便回收已退出的子进程，
    /// 所以异常退出能在下一次 `mitm_status` 里被看到。
    pub fn running(&self) -> bool {
        let Ok(mut child) = self.child.lock() else {
            return false;
        };
        match child.as_mut() {
            Some(process) => matches!(process.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// 保留临时 JSONL（解析失败时用），`Drop` 不再删除。
    pub fn preserve_temp_dir(&mut self) {
        self.keep_temp = true;
    }
}

/// 内置 mitmproxy 资源在 `resource_dir()` 下的相对路径（到 mitmdump 可执行文件）。
/// 纯函数，按平台分支——便于单测，也让"从哪找二进制"只有一处定义。
///
/// 产物结构由 `scripts/prepare-mitmproxy.*` 决定：
/// - macOS：官方 `mitmproxy.app/` 去掉 `.app` 后缀改名为 `runtime/`，可执行文件在
///   `Contents/MacOS/mitmdump`。去掉后缀避免被 macOS 当独立应用做 Gatekeeper 校验；
///   `Contents/MacOS/_internal → ../Frameworks` 软链供 PyInstaller 定位运行时。
/// - Windows/Linux：解压得到一个含 `mitmdump[.exe]` 的目录，用递归查找兜底。
pub fn bundled_relative_path() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "resources/mitmproxy/runtime/Contents/MacOS/mitmdump"
    }
    #[cfg(target_os = "windows")]
    {
        "resources/mitmproxy"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "resources/mitmproxy"
    }
}

/// 可执行文件判定：Unix 看执行位，Windows 的 .exe 只看是不是普通文件。
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// 递归查找目录下的 mitmdump 可执行文件（Windows / Linux 的解压目录形态）。
#[cfg(not(target_os = "macos"))]
fn find_mitmdump_recursive(dir: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) { "mitmdump.exe" } else { "mitmdump" };
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if is_executable_file(&path)
                && path.file_name().and_then(|n| n.to_str()) == Some(name)
            {
                return Some(path);
            }
            if path.is_dir() {
                if let Some(found) = find_mitmdump_recursive(&path) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// 从资源目录解析出内置 mitmdump 路径。macOS 是固定相对路径，其它平台递归查找。
fn resolve_executable(app: &AppHandle) -> Option<PathBuf> {
    let resource_dir = app.path().resource_dir().ok()?;
    let relative = bundled_relative_path();
    #[cfg(target_os = "macos")]
    {
        let candidate = resource_dir.join(relative);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        find_mitmdump_recursive(&resource_dir.join(relative))
    }
}

/// 从 `mitmdump --version` 输出里取版本号，例如 `Mitmproxy: 11.1.2` → `11.1.2`。
pub fn parse_version(text: &str) -> String {
    for line in text.lines() {
        let line = line.trim();
        if line.to_ascii_lowercase().starts_with("mitmproxy:") {
            let value = line.split_once(':').map(|(_, v)| v.trim()).unwrap_or("");
            if !value.is_empty() {
                return value.split_whitespace().next().unwrap_or(value).to_string();
            }
        }
    }
    String::new()
}

/// 检测随应用内置的 mitmdump：路径 + 版本。缺失时 `available = false`，不触发任何设备操作。
/// 不再从 PATH 查找——内置资源是唯一来源，避免用到用户机器上版本不一致的系统安装。
pub fn detect(app: &AppHandle) -> MitmDetection {
    let Some(path) = resolve_executable(app) else {
        return MitmDetection::default();
    };
    let executable = path.to_string_lossy().into_owned();
    let version = Command::new(&path)
        .arg("--version")
        .output()
        .ok()
        .map(|output| {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            parse_version(&text)
        })
        .unwrap_or_default();
    MitmDetection {
        available: true,
        executable,
        version,
    }
}

/// 内置资源缺失时的指引（用户可见）。分发态是安装不完整，开发态是没跑准备脚本。
pub fn install_hint() -> String {
    "未找到内置 mitmdump。开发模式请先执行 scripts/prepare-mitmproxy.sh（Windows 用 .ps1）生成资源；正式安装包若出现此提示，请重新安装应用。".to_string()
}

/// mitmdump 的配置目录固定到应用私有目录，不写用户 HOME——
/// 与系统安装的 mitmproxy 隔离，也避免卸载后残留。
pub fn confdir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("无法定位应用数据目录: {e}"))?
        .join("mitmproxy");
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建 mitmproxy 配置目录: {e}"))?;
    Ok(dir)
}

/// CA 证书路径由 confdir 拼装。纯函数便于单测。
pub fn ca_path_from_confdir(dir: &Path) -> String {
    dir.join("mitmproxy-ca-cert.pem").to_string_lossy().into_owned()
}

pub fn ca_path(app: &AppHandle) -> Result<String, String> {
    Ok(ca_path_from_confdir(&confdir(app)?))
}

pub fn ca_exists(app: &AppHandle) -> bool {
    confdir(app)
        .map(|dir| dir.join("mitmproxy-ca-cert.pem").is_file())
        .unwrap_or(false)
}

/// 编译期嵌入的 add-on 内容（本任务只引用、不修改 `scripts/mitmproxy_jsonl.py`）。
pub fn addon_source() -> &'static str {
    ADDON_SOURCE
}

/// 设备能回连的主机地址。mitmdump 监听所有网卡，未识别到局域网地址时
/// 退回回环地址（模拟器 / adb reverse 场景仍可用，面板会显示实际端点）。
fn host_ip() -> String {
    crate::proxy::lan_address()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// 有界轮询端口是否开始监听。失败时调用方负责 kill 进程、删临时文件、撤预约。
fn wait_for_listen(port: u16, timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    let addresses = ("127.0.0.1", port)
        .to_socket_addrs()
        .map_err(|e| format!("解析本地端口失败: {e}"))?;
    let target: Vec<_> = addresses.collect();
    while started.elapsed() < timeout {
        if target.iter().any(|addr| TcpStream::connect(addr).is_ok()) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("mitmdump 在 {} 秒内没有监听端口 {port}", timeout.as_secs()))
}

/// 端口已被占用时直接报错，避免 mitmdump 绑定到别处后误判启动成功。
pub fn port_in_use(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port)).is_ok()
}

#[cfg(unix)]
fn restrict_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) {}

#[cfg(unix)]
fn restrict_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file(_path: &Path) {}

/// 启动 mitmdump 并接管其生命周期。任一步失败都完整回滚：
/// kill 进程、删临时目录；设备代理只在最后一步创建，创建失败即时撤销。
pub fn start(
    executable: &str,
    serial: &str,
    id: &str,
    port: u16,
    adb_path: &Path,
    confdir: &Path,
) -> Result<MitmProcess, String> {
    let port = if port == 0 { MITM_PORT } else { port };
    let endpoint = format!("{}:{}", host_ip(), port);

    let temp_dir = std::env::temp_dir().join(format!("loglens-mitm-{id}"));
    if temp_dir.exists() {
        fs::remove_dir_all(&temp_dir).map_err(|e| format!("清理旧临时目录失败: {e}"))?;
    }
    fs::create_dir_all(&temp_dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    restrict_dir(&temp_dir);

    let result = (|| -> Result<MitmProcess, String> {
        let addon_path = temp_dir.join("mitmproxy_jsonl.py");
        let jsonl_path = temp_dir.join("capture.jsonl");
        let stderr_path = temp_dir.join("stderr.log");

        fs::write(&addon_path, ADDON_SOURCE).map_err(|e| format!("释放 add-on 失败: {e}"))?;
        File::create(&jsonl_path).map_err(|e| format!("创建 JSONL 失败: {e}"))?;
        let stderr_file = File::create(&stderr_path).map_err(|e| format!("创建日志失败: {e}"))?;
        restrict_file(&addon_path);
        restrict_file(&jsonl_path);
        restrict_file(&stderr_path);

        let mut child = Command::new(executable)
            .arg("--set")
            .arg(format!("confdir={}", confdir.display()))
            .arg("-s")
            .arg(&addon_path)
            .arg("-p")
            .arg(port.to_string())
            .env("LOGLENS_JSONL", &jsonl_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|e| format!("启动 mitmdump 失败: {e}"))?;

        if let Err(e) = wait_for_listen(port, LISTEN_TIMEOUT) {
            let _ = child.kill();
            let _ = child.wait();
            let detail = fs::read_to_string(&stderr_path).unwrap_or_default();
            let tail = detail
                .lines()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .join(" / ");
            return Err(format!(
                "{e}。{}{}",
                if tail.is_empty() { String::new() } else { format!("mitmdump: {tail}。") },
                "请检查端口是否被占用、mitmdump 是否能正常启动。"
            ));
        }

        // 监听已确认后才设设备代理；失败立即杀进程，不留半启动状态。
        let guard = match ProxyGuard::apply(adb_path, serial, &endpoint) {
            Ok(guard) => guard,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };

        Ok(MitmProcess {
            id: id.to_string(),
            serial: serial.to_string(),
            endpoint,
            jsonl_path,
            temp_dir: temp_dir.clone(),
            child: Mutex::new(Some(child)),
            guard: Some(guard),
            keep_temp: false,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&temp_dir);
    }
    result
}

/// 把 add-on 写出的 JSONL 接入统一请求表：复用 `network::parse_capture_file`，
/// 不另起解析逻辑；补齐 index / device，并标记来源为 `mitm` 便于 UI 区分。
pub fn parse_capture_jsonl(text: &str, device: &str) -> Result<Vec<NetworkRequest>, String> {
    let mut rows = crate::network::parse_capture_file(text)?;
    for (index, row) in rows.iter_mut().enumerate() {
        row.index = index as u32;
        if row.device.is_empty() {
            row.device = device.to_string();
        }
        row.source = "mitm".to_string();
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_from_mitmdump_output() {
        let output = "Mitmproxy: 11.1.2\nPython:    3.12.8\nOpenSSL:   OpenSSL 3.4.0\n";
        assert_eq!(parse_version(output), "11.1.2");
        assert_eq!(parse_version("mitmproxy: 10.4.7\r\n"), "10.4.7");
        assert_eq!(parse_version("not a version banner"), "");
    }

    #[test]
    fn install_hint_is_actionable() {
        let hint = install_hint();
        assert!(!hint.is_empty(), "内置资源缺失时必须给出明确指引");
        assert!(
            hint.contains("mitmproxy"),
            "指引里要写清楚准备哪个资源，用户才能照着执行"
        );
        assert!(hint.contains("prepare-mitmproxy"), "开发态要指向准备脚本");
    }

    #[test]
    fn bundled_relative_path_is_platform_specific() {
        let path = bundled_relative_path();
        assert!(path.starts_with("resources/mitmproxy/"));
        #[cfg(target_os = "macos")]
        assert_eq!(
            path,
            "resources/mitmproxy/runtime/Contents/MacOS/mitmdump"
        );
    }

    #[test]
    fn ca_path_is_built_under_confdir() {
        let path = ca_path_from_confdir(Path::new("/tmp/loglens-config/mitmproxy"));
        assert_eq!(
            path,
            "/tmp/loglens-config/mitmproxy/mitmproxy-ca-cert.pem"
        );
        assert!(!path.contains(".mitmproxy/"), "不再写入用户 HOME 的隐藏目录");
    }

    #[test]
    fn addon_is_embedded_and_reads_loglens_jsonl() {
        let source = addon_source();
        assert!(!source.is_empty(), "add-on 必须编译期嵌入，打包态不能依赖仓库");
        assert!(source.contains("LOGLENS_JSONL"));
        assert!(source.contains("def response"));
    }

    #[test]
    fn mitm_jsonl_flows_into_unified_request_table() {
        // 与 scripts/mitmproxy_jsonl.py 写出的字段保持一致。
        let line = r#"{"startedAt":"2026-11-24T09:30:11.025Z","method":"POST","url":"https://api.example.com/v1/login","host":"api.example.com","path":"/v1/login","scheme":"https","durationMs":128,"requestHeaders":[{"name":"Authorization","value":"Bearer secret-token"}],"responseHeaders":[],"requestBody":"{\"password\":\"p@ss\"}","responseBody":"{\"code\":0}","status":200,"statusText":"OK","mimeType":"application/json","error":"","source":"jsonl"}"#;
        let rows = parse_capture_jsonl(line, "emulator-5554").expect("JSONL 应接入请求表");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].index, 0);
        assert_eq!(rows[0].device, "emulator-5554");
        assert_eq!(rows[0].source, "mitm");
        assert_eq!(rows[0].time_key, "09:30:11.025");
        assert_eq!(rows[0].response_body, "{\"code\":0}");
    }
}
