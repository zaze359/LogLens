# 设备实时镜像与操控（类 Running Devices）

## Goal

在「设备控制」内新增「实时操控」面板：把 Android 设备屏幕以接近实时的帧率显示出来，并直接
点击、滑动、输入文本、按系统键和旋转屏幕，像 Android Studio 的 Running Devices 一样在同一处
完成「看画面 + 做操作」，不用在截图/Shell 面板之间来回切。

## Background / Confirmed Facts

- 已有「截图」面板用 `adb exec-out screencap -p`，单次约 0.85 秒，只能做快照，不能做实时画面。
- 真机 `adb exec-out screenrecord --output-format=h264 -` 可输出 H264 Annex-B 裸流；实测 720×1280、
  约 25 fps、2s 约 146KB，无需 scrcpy 或外部 ffmpeg。
- WebCodecs `VideoDecoder` 可解码该流；Safari 16.4+ / Chromium 94+ 支持，Edge headless 已验证配置。
- `adb shell input tap/swipe/text/keyevent` 可发送操控；`input text` 仅支持 ASCII。
- 屏幕旋转通过 `settings put system ...` 实现，属于持久设置，停止时必须恢复。
- 当前工作区有未提交的「设备录像」任务改动；本任务只新增独立模块，对共享文件的改动保持最小，
  且不替用户提交那批改动。

## Requirements

- R1 在「设备控制」新增第 8 个面板「实时操控」，与截图/录像并列；面板常驻挂载（`v-show`），
  切走后自动停止镜像，切回来自动重启。
- R2 后端启动 `screenrecord` 输出 H264 裸流，解析为 WebCodecs 可用的 AVCC 帧，经 Tauri 事件推送；
  前端用 WebCodecs 解码并绘制到 canvas，显示连续画面。
- R3 提供画质档位（流畅 480 / 标清 720 / 高清 1080），切换档位会重启镜像；默认标清。
- R4 操控覆盖：单击、滑动/拖拽、长按、ASCII 文本输入；返回 / Home / 最近任务 / 电源 / 音量 ±；
  旋转到 0/90/180/270 度（停止时恢复启动前的旋转设置）。
- R5 每台设备同时最多一段实时镜像；若该设备正在「录像」，启动镜像时给出中文提示并拒绝。
- R6 以下路径都必须停掉远端 `screenrecord`，不留进程：离开面板 / 设备断开 / 换设备 / 关闭设备工作区 /
  退出应用 / 启动失败。
- R7 WebCodecs 不可用时展示明确的中文提示，不静默白屏；所有错误中文内联显示。
- R8 真机启动失败（如屏幕熄灭导致 `INVALID_LAYER_STACK`）时提示「点亮并解锁设备屏幕」。
- R9 新增命令和 IPC 类型镜像，更新 README 的设备控制说明与验收步骤。

## Acceptance Criteria

- [ ] 连接设备后打开「设备控制 → 实时操控」，2 秒内出现持续刷新的设备画面。
- [ ] 在画面上点击图标能打开对应应用；滑动能滚动列表；长按能触发上下文菜单。
- [ ] 文本输入框发送 `hello world` 能出现在设备当前输入框（空格正确）。
- [ ] 返回 / Home / 最近任务 / 音量按钮在设备上有对应行为；旋转按钮切换横竖屏。
- [ ] 停止镜像或被系统清理后，设备上无残留的 `screenrecord --output-format=h264` 进程；
      旋转设置恢复到启动前的值。
- [ ] 正在录像的设备点「开始实时操控」会收到中文拒绝提示，录像本身不受影响。
- [ ] 断线 / 未连接设备时面板显示中文提示，不发无意义的 adb 调用。
- [ ] `cargo test --lib`、`npm run build`、新模块的 `rustfmt --check` 全部通过。

## Out of Scope

- 多点触控、双指缩放、指纹/生物识别模拟。
- 中文/emoji 输入（`input text` 的固有限制；后续如需要应引入 ADB 输入法）。
- 音频转发、设备摄像头重定向、投屏到外部显示器。
- 自动画质自适应、帧录制、截图快捷键。
- 安装 scrcpy 或打包 ffmpeg 可执行文件。
- 反向并发保护（录像启动时不检查镜像是否在运行）——受未提交改动约束，记录为已知限制。

## Technical Notes

- 后端新增独立 `livecontrol.rs`；NAL/AVCC 组装为纯函数并配单测，进程管理单独测试。
- `AppState` 增加 `live_mirrors: Mutex<HashMap<String, LiveMirror>>`；`stop_all_streams` 并入清理。
- Tauri 事件：`device-live-frame`（帧）、`device-live-status`（起停/错误）；前端按 serial 过滤。
- 目标帧率由设备与 USB 决定，PRD 不承诺固定 30fps。
