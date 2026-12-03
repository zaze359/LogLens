# Implement: 内建 TLS 终止

## 已完成（2026-12-02）

| 阶段 | 内容 | 状态 |
|---|---|---|
| P0 | `read_head` / `read_proxy_line` / `read_chunked_request` / `read_response_head` / `relay_*` / `write_*` 泛型化；`handle_http` → 泛型 `serve_http` + 薄包装 | ✅ |
| P1a | `tls.rs`：`CertAuthority`（CA 持久化 / 按 SNI 签叶子 / 缓存）、`server_config`、`client_config`、`connect`、`decrypt_for`、`export_ca` | ✅ |
| P1b | `handle_connect` 白名单分支 + `mitm_tunnel`（200 → 握手 → keep-alive 循环 → 逐请求记录）；握手失败落 CONNECT 行 | ✅ |
| P3 | 面板：解密域名输入 + CA 状态 + 导出；`decryptHosts` 随 `start_proxy_capture` 下发 | ✅ |
| P3b | 面板： `install_ca_on_device` —— `adb push` 到 `/sdcard/Download/loglens-ca.pem` 后直接拉起 `com.android.certinstaller/.CertInstallerMain`（失败回退安全设置页） | ✅ |
| P3c | 白名单校验 `tls::validate_patterns`：留空 = 全不解密；`api.*.com` 直接报错，不再是静默无效 | ✅ |
| P3d | **ALPN 闸门**：`sniff_hello` 用 `peek` 零消费读取 ClientHello → `decrypt_decision` 只放行自报 `http/1.1` 的隧道，其余原样透传并在行上写原因；`*` 因此成为合法的「全解密」 | ✅ |
| P2 | 101 升级：记录后关闭（双向透传未做，见下） | ⚠️ 已知限制 |

## P3d：为什么 `*` 现在安全（2026-12-02 第二轮）

用户的原话：「导入表中域名的前提必须是抓到过，无法实现一开始就解密」。也就是说「导入已见域名」
只是操作替代品，不是解法 —— 首启、登录这类最该看的流量恰好还没被见过。

真正的解法是把「解不解」的判断从「域名是否在白名单」下移到「这条隧道自己会不会讲 HTTP/1.1」：

- `parse_alpn` 解析扩展 `0x0010`；`decrypt_decision` 的三条出口：
  - 含 `http/1.1` → `Http1`，终止 TLS；
  - 只有 `h2` → 透传（原因写进 `status_text`）；
  - 没有 ALPN 扩展 → 透传（MQTT / 私有二进制协议都不声明 ALPN）。
- 于是 `*` 的语义从「切断一切非 HTTP」变成「能读的都读，读不了的只记录」。这会话里
  `tls::validate_patterns` 对 `*` 的拒绝随之删除，面板提示同步改写。
- 读取改为 **先 `peek` 再消费**：`head[0] != 0x16` 或记录长度超 `MAX_TLS_RECORD` 时
  **零字节消费**直接回落到 `relay_tunnel`。若沿用 `read_exact` 先读 5 字节，白名单误填了非 TLS
  端口就会按错误长度空等 10 秒再断流。

## 验证（第二轮）

## 验证

- `cargo test --lib`：**167 passed / 0 failed / 10 ignored**（第二轮新增 5 个：ALPN 解析、
  闸门三出口、`*` 覆盖一切、非 HTTP 隧道端到端透传、无 SNI 客户端选证回落）。
- `a_client_without_sni_still_gets_a_leaf_for_the_connect_host`：客户端以 `IpAddress` 作 ServerName
  （rustls 因此不发 SNI），验证 `server_config_for(Some(host))` 用 CONNECT 的 host 签 IP SAN，
  握手成功、`/probe` 入库 —— 否则「全解密」会把 IP 直连的隧道弄断。
- `a_wildcard_whitelist_relays_non_http_tunnels_byte_for_byte`：白名单 `*` + 一个只认 6 字节原始帧的
  上游（冒充 MQTT），验证上行字节原样到达、回包原样带回、行上写「非 TLS 流量，已透传」、
  `source` 仍是 `proxy`（`mitm` 专指解密后的明文请求）。
- `mitm_tunnel_terminates_tls_and_records_a_readable_failure` 覆盖：200 先回 → 自家 CA 握手成功 →
  解密后的 `GET /probe` 入库（`scheme=https`、`source=mitm`）→ 上游不可达时客户端收到 502 且行上有 reason。
- `npx vite build` 通过（45.37 kB CSS / 263.50 kB JS）。
- `npx vue-tsc --noEmit`：仅剩 `src/__harness.ts` 一条历史遗留报错（另一任务的临时验收页，非本任务文件）。

## 与设计的偏差（已回写 design.md）

1. **101 没有做双向透传**。`StreamOwned` 只有一个 `&mut`，两个方向并发读写需要拆到 rustls
   `Connection` 级别（`read_tls`/`write_tls`/`process_new_packets` + 半连接克隆）。当前实现记录 101
   并明确关闭，白名单里不要放 WebSocket 域名。
2. **上游根证书用 `webpki-root-certs`**（已在依赖树里），不是 `webpki-roots`；少一个 crate。
3. **叶子有效期 397 天**，不是 90 天：够长到不会在会话中途过期，又避开 825 天上限。
4. **白名单落在 `Route`**，没落到 `NetworkSession`：UI 不需要回读，少一层状态同步。
5. **CA 指纹未做**（需要摘要依赖），面板只显示路径与存在性。

## 证书安装（为什么停在这一步）

非 root 设备没有静默安装用户 CA 的接口：`adb shell` 写不进 keychain，写 `/system` 需要 root，
且 Android 14+ 的系统 CA 在只读 APEX conscrypt 里（要 bind mount，不是 push 一个文件）。

**2026-12-02 真机实测（07724S000011，定制 ROM「xingxueban」，SDK 35）推翻了「拉起安装器就好」的假设：**

| 尝试 | 结果 |
|---|---|
| `am start -n com.android.certinstaller/.CertInstallerMain -a VIEW -d file://…` | 弹「在"设置"中安装 CA 证书（由 Shell 提供）」，唯一按钮「关闭」，点完无任何跳转 |
| 文件管理器里点 `.crt`（调用者是 documentsui） | 同一个框，文案变成「由文件提供」——这台 ROM 拦截**一切**外部来源，不只是 shell |
| `GET_CONTENT` + 文件选择器 | 选择器能列出文件（`.crt` → `application/x-x509-ca-cert` 已验证），但结果要回调给调用方，而 `am` 已退出 → 选择器直接关闭，**什么都没装** |
| `settings/.security.CredentialStorage` 直接启动 | 起来立刻 self-finish（不能独立启动），退回上一页 |
| 设置 fragment 协议 `:settings:show_fragment` | 该 ROM 不支持，落到设置首页 |

**第二个硬前提**：这台设备 `locksettings get-disabled` = `true`、`Password quality: 0`，
即**没有屏幕锁定**。安全中心自己就写着「为了提高安全性，请为此设备设置 PIN 码、图案或密码」。
Android 11+ 没有安全锁屏时 `CertInstaller` 直接退出 —— 这也是「点了没反应」的真正原因。

因此 `install_ca_on_device` 改成不骗人的三件事：
1. push **DER + `.crt`** 到 `/sdcard/Download`（`.pem` 在多数 ROM 的 MimeTypeMap 里映射不到目标 MIME，
   用户从任何列表都看不到它）；
2. `device_has_screen_lock()` 探测锁屏，没有就在返回文案里直说「先设屏锁，否则装不上」；
3. 打开安全设置页（这台设备落到 Safety Center），把用户送到真正的入口。

**完全免安装只有三条路**：root 写系统 CA、`-writable-system` 模拟器、或自家 debug 包带
`network_security_config`（`<certificates src="@raw/…"/>`）。被测 App 是自己产品时，第三条最省事。

### 握手失败提示已分级（2026-12-02）

设备侧的拒绝会以 `received fatal alert: …` 记在 CONNECT 行上。原来统一写「设备是否已信任
LogLens CA？」，把三种完全不同的病因混成一句。现在 `tls_refusal_hint` 按 alert 分流：

| 客户端 alert | 提示 |
|---|---|
| `CertificateUnknown` / `UnknownCA` | 设备不信任这张证书：CA 未装，或该 App 只信系统 CA（Android 7+ 默认不把用户 CA 当信任锚） |
| `BadCertificate` | 域名与 SNI 不匹配或证书链损坏 |
| `CertificateExpired` | 检查设备时间 |
| `HandshakeFailure` / `AccessDenied` | 常见于证书固定（`CertificatePinner`） |
| `DecryptError` | 握手数据无法解析，可能不是标准 TLS |

单测 `a_refusal_alert_tells_the_reader_what_to_fix` 锁住这张映射表。

### 装了 CA 仍然 `CertificateUnknown` 的真因（2026-12-02，实测 APK）

设备「用户凭据」里已经能看到 `LogLens MITM CA`，握手依旧被拒。`aapt2` 拆开被测 App 的
`base.apk`（`com.hailiang.workcloud.teacher`，`targetSdk=36`、`debuggable=true`）：

```xml
<network-security-config>
    <base-config cleartextTrafficPermitted="true" />
</network-security-config>
```

**没有 `<trust-anchors>`**。而 targetSdk ≥ 24 时的默认信任锚只有 `system`，所以用户装的 CA
对该 App 完全不生效 —— 与「装没装上」无关。这正是 `CertificateUnknown` 的来源。

对自家 App 的最小改动（只影响 debug 包，release 不受影响）：

```xml
<network-security-config>
    <base-config cleartextTrafficPermitted="true" />
    <debug-overrides>
        <trust-anchors>
            <certificates src="user" />
        </trust-anchors>
    </debug-overrides>
</network-security-config>
```

想连「装 CA」这一步都省掉，就把证书打进包：`<certificates src="@raw/loglens_ca" />`
（`res/raw/loglens_ca.crt`，DER 或 PEM 均可），彻底不依赖设备信任区。

**若决定对所有构建放开（去掉 `debug-overrides`）：必须同时列出 `system`。**

```xml
<base-config cleartextTrafficPermitted="true">
    <trust-anchors>
        <certificates src="system" />
        <certificates src="user" />
    </trust-anchors>
</base-config>
```

`<trust-anchors>` 一旦出现就是**替代**默认值，不是追加：只写 `user` 会把系统 CA 挤掉，
连正常 HTTPS 都会失败。这是这套配置最常见的事故。

代价也要写清：release 包信任 user 后，设备上任何一张根证书都能解密该 App 的全部流量；
只想抓特定接口时用 `<domain-config>` 按域名放开更划算。

## 待真机验收

- AC1：装 CA 后抓一次原生 HTTPS，明文行齐全（需要一台能信任 CA 的设备 / 带 `debug-overrides` 的包）。
- AC2：未装 CA 时落 CONNECT 行并带握手失败原因（本机无法造出「设备拒绝」的真实场景）。
- AC5：chunked / gzip / keep-alive 三连（单测覆盖解析，真机覆盖端到端）。
- ~~AC7：内建采集运行时 mitmdump 入口禁用~~ —— 外部入口已于 2026-12-02 整体删除，互斥条件不复存在。

## 已知风险

- 上游用 vendored Mozilla 根证书，内网自建 CA 的接口会 502；需要时再补「信任额外根」的入口。
- 目标接口若强制 HTTP/2，内建路径抓不到（ALPN 只宣告 http/1.1）：现在是**透传并写明原因**，不是断流；
  要看明文仍需设备侧信任 CA 用一个能讲 http/1.1 的客户端重试（外部 mitmdump 入口已删除，无第二条路）。

## 删除外部 mitmdump 路径（2026-12-02 收尾）

用户判断：既然路线已定为「改 App 让它信任 CA」，外部 mitmproxy 这条平行实现就没有存在意义，
留着只会让后来者以为还有第二条抓包路。按 design.md 的 Removal Checklist 逐项执行。

| 层 | 改动 |
|---|---|
| 后端模块 | 删 `src-tauri/src/mitm.rs`（482 行：进程拉起 / 端口探测 / 状态上报 / CA 导出） |
| 命令 | 删 `mitm_status` / `export_mitm_ca` / `start_mitm_capture` / `stop_mitm_capture` 四个 tauri 命令及 `lib.rs` 注册 |
| 状态 | 删 `SessionState.mitm_processes` 字段、初始化、关机清理块（`session.rs` 的 shutdown 日志不再带 `mitm=`）；删 `start_proxy_capture` 里的互斥检查 |
| 资源 | 删 `src-tauri/resources/mitmproxy/`（231 MB 的独立 Python 运行时）；`resources` 目录整体移除 |
| 配置 | `tauri.conf.json` 的 `"resources": ["resources/mitmproxy"]` → `[]` |
| 脚本 | 删 `prepare-mitmproxy.sh` / `.ps1`；`package.sh` / `.ps1` 的调用点与 BUILD-INFO 里的「内置 mitmproxy」行一并删除 |
| 前端 | 删 `MitmStatus` / `MitmStartOptions` 类型、4 个 ipc 方法、`.net-mitm` 整块模板、相关 computed / 函数（`mitmRunning` / `mitmStartHint` / `refreshMitmStatus` / `upsertRows` 等），`busyChannel` 收窄为 `'cdp' \| 'proxy'` |
| 样式 | 删 `.net-mitm*` / `.mitm-ok` / `.mitm-warn` 共 7 条规则 |
| 文档 | `README.md` 的「外部 MITM 采集」整节改写为「内建 MITM：原生 HTTPS 明文（无外部进程）」；`network.rs` / `netprobe.rs` 里指路 mitmdump 的注释与步骤文案改写 |

验证：`cargo test --lib` **162 passed / 0 failed / 10 ignored**（从 168 掉到 162，掉的 6 个正是
`mitm.rs` 自带的单测，无其他用例受影响）；`npx vite build` 44.68 kB CSS / 259.23 kB JS；
`npx vue-tsc --noEmit` 仅剩 `src/__harness.ts` 那条历史报错。

删 `upsertRows` 是连带动作：它只服务于 mitm 轮询的增量合并，`stopMitm` 一走就成了 TS6133 未使用。
