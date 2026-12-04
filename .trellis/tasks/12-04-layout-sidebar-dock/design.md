# Technical Design — 左右布局改版

## Scope

单仓库前端改动，涉及 `src/App.vue`、`src/styles/main.css`、`src/components/LogPane.vue`、`src/components/LogDetail.vue`，新增 `src/components/AppSidebar.vue`，移除不再使用的 `TopBar.vue` / `SessionTabs.vue`。后端与 store 不变。

## Layout Contract

```
.app-shell (flex row, 100vh)
├── .app-sidebar (232px, flex column)
│   ├── .side-brand
│   ├── .side-new + 下拉菜单（新工作区）
│   ├── .side-quick（JSON / 代理 / 诊断 / 更新）
│   ├── .side-workspaces（设备 + 文件；设备展开显示工具）
│   └── .side-footer（版本号 / 更新入口）
└── .app-main (flex column, min-width: 0)
    ├── .workspace-head (40px)      ← 仅文件工作区 / 欢迎页；设备视图不渲染
    ├── .banner (v-if，沿用)
    ├── .content-stage (flex: 1)    ← 欢迎页 / LogPane / 设备页 / 采集入口
    │   ├── DeviceWorkbenchHead     ← 设备视图唯一的定位 / 重连行
    │   └── LogDetail (v-if selected, 右侧浮层)
    └── 浮层（Picker / JSON / 代理 / 更新 / 导入 / toast）
```

- `.content-stage` 内部继续用 `v-show` 常驻挂载 `LogPane` 与每台 `DevicePage`；设备工具横条 `DeviceToolRail` 不再单独占内容区宽度，它的三棵树搬进左侧设备工作区下面。
- `DeviceWorkbenchHead` / `DeviceCaptureBar` 仍留在内容区顶部，保持连接状态与采集入口跟随设备日志；**设备视图不再渲染 `.workspace-head`**，避免设备名 / serial / 状态重复两行。
- 日志详情回到 `LogPane` 内部、以 `v-if="store.selected"` 渲染的右侧抽屉；关闭只清 `store.selected`，未选中时不渲染也不占宽度。底部停靠栏整体移除。

## Data Flow

- `AppSidebar` 不接收 props，直接读 `store.tabs` / `store.deviceWorkspaces` / `store.deviceOps` / `store.proxyServer` / `store.errorLogUnread` / `store.update.available`。
- 行为继续调用已有 store 函数：`pickAndLoadFile`、`openDevicePicker`、`openJsonPanel`、`openProxyPanel`、`openErrorLog`、`openUpdatePanel`、`activateTab`、`closeTab`、`showDeviceWorkspace`、`closeDeviceWorkspace`、`deviceOp`、`setDeviceOp`、`deviceBySerial`。
- 新工作区下拉菜单、工作区过滤输入是组件本地 `ref`，不进 store。
- 标题栏从 `store.fileInfo` / `store.deviceView` / `store.activeSerial` 派生；设备视图显示设备名，文件视图显示文件名与元信息。
- `LogDetail` 继续读 `store.selected`，复制原始行仍用 `navigator.clipboard` + `setNotice`。

## Compatibility & Risk

- 旧 `TopBar.vue`、`SessionTabs.vue` 从 `App.vue` 移除并删除；所有入口必须在侧栏有等价物（含诊断日志未读角标、代理状态、版本号与更新提示点）。
- 旧 `.tab` / `.topbar` 样式删除前确认没有别处引用；`.brand`、`.brand-mark`、`.source-badge`、`.live-dot` 等复用类保留。
- `LogPane` 移除详情抽屉后，`.drawer` 相关样式删除；`.workspace` / `.main-pane` 仍被日志面板使用。
- 浏览器预览（`!tauriReady`）里设备相关入口不可用时保持禁用或提示，不新增运行时异常。

## Validation

- `npm run build` = `vue-tsc --noEmit && vite build`，作为类型与打包门禁。
- 人工核对清单：侧栏入口、工作区切换 / 关闭、设备工具切换、详情栏复制 / 关闭、无工作区引导页、窄窗口下列表滚动不溢出。
- 无自动化测试框架；本任务不新增测试依赖。
