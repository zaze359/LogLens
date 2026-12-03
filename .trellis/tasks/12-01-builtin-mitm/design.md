# Design: 内建 TLS 终止（rustls + rcgen）

## 一句话

不新增监听、不新增进程：在 `handle_connect` 决定「这条 CONNECT 解不解」——解就回 200 后换成
`client ⇄ rustls Server ⇄ 记录层 ⇄ rustls Client ⇄ upstream`，不透传字节而是透传**已解密的字节**，
HTTP/1.1 解析直接复用明文那条路径。

## Architecture

```
ProxyRuntime (proxy.rs:1545 run_listener)  —— 唯一 listener，18999
   │  route_for(source) → Route
   ▼
handle_connection (proxy.rs:1149)
   ├─ 请求行 "CONNECT host:port"
   ▼
handle_connect (proxy.rs:1083)
   ├─ 白名单不命中 ──────────────► 现有 relay()：原样透传 + CONNECT 元数据（一行不改）
   └─ 白名单命中
        ▼
     mitm_or_relay
        ├─ 回 200 Connection Established
        ├─ sniff_hello：peek 5 字节
        │    ├─ 不是 0x16 0x03 / 记录超长 ──► 零字节消费，回落 relay_tunnel（行上写原因）
        │    └─ 是 TLS ──► peek 整条记录 → read_exact 消费 → Prefixed 重放
        ├─ decrypt_decision(hello)
        │    ├─ ALPN 含 http/1.1 ──► mitm_tunnel
        │    │                          ├─ rustls::StreamOwned<ServerConnection>  ← tls.rs 提供 ServerConfig
        │    │                          ├─ serve_http() ── 产出 NetworkRequest(source="mitm")
        │    │                          │       └─ 上游：rustls ClientConnection(webpki-root-certs) + SNI=host
        │    │                          └─ 101 Upgrade ──► 记录后关闭（双向透传需 rustls Connection 级拆分，P2 外）
        │    └─ 无 ALPN / 仅 h2 ──► 连上游 → 补发 hello → relay_tunnel（行上写原因）
        └─ 握手失败 ──► 落一条 CONNECT 行（SNI + 失败原因），关连接
```

**ALPN 闸门是 `*` 能存在的前提**：白名单只回答「想不想解」，ClientHello 的 ALPN 回答「能不能解」。
两条都通过才终止 TLS；否则原样透传并写明原因。因此 2026-12-02 起 `*` 是合法输入，
「全解密」不再等价于「切断非 HTTP 流量」。

关键边界：**解密只影响被白名单选中的域名**；写进 `NetworkRequest` 的仍是明文（现有 `redact` 照旧生效），
但**不落盘**——没有 JSONL、没有临时目录。

## 新增模块与改动点

| 文件 | 改动 | 说明 |
|---|---|---|
| `src-tauri/src/tls.rs`（新） | `CertAuthority` / `server_config` / `client_config` / `connect` / `decrypt_for` | 唯一持有 rcgen 与 rustls 的地方；proxy.rs 不直接碰证书 API |
| `src-tauri/src/proxy.rs` | `handle_connect` 分支 + `serve_http`（原 `handle_http` 泛型化）+ `mitm_tunnel` | 记录逻辑复用，明文与解密共用一条解析路径 |
| `src-tauri/src/proxy.rs`（`Route`） | 新增 `decrypt: Option<Arc<Decrypt>>` | 会话级属性；未落到 `NetworkSession`（路由层就够，UI 不需要回读白名单） |
| `src-tauri/src/commands.rs` | `start_proxy_capture` 加 `decryptHosts`；新增 `builtin_ca_status` / `export_builtin_ca` | 白名单为空时**不创建 CA**，只记元数据 |
| `src/types.ts` / `src/lib/ipc.ts` | `decryptHosts`、`BuiltinCaStatus` | 镜像 serde camelCase |
| `src/components/device/NetworkCaptureTab.vue` | 白名单输入 + CA 状态/导出 | 文案注明「需设备信任 CA、不支持 HTTP/2」 |

## 证书管理（tls.rs）

- **CA**：首次使用生成，存 `<app data>/mitm/ca.pem`（证书，公开）与 `ca-key.pem`（私钥，Unix `0600`）。
  CN = `LogLens MITM CA`，`IsCa::Ca(Unconstrained)`，有效期 10 年。已存在则读回，不重复生成。
- **叶子**：`CertificateParams::new(vec![host])` → SAN 走 `SanType::DnsName`；`IsCa::ExplicitNoCa`；
  `ExtendedKeyUsage::server_auth()`；有效期 397 天（避开 825 天上限）；`KeyPair::generate()`
  （默认 ECDSA P-256，若真机验证出现老栈不支持再退 RSA 2048）。
- **缓存**：`Mutex<HashMap<String, Arc<CertifiedKey>>>`，上限 256 条，满了整体清空（比实现 LRU 便宜，
  证书重签一次 ~1ms，不值得为淘汰策略写链表）。
- **选证**：实现 `rustls::server::ResolvesServerCert::resolve`，优先用 `ClientHello::server_name()`；
  没有 SNI（客户端用 IP 直连，RFC 6066 规定不发）时回落到 CONNECT 的 host —— 那正是客户端接下来
  会去校验的地址，签 IP SAN 即可通过。`server_config_for(Some(host))` 每连接构造一次（resolver 不同，
  签发缓存仍共享）。
  （2026-12-02 修订：原设计「没有 SNI 直接失败」在 `*` 全解密下会把 IP 直连的隧道弄断。）
- **指纹**：未实现（需要额外的摘要依赖）。面板只显示路径与「已生成/未生成」。

## 上游客户端

- `client_config()`：`RootCertStore` 从 `webpki_root_certs::TLS_SERVER_ROOT_CERTS` 灌入（该 crate 已在
  依赖树里，随 rustls-platform-verifier）；ALPN 同样只宣告 `http/1.1`；
  `ServerName::try_from(host)` 带 SNI（IP 直连时用 `ServerName::IpAddress`）。
- **不复用上游连接**：客户端 keep-alive 时，每个请求新建一条上游 TLS 连接并带 `Connection: close`。
  在 LAN 场景下多一次握手的代价远低于维护连接池 + 多路复用状态机的复杂度。
- 上游握手失败（证书过期、DNS、超时）→ 给客户端写 502 并记一条带原因的请求，不静默断开。

## HTTP/1.1 复用：先做泛型化重构（P0）

现有 I/O 辅助函数全部硬绑 `TcpStream`，这是复用前必须先解决的结构问题：

| 函数 | 现状 | 改成 |
|---|---|---|
| `read_head` (529) | `&mut TcpStream` | `R: BufRead` |
| `read_response_head` (651) | `&mut TcpStream` | `R: Read` |
| `read_proxy_line` (585) / `read_chunked_request` (616) | `&mut TcpStream` | `R: BufRead` |
| `relay_exact` (698) / `relay_chunked` (721) / `relay_until_eof` (774) | `TcpStream` 两端 | `R: Read, W: Write` |
| `write_gateway_error` / `write_bad_request` / `write_error_response` (799–831) | `&mut TcpStream` | `W: Write` |
| `handle_http` (832) | 一次请求 + 直接关连接 | 抽出泛型 `serve_http() -> Exchange { Close, KeepAlive }`，原函数变成薄包装 |

这是纯重构：行为不变、明文路径回归靠现有单测 + 真机测试兜住。**先做这一步再碰 TLS，否则 P1 会变成重写 proxy.rs。**

## 两个必须提前处理的坑

1. **读超时会把握手打断**。`prepare_client` 设了 500ms 读超时；TLS 握手期间一次 `WouldBlock` 就会被
   rustls 当成 EOF/错误。做法：回 200 后把超时抬到 `HANDSHAKE_TIMEOUT`（10s），握手完成后 `relay` 自己
   会重设回 500ms。
2. **`StreamOwned` 的 flush 语义**。写完必须 `flush()` 再等下一个请求，否则 keep-alive 下最后一个响应体
   可能停在 rustls 缓冲里；隧道里的 keep-alive 循环必须每轮 `flush()` 后再读下一个请求头。

## 选择性解密的匹配规则

- 白名单项按小写比较，支持精确域名、`*.` 前缀（`*.example.com` 匹配 `a.example.com`，**不匹配** `example.com`）
  与裸 `*`（匹配一切）。
- 匹配对象是 CONNECT 的 host（不是 SNI）：设备发 CONNECT 时就已决定目标，事后改 SNI 不影响路由。
- 纯函数 `decrypt_for(host, &[String]) -> bool`，单测覆盖通配、大小写、子域越界（`*.example.com` 不吃 `xample.com`）、
  `*` 覆盖任意 host。
- 第二道闸门 `decrypt_decision(hello)` 独立于白名单：白名单说「想不想解」，ALPN 说「能不能解」。

## 依赖取舍

| crate | 为什么必需 | 约束 |
|---|---|---|
| `rustls` | TLS 两端；纯 Rust，无 OpenSSL | `default-features = false, features = ["ring","std","tls12","logging"]` |
| `rcgen` | 运行时签证书，不能预先内置固定私钥 | 0.13.x |
| `webpki-root-certs` | 上游校验根，避免读系统证书库 | vendored，离线可构建（已在依赖树中） |
| `rustls-pemfile` | 读写 CA 的 PEM | 极轻 |

**选 `ring` 而不是默认的 `aws-lc-rs`**：后者需要 cmake + nasm，Windows CI runner 上多一层工具链风险；
`ring` 自带预编译汇编，三平台都能直接过。二进制增加约 1.5MB。

## Removal Checklist（**已于 2026-12-02 16:55 执行完毕**）

> 2026-12-02 决策变更：内建 TLS 终止落地后，赵臻决定删除外部 mitmdump 整条路径（"很早前的 mitmproxy 这个东西就没用了"）。
> 下表逐项已执行，验证见 implement.md「删除 mitmdump」一节。

| 目标 | 位置 | 状态 |
|---|---|---|
| mitmdump 进程托管模块 | 删 `src-tauri/src/mitm.rs`（482 行） | ✅ 已删 |
| 命令与注册 | `commands.rs` 的 4 个命令、`use crate::mitm`、`lib.rs` 的 `mod mitm` 与注册 | ✅ 已删 |
| 应用状态 | `session.rs` `mitm_processes` 字段、初始化、关窗清理 | ✅ 已删 |
| 打包资源 | `tauri.conf.json` `resources`；`src-tauri/resources/mitmproxy/`（231M） | ✅ 已删 |
| 准备脚本 | `scripts/prepare-mitmproxy.sh` / `.ps1`；`package.sh` / `package.ps1` 的调用与版本行 | ✅ 已删 |
| 前端 | `types.ts` 的 `MitmStatus` / `MitmStartOptions`、`ipc.ts` 4 个方法、`NetworkCaptureTab.vue` 的整块外部 MITM UI 与相关 computed / 函数 | ✅ 已删 |
| 样式 | `main.css` 的 `.net-mitm*` / `.mitm-ok` / `.mitm-warn` | ✅ 已删 |
| 文档 | README「外部 MITM 采集」→ 改写为「内建 MITM」 | ✅ 已改 |
| **保留** | `scripts/mitmproxy_jsonl.py`、`network.rs` 的 `source="mitm"` 与 JSONL 解析、手动代理设置按钮、HAR/JSONL 导入 | ✅ 保留 |

## 分阶段

| 阶段 | 内容 | 出口条件 |
|---|---|---|
| P0 | I/O 辅助函数泛型化 + `serve_http` 拆分 + 引入依赖 + `tls.rs` 证书单测 | `cargo test --lib` 全绿且明文抓包行为不变 |
| P1 | TLS 终止 + h1 记录 + 白名单 + 握手失败落 CONNECT 行 | AC1 / AC2 / AC3 / AC5 / AC6 |
| P2（改为已知限制） | 101 Upgrade 记录后关闭，不做双向透传 | AC4 调整为「不崩、明确记录」；真要做需 rustls Connection 级拆分 |
| P3 | 面板：CA 块 + 白名单输入 + 文案 + 与 mitmdump 入口互斥 | AC3 / AC7 |
| P4（取消） | ~~删 mitmdump 整链~~ → 改由后续独立任务评估 | 本任务不做 |

## 测试计划

- 纯逻辑单测：`decrypt_for` 通配、CA 复用（二次调用不重写文件）、叶子证书 SAN/EKU/有效期、`dechunk` 已有覆盖。
- 握手集成：本机起一个 `rustls` 服务端做假上游，用 `rustls` 客户端连 MITM 端口，验证 200 + 明文入库（不需要设备）。
- 真机（`#[ignore]`）：装 CA → 抓一次真实接口（AC1）；不装 CA → AC2；WebSocket → AC4。
- 回归：现有 78 个 `cargo test --lib` 用例 + 明文 HTTP 三连真机测试必须保持绿。
