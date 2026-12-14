# `adb track-devices` 可行性实测

## 环境

- macOS，adb 路径：`~/Library/Android/sdk/platform-tools/adb`
- 版本：`Android Debug Bridge version 1.0.41`，`Version 35.0.2-12147458`
- 当前 adb server 可见 1 台 USB 设备：`adb devices -l` 显示裸 serial `07724S000011`，`transport_id:2`

## 实测方法

1. 用 Python 启动 `adb track-devices`，2 秒后 terminate，读取 stdout/stderr。
2. 用本地假 TCP 端口 5555 让 `adb connect` 成功、再 `adb disconnect` 触发设备增减，继续读输出。

## 原始输出

首次启动：

```text
001407724S000011\tdevice\n
```

设备增减时（节选）：

```text
002b07724S000011\tdevice\n
127.0.0.1:5555\toffline\n
002b07724S000011\tdevice\n
...
001407724S000011\tdevice\n
```

## 关键发现：serial 带前缀，且没有空行分批

1. USB 设备的 serial 前面被加上 **4 位十六进制前缀**（`0014` / `002b` / `0001` …），不同 adb server 会话前缀还会变；网络 adb 设备（`127.0.0.1:5555`）没有前缀。这个前缀不是 `adb devices -l` 里的 `transport_id`（当时是 `2`）。
2. 批次**没有空行分隔**。同一批的多行前缀相同，但前缀会重复出现，不能当作可靠的批次 ID。
3. 因此 **track-devices 输出的 serial 不能直接拿去匹配设备工作区**（serial 是工作区的唯一标识）。它只能当作「设备列表发生了变化」的信号。

## 结论

1. `adb track-devices` 是长驻子进程：启动后立刻推当前快照，之后 adb server 检测到变化就再推若干行。
2. 每行格式近似 `<prefix><serial>\t<state>\n`，不完整也不稳定；完整字段（`model` / `product` / `transport_id`）继续走现有 `list_adb_devices` IPC。
3. 这是 adb server 级别的订阅，不占设备 shell，不会像 800ms 轮询那样把设备 shell 打满。
4. 进程需要显式管理：退出时必须 kill 子进程；adb server 重启会导致管道 EOF，monitor 需要带退避重启。

## 对设计的约束

- **事件只作为变化信号**：前端收到后无条件 `refreshDevices(true)`，以 `adb devices -l` 为权威来源；绝不用事件里的 serial 匹配工作区。
- 后端逐行 emit 即可，不需要做批次合并 / diff / 基线：首批到达时前端的权威快照通常已是最新状态，diff 自然不会误提示。
- 连续多个事件由前端 `deviceRefreshSeq` 保证只有最后一次刷新落到 store、产生提示。
- adb 未安装 / 启动失败时 monitor 静默降级：手动刷新路径完全不受影响。
