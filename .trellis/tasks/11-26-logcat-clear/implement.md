# 执行计划：实时抓取日志清空已抓内容

## 前置检查

- [ ] 确认 `task.json.status = in_progress`（`python3 ./.trellis/scripts/task.py current --source`）。
- [ ] 重读 `design.md` 的 generation 比对与前端 epoch 守卫两处，实现时不得简化。
- [ ] 工作树已有大量前序 staged 改动（mitmproxy / Tag 片段），本次只改本任务文件，提交时按路径隔离，不混提。

## 实施顺序（Rust 后端 → IPC → store → UI）

### 1. `src-tauri/src/session.rs`
- [ ] `LogSession` 增字段 `clear_generation: u64`，`new()` 初始化为 0。
- [ ] 新增 `pub fn clear(&mut self)`：清 `entries`、`cache`、`time_axis = None`，`clear_generation = wrapping_add(1)`。
- [ ] 新增 `pub fn clear_generation(&self) -> u64` 读值（供命令层比对）。
- [ ] 加单测：clear 后 entries 空、generation +1、随后 append_all 的 index 从 0 连续。

### 2. `src-tauri/src/stream.rs`
- [ ] `DeviceStream` 新增 `pub fn clear(&mut self)`：`shared.lock().unwrap_or_else(|p| p.into_inner()).pending.clear()`；只清 pending，不动统计与子进程。
- [ ] 加单测：spawn 后塞入 pending → clear → drain 拿到空 pending 且 total_lines 保留。用真机的用例标 `#[ignore]`。

### 3. `src-tauri/src/commands.rs`
- [ ] 新增 `#[tauri::command] pub fn clear_device_stream(session_id: String, state: State<'_, AppState>) -> Result<(), String>`：
  - 先在 `sessions` 锁下取 session 清（记录被清条数），再在 `streams` 锁下取 stream 清；两把锁不嵌套；
  - 找不到静默 `Ok(())`；写 `capture_flow("device.stream.clear", "清空已抓日志", "...")`。
- [ ] 修改 `poll_device_stream`：drain 前读 `clear_generation`，append 前比对，不一致则丢弃 pending、不更新 facets、`entry_count` 取当前 entries.len()。
- [ ] 加单测（纯内存，不起 adb）：构造 session + 模拟 generation 变化，验证「generation 变了 → 旧 pending 不入 entries」。

### 4. `src-tauri/src/lib.rs`
- [ ] 在 `generate_handler!` 注册 `commands::clear_device_stream`（放在 stream 三个命令附近）。

### 5. `src/lib/ipc.ts`
- [ ] `ipc` 对象新增 `clearDeviceStream: (sessionId: string) => call<void>('clear_device_stream', { sessionId })`。

### 6. `src/stores/session.ts`
- [ ] 模块级新增 `let clearEpoch = 0`（紧邻 `requestSeq`）。
- [ ] 新增 `export async function clearDeviceStream(): Promise<void>`，按 design 顺序：epoch++ → 乐观清视图与 tab 快照 → await IPC → 成功 notice / 失败写 error。
- [ ] `syncStream()`：poll 后在 apply/append 前判 epoch；catch 分支判 epoch 后再决定是否停流。
- [ ] `appendNewMatches()`：query 落地前判 epoch。
- [ ] 注意：`store.result = null` 后下一次 `appendNewMatches` 的 `loaded = 0`，query 从 offset 0 拉，与新 session 的 index 从 0 对齐。

### 7. `src/components/device/DeviceCaptureBar.vue`
- [ ] `import clearDeviceStream`；`canClear = computed(() => count.value > 0)`。
- [ ] 在「停止 / 重新开始」按钮前插入「清空」按钮（btn-ghost / btn-sm / disabled / title）。
- [ ] 点击处理：`if (busy.value || !canClear.value) return; busy.value = true; try { await clearDeviceStream() } finally { busy.value = false }`。

## 验证命令

```bash
cd /Users/zhaozhen/Documents/GitRepository/LogAnalyse
npm run build                       # vue-tsc --noEmit + vite build
cd src-tauri && cargo test --lib    # 单元（含新增 3 组单测）
cd src-tauri && cargo test --lib -- --ignored   # 可选：真机 probe（需 adb 设备）
```

手动冒烟（`npm run tauri dev`）：连接设备 → 开始实时抓取 → 点「清空」→ 观察条目归零、状态仍「实时抓取中」、计时继续 → 等新日志进入且只有新日志 → 停止 → 重新开始 → 确认 index 与条目数一致。

## 风险文件与回滚点

- 高风险：`commands.rs::poll_device_stream`（热路径，generation 比对要轻、不能引入死锁）、`session.ts::syncStream`（catch 停流逻辑）。
- 回滚点：每完成一节可单独 `git diff` 检查；出错按「后端 → IPC → store → UI」逆序回退。
- 不触碰：前序已 staged 的 mitm / Tag 片段 / JSON worker 等文件。

## start 前复查

- [ ] `prd.md` / `design.md` / `implement.md` 均已 review。
- [ ] `implement.jsonl` / `check.jsonl` 已填真实条目，`task.py validate` 通过。
- [ ] 用户已明确批准规划摘要。
