# 技术设计：设备连接状态实时反馈

## 架构

```
adb server
  └─ adb track-devices (长驻子进程，本任务新增)
       └─ device_monitor.rs (Rust 线程：逐行读 → emit 变化信号)
            └─ Tauri event "device-presence-changed"
                 └─ ipc.ts (onDevicePresence)
                      └─ session.ts (refreshDevices → diff → setNotice)
                           ├─ AppSidebar.vue 状态点
                           ├─ DeviceWorkbenchHead.vue 状态文案 / 重连按钮
                           └─ DevicePickerDialog.vue 设备列表
```

**关键约束**：实测发现 `track-devices` 输出的 serial 带 4 位十六进制前缀（如 `0014` + `07724S000011`），与 `adb devices -l` 的裸 serial 不一致，且批次间没有空行分隔。因此事件**只作为「设备列表变了」的信号**，前端一律以 `list_adb_devices` 为权威来源重新拉取；绝不拿事件里的 serial 去匹配工作区或决定提示对象。

## 后端

### 新模块 `src-tauri/src/device_monitor.rs`

- `DEVICE_PRESENCE_EVENT: &str = "device-presence-changed"`
- wire type（serde camelCase，镜像到 `src/types.ts`）：
  - `DevicePresence { serial: String, state: String }` — `serial` 是 track 输出的原始值（可能带前缀），只用于诊断展示。
  - `DevicePresenceEvent { devices: Vec<DevicePresence> }` — 每行一个条目，前端忽略其字段。
- 纯函数：
  - `parse_track_line(&str) -> Option<DevicePresence>`：按 `\t` 切一次，左侧是带前缀的 serial、右侧是 state；忽略空行、无 tab、空字段的行。
- 线程：
  - `start(app: AppHandle)`：先 `adb::locate()`；找不到就静默返回（`adbStatus` 仍会在手动刷新时给出「未找到 adb」的提示，职责不重复）。
  - 后台线程循环：`adb::command(&adb).args(["track-devices"])`，stdout piped、stderr null；`BufReader::lines()` 每读到一行就 emit 一次事件（adb 只在变化时推送，频率极低）。
  - 不做批次合并 / diff / 基线：首批到达时前端的权威快照通常已是最新状态，前端 diff 自然不会误提示。
  - 管道 EOF / 读取错误：kill 子进程，退避 1s → 2s → 3s → 5s（上限 5s）后重启；正常读到行时退避清零。
  - 全局 `AtomicBool RUNNING` + `Mutex<Option<Child>>`：`stop()` 置 false 并 kill，线程在循环顶部检查后退出。
- 在 `lib.rs` 注册 `mod device_monitor;`，`.setup()` 里 `device_monitor::start(app.handle())`；窗口关闭和 `RunEvent::Exit` 的现有清理处一并 `device_monitor::stop()`。

### 为什么不轮询 / 不开新 command

- `adb track-devices` 是 adb server 级订阅，不占设备 shell，避免现有注释里「800ms 轮询把设备 shell 打满」的问题。
- 不需要新增 invoke command：monitor 随进程自动启停，前端只订阅事件。

## 前端

### `src/types.ts`

新增 `DevicePresence` / `DevicePresenceEvent`，与 Rust wire type 镜像；注明 serial 可能带前缀、不可用于匹配。

### `src/lib/ipc.ts`

```ts
onDevicePresence: (handler: (event: DevicePresenceEvent) => void) =>
  listen<DevicePresenceEvent>('device-presence-changed', (event) => handler(event.payload))
```

### `src/stores/session.ts`

- 增加模块级 `deviceRefreshSeq = 0`。`refreshDevices(quiet)` 每次调用先 `++deviceRefreshSeq`，两次 IPC 完成后若 `seq !== deviceRefreshSeq` 则丢弃本次结果（不写 store、不清 loading）；返回 `boolean` 表示结果是否被应用。现有调用点不读返回值，行为不变。这解决连续快速插拔时旧响应覆盖新状态的问题，也保证只有最后一次事件产生提示。
- 新增 `startDevicePresenceWatch(): Promise<() => void>`：
  - 订阅事件；事件到达时先用 `store.devices` 构造 `before` 映射，再 `await refreshDevices(true)`。
  - 仅当刷新结果被应用时，diff `before` / `after`：
    - 只处理 `store.deviceWorkspaces.includes(serial)` 的设备；
    - `ready → 非 ready`：`setNotice('${label} 已断开（${stateText}）')`
    - `非 ready → ready`：`setNotice('${label} 已重新连接')`
    - 其他状态间迁移（如 `offline → unauthorized`）只更新状态，不弹提示。
  - 返回 `unlisten`。
- 状态文案继续用 `deviceStateLabel()`；`setNotice` 仍走顶栏通道（4.5s 自动消失）。

### `src/App.vue`

`onMounted` 中在 `init()` 之后调用 `startDevicePresenceWatch()` 保存 unlisten；`onBeforeUnmount` 调用它。组件常驻，无需在其他组件重复订阅。

## 生命周期与降级

- 后端 monitor 在 `.setup()` 启动，在窗口关闭 / 进程退出时停止并 kill 子进程；adb server 重启导致 EOF 时自动带退避重启。
- 未装 adb：monitor 静默不启动；`adbStatus()` / `listAdbDevices()` 的原有错误路径不变。
- 前端订阅失败（非 Tauri 环境，例如纯 Vite dev）：`listen` 返回 rejected promise；`startDevicePresenceWatch` 内部 catch 并返回空 unlisten，不影响应用启动。

## 性能与边界

- 事件频率由 adb server 决定，只在设备集合 / 状态变化时推送；不存在高频循环。
- 每次事件最多触发 2 次轻量 IPC（`adb_status` + `list_adb_devices`），与手动刷新同成本。
- 提示只针对已打开工作区，避免无关设备插拔打扰用户。
- 首批事件不提示：靠前端权威快照 diff（启动时的 `init()` 已拉过一次），而非后端基线。
- 相同状态的高级重复事件最多造成一次刷新，不会重复提示。

## 兼容性 / 回滚

- 新事件名不与现有 `log-open-progress`、`device-live-frame` 等冲突；新增字段不修改已有 wire type。
- 回滚：删除 `device_monitor.rs` 与 `lib.rs` 的注册 / 启停调用、前端事件订阅与 `types.ts` 里的新类型；`refreshDevices` 保留 seq 保护（独立改进，可留可撤）。
