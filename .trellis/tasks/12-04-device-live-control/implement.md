# 执行计划：设备实时镜像与操控

## 实现顺序

1. [ ] 后端 `src-tauri/src/livecontrol.rs`
   - [ ] 类型 `LiveFrame` / `LiveMirrorStatus` / `LiveInputAction` 与 serde 命名
   - [ ] 纯函数：`split_annexb_units`、`avcc_description`、`codec_string`、`build_avcc_frame`；单测覆盖
         3/4 字节起始码、跨 chunk、SPS/PPS 变化、长度前缀、IDR key 标记
   - [ ] `LiveMirror::start`：分辨率计算、spawn adb、短探针捕获启动失败
   - [ ] reader 线程 + 有界缓冲 + Tauri 事件发送
   - [ ] `stop()` / `Drop`：pkill 匹配镜像、线程回收、旋转设置恢复
   - [ ] `input()`：tap/swipe/key/text/rotate 的参数校验与转义；单测覆盖坐标钳制与文本转义
2. [ ] 接入层
   - [ ] `session.rs`：`live_mirrors` 字段 + `stop_all_streams` 追加清理（保留用户未提交改动）
   - [ ] `commands.rs`：4 个命令 + `lib.rs` 注册（保留未提交改动）
   - [ ] `types.ts` / `lib/ipc.ts`：类型与调用镜像，事件订阅 `onLiveFrame` / `onLiveStatus`
3. [ ] 前端 `src/components/device/DeviceLivePanel.vue`
   - [ ] WebCodecs 解码 + canvas 绘制 + 队列限流 + 重配置
   - [ ] 指针交互（tap / long press / swipe）+ 工具栏（按键/文本/旋转/画质）
   - [ ] active / connected / serial 变化时起停、generation 防串台、错误内联
4. [ ] 接线与样式
   - [ ] `DeviceControlTab.vue` 加第 8 个 tab，`shutdown()` 一并停镜像
   - [ ] `main.css` 追加 `.device-live-*` 样式，沿用现有 CSS 变量
   - [ ] README 特性表 + 设备控制段落 + 验收步骤
5. [ ] 验证与收尾
   - [ ] `cd src-tauri && cargo test --lib`
   - [ ] `rustfmt --check src-tauri/src/livecontrol.rs`（只检查新文件）
   - [ ] `npm run build`
   - [ ] 真机 GUI：画面刷新、点击/滑动/文本/按键/旋转、停止后无残留进程
   - [ ] spec 更新（前端事件订阅/进程生命周期约定）
   - [ ] 提交计划需区分用户未提交的录像改动，先确认再执行

## 验证命令

```bash
cd /Users/zhaozhen/Documents/GitRepository/LogAnalyse
cd src-tauri && cargo test --lib && rustfmt --check src/livecontrol.rs
cd .. && npm run build
adb devices
adb -s <serial> shell 'ps -A | grep screenrecord'
```

## 风险点与回滚

- `session.rs` / `commands.rs` / `lib.rs` / `ipc.ts` / `DeviceControlTab.vue` 同时有用户未提交的录像改动：
  每处只追加，改完用 `git diff` 逐段核对；回滚只回退本任务的 hunk。
- WebCodecs 在 Tauri WKWebView 的行为与 Edge headless 可能有差异：真机 GUI 是必须验收项；
  若不支持，面板提示并保持其他设备功能不受影响。
- `screenrecord` 依赖屏幕点亮解锁；启动失败提示必须明确，不能只显示原始英文。
- 远端 `pkill` 模式必须精确匹配 `--output-format=h264`，避免误杀「录像」面板的 screenrecord。
