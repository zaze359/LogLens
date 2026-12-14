# 执行计划：设备连接状态实时反馈

## 顺序

1. **后端事件源**
   - 新建 `src-tauri/src/device_monitor.rs`：wire types、`parse_track_line` 纯函数、`start/stop` 与后台线程（逐行 emit，不做基线/批次 diff）。
   - 在 `src-tauri/src/lib.rs` 注册 `mod`，在 `.setup()` 调用 `start`，在 `on_window_event` / `RunEvent::Exit` 的清理处调用 `stop`。
   - 用 `rustfmt` 只格式化新文件（不全项目格式化，历史 rustfmt 版本差异会产生无关 diff）。

2. **后端单测**
   - 覆盖：带前缀 USB 行、无前缀网络行、空行 / 无 tab / 空字段的脏行忽略。
   - 运行 `cd src-tauri && cargo test --lib`。

3. **前端 wire type 与 IPC**
   - `src/types.ts` 加 `DevicePresence` / `DevicePresenceEvent`。
   - `src/lib/ipc.ts` 加 `onDevicePresence`。

4. **前端 store**
   - `refreshDevices` 加 `deviceRefreshSeq` 保护并返回 `boolean`。
   - 新增 `startDevicePresenceWatch()`：事件 → refresh → 只对已打开工作区 diff 并提示；非 Tauri 环境静默降级。
   - 提示文案复用 `deviceStateLabel()`，走 `setNotice()`。

5. **前端订阅**
   - `src/App.vue` 在 `onMounted` 的 `init()` 后订阅，`onBeforeUnmount` 退订。

6. **验证**
   - `cd src-tauri && cargo test --lib`
   - `npm run build`
   - 人工：启动 `npm run tauri dev`，观察设备插拔 / `adb reconnect offline` 后侧栏状态点、设备头部文案、顶栏提示是否符合验收标准；退出进程后确认无遗留 `adb track-devices` 子进程。
   - 可选：用 `adb connect` / `adb disconnect` 模拟设备增减，验证事件链路（不需要物理插拔）。

## 质量关口

- 每步完成后跑对应验证；第 6 步必须两项命令都通过。
- 检查跨层一致性：Rust 字段名（camelCase）↔ `types.ts` ↔ `ipc.ts` ↔ store 的 diff 键（`serial` / `state`）。
- 检查没有引入 800ms 级设备 shell 轮询；没有把事件处理写成组件内部逻辑。

## 回滚点

- 后端：移除 `device_monitor.rs` 及 `lib.rs` 中的注册与启停调用。
- 前端：移除 `types.ts` 新类型、`ipc.ts` 订阅、`session.ts` 的 watch 函数与 `App.vue` 订阅；`refreshDevices` 的 seq 保护可保留为独立改进。
- 无需数据迁移，无持久化状态变更。

## 待确认 / 风险

- 真机插拔无法在本环境完成，验收标准里的真机项需在有设备时补验。
- adb server 重启时 track-devices 会 EOF；已设计退避重启，但未做长稳测试。
