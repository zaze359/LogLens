# 实时镜像方案可行性调研（2026-12-04）

## 结论

用 `adb exec-out screenrecord --output-format=h264 -` 拿设备 H264 裸流、前端 WebCodecs 解码，
配合 `adb shell input` 发送操控指令，可以在不安装 scrcpy / 不引入 ffmpeg 可执行文件的前提下
做出类 Running Devices 的实时画面 + 操控面板。截图轮询不是实时方案：真机 `screencap` 实测
0.845s/张，最多约 1 fps。

## 实测证据

| 项目 | 结果 |
|---|---|
| `adb -s HA20ZD1H exec-out screencap -p` | 0.845s / 309KB PNG（1200×1920） |
| `adb -s HA20ZD1H exec-out screenrecord --output-format=h264 --size 720x1280 --bit-rate 2000000 --time-limit 3 -` | 171KB / 3s，720×1280，ffprobe 识别为 h264 |
| 2s 流的 NAL 类型分布 | `{7:1, 8:1, 5:1, 1:165}`：SPS/PPS 只在开头出现一次，随后 IDR + 非 IDR 片；无 AUD |
| 帧数 | 166 帧 / 2s（avg_frame_rate=25），每个 type-1 NAL 基本就是一帧 |
| 起始码 | 全部是 4 字节 `00 00 00 01`，解析时仍需兼容 3 字节形式 |
| WebCodecs `VideoDecoder.isConfigSupported` | Edge（Chromium）headless 实测：`avc:{format:'annexb'}` 与带 AVCC `description` 两种配置均 supported |
| 实际 SPS/PPS 生成 AVCC description | `avc1.420029` + 30 字节 description，Edge 实测 supported |
| Safari / WKWebView | WebCodecs 自 Safari 16.4 / macOS 16.4 可用（MDN browser-compat-data，2026-10 验证）；本仓无法直接跑 WKWebView 自动化，需在真机 GUI 验收 |
| `adb shell input tap/swipe/text/keyevent` | Android 标准接口；`input text` 只支持 ASCII（空格用 `%s`），中文/emoji 无解 |
| 旋转 | `settings put system accelerometer_rotation 0` + `user_rotation <0..3>` 有效；**这是持久设置**，停止时必须恢复原值 |
| 停止远端录制 | Toybox `pkill -INT -f <pattern>` 可用；模式需带 `--output-format=h264`，避免误杀「录像」面板的 screenrecord |

## 技术约束

1. **H264 是 Annex-B 裸流**，WebCodecs 默认收 AVCC 长度前缀块。后端把每个 NAL 的起始码换成
   4 字节大端长度，`description` 由首帧 SPS/PPS 组装 AVCDecoderConfigurationRecord。
2. **SPS/PPS 只在流开头出现一次**：解码器必须先 configure 再 decode；旋转导致分辨率变化时
   SPS 会再次出现，需要检测字节变化并触发前端 reconfigure。
3. **时间戳必须单调**：用 Rust 进程内 `Instant` 的微秒偏移作为 `timestampUs`，不要用系统时间。
4. **帧必须有限流**：后端 NAL 缓冲上限 2 MiB，前端 `decoder.decodeQueueSize > 3` 时丢帧；
   否则 IPC 堆积会让画面越来越滞后。
5. **屏幕熄灭 / 锁屏**：定制 ROM 会让 screenrecord 报 `INVALID_LAYER_STACK`，错误文案要提示
   「点亮并解锁设备屏幕」（与 12-04-screen-record 任务的踩坑一致）。
6. **并发冲突**：同设备同时跑「录像」和「镜像」是两个 screenrecord 进程。本任务只做单向保护
   （镜像启动时检查录像状态）；反向保护需要改未提交的 `screenrecord.rs`，本任务不碰。
7. **坐标映射**：`input tap x y` 使用设备当前旋转坐标系；前端用解码后的
   `VideoFrame.displayWidth/Height` 与 canvas 的 bounding rect 换算，旋转按钮改变系统 rotation 后
   下一帧的尺寸会跟随变化。

## 参考实现位置

- 现有截图 IPC：`src-tauri/src/adb.rs::screenshot` → `commands.rs::adb_screenshot` → `ipc.ts::adbScreenshot`
- 现有录像进程管理：`src-tauri/src/screenrecord.rs`（child + stderr 有界收集 + cleanup 路径）
- AppState 清理：`src-tauri/src/session.rs::AppState::stop_all_streams`
- 设备面板挂载：`src/components/device/DeviceControlTab.vue` + `DevicePage.vue::shutdownOperations`
