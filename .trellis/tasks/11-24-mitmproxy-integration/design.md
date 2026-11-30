# Design: 外部 mitmproxy 产品化

## Architecture

新增一个 Rust 模块 `src-tauri/src/mitm.rs`，职责单一：管理**随应用分发的** `mitmdump` 进程的生命周期，并产出 CA / 环境状态。它不解析网络请求、不碰设备代理本身——这两件事分别交给已有的 `network.rs` 与 `ProxyGuard`。

mitmproxy 由打包阶段下载官方预编译包并作为 Tauri `resources` 内置（D1 v2，替换早先的"检测本机安装"）：用户零安装，运行时从 `AppHandle::path().resolve()` 定位。实测包体积 mac 53MB / win 84MB / linux 103MB；macOS 官方包是嵌套 `.app`，因此三平台统一整体打包，不使用 externalBin。

macOS 产物在准备阶段**去掉 `.app` 外壳**（v2.1）：`mitmproxy.app/` 改名为普通目录 `runtime/`，删除 `Info.plist` 与 `_CodeSignature`，并在 `Contents/MacOS/` 下建 `_internal → ../Frameworks` 软链。原因：带 `.app` 后缀会被 LaunchServices 当独立应用做 Gatekeeper 公证校验，用户双击会弹「已损坏，移到废纸篓」（实测官方包 `spctl` 虽 accepted，但离线/代理环境下校验票据失败就误报）。客户端实际是 `Command::new(<mitmdump>)` 直接执行命令行二进制，不走 GUI 启动路径，去掉外壳不影响功能；软链是 PyInstaller bootloader 在非 bundle 布局下定位 Python 运行时的必要条件，已实测 `--version`、进程监听、add-on 加载全正常。

```
NetworkCaptureTab.vue
   │  ipc.call<T>()  (src/lib/ipc.ts)
   ▼
commands.rs  ──►  mitm.rs          进程 + 环境 + CA 导出
   │                  │
   │                  │ 启动后写入临时 JSONL
   │                  ▼
   │             external mitmdump (+ addon)
   │                  ▲ 设备流量（HTTPS 已被 mitmproxy 解密）
   │                  │
   │  ProxyGuard::apply(device → 本机 <port>)
   ▼
network::parse_capture_file  ──►  NetworkSession (source="mitm")  ──►  现有请求表
```

关键边界：**mitmproxy 负责 TLS 终止，LogLens 只负责编排与接入**。不引入 rustls / rcgen，不改 `proxy.rs` 的透传语义。

## Data flow & contracts

### IPC 契约（`commands.rs` 新增，注册进 `lib.rs`）

| 命令 | 入参 | 返回 | 说明 |
|------|------|------|------|
| `mitm_status` | — | `MitmStatus` | 内置 mitmdump 路径 / 版本 / CA 路径与存在性；资源缺失时报准备指引 |
| `export_mitm_ca` | `dest: String` | `()` | 复制 CA 到用户选定路径（dialog 在 UI 侧选，路径传进来） |
| `start_mitm_capture` | `{ serial, port }` | `NetworkSessionInfo` | 起进程 → 设代理 → 建会话，会话 `source="mitm"` |
| `stop_mitm_capture` | `id: String` | `NetworkPollResult` | 撤代理 → 杀进程 → 读 JSONL → 解析入会话 → 删临时文件 |

`MitmStatus`（serde camelCase，与 `src/types.ts` 镜像）：

```rust
pub struct MitmStatus {
    pub available: bool,        // mitmdump 可执行
    pub executable: String,     // 解析到的路径，缺失为空
    pub version: String,        // "Mitmproxy: 11.x.x" 里的版本号
    pub install_hint: String,   // 内置资源缺失时的准备脚本指引（不再是"用户自行安装"）
    pub ca_path: String,        // <app data>/mitmproxy/mitmproxy-ca-cert.pem
    pub ca_exists: bool,
    pub running: bool,          // 是否已有本应用管理的 mitmdump 在跑
    pub endpoint: String,       // "127.0.0.1:<port>"
}
```

进程状态保存在 `AppState` 新增字段 `mitm_processes: Mutex<HashMap<String, MitmProcess>>`（key 为 capture id）。`MitmProcess` 持有 `Child`、临时 JSONL 路径、`ProxyGuard` 的所有权，并 `Drop` 时终止进程 + 清理临时文件。设备代理的注册仍复用 `state.proxy_guards`——`MitmProcess` Drop 时把 guard 一起 drop，保证 AOSP 拆键恢复与 journal 机制生效。

### 启动顺序（失败可回滚）

1. `mitm_status()` 通过 `AppHandle::path().resolve()` 定位内置 mitmdump 并确认可执行；资源缺失返回带 `install_hint` 的错误（指向准备脚本），不改动任何设备状态。
2. 用 `AppState::begin_proxy_start(serial)` 预约设备，防止与内建原生采集并发抢全局代理。
3. 分配端口（默认 `19099`，与 `PROXY_PORT=18999` 错开）；端口被占直接报错。
4. 创建临时目录 / JSONL 文件与 CA confdir，权限收紧到仅当前用户（`Unix` 用 `set_permissions`，Windows 用目录 ACL 的 best-effort）。
5. 把 add-on 内容（编译期 `include_str!("../../scripts/mitmproxy_jsonl.py")`）释放到临时文件；启动 `<内置 mitmdump> --set confdir=<app data>/mitmproxy -s <addon> -p <port>`，env 注入 `LOGLENS_JSONL`。macOS 内置的是 `runtime/Contents/MacOS/mitmdump`，依赖随包的 `Frameworks/` 与 `Resources/`（经 `_internal` 软链定位），必须从 resolve 出的完整目录启动，不能复制单文件。
6. 轮询端口是否开始监听（有界，例如 5s）；失败则 kill 进程 + 删临时文件 + 释放预约。
7. `ProxyGuard::apply(adb, serial, "<本机 LAN IP>:<port>")`。物理设备无法回连主机回环地址，因此端点用 `proxy::lan_address()`（无局域网时回退 `127.0.0.1`），与内建代理行为一致；回环地址不会写进设备代理。这是实现阶段对原设计字面 `127.0.0.1` 的修正。
8. 建 `NetworkSession { source: "mitm", device: serial, device_ip, streaming: true }`，返回 `NetworkSessionInfo`。

### 停止顺序

1. 从 `appstate.mitm_processes` 移除该 id——`MitmProcess::drop` 负责：先 drop `ProxyGuard`（撤设备代理），再 `Child::kill` + `wait`，再删临时目录。
2. 在 drop **之前**读取临时 JSONL（否则文件已删）：`network::parse_capture_file` → 逐条重排 `index` → 追加进 `NetworkSession.requests`。
3. 解析失败时保留临时文件，错误信息里带完整路径。
4. 更新 `session.streaming = false`。

UI 侧停止后走现有 `query_network_requests` / `poll_network_capture` 读取会话——不新增请求表数据源。

## CA 状态与引导

- CA 路径：`<app data>/mitmproxy/mitmproxy-ca-cert.pem`，由启动参数 `--set confdir=<app data>/mitmproxy` 固定到应用私有目录（不写用户 HOME，与系统安装版本隔离）；`MitmStatus.ca_exists` 为 false 时提示首次启动 mitmdump 会生成。
- 信任引导文案由 `netprobe::assess()` 的 `DeviceEvidence` 推导，复用已有四条路线判定；`mitm-debug` 的 `DEBUGGABLE` 假阳性在文案里明确标注「仍需 APK 的 `debug-overrides`」。
- 应用只导出证书与给出命令文本；Android 设置页的安装动作由用户完成（D2）。

## Compatibility & operational notes

- **add-on 打包**：`include_str!` 把脚本编进二进制，运行时释放到临时目录，避免打包用户机器上有仓库路径的依赖；脚本本身保持与手工用法兼容（`LOGLENS_JSONL` 可覆盖输出）。
- **互斥**：与外部 Charles/Fiddler 手动代理（面板 advanced 区）互斥——`ProxyGuard` 已有一份/设备的 journal，两个入口同时写会互相覆盖；UI 上用 `proxyRunning || proxyState.active` 禁用新入口，后端用 `begin_proxy_start` 兜底。
- **崩溃恢复**：mitmdump 是子进程，应用被强杀时子进程可能存活。启动时 `mitm_status()` 检测 `running=true` 并给出「残留进程」提示与清理入口；设备代理由现有 `ProxyGuard` journal + `heal_stale_proxies` 在启动自愈。
- **退出清理**：`AppState::stop_all_streams()` 增加 `mitm_processes.drain()`——与现有 `network_captures` 的清理并列，保证关窗口不留进程 / 代理 / 临时文件。
- **隐私**：JSONL 含明文凭据，临时文件仅在采集期间存在；导出与停止失败保留时，UI 显式提示「含 token / Cookie，排查完请删除」。

## Trade-offs

- **内置官方二进制 vs 检测本机安装**：接受安装包增大 53–103MB/平台，换取用户零安装、版本可控、行为可复现（D1 v2）。不自己 PyInstaller，直接用官方预编译包；不打包 Python runtime 本体，因为官方包已自带。
- **resources 整体打包 vs externalBin**：macOS 启动器依赖随包 `Frameworks/`，externalBin 只适合单文件，故三平台统一用 Tauri `resources`。二进制从 `AppHandle::path().resolve()` 定位，不从 PATH 查找。
- **保留 .app vs 去掉外壳**：去掉。`.app` 会让用户看到"另一个应用"并被 Gatekeeper 独立校验（弹「已损坏」），与"能力内置在 LogLens 里"的产品认知冲突。改为普通 `runtime/` 目录 + `_internal` 软链后，命令行能力不变，且不再触发 GUI 应用校验。
- **停止时一次性导入 vs 实时逐条**：mitmdump 的 add-on 已在写 JSONL，可做成实时 tail + poll；但首版采用停止后一次性导入——复用 `parse_capture_file`，实现面最小；实时导入留作后续增强，不影响 AC4（明文行进入请求表）。
- **新模块 vs 塞进 `proxy.rs`**：`proxy.rs` 是同步 TCP relay，与外部进程生命周期关注点不同；独立模块更易测试（进程检测、CA 路径解析、状态解析都是纯函数 + 少量 IO）。

## Rollback

改动集中在新增 `mitm.rs`、`commands.rs` / `lib.rs` 注册、`session.rs` 字段、`ipc.ts` / `types.ts` 镜像、`NetworkCaptureTab.vue` 面板，以及资源内置链路（`tauri.conf.json` 的 `bundle.resources`、`scripts/prepare-mitmproxy.*`、`package.sh` / `package.ps1` 与 `release.yml` 的下载步骤）。回滚时移除这些新增项即可；不触碰 `proxy.rs` 的现网行为，内建代理与 CDP 采集保持原样。
