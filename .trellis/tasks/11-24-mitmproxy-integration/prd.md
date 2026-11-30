# 外部 mitmproxy 产品化：原生 HTTPS 明文采集

## Goal

把当前散落在脚本和手动操作里的 mitmproxy 抓包流程收进 LogLens 抓包面板：在一个入口完成「环境自检 → CA 证书引导 → 启动 mitmdump 并托管设备代理 → 抓完自动把 JSONL 导回请求表」，不再需要用户敲命令、手填代理地址、手动选文件导入。

用户价值：原生 OkHttp 的 HTTPS 明文从「查 README + 手工拼命令 + 自己装 mitmproxy」变成面板上的一个按钮——mitmproxy 随应用分发，开箱即用；同时诚实呈现设备与 APK 的证书信任条件，避免装完证书才发现全是 `SSLHandshakeException`。

## Background

- 内建代理 `proxy.rs` 是刻意 dependency-free 的 TCP relay：明文 HTTP 全文可见，HTTPS 只见 CONNECT 目标 / TLS SNI / 字节数 / 耗时，不解密（见 `proxy.rs` 模块注释 line 1-17）。要原生 HTTPS 明文必须靠外部 MITM，且设备要信任其 CA。
- `netprobe.rs` 已定义四条采集路线（`cdp` / `mitm-root` / `mitm-debug` / `proxy-metadata`），`assess()` 是纯函数、可单测。但 `mitm-debug` 只依据 `DEBUGGABLE` 就标 available，未验证 APK 是否真声明 `debug-overrides`；`mitm-root` 也未验证系统 CA 目录是否可写。
- 手工链路已存在但割裂：`scripts/mitmproxy_jsonl.py` add-on 用 `LOGLENS_JSONL` 环境变量指定 JSONL 输出；抓包面板的「手动 MITM 代理设置」只有 `configureProxy` / `restoreProxy` 两个裸按钮；导入靠用户手动点「导入 HAR / JSONL」选文件。
- 可复用基础设施：`ProxyGuard`（`netcapture.rs`）记录代理原值并在 `Drop` / 窗口退出时还原全套 AOSP 拆键；`AnyCapture` + `poll_network_capture` 是统一采集抽象；`import_network_capture` 已能解析 HAR / JSONL。
- IPC 走 `src/lib/ipc.ts` 的 `call<T>()`；命令在 `src-tauri/src/commands.rs` 定义、`lib.rs` 注册；解析 / 过滤 / 持久化都在 Rust 侧，UI 是状态视图层。
- `setup.sh` / `setup.ps1` 只检测 Node / Rust / 图标 / 端口 1420；`tauri.conf.json` 原无 `externalBin` / `resources` 配置。
- 当前开发机 PATH 与 pip 均未安装 mitmproxy，`~/.mitmproxy` 不存在。
- CI（`.github/workflows/release.yml`）已有三平台矩阵：macOS arm64、Windows x64、Linux x64，与 mitmproxy 官方预编译包支持的平台一致。
- 官方预编译包实测（`https://downloads.mitmproxy.org/<version>/`）：`mitmproxy-<v>-macos-arm64.tar.gz` 53MB、`windows-x86_64.zip` 84MB、`linux-x86_64.tar.gz` 103MB。macOS 包是嵌套 `.app`（`Contents/MacOS/mitmdump` 依赖同级 `Frameworks/` 与 `Resources/`），不能只抽单文件当 externalBin；三平台统一按 `resources` 整体随包分发。

## Key decisions（已确认）

- **D1 分发（v2，替换早先的「检测本机安装」）**：打包阶段下载官方预编译包，作为 Tauri `resources` 随应用分发；运行时从应用资源目录定位 mitmdump，用户零安装。接受安装包增大（约 53–103MB/平台）。
- **D1.1 macOS 形态（v2.1）**：官方 `.app` 外壳在准备阶段去掉（改名 `runtime/`、删 `Info.plist`/`_CodeSignature`、建 `_internal → ../Frameworks` 软链）。不向用户暴露第二个"应用"，避免被 Gatekeeper 独立校验弹「已损坏」；命令行能力不变。
- **D2 CA 边界**：应用只做「导出 CA + 拉起设备安装引导 + 说明信任条件」；不自动 push 到 `/system/etc/security/cacerts/`，不修改设备系统分区。

## Requirements

### R1 环境自检

- `mitm_status` 命令返回内置 mitmdump 的解析路径与版本（解析 `<内置 mitmdump> --version`）；内置资源缺失时给出明确错误（构建/安装不完整），**不再**给"用户自行安装"的提示。
- CA 状态：报告 mitmdump 配置目录里的 CA 证书是否存在；不存在时说明首次启动会生成，并提供设置自定义 CA 目录的入口（内置二进制不应写入用户 HOME）。
- 面板在「开始外部 MITM 采集」前展示这三项（mitmdump / CA / 设备信任条件）。
- 开发态：未执行资源准备脚本时给出明确指引（`scripts/prepare-mitmproxy.*`），不静默回退到 PATH 查找。

### R2 CA 证书引导

- `export_mitm_ca` 命令：把 CA 证书复制到用户选定的目标路径（复用 dialog 插件），供 adb push 或设备设置安装。
- 结合 `netprobe` 已有体检证据生成 `trustGuidance`：root 可写系统信任区、debuggable 需有 `debug-overrides`、pinning 风险提示。
- 提供设备端安装步骤文案（用户 CA：`adb push` + 系统设置 → 安全 → 从存储安装；root：按 `subject_hash_old` 命名写入系统 CA，应用只给命令不代执行）。
- 条件不满足时明确说明是哪一条，不谎称可看明文。

### R3 mitmdump 进程与设备代理托管

- 新模块 `mitm.rs` 管理**内置** mitmdump（`app.path().resolve()` 定位随包资源）执行 `-s <addon> -p <port>` 子进程：记录 PID、`LOGLENS_JSONL` 指向应用临时目录内的文件；监听线程检测异常退出。
- 内置二进制的 CA 目录通过 `--set confdir=<应用数据目录>/mitmproxy` 固定到应用私有目录，避免写用户 HOME 并与系统 pip 版本隔离。
- 与 `ProxyGuard` 协同：先启动 mitmdump 并确认在监听，再设置设备代理（复用 `ProxyGuard::apply`）；停止时先撤代理再杀进程。
- 与内建原生采集互斥：复用 `AppState::begin_proxy_start` 的预约语义，同一设备同一时间只有一个全局代理。
- 端口与现有 `PROXY_PORT = 18999` 错开，避免与内建代理冲突。
- 进程退出 / 工作区关闭 / 应用退出时，统一清理进程、设备代理、临时 JSONL（`AppState::stop_all_streams` 增加 mitm 会话清理）。
- add-on 脚本路径：开发态指向仓库 `scripts/mitmproxy_jsonl.py`，打包态用 `include_str!` 在运行时释放到临时目录（不依赖仓库存在）。

### R4 数据回流

- 停止采集时读取临时 JSONL，调 `network::parse_capture_file` 解析，写入当前设备工作区对应的 `NetworkSession`，来源标记 `mitm`。
- 复用现有 `NetworkRequest` 与请求表渲染，不做第二套解析或过滤逻辑。
- 解析失败保留临时文件并在面板给出路径；原始 JSONL 含明文凭据，临时目录权限收紧，成功后删除。

### R5 面板交互

- 抓包面板提供「开始 / 停止外部 MITM 采集」单一入口，展示 mitmdump / CA / 设备代理 / 已抓条数状态。
- 保留现有「手动 MITM 代理设置」（Charles / Fiddler 仍可用），两者互斥提示。

## Acceptance Criteria

- [ ] AC1 内置 mitmdump 资源缺失（开发态未执行准备脚本 / 安装包不完整）时，点「开始外部 MITM 采集」给出明确错误与准备指引，不崩溃、不留代理、不留进程。
- [ ] AC1b 三平台打包产物均包含内置 mitmproxy 资源，安装后应用能定位并执行内置 mitmdump，用户无需自行安装 Python / mitmproxy。
- [ ] AC2 证书条件不满足时，面板明确说明是哪一条（无 root / 无 `debug-overrides` / 有 pinning 风险），且不会谎称可看明文。
- [ ] AC3 采集启动后 mitmdump 在监听、设备代理指向本机；停止后进程结束、端口释放、设备代理恢复到原值（按 AOSP 拆键逐项核对）。
- [ ] AC4 触发一次 HTTPS 请求后，请求表中出现带请求头 / 响应体的明文行，可与日志时间线对齐，且可复制 cURL。
- [ ] AC5 应用退出 / 设备工作区关闭后，无遗留 mitmdump 进程、无遗留代理、无遗留临时 JSONL。
- [ ] AC6 `cargo test --lib` 与 `npm run build` 全绿。

## Out of Scope

- 内建 TLS/MITM（rustls + rcgen 动态签发证书）——独立后续任务。
- Frida / gadget hook 绕过 `CertificatePinner`——需要 root 或重打包 APK，违背「不改被测 App」前提。
- QUIC / HTTP3 抓包，以及任何需要修改被测 App 网络安全配置的方案。
- 应用自动向设备系统信任区写证书（D2）；应用自动完成 Android 设置页的用户 CA 安装点击。
