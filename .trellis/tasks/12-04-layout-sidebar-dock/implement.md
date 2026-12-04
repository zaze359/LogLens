# Implementation Plan — 左右布局改版

## Ordered Steps

1. 新增 `src/components/AppSidebar.vue`：品牌、新工作区下拉、快捷入口、工作区列表（设备嵌套工具 / 文件）、过滤输入、底部版本入口。只用现有 store 函数与 `DEVICE_OPERATIONS`。
2. 重写 `src/components/LogDetail.vue`：从绝对定位抽屉改为底部停靠栏（字段 + 原文并排，空态引导），保留复制与关闭行为。
3. 修改 `src/components/LogPane.vue`：移除内部 `<LogDetail>`，只保留 `RuleSidebar` + `main-pane`。
4. 修改 `src/App.vue`：引入 `AppSidebar`；删除 `TopBar` / `SessionTabs` / `DeviceToolRail` 的直接使用；搭出 `.app-main > .workspace-head + .content-stage + .detail-dock`；把错误 / 浏览器预览提示放进右侧；保留所有浮层。
5. 更新 `src/styles/main.css`：新增侧栏 / 工作区列表 / 标题栏 / 详情栏样式；清理 `.topbar`、`.tabbar`、`.drawer` 等失效规则；保留 `.brand`、`.source-badge`、`.live-dot` 等仍被引用的类。
6. 删除 `src/components/TopBar.vue` 与 `src/components/SessionTabs.vue`。
7. 运行 `npm run build`，修复类型 / 打包错误；按 PRD 验收清单逐项人工核对。

## Validation Commands

```bash
cd /Users/zhaozhen/Documents/GitRepository/LogAnalyse
npm run build
git status --short
```

## Review Gates

- 实现后先确认：所有旧顶栏入口在侧栏都有对应入口；设备工具切换不会卸载 `DevicePage` / `LogPane`。
- 样式只用 `main.css` 的 CSS 变量与既有类族，不引入组件 `<style>`、不硬编码新色值。
- 变更仅限前端布局；`src-tauri/` 与 `src/types.ts` / `src/stores/session.ts` 不应出现 diff。

## Rollback

- 单步回滚点：每个组件修改前文件在 git 中可恢复；`npm run build` 失败时优先修复类型错误，不通过降级删功能绕过。
- 整体回滚：`git checkout -- src/components src/App.vue src/styles/main.css`，并恢复被删除的 `TopBar.vue` / `SessionTabs.vue`（`git checkout -- src/components/TopBar.vue src/components/SessionTabs.vue`）。

## 修正轮（用户反馈：详情不放底部、不常驻）

1. `LogDetail.vue` 恢复为右侧抽屉，只在 `store.selected` 有值时由 `LogPane` 用 `v-if` 渲染。
2. `LogPane.vue` 重新 import 并挂载 `<LogDetail v-if="store.selected" />`；`App.vue` 移除 `LogDetail` 引用，`.app-main` 不再有 `.detail-dock`。
3. `main.css` 删除 `.detail-dock*` 规则，恢复 `.drawer` / `.drawer-head` / `.drawer-body` 样式。
4. 同步更新 PRD / design 与前端规范中的布局约定；`npm run build` 复核。

## 修正轮 2（用户反馈：设备定位重复）

1. `App.vue` 的 `.workspace-head` 改为 `v-if="!store.deviceView"`，只服务文件工作区 / 欢迎页。
2. 删除只为设备视图服务的 `device` / `deviceState` / `currentOpLabel` 计算与 `DEVICE_OPERATIONS`、`deviceBySerial` 导入，避免 `noUnusedLocals` 报错。
3. 设备视图继续由 `DeviceWorkbenchHead` 单独承担设备名 / serial / 状态 / 重连 / 关闭；不再新增第二行。
4. `npm run build` 复核。

## 修正轮 3（用户反馈：新工作区应显示面板而非下拉）

1. `stores/session.ts` 增加 `newWorkspaceView: boolean`（初值 false）与 `showNewWorkspace()`；`activateTab` / `showDeviceWorkspace` / `setDeviceOp` 进入工作区时置 false。
2. `AppSidebar.vue` 删除下拉菜单状态与模板，主按钮直接调用 `showNewWorkspace()`；默认工作区行同样走该入口。
3. `App.vue` 的 `welcomeVisible` 纳入 `store.newWorkspaceView`；为真时隐藏 `.workspace-head`、`DeviceWorkbenchHead`、采集条、日志面板与设备页，只显示 `WelcomePanel`。
4. `WelcomePanel.vue` 标题改为「新建工作区」，明确这是默认面板与新建入口共用的选择页。
5. `main.css` 删除 `.side-menu` / `.side-caret` 等下拉样式；`npm run build` 复核。
