# 内建 TLS 终止：原生 HTTPS 明文采集（并移除 mitmdump）

## Goal

把原生 HTTPS 明文从「外部 mitmdump 子进程 + 临时 JSONL 落盘 + 停止后解析回流」，改成
「`proxy.rs` 在 CONNECT 之后自己终止 TLS + 直接构造 `NetworkRequest`」。

**本任务只做加法**：mitmdump 那条链原样保留，两条路径共存互斥。删除是后续独立任务，需重新拍板。

信任边界不变：这条改动**不会**让非 root、无 `debug-overrides`、有 `CertificatePinner` 的目标包
突然可见明文。它的价值是「同一份能力，代价更小、明文不落盘、可按域名选择性解密」。

## Background

- 内建代理 `proxy.rs` 是刻意的 TCP relay：明文 HTTP 全文可见；HTTPS 只解析 CONNECT 目标与
  TLS ClientHello 的 SNI，记耗时/字节数，不解密（`handle_connect`，`proxy.rs:1083`）。
- 11-24 任务把 mitmdump 产品化成一键入口，代价是：三平台分别随包 53 / 84 / 103MB；
  子进程 + 端口竞争 + 临时 JSONL 的状态机；JSONL 里含明文 token / Cookie。
- 真机体检（Android 15、`user` 构建、无 `su`、`adb root` 被拒、系统 CA 在只读 APEX conscrypt 内；
  目标包 `res/xml/network_security_config.xml` 只有 `cleartextTrafficPermitted=true`、无
  `debug-overrides`；dex 有 `CertificatePinner` 痕迹）→ 原生 HTTPS 明文在「不改 App / 不 root /
  不装 CA」前提下拿不到。**这是 Android 7+ 的安全模型，与用 mitmdump 还是内建 TLS 无关。**
- 因此本任务的收益必须落在可实现的三点上，而不是「让用户看到以前看不到的明文」：
  1. **明文不落盘**：数据只在内存里变成 `NetworkRequest`，不再有含凭据的临时 JSONL。
  2. **按域名选择性解密**：同一条监听里对白名单解密、其余原样透传，比 mitmdump 加 add-on 更细。
  3. **去掉外部依赖**：没有子进程、没有资源目录定位、没有 Python 运行时，安装包回到 30MB 级。

## Key decisions（已确认）

- **D1 内建 TLS 终止为目标；mitmdump 暂时保留。** 12-01 原定「全链删除」，12-02 改为先实现内建、
  mitmdump 原样留着，真机验收通过后再单独评估删除。保留的实际理由：mitmproxy 原生支持 HTTP/2，
  是 h2 / 怪协议的唯一退路。
- **D1.1 共存方式。** 两条路径都能改设备全局代理，因此互斥仍靠现有 `begin_proxy_start` 预约 +
  运行态检查；面板上两个入口并列，互相禁用并说明原因。
- **D2 ALPN 只宣告 `http/1.1`，不实现 HTTP/2。** OkHttp 在服务端只给 h1 时会正常降级，语义不变；
  省掉整套 h2 帧层。gRPC 类接口会断，属于已知边界。
- **D3 信任边界不改善。** CA 仍须安装到设备、pinning 仍会失败；面板文案不得出现「内建即可看明文」。
- **D4 选择性解密。** 默认只解密用户勾选的域名（初始为空 = 全部透传，只升级为元数据），
  避免 App 把整个手机的流量都变成可解密对象。
- **D5 明文不落盘。** 不写临时文件；解析失败也没有「保留 JSONL 并提示路径」这条分支。
- **D6 不删，只增。** 本任务不改动、不删除 mitmdump 的任何代码、命令与打包资源；`mitm.rs`、
  `resources/mitmproxy`、4 个 IPC 命令、JSONL 回流全部保持原样。删除留给后续独立任务。
- **D7 保留逃生通道。** `scripts/mitmproxy_jsonl.py`、面板的「手动 MITM 代理设置」、
  `导入 HAR / JSONL` 全部保留——用户自装 mitmproxy 时仍可用（不占包体，且是 h2 / 怪协议的退路）。

## Requirements

### R1 TLS 终止与证书

- 在 CONNECT 分支把裸 `relay()` 换成可选的两段式：`client ⇄ rustls Server ⇄ 内建记录 ⇄ rustls Client ⇄ upstream`。
- 证书：`rcgen` 生成**运行时 CA**（首次启动写入 `<app data>/mitm/ca.pem` + 私钥，权限收紧），
  按 SNI 现签叶子证书并缓存（内存 LRU，key = 规范化后的 host）。叶子证书必须满足：
  `subjectAltName = DNS:<host>`（Android 不看 CN）、`CA:FALSE`、`ExtendedKeyUsage = serverAuth`、
  有效期 ≤ 90 天、RSA 2048 或 ECDSA P-256。
- 支持两种上游：`http/1.1` over TLS（默认）与**明文 80 端口的 CONNECT**（少数 App 会 CONNECT 到 80）。
  上游校验使用 `webpki-roots`（vendored，可离线构建），不读系统根证书。
- CA 导出复用现有 `export_mitm_ca` 的语义（选路径 → 复制），但改指向内建 CA。

### R2 HTTP/1.1 明文记录

- 解密后的请求/响应必须产出与现在同构的 `NetworkRequest`：方法、URL、头、体、状态码、
  `durationMs`、`requestSize` / `responseSize`，`source = "mitm"`（沿用已有来源标识，避免筛选与 UI 大改）。
- 必须支持：`Content-Length`、`Transfer-Encoding: chunked`、请求体（含表单 / JSON / multipart 透传）、
  keep-alive 上的连续多请求、`gzip/deflate/br` 响应体（沿用现有仅用于展示的解压路径）。
- 响应体只保留展示上限（沿用 `MAX_BODY = 2MB`），转发字节不受限。
- 非 HTTP（首字节不是 ASCII 方法名）或 `101 Switching Protocols` → 该连接**立即回退到现有 `relay()`**，
  WebSocket 与未知协议不断连、不记成解密失败。

### R3 与现有采集的协同

- 仍只有 `18999` 一个 listener；MITM 不新开端口，`ProxyGuard` / `NetworkSession` / 请求表全部复用。
- 解密开关是会话级属性：`start` 时带上域名白名单；同一设备同一时间仍只允许一个全局代理（现有 `begin_proxy_start` 预约语义不变）。
- 设备信任条件不满足时的表现：TLS 握手失败要在请求表里落一条可读的 `CONNECT` 行（带 SNI + 失败原因
  `SSLHandshakeException` 的等价描述），而不是静默丢失。

### R4 证书状态与引导 UI

- 面板把「内置 mitmdump 版本」块换成「内建 MITM 证书」块：CA 路径、是否存在、指纹（SHA-256 前 8 字节）、
  导出按钮、安装步骤文案（复用 `netprobe::assess()` 的 `trustGuidance`）。
- 域名白名单输入：逗号 / 换行分隔，支持 `*.example.com` 通配；留空时按钮旁明确写「仅记录元数据」。
- **`*` = 全解密，且不会切断非 HTTP 流量**：解密前先看 ClientHello 的 ALPN，只终止自报
  `http/1.1` 的隧道，其余（无 ALPN / 仅 h2）原样透传并在行上写明原因。因此不存在「必须先把
  域名抓到过一次才能解密」的前提 —— 首启与登录流量开局就能看到（2026-12-02 修订）。

### R5 与 mitmdump 共存（不删除）

- 本任务**不碰** mitmdump 整链：`src-tauri/src/mitm.rs`、4 个 IPC 命令、`AppState::mitm_processes`、
  `tauri.conf.json` 的 `resources`、两个 `prepare-mitmproxy.*` 与 `package.*` 的准备步骤全部保持原样。
- 两个入口互斥：任一运行时另一个按钮禁用并给出原因（沿用现有 `busyChannel` 与 `begin_proxy_start` 预约）。
- 面板需让用户一眼看出区别：内建路径「明文不落盘、只解白名单域名、不支持 h2」；
  mitmdump 路径「支持 h2、临时 JSONL 落盘、需随包资源」。默认推荐内建，h2 场景提示切 mitmdump。
- `source = "mitm"` 仍作为内建解密结果的来源标识（复用现有筛选与 UI）；mitmdump 回流也用它——
  两条路径在请求表里视觉一致，靠「会话来源说明」区分，不新增枚举值。

### R6 性能与资源

- 每连接握手 + 现签证书的平均额外开销 < 30ms（本机、缓存命中）；证书缓存必须避免每次握手都跑 keygen。
- 单设备 100 并发连接下不出现线程爆炸：沿用现有「一连接一线程」模型，但 TLS 上下文用 `Arc` 共享，
  不按连接复制证书材料。
- 关闭采集 / 关窗 / 应用退出后无残留监听、无残留代理（沿用 `ProxyGuard` 的 AOSP 拆键还原）。

## Acceptance Criteria

- [ ] AC1 真机（装好 CA 的条件下）抓一次原生 HTTPS 请求，请求表出现明文行：URL、请求头、请求体、状态码、响应头、响应体、耗时齐全，`来源` 显示 MITM。
- [ ] AC2 未装 CA 的设备上，同一请求落一条 `CONNECT` 行，带 SNI 与握手失败原因，不崩、不丢。
- [ ] AC3 白名单为空时，HTTPS 只有元数据（与当前行为等价）；加入 `*.example.com` 后仅该域解密，其余仍只有元数据。
- [ ] AC3b 白名单填 `*` 后，同一台设备上的非 HTTP 隧道（聊天 MQTT / 私有协议）不断流：请求表出现
  「HTTPS 隧道 · 非 TLS 流量，已透传」或「仅支持 HTTP/2…已透传」的行，且对应 App 功能正常。
- [ ] AC4 `101 Switching Protocols` 不静默丢弃：请求行与 101 状态可见，连接随后关闭并在日志里写明「升级后的帧不解密」。（原 AC 要求双向透传，实测需 rustls Connection 级拆分，已降为后续项。）
- [ ] AC5 chunked 响应、gzip 响应、keep-alive 上连续 3 个请求均正确入库，请求数不多不少。
- [ ] AC6 停止采集 / 关闭窗口后：无 18999 监听残留、设备代理键全部还原、无临时目录残留（本任务不产生临时文件）。
- [ ] AC7 mitmdump 路径未被破坏：`resources/mitmproxy` 仍在，`mitm_status` / `start_mitm_capture` / `stop_mitm_capture` / `export_mitm_ca` 仍可用；内建采集运行时点 mitmdump 入口被禁用并说明「设备代理被内建采集占用」，反之间理。
- [ ] AC8 `cargo test --lib` 与 `npm run build` 全绿；证书生成、SNI 选证、白名单匹配、chunked 解析均有单测覆盖。

## Out of Scope

- HTTP/2 / gRPC（D2）。这类场景继续走保留的 mitmdump 路径；要内建支持则另立任务做 h2 帧层。
- `CertificatePinner` 绕过、root 装系统 CA、重打包注入 `network_security_config`——都属于「改被测 App / 改设备」，与工具无关。
- mTLS（客户端证书透传）、QUIC / HTTP3、IPv6-only 网络。
- 应用自动向设备系统信任区写证书。

## Risks

| 风险 | 影响 | 缓解 |
|---|---|---|
| 目标接口只走 h2 | 内建路径抓不到该接口 | D2 已接受；D1 保留 mitmdump 作为退路，面板明确提示 h2 场景切过去 |
| 上游 rustls 指纹与 OkHttp 不同（JA3） | 服务端风控拒绝，表现为 403 / 断连 | 内网接口一般不做 JA3；若命中，同样切 mitmdump 路线 |
| 证书字段不合 Android 校验 | 握手失败，误判为「工具坏了」 | 叶子证书按 R1 字段要求 + 单测 + 真机验证（AC1） |
| 手写 HTTP/1.1 解析在 TLS 流上语义差异 | 分块 / keep-alive 边界错位 | 复用现有解析路径；AC5 用真机请求验证 |
| 两条路径抢设备代理 | 采集互相打断、设备断网 | D1.1 互斥 + `begin_proxy_start` 预约；AC7 覆盖 |

## 变更记录

- 2026-12-01 立项：确认走内建 TLS 终止，MITM 后删除随包 mitmdump。
- 2026-12-02 范围收窄：**mitmdump 不删、原样保留**，本任务只做加法；删除另立任务（赵臻拍板「那先留着，做内建 TLS」）。
  相应调整 D1、D6、R5、AC7、Risks。
