# 实时抓取日志支持清空已抓内容

## Goal

设备 logcat 实时抓取时提供「清空」操作：把这次抓取已经收到的日志从界面和后端会话里清掉，抓取进程**不中断**；清空后界面只显示清空之后新进来的日志。对标现有 NetworkCaptureTab 的「清空请求列表」。

## Background（已确认事实）

- 采集状态条 `DeviceCaptureBar.vue`（`App.vue:124` 挂载）显示「N 条 / 速率 / 时长 / 缓冲区」，已有「停止抓取 / 重新开始」按钮，但没有清空入口；清空按钮放这里最自然。
- 实时日志的数据权威在后端：`LogSession.entries`（`session.rs:22`），前端 `store.entries` 只是分页视图；`poll_device_stream`（`commands.rs:453`）每次 drain reader 缓冲的 pending 并 append 到 session。
- 已有可复用的清空范式：`clear_network_capture`（`commands.rs:1241`）同时清「session 已收请求」和「capture 尚未 poll 的 pending」两半；`NetworkCaptureTab.clearRequests`（`:924`）先清界面再清后端，并用 `clearEpoch` 丢弃清空前发出的轮询结果。
- 前端有两类竞态守卫：`requestSeq`（查询/分页）与 `clearEpoch`（抓包清空）。实时日志的 poll 结果经 `syncStream`（`session.ts:1235`）→ `appendNewMatches`（`:1165`）落地，清空必须让在途的 poll/query 结果失效，否则旧日志回填。
- `StreamStatus`（`types.ts:145`）携带 `entryCount` / `totalLines` / `facetsUpdated`；清空后需让条目计数归零、facets 重建。
- 项目规范：UI 文案中文、错误 `Result<_, String>`、命令在 `lib.rs` 注册、IPC 统一走 `ipc.ts`、异步 store 变更必须带 sequence token。

## Requirements

- R1 后端新增 `clear_device_stream(session_id)` 命令并在 `lib.rs` 注册；对指定实时会话：
  - 清掉 `LogSession.entries` 及其匹配缓存 / 时间轴缓存（复用 `LogSession` 新增的 clear 语义）；
  - 清掉该 stream 尚未被 poll 走的 reader pending，避免下一次 poll 把清空前的旧行回填；
  - 不停止 `adb logcat` 子进程、不移除 stream 记录、不动设备缓冲区（与 `clearBefore` 互不混淆）。
- R2 `LogSession` 提供清空方法：entries 清空后 index 从 0 重新计数（与 `append_all` 的 base 语义一致），缓存与时间轴失效。
- R3 IPC 层（`ipc.ts`）暴露 `clearDeviceStream(sessionId)`；`SILENT_COMMANDS` 无需改动（清空是低频主动操作，失败应上报）。
- R4 store 新增 `clearDeviceStream()` 动作：
  - 用递增的 epoch 让清空前发出的 poll / query 结果失效；
  - 清空当前 tab 的 `entries` / `result` / `timeline` / `selected` 及快照；
  - 调后端命令；成功后界面立刻归零，下一轮 poll 只接收新日志。
- R5 清空按钮放在 `FindBar.vue`（紧贴日志表格上方、统计条之下的查找条右侧）：不在采集状态条的角落；也不能放统计条——它有 `overflow-x: auto`，高频 Tag 一长就会把按钮顶出可视区。面板上有已加载日志且来源是实时流时可用；点击先弹 Tauri 原生二次确认（说明不可恢复），确认后才清空；title 说明「抓取不中断，之后只显示新日志」。样式复用既有 `btn` 类与 CSS 变量。
- R6 清空只作用于当前这台设备当前的实时日志会话；不影响文件来源日志、不影响其他设备 / 其他 tab；筛选条件、规则面板、导出等状态不重置。
- R7 清空必须真正清掉用户看到的面板内容（`store.entries` 分页列表），解决长时间抓取后面板内容过多的问题；仅把后端计数归零不算完成。清空前攒在 reader 线程里尚未 poll 的旧行也不得在清空后回填。

## Acceptance Criteria

- [ ] AC1 实时抓取中点「清空」，界面条目数立即归零；抓取状态仍是「实时抓取中」，速率 / 时长继续走，adb 子进程未被停止。
- [ ] AC2 清空后只出现清空之后新进来的日志：清空前的行不会在下一次 poll 被回填（后端 session entries 与 reader pending 两半都已清）。
- [ ] AC3 清空时若有在途的 poll / query 返回，其旧数据不落地；清空后的条目 index 从 0 连续编号，时间轴 / 匹配缓存不残留旧数据。
- [ ] AC4 清空不改变筛选条件、当前设备其他工具状态、其他 tab 的日志；对文件日志不显示该按钮。
- [ ] AC5 `cd src-tauri && cargo test --lib` 通过（含新增清空相关单测）；`npm run build`（含 `vue-tsc --noEmit`）通过。
- [ ] AC6 桌面端手动冒烟：抓取 → 清空 → 继续抓 → 停止 → 重新开始，全程无报错，条目数与时间轴一致。

## Out of Scope

- 清空设备 logcat 缓冲区（`adb logcat -c`）——启动选项里已有的 `clearBefore` 保持原样，本次不改。
- 文件来源日志的「清空」（只读文件没有清空语义）。
- 清空筛选条件 / 查找关键词（那是 FilterBar 的职责）。
- 撤销清空 / 恢复已清日志（不可恢复，与抓包清空一致）。
- 快捷键与右键菜单入口。

## Notes

- 复杂任务：产出 `design.md` + `implement.md` 后再 `task.py start`。
- 验收以桌面端 `npm run tauri dev` 手动冒烟为准；前端无测试框架，靠 `npm run build` 类型检查。
