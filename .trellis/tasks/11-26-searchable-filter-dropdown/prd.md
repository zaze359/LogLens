# 日志筛选下拉支持输入搜索

## Goal

把日志筛选栏（FilterBar）里 **包名 / Tag / PID** 三个原生 `<select>` 换成「可输入过滤的下拉」：点击展开候选面板，面板顶部可直接输入关键字，下方列表按输入实时过滤；没有输入时显示全部候选。

用户价值：包命、复合 Tag、PID 候选多的时候，不用在一长串列表里滚动找——输入几个字符即可定位并选中；同时保留「不选、只看全部」的能力。

## Background

- `src/components/FilterBar.vue` 第一行筛选栏有三处原生 `<select>`：
  - 包名 `:value="packageChoice"`，候选 `store.fileInfo?.packages`，选中走 `onPackageChange` → `updateFilter({ packages: [...] })`。
  - Tag `:value="tagChoice"`，候选 `store.fileInfo?.tags`，选中走 `onTagChange` → `updateFilter({ tags: [...] })`。
  - PID `:value="pidChoice"`，候选 `store.fileInfo?.pids`，选中走 `onPidChange` → `updateFilter({ pids: [...] })`。
- 原生 `<select>` 的弹出层由浏览器/系统接管，无法加输入框、无法按输入过滤，候选一多就只能滚动——这正是用户描述的痛点。
- 「输入 Tag 片段」（`tagContains`）是**整行包含匹配**的独立能力（可命中被解析切断的复合 Tag），与「在候选里输入过滤后精确选择」语义不同。第一版计划保留独立输入框；**后续用户要求合并两个 Tag 控件**（见 R4），因此改为把片段匹配并进 Tag 下拉。
- 三处选完后的既有行为是：加入已选 chip + 下拉 choice 重置为 `''`，多选取并集；必须保持不变。
- 样式约束：全局 `src/styles/main.css`，禁止 `<style scoped>`；颜色一律用 `var(--*)`；组件用 `<script setup lang="ts">`，props/emits 用类型宏；无 `any`。
- 项目无前端测试框架，验证靠 `npm run build`（`vue-tsc --noEmit` + `vite build`）。

## Requirements

### R1 可搜索下拉组件

- 新增一个可复用的 Vue SFC（如 `src/components/SearchableSelect.vue`），以 props 接收候选列表与占位文案，以 emit 抛出选中值；不直接读写 store，三处筛选状态仍由 FilterBar 通过现有 `updateFilter` 更新。
- 组件形态：一个只读 input（显示占位文案，如「+ 添加包名」）+ 点击展开的候选面板；面板顶部是输入用的 input，下方是过滤后的候选列表。
- 面板内输入时，按**包含匹配、大小写不敏感**过滤候选；输入为空时显示全部候选。
- 候选项用真实 `<button>`，点击即选中并 emit，随后关闭面板、清空输入。
- 交互细节：
  - 点击触发器 / 输入框展开面板；点击面板外部关闭（`document` 监听在 `onBeforeUnmount` 清理）。
  - 键盘支持：↑ / ↓ 移动高亮，Enter 选中高亮项，Esc 关闭。
  - 候选列表设最大高度并滚动，避免 PID 候选过多时撑爆页面。
  - 无匹配时显示「无匹配项」提示，不出现空白面板。
  - 已选中的候选再次选中不应重复加入（重复判断留在 FilterBar 既有逻辑里，组件不持有筛选状态）。

### R2 FilterBar 三处接入

- 包名 / Tag / PID 三个原生 `<select>` 全部替换为 R1 组件，候选分别来自 `store.fileInfo?.packages / tags / pids`。
- 级别 chip、关键字筛选、排除、历史等其余交互不变。

### R4 合并 Tag 入口 + 三个维度统一支持任意输入（后续追加）

- 原布局里「+ 添加 Tag」下拉与「输入 Tag 片段」输入框并排，入口重复。合并为**一个 Tag 下拉**。
- 三个下拉统一交互：输入过滤候选 → 点选候选（精确值）→ 若输入的文字不在候选里，面板底部出现一条可提交项，选中/回车即把该文字加入对应维度的筛选。
- 提交项的匹配语义按维度不同：
  - **Tag**：`≈ 按片段匹配「xxx」` → 写入 `tagContains`，对**整行原文**做包含匹配（可命中被解析切断的复合 Tag）。
  - **包名 / PID**：`+ 精确匹配「xxx」` → 直接写入 `packages` / `pids`，与后端精确比较语义一致（不引入模糊匹配）。
- 输入恰好等于某个候选时不出提交项，精确匹配优先。
- Tag 片段 chip 仍以虚线 `≈` 前缀展示，可单独删除；包名/PID 的 chip 与候选选中一致。
- 无文件信息（候选为空）时组件仍可展开并给出空态提示，不报错。

### R3 样式与规范

- 在 `src/styles/main.css` 的 filter bar 段落附近新增样式，复用现有 `.input` / `.btn` / `.chip` 与 CSS 变量；选中态沿用 `var(--accent-soft)` + `var(--accent)`，不引入新色值。
- 样式在暗色主题下可读，面板带边框与阴影，与现有 search-history 面板观感一致。

## Acceptance Criteria

- [ ] 点击包名 / Tag / PID 任一触发器，弹出候选面板，且面板顶部有可聚焦的输入框。
- [ ] 输入框为空时，面板列出该维度的全部候选（与 `store.fileInfo` 一致）。
- [ ] 输入任意子串后，面板只显示包含该子串的候选；大小写不敏感；输入不命中时显示「无匹配项」。
- [ ] 点击候选项后：该项以 chip 形式加入对应筛选维度，面板关闭，输入清空；再次选中同一项不会重复加入。
- [ ] 键盘 ↑ / ↓ / Enter / Esc 行为符合 R1；点击面板外部可关闭。
- [ ] PID / 候选很多时面板可滚动，不撑破筛选栏布局。
- [ ] 原有的「输入 Tag 片段」、级别、关键字、排除、历史、正序/倒序、清空筛选全部照常工作。
- [ ] Tag 下拉中输入不在候选里的文字时，出现「≈ 按片段匹配」项；选中后加入片段 chip（虚线 ≈），列表按整行包含匹配收窄。
- [ ] 包名 / PID 下拉中输入不在候选里的文字时，出现「+ 精确匹配」项；选中后加入对应 chip，列表按精确值收窄。
- [ ] `npm run build` 通过（无 `vue-tsc` 错误、无未使用变量）。

## Out of Scope

- 不改变 Rust 侧的解析、筛选、facets 生成逻辑，也不改 IPC 契约（包名/PID 的任意输入沿用后端既有的精确比较）。
- 不为包名/PID 引入模糊/包含匹配；需要模糊时通过输入过滤候选、再选完整值实现。
- 不改造规则编辑器（`ConditionEditor.vue`）里的字段/操作符下拉，也不改造设备页的其它下拉。
- 不引入下拉组件库或新依赖；不增加前端测试框架。
- 不处理候选上万条时的虚拟滚动（本次用滚动容器 + 最大高度即可）。

## Risks / Deferred

- 候选数量极大时 DOM 节点会随之增多；如实测卡顿，后续再考虑虚拟滚动或限制渲染条数。
- 键盘导航与 input 原生光标交互需要在实现时手工验证（无自动化测试）。

## Artifact Status

- 轻量任务：`prd.md` 单文件即可，无需 `design.md` / `implement.md`。
