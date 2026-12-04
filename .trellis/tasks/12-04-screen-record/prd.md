# 设备录像：adb screenrecord 录屏并保存 MP4

## Goal

在设备控制中新增录像面板，用 adb shell screenrecord 录制设备屏幕，支持时长选择、状态轮询、停止/取消、保存到用户指定 MP4 路径，以及关闭工作区/应用退出时清理设备侧进程与临时文件。

## Requirements

- 在「设备控制」内新增「录像」面板，与截图并列；面板常驻挂载（v-show），切走不中断录制。
- 用户选择录制时长（30 / 60 / 180 秒），点「开始录像」后先通过系统对话框选择本地 MP4 保存路径。
- 后端用 `adb -s <serial> shell screenrecord --time-limit <n> <remote>.mp4` 录制；每台设备同时最多一段录像。
- 录制期间前端轮询状态：运行中 / 已结束 / 错误、已录制秒数、目标路径；到时自动结束并拉取视频。
- 用户可「停止并保存」（优雅 SIGINT → adb pull → 删除设备临时文件）或「取消」（停止并删除设备临时文件）。
- 关闭设备工作区与退出应用时，必须终止设备侧 screenrecord 并清理临时文件，不能把录像进程留在设备上。
- 单段时长限制 1~180 秒（Android screenrecord 上限），本地保存路径由用户选择，后端校验非空与父目录存在。
- 所有错误用中文返回并在面板内联显示；轮询失败不能反复弹全局错误。

## Acceptance Criteria

- [ ] 连接设备后可在「设备控制 → 录像」选时长、选择保存路径并开始录制，面板显示红色录制状态与秒数。
- [ ] 点「停止并保存」后得到可播放的 MP4，设备上的临时 MP4 被删除。
- [ ] 点「取消」后设备侧 screenrecord 退出且不留临时文件。
- [ ] 到时自动结束时会拉取视频到开始前选定的本地路径。
- [ ] 关闭设备工作区 / 退出应用不会在设备上残留 screenrecord 进程。
- [ ] `cargo fmt --check`、`cargo test --lib`、`npm run build` 全部通过。

## Notes

- Keep `prd.md` focused on requirements, constraints, and acceptance criteria.
- Lightweight tasks can remain PRD-only.
- For complex tasks, add `design.md` for technical design and `implement.md` for execution planning before `task.py start`.
