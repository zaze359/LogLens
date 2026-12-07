# 技术设计：设备实时镜像与操控

## 架构与边界

```
DeviceLivePanel.vue  ──invoke──▶  commands.rs::start_live_mirror / stop_live_mirror / live_input
        ▲                                   │
        │ Tauri events                      │ spawn
        │ device-live-frame / -status       ▼
        │                         livecontrol.rs::LiveMirror
        └───────────────────────────  adb -s <serial> exec-out screenrecord … -
                                      reader thread: Annex-B → AVCC → base64 → emit
```

- `livecontrol.rs` 是新模块，只依赖 `adb` / `base64` / `tauri` / 标准库；不改 `adb.rs`。
- `commands.rs` 只做参数校验、状态锁和调用；`AppState` 只持有镜像句柄并在退出时统一清理。
- 前端所有 IPC 走 `lib/ipc.ts`；组件只处理 canvas、输入事件和 UI 状态。

## 数据契约（Rust → TS 镜像）

```rust
struct LiveFrame {
  serial: String,
  codec: String,          // avc1.PPCCLL，来自 SPS 前 3 字节
  description: String,    // base64 AVCDecoderConfigurationRecord（SPS/PPS）
  data: String,           // base64 AVCC access unit（4 字节长度前缀 NAL）
  timestamp_us: u64,      // 进程内单调时钟偏移
  key: bool,              // 含 IDR
  config_changed: bool,   // SPS/PPS 变化，前端需重新 configure
}

struct LiveMirrorStatus {
  serial: String,
  running: bool,
  codec: String,
  width: u32,
  height: u32,
  error: String,
}

enum LiveInputAction {
  Tap { x: u32, y: u32 },
  Swipe { x1: u32, y1: u32, x2: u32, y2: u32, duration_ms: u32 },
  Key { code: u32 },                 // Android KeyEvent KEYCODE_*
  Text { value: String },            // 只接受可打印 ASCII，长度 ≤ 256
  Rotate { rotation: u32 },          // 0/90/180/270 → user_rotation 0..3
}
```

新增命令（都绑定 serial，前端不直接拼 adb 参数）：

| 命令 | 作用 |
|---|---|
| `start_live_mirror(serial, max_dimension, bitrate_bps)` | 校验档位、查重、查录像冲突、启动子进程与读取线程 |
| `stop_live_mirror(serial)` | 远端 SIGINT + 本地 kill + 恢复旋转设置 + 发停止事件 |
| `live_input(serial, action)` | 用 `adb shell input ...` / `settings put ...` 执行操控 |
| `live_mirror_status(serial)` | 供面板刷新时同步状态（事件丢失时的兜底） |

事件：`device-live-frame`、`device-live-status`。帧事件只推给当前仍在运行的 serial。

## H264 处理流程

1. `adb -s <serial> exec-out screenrecord --output-format=h264 --size WxH --bit-rate B -`。
   `WxH` 由 `wm size` 原始尺寸按 max_dimension 等比缩小、各维取偶数。
2. reader 线程读 stdout（8 KiB chunk），增量扫描 `00 00 01` / `00 00 00 01` 起始码。
3. NAL 解析纯函数 `split_annexb_units(&[u8]) -> Vec<&[u8]>`；缓冲上限 2 MiB，超限时丢弃重同步。
4. 首个 SPS(7)/PPS(8) 组装 `AVCDecoderConfigurationRecord`：
   `01 <profile> <compat> <level> FF E1 <len> <sps> 01 <len> <pps>`；codec 串 `avc1.<hex×3>`。
5. 以 VCL NAL(1/5) 为帧边界，把当前帧的 NAL 转成 4 字节大端长度前缀并 base64；
   非 VCL（SEI/AUD）并入当前帧，SPS/PPS 只进 description。
6. SPS 字节变化时发 `config_changed=true`，前端 `VideoDecoder.configure` 重新配置。
7. `AppHandle.emit("device-live-frame", frame)`；`decodeQueueSize > 3` 的丢帧在前端做。

## 进程与状态生命周期

- `LiveMirror` 持 `Child`、`Arc<AtomicBool>`、`JoinHandle`、启动前旋转设置、`AppHandle`。
- `stop()`：置停止标志 → `pkill -INT -f 'screenrecord --output-format=h264'`（只匹配镜像进程）→
  等 reader 线程最多 3s → 必要时 `child.kill()` → `settings put system accelerometer_rotation/user_rotation`
  恢复启动前值 → 发停止状态事件。
- `Drop` 调 `stop()` 的同步子集，保证异常路径也不留进程；`AppState::stop_all_streams` drain 所有镜像。
- 启动失败（设备熄屏 / 锁屏 / 不支持 stdout）：关闭子进程，发 `device-live-status` 错误事件，
  用 `INVALID_LAYER_STACK` → 「点亮并解锁设备屏幕」的中文提示。
- 启动时若 `recordings` 已有该 serial，返回「该设备正在录像，请先停止录像」。

## 前端交互

- 面板内 `<canvas>` 承载 WebCodecs 解码帧；用 `VideoFrame.displayWidth/Height` 设置 canvas 尺寸。
- 解码器：`new VideoDecoder({output, error})` + `configure({codec, description, optimizeForLatency:true})`；
  输出帧 `ctx.drawImage(frame, 0, 0)` 后立即 `frame.close()`。
- 指针事件用 `setPointerCapture`：按下记起点，`pointerup` 时按位移与时长判为 tap / long press / swipe；
  坐标 = canvas rect 内比例 × `displayWidth/Height`，取整后发 IPC。
- 工具栏：画质选择、开始/停止、返回/Home/最近任务/电源/音量 ±、旋转 0/90/180/270、文本输入与发送。
- 事件订阅在 `onBeforeUnmount` 解除；serial / active / connected 变化时重启或停止并递增 generation，
  旧事件一律丢弃。

## 兼容与风险

- WKWebView 的 WebCodecs 支持自 Safari 16.4 起；老系统显示明确提示，不降级到截图轮询。
- `input text` 仅 ASCII；空格转义为 `%s`，`\` 与 `%` 由后端转义，中文输入直接提示不支持。
- 镜像期间设备旋转会导致 SPS 变化，前端依赖 `config_changed` 重新 configure；若设备 ROM 不重发 SPS，
  画面可能停住——这是已知设备相关风险，重启镜像可恢复。
- 「录像 → 镜像」有保护，「镜像 → 录像」没有（见 PRD Out of Scope），避免出现两个 screenrecord。
- 本任务与未提交的 `screenrecord.rs` / `session.rs` / `commands.rs` 改动共享文件；只做追加式修改，
  不重排、不覆盖用户的那批改动。
