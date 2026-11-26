# 设计：实时抓取日志清空已抓内容

## 一句话设计

后端给 `LogSession` / `DeviceStream` 各加一个清空能力，用一个新命令同时清「会话已收 entries」与「reader 未 poll 的 pending」两半；前端用 `clearEpoch` 作废在途 poll/query 结果并乐观清视图，下一轮 poll 只接收清空后的新行。用 session 上的 generation 计数防止「clear 与 poll 交错导致旧 pending 回填」。

## 边界与职责

| 层 | 拥有什么 | 本次职责 |
|----|----------|----------|
| Rust `stream.rs` | `StreamBuffer.pending`（reader 解析好、尚未被 poll 的行）、adb 子进程 | 新增 `clear()`：只清 pending，不碰子进程 / 统计值 |
| Rust `session.rs` | `LogSession.entries` + 匹配缓存 + 时间轴 + generation | 新增 `clear()`：清 entries/cache，失效 time_axis，generation++；新增 generation 字段 |
| Rust `commands.rs` | 会话与流的 HashMap | 新增 `clear_device_stream(session_id)`；给 `poll_device_stream` 加 generation 比对 |
| Rust `lib.rs` | 命令注册 | 注册新命令 |
| `ipc.ts` | IPC 封装 | 新增 `clearDeviceStream` |
| `stores/session.ts` | 视图、tab 快照、竞态 token | 新增 `clearDeviceStream()` + clearEpoch 守卫 |
| `DeviceCaptureBar.vue` | 采集状态条 UI | 新增「清空」按钮 |

## 数据流

```
点击「清空」
  → store.clearDeviceStream()
      1) clearEpoch++                        // 在途 poll/query 结果作废
      2) 清 store.entries/result/timeline/selected + 当前 tab 快照（乐观更新）
      3) await ipc.clearDeviceStream(sessionId)
  → Rust clear_device_stream(sessionId)
      a) sessions.lock: session.clear()      // entries + cache + time_axis，generation++
      b) streams.lock:  stream.clear()       // 丢 pending（清空前解析但未 poll 的行）
  → 下一次 STREAM_POLL_MS tick
      poll_device_stream → drain 到的只有清空后新行 → append_all(index 从 0) → 界面追加
```

## 契约细节

### Rust

- `LogSession`：
  - 新增 `clear_generation: u64`（初始 0）；
  - `clear(&mut self)`：`entries.clear()`、`cache.clear()`、`time_axis = None`、`clear_generation = clear_generation.wrapping_add(1)`；
  - index 无需单独重置——`append_all` 用 `base = entries.len() = 0` 自然从 0 重编号。
- `DeviceStream::clear(&mut self)`：只 `buffer.pending.clear()`（沿用 `drain` 里 poisoned-lock 的 `into_inner()` 兜底）。**不动** `total_lines` / `unparsed_lines` / `finished` / 子进程——它们是本次抓取的累计统计，保留「这次抓了多久多少行」的语义；界面条目数看 `entryCount`（来自 `session.entries.len()`）。
- `clear_device_stream(session_id, state) -> Result<(), String>`：
  - 两把锁分开取、不嵌套（遵守 `poll_device_stream` 的锁序约定）；先 `sessions` 清 session，再 `streams` 清 pending；
  - 找不到 id 静默 `Ok(())`（幂等，与 `stop_device_stream` 一致）；
  - 写一条 `capture_flow` 诊断（id + 被清条数）。
- `poll_device_stream` 的 generation 比对（防回填）：
  1. drain 之前先在 `sessions` 锁下读出 `session.clear_generation`（短锁，读完即放）；
  2. 照常 `stream.drain()` 拿 pending；
  3. append 之前再取 `sessions` 锁，若 `session.clear_generation != 读到的值`，说明期间发生清空，**丢弃这批 pending**（它们属于清空前），把 `status.entry_count` 设为当前 `session.entries.len()`，不做 facets 更新；
  4. 一致则照常 `append_all` + facets 更新。
  - 代价：每次 poll 多一次短 sessions 锁读取（无竞争，微秒级），换取消空与 poll 交错时的旧数据回填。
- 命令签名 `Result<(), String>`；错误串中文，符合现有约定。

### TypeScript / Vue

- `types.ts`：无需新增 wire type（入参仅 `sessionId: string`）。
- `ipc.ts`：`clearDeviceStream: (sessionId) => call<void>('clear_device_stream', { sessionId })`。低频主动操作，失败保留上报（不改 `SILENT_COMMANDS`）。
- `stores/session.ts`：
  - 模块级 `let clearEpoch = 0`（与 `requestSeq` 并列）。
  - `export async function clearDeviceStream(): Promise<void>`：
    - 读 `store.fileInfo` 与 `activeTab`，无 stream 会话则直接返回；
    - `clearEpoch++`，记 `const epoch = clearEpoch`；
    - 本地乐观清空：`store.entries = []`、`store.result = null`、`store.timeline = null`、`store.selected = null`、`store.scrollTop = 0`、`clearFind()`，并同步清该 tab 快照（entries/result/timeline/selected/scrollTop）；
    - `await ipc.clearDeviceStream(id)`；失败写 `store.error`；成功 `setNotice('已清空已抓日志，抓取继续')`。
  - 在 `syncStream()` 的 poll 落地前与 `appendNewMatches()` 的 query 落地前加 `if (epoch !== clearEpoch) return`；**在途 poll 的 catch 分支也要判 epoch**，避免把「会话刚被清空」的竞态误判成抓取结束而停流。
  - `applyStreamStatus` 正常执行；清空后首轮 `entryCount` 归零。facets 不在清空当轮强制清空，等下一批新行 append 时由后端的 facets 更新自然重建，避免一次额外全量请求。
- `FindBar.vue`（按钮落位，紧贴日志表格上方）：
  - `canClear = computed(() => store.fileInfo?.source === 'stream' && store.entries.length > 0)`；判定用面板实际渲染的 `store.entries`，不用后端 `entryCount`。
  - 按钮放在 `spacer` 之后、`find-hint` 之前，`v-if="canClear"`；`class="btn btn-sm btn-ghost"`，`:disabled="clearing"`，文案「清空日志 / 清空中…」，title 同前。
  - 为什么不是 `StatsPanel`：它有 `overflow-x: auto`（为防止高频 Tag 挤压换行），长 Tag 会把同行的按钮顶出可视区；`FindBar` 无横向滚动、输入框随窗口收缩，按钮位置稳定。
  - 二次确认的 `confirmDialog` + try/catch 也在这里（与 `ErrorLogPanel.vue` 范式一致）；`DeviceCaptureBar.vue` 不再含任何清空逻辑，只保留采集状态与停止/重启。

## 兼容性 / 回滚

- 纯增量：不改既有 wire type、不改 `DeviceCaptureOptions`、不改设备侧行为；老客户端行为不变。
- 回滚只需移除命令注册、命令、IPC/store 函数、按钮四处，无数据迁移。
- `clearBefore`（启动前 `adb logcat -c`）与本次「清空已抓」并存、互不调用：前者动设备缓冲区，后者只动应用内会话；按钮文案明确区分，避免误解。

## 风险

- **在途 poll 回填**：前端 epoch + 后端 session generation 双重防护，单测覆盖「clear 发生在 drain 之后、append 之前」。
- **reader 里的旧批次回填**（实测漏点）：reader 线程手里有尚未 flush 的 `batch` 和 parser 尾行。仅在「读到新行时」比对代数不够——`clear()` 若落在代数检查之后、`flush()` 之前（中间可能有 ~120ms 的 `ps` 快照），旧批次仍会在清空后进入 pending，下一轮 poll 读到的是**新** generation，把它当新行 append。解法：`StreamBuffer` 再记一个 `pending_generation`，`flush()` 用**批次解析时**的代数打标（不是 flush 当刻的共享值，否则 clear 抢先会把旧批次洗白），`drain()` 做最终裁决：代数不符整批丢弃。EOF 收尾的 flush 走同一机制。全程只拿 `shared` 一把锁，无 AB-BA。
- **误停流**：`syncStream` catch 里无条件停流的逻辑不能被清空竞态触发。
- **index / 分页一致性**：清空后必须把 `result` 置 null 并重建，避免旧 `matched` 误导 `loadMore`；index 由 `append_all` 从 0 重排，虚拟列表 key 连续。
- **多 tab**：状态条是 `v-show` 常驻，activeId 可能停在别的日志上；`canClear` 必须要求状态条 tab === activeId === `store.fileInfo` 的会话，否则点了会静默无效。
- **二次确认**：用 Tauri 原生 `confirmDialog` + try/catch，不用 `window.confirm`（Tauri 下返回 Promise，`!` 恒 false，且拒绝会变成诊断日志）。
