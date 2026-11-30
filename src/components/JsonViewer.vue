<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue'
import { parseJsonAsync } from '../lib/json-async'
import type { JsonParsePayload } from '../lib/json-async'
import type { JsonLine } from '../lib/json'

/**
 * 通用 JSON 查看器：正文来自抓包时直接进入格式化树视图，空白打开时停在原文方便粘贴；
 * 「原文 / 格式化」可随时切换，支持逐节点折叠与复制。不是合法 JSON 时格式化按钮不可用，
 * 始终按原文展示、不改动内容。
 *
 * 解析/格式化放到 worker 里做：原文大时同步解析会卡死主线程，连 loading 都画不出来。
 */
const props = defineProps<{ text: string; label: string }>()

type ViewMode = 'raw' | 'pretty'

const mode = ref<ViewMode>('raw')
/** 本地可编辑的正文。面板里允许用户粘贴任意 JSON，不能改动 prop。 */
const source = ref(props.text)
/** 折叠状态的容器 path 集合；换一条正文时清空，避免沿用上一次的折叠位置。 */
const collapsed = ref<Set<string>>(new Set())
const copied = ref(false)
/** 后台解析中：原文仍可编辑/复制，只是格式化按钮不可用。 */
const parsing = ref(false)
/** 与 parsedSource 对应的结果；编辑后到新结果返回前一律视为未解析。 */
const parsedSource = ref<string | null>(null)
const result = ref<JsonParsePayload | null>(null)
/** 外部传入新正文时，解析成功后自动切到格式化视图；用户自己编辑不切。 */
let autoSwitch = !!props.text.trim()
/** 超过这个行数先收起顶层容器，否则几十万行 DOM 一样会把界面卡住。 */
const RENDER_LIMIT = 5000
/** 超过这个行数改用按需渲染：DOM 只保留视口附近的几十行，全部展开也不卡。 */
const VIRTUAL_THRESHOLD = 2000
const ROW_H = 19
const OVERSCAN = 8
const autoFolded = ref(false)
let wasHuge = false
let controller: AbortController | null = null
let debounceTimer: ReturnType<typeof setTimeout> | null = null
let copyTimer: ReturnType<typeof setTimeout> | null = null

const isJson = computed(
  () => !!result.value?.ok && parsedSource.value === source.value && !!source.value.trim()
)
/** 格式化视图要展示的行：祖先被折叠的整段隐藏，折叠容器自身的闭合行也隐藏。 */
const lines = computed(() => {
  if (!isJson.value) return []
  const folded = collapsed.value
  return (result.value?.lines ?? []).filter(
    (line) =>
      !line.ancestors.some((path) => folded.has(path)) &&
      !(line.kind.startsWith('close') && folded.has(line.path))
  )
})
const allContainerPaths = computed(() =>
  (result.value?.lines ?? []).filter(isOpen).map((line) => line.path)
)
/** 复制按钮取的文本：格式化视图给规范缩进的 JSON，原文视图给正在编辑的原样字符串。 */
const copyText = computed(() =>
  mode.value === 'pretty' && isJson.value ? result.value!.formatted : source.value
)

/**
 * 行数暴涨时默认收起顶层容器：解析已经在 worker 里做了，但几十万行 DOM 仍然会卡死渲染。
 * 只在从「普通」变成「超大」时收一次，用户手动展开后继续编辑不会被反复折叠。
 */
function applyFoldLimit(data: JsonParsePayload): void {
  const huge = data.lines.length > RENDER_LIMIT
  if (huge && !wasHuge) {
    const top = data.lines.filter((line) => isOpen(line) && line.depth === 1)
    const roots = top.length ? top : data.lines.filter((line) => isOpen(line) && line.depth === 0)
    collapsed.value = new Set(roots.map((line) => line.path))
    autoFolded.value = true
  } else if (!huge) {
    autoFolded.value = false
  }
  wasHuge = huge
}

/** 取消尚未完成的解析：旧任务占着 worker 时，新正文要等它跑完才出结果。 */
function cancelPending(): void {
  if (controller) {
    controller.abort()
    controller = null
  }
  if (debounceTimer) {
    clearTimeout(debounceTimer)
    debounceTimer = null
  }
}

/** 原文变化后重新解析。连续输入做 250ms 防抖，外部换正文则立即开始。 */
function scheduleParse(immediate: boolean): void {
  cancelPending()
  const text = source.value
  if (!text.trim()) {
    parsedSource.value = text
    result.value = null
    parsing.value = false
    autoSwitch = false
    autoFolded.value = false
    wasHuge = false
    return
  }
  parsing.value = true
  const run = async (): Promise<void> => {
    const ctrl = new AbortController()
    controller = ctrl
    try {
      const data = await parseJsonAsync(text, ctrl.signal)
      if (source.value !== text) return // 结果过期（防抖期间又改了原文）
      parsedSource.value = text
      result.value = data
      applyFoldLimit(data)
      if (autoSwitch) {
        mode.value = data.ok ? 'pretty' : 'raw'
        autoSwitch = false
      }
    } catch (error) {
      if ((error as Error)?.name === 'AbortError' || source.value !== text) return
      parsedSource.value = text
      result.value = { ok: false, formatted: text, error: String(error), lines: [] }
      if (autoSwitch) {
        mode.value = 'raw'
        autoSwitch = false
      }
    } finally {
      if (controller === ctrl) {
        controller = null
        parsing.value = false
      }
    }
  }
  if (immediate) void run()
  else debounceTimer = setTimeout(() => { debounceTimer = null; void run() }, 250)
}

function onSourceInput(event: Event): void {
  source.value = (event.target as HTMLTextAreaElement).value
  copied.value = false
  autoSwitch = false // 用户自己在编辑，解析完不要把他拽回格式化视图
  scheduleParse(false)
}

function isOpen(line: JsonLine): boolean {
  return line.kind === 'open-object' || line.kind === 'open-array'
}

function isCollapsed(path: string): boolean {
  return collapsed.value.has(path)
}

/** 标量行的逗号跟在自己行尾；容器的逗号跟闭合行，折叠时改挂在开口行上。 */
function showComma(line: JsonLine): boolean {
  if (!line.comma) return false
  return (
    line.kind === 'value' ||
    line.kind.startsWith('close') ||
    (isOpen(line) && isCollapsed(line.path))
  )
}

function toggle(path: string): void {
  const next = new Set(collapsed.value)
  if (next.has(path)) next.delete(path)
  else next.add(path)
  collapsed.value = next
}

function expandAll(): void {
  collapsed.value = new Set()
  autoFolded.value = false
}

function collapseAll(): void {
  collapsed.value = new Set(allContainerPaths.value)
}

function setMode(next: ViewMode): void {
  if (next === 'pretty' && !isJson.value) return
  autoSwitch = false // 用户主动切了视图，解析完成不再覆盖他的选择
  mode.value = next
}

scheduleParse(true)

/* ---------- 关键字搜索：高亮所有命中，并把当前命中滚动到视野中间 ---------- */

/** 一段文本要么是普通片段（hit = -1），要么是第 N 个命中。 */
interface Segment {
  text: string
  hit: number
}
interface Hit {
  /** 格式化视图里命中所在的行号，用于滚动定位。 */
  line: number
  /** 原文视图里命中在整段文本中的字符偏移，用于滚动与选中。 */
  start: number
}
interface SearchRow {
  key: Segment[]
  value: Segment[]
}

const query = ref('')
/** 当前命中的序号；命中的集合会随折叠 / 编辑 / 切换视图变化，比较时统一走 activeHit。 */
const matchIndex = ref(0)
const tree = ref<HTMLElement | null>(null)
const scrollTop = ref(0)
const viewportHeight = ref(420)
const rawEditor = ref<HTMLTextAreaElement | null>(null)
const rawLayer = ref<HTMLElement | null>(null)

/** 格式化视图：逐行切段，key 与 value 都参与匹配。 */
const prettySearch = computed<{ rows: SearchRow[]; hits: Hit[] }>(() => {
  const needle = query.value.trim().toLowerCase()
  // 没输入关键字时不构造逐行 Segment 数组：几十万行时这里也会卡一下。
  if (!needle) return { rows: [], hits: [] }
  const hits: Hit[] = []
  const rows = lines.value.map((line, index) => ({
    key: line.key === null ? [] : splitHits(line.key, needle, index, hits),
    value: splitHits(line.text, needle, index, hits)
  }))
  return { rows, hits }
})

/** 原文视图：整段文本切段，段落按顺序拼接后必须与原文完全一致（含空白与换行）。 */
const rawSearch = computed<{ segments: Segment[]; hits: Hit[] }>(() => {
  const needle = query.value.trim().toLowerCase()
  const text = source.value
  if (!needle) return { segments: [{ text, hit: -1 }], hits: [] }
  const hits: Hit[] = []
  const lower = text.toLowerCase()
  const segments: Segment[] = []
  let from = 0
  for (let at = lower.indexOf(needle); at >= 0; at = lower.indexOf(needle, from)) {
    if (at > from) segments.push({ text: text.slice(from, at), hit: -1 })
    segments.push({ text: text.slice(at, at + needle.length), hit: hits.length })
    hits.push({ line: -1, start: at })
    from = at + needle.length
  }
  if (from < text.length) segments.push({ text: text.slice(from), hit: -1 })
  if (segments.length === 0) segments.push({ text, hit: -1 })
  return { segments, hits }
})

const rows = computed(() => prettySearch.value.rows)
/** 长列表走虚拟滚动；索引仍按完整 lines 计算，搜索命中/折叠路径不受影响。 */
const virtual = computed(() => lines.value.length > VIRTUAL_THRESHOLD)
const startIndex = computed(() =>
  virtual.value ? Math.max(0, Math.floor(scrollTop.value / ROW_H) - OVERSCAN) : 0
)
const endIndex = computed(() =>
  virtual.value
    ? Math.min(
        lines.value.length,
        startIndex.value + Math.ceil(viewportHeight.value / ROW_H) + OVERSCAN * 2
      )
    : lines.value.length
)
const renderRows = computed(() => {
  const withSearch = !!query.value.trim()
  const items: Array<{ line: JsonLine; row: SearchRow | null; index: number }> = []
  for (let i = startIndex.value; i < endIndex.value; i++) {
    items.push({ line: lines.value[i], row: withSearch ? rows.value[i] : null, index: i })
  }
  return items
})

/** 无搜索时直接取原文片段，避免为每一行都分配 Segment 对象。 */
function keySegments(line: JsonLine, row: SearchRow | null): Segment[] {
  if (row) return row.key
  return line.key === null ? [] : [{ text: line.key, hit: -1 }]
}
function valueSegments(line: JsonLine, row: SearchRow | null): Segment[] {
  if (row) return row.value
  return [{ text: line.text, hit: -1 }]
}
const rawSegments = computed(() => rawSearch.value.segments)
/** 两种视图共用计数与 ↑/↓，切换视图后从新视图的第一个命中开始。 */
const hits = computed(() => (mode.value === 'raw' ? rawSearch.value.hits : prettySearch.value.hits))
/** 折叠 / 编辑后命中数可能变少，计数器永远落在一个真实存在的命中上。 */
const activeHit = computed(() =>
  hits.value.length === 0 ? -1 : Math.min(matchIndex.value, hits.value.length - 1)
)

/** 按小写匹配切段，命中段记录自己的全局序号，渲染时与 activeHit 对比即可。 */
function splitHits(text: string, needle: string, line: number, hits: Hit[]): Segment[] {
  if (!text) return [{ text: '', hit: -1 }]
  const lower = text.toLowerCase()
  const segments: Segment[] = []
  let from = 0
  for (let at = lower.indexOf(needle); at >= 0; at = lower.indexOf(needle, from)) {
    if (at > from) segments.push({ text: text.slice(from, at), hit: -1 })
    segments.push({ text: text.slice(at, at + needle.length), hit: hits.length })
    hits.push({ line, start: -1 })
    from = at + needle.length
  }
  if (from < text.length) segments.push({ text: text.slice(from), hit: -1 })
  return segments
}

/** 等宽字体下单字符宽度；只在切换正文 / 改字号时才重新测量。 */
let monoWidth: { key: string; width: number } | null = null
function monoCharWidth(el: HTMLElement): number {
  const style = getComputedStyle(el)
  const key = `${style.fontStyle}|${style.fontWeight}|${style.fontSize}|${style.fontFamily}`
  if (monoWidth?.key === key) return monoWidth.width
  const context = document.createElement('canvas').getContext('2d')
  if (context) context.font = `${style.fontStyle} ${style.fontWeight} ${style.fontSize} ${style.fontFamily}`
  const width = context?.measureText('0').width || parseFloat(style.fontSize) * 0.6
  monoWidth = { key, width }
  return width
}

/** 原文是 textarea，按行列算出偏移再滚过去；同时选中它，方便直接复制。 */
function scrollRawTo(start: number): void {
  const editor = rawEditor.value
  if (!editor) return
  const before = source.value.slice(0, start)
  const lineIndex = before.split('\n').length - 1
  // tab-size: 2，按两列估算列宽，否则带缩进的命中会横向偏一点。
  const column = before.slice(before.lastIndexOf('\n') + 1).replace(/\t/g, '  ').length
  const style = getComputedStyle(editor)
  const lineHeight = parseFloat(style.lineHeight) || 19
  const needleLength = query.value.trim().length
  editor.setSelectionRange(start, start + needleLength)
  editor.scrollTop = Math.max(0, lineIndex * lineHeight - editor.clientHeight / 2)
  editor.scrollLeft = Math.max(0, column * monoCharWidth(editor) - editor.clientWidth / 2)
  syncRawScroll()
}

/** 原文层与 textarea 是两个元素，滚动位置必须同步，否则高亮会错位。 */
function syncRawScroll(): void {
  const editor = rawEditor.value
  const layer = rawLayer.value
  if (!editor || !layer) return
  layer.scrollTop = editor.scrollTop
  layer.scrollLeft = editor.scrollLeft
}

function onTreeScroll(): void {
  const el = tree.value
  if (!el || !virtual.value) return
  scrollTop.value = el.scrollTop
  viewportHeight.value = el.clientHeight || viewportHeight.value
}

function scrollToActive(): void {
  const hit = hits.value[activeHit.value]
  if (!hit) return
  if (mode.value === 'raw') {
    scrollRawTo(hit.start)
    return
  }
  const el = tree.value
  if (!el) return
  if (virtual.value) {
    // 目标行可能还没渲染，直接按固定行高定位滚动条，不用 querySelector。
    el.scrollTop = Math.max(0, hit.line * ROW_H - el.clientHeight / 2)
    scrollTop.value = el.scrollTop
    return
  }
  el.querySelector<HTMLElement>(`[data-line="${hit.line}"]`)?.scrollIntoView({ block: 'center' })
}

function stepHit(delta: number): void {
  const total = hits.value.length
  if (total === 0) return
  matchIndex.value = (activeHit.value + delta + total) % total
  scrollToActive()
}

watch(query, (value) => {
  matchIndex.value = 0
  if (!value.trim()) {
    syncRawScroll()
    return
  }
  void nextTick(scrollToActive)
})

// 切视图后命中集合换了一套，从新视图的第一个命中重新开始。
watch(mode, () => {
  matchIndex.value = 0
  if (query.value.trim()) void nextTick(scrollToActive)
})

/* 虚拟滚动：视口高度随全屏/折叠变化，重新测量后再决定渲染哪一段。 */
let treeObserver: ResizeObserver | null = null
watch(virtual, (on) => {
  treeObserver?.disconnect()
  treeObserver = null
  if (!on) return
  void nextTick(() => {
    const el = tree.value
    if (!el) return
    viewportHeight.value = el.clientHeight || viewportHeight.value
    scrollTop.value = el.scrollTop
    if (typeof ResizeObserver === 'undefined') return
    treeObserver = new ResizeObserver(() => {
      if (tree.value) viewportHeight.value = tree.value.clientHeight || viewportHeight.value
    })
    treeObserver.observe(el)
  })
})

// 折叠/展开会改变总高度，浏览器可能自动钳制 scrollTop，同步回状态避免窗口停在旧位置。
watch(() => lines.value.length, () => {
  if (!virtual.value) return
  void nextTick(() => {
    if (tree.value) scrollTop.value = tree.value.scrollTop
  })
})

async function copy(): Promise<void> {
  const text = copyText.value
  if (!text) return
  try {
    await navigator.clipboard.writeText(text)
    copied.value = true
    if (copyTimer) clearTimeout(copyTimer)
    copyTimer = setTimeout(() => (copied.value = false), 1600)
  } catch {
    copied.value = false
  }
}

// 面板复用于多段正文：传入新文本时重置编辑内容、折叠与模式，但不改动视图习惯之外的东西。
watch(
  () => props.text,
  (text) => {
    source.value = text
    collapsed.value = new Set()
    copied.value = false
    // 先停在原文，等 worker 解析完再决定是否自动进格式化视图。
    mode.value = 'raw'
    query.value = ''
    matchIndex.value = 0
    autoSwitch = !!text.trim()
    autoFolded.value = false
    wasHuge = false
    scheduleParse(true)
  }
)

onBeforeUnmount(() => {
  cancelPending()
  treeObserver?.disconnect()
  if (copyTimer) clearTimeout(copyTimer)
})
</script>

<template>
  <div class="jv">
    <div class="jv-toolbar">
      <span v-if="label" class="jv-label">{{ label }}</span>
      <span v-if="parsing" class="jv-loading" role="status">
        <span class="jv-spinner" aria-hidden="true" />解析中…
      </span>
      <span
        v-if="autoFolded && mode === 'pretty'"
        class="muted jv-note"
        title="节点过多，已自动收起顶层容器；需要时点「全部展开」"
      >已自动收起顶层</span>
      <span
        v-if="virtual && mode === 'pretty'"
        class="muted jv-note"
        title="长列表按需渲染可见行，全部展开也不会一次生成几十万 DOM"
      >按需渲染</span>
      <button class="jv-view" :class="{ on: mode === 'raw' }" @click="setMode('raw')">原文</button>
      <button
        class="jv-view"
        :class="{ on: mode === 'pretty' }"
        :disabled="!isJson || parsing"
        :title="parsing ? '大文本解析中，请稍候' : isJson ? '格式化随意贴入的 JSON' : '不是合法 JSON，无法格式化'"
        @click="setMode('pretty')"
      >
        格式化
      </button>
      <template v-if="mode === 'raw' || isJson">
        <input
          v-model="query"
          class="jv-search mono"
          placeholder="搜索关键字"
          spellcheck="false"
          @keydown.enter.prevent="stepHit($event.shiftKey ? -1 : 1)"
          @keydown.esc="query = ''"
        />
        <span v-if="query.trim()" class="jv-search-count mono">
          {{ hits.length > 0 ? `${activeHit + 1}/${hits.length}` : '无匹配' }}
        </span>
        <button
          class="jv-step"
          :disabled="hits.length === 0"
          title="上一个匹配（Shift+Enter）"
          @click="stepHit(-1)"
        >
          ↑
        </button>
        <button
          class="jv-step"
          :disabled="hits.length === 0"
          title="下一个匹配（Enter）"
          @click="stepHit(1)"
        >
          ↓
        </button>
      </template>
      <template v-if="mode === 'pretty' && isJson">
        <span class="spacer" />
        <button class="btn btn-ghost btn-sm" title="展开全部节点" @click="expandAll">全部展开</button>
        <button class="btn btn-ghost btn-sm" title="收起全部节点" @click="collapseAll">全部收起</button>
      </template>
      <span v-else-if="!isJson && !parsing" class="muted jv-note">非 JSON，仅显示原文</span>
      <span class="spacer" />
      <button
        class="btn btn-ghost btn-sm"
        :class="{ copied }"
        :title="mode === 'pretty' && isJson ? '复制格式化后的 JSON' : '复制原文'"
        @click="copy"
      >
        {{ copied ? '已复制' : '复制' }}
      </button>
    </div>

    <!-- 原文是可编辑的 textarea；高亮层垫在它下面，只画底色，文字仍由 textarea 显示，
         这样输入法组词、选区、光标都不受影响。两层滚动位置在 syncRawScroll 里同步。 -->
    <div v-if="mode === 'raw'" class="jv-edit-wrap">
      <pre ref="rawLayer" class="jv-edit jv-edit-layer mono" aria-hidden="true"><span v-for="(segment, si) in rawSegments" :key="si" :class="{ 'jv-hit': segment.hit >= 0, current: segment.hit === activeHit }">{{ segment.text }}</span></pre>
      <textarea
        ref="rawEditor"
        :value="source"
        class="jv-edit jv-edit-input mono"
        spellcheck="false"
        @input="onSourceInput"
        @scroll="syncRawScroll"
      />
    </div>

    <div
      v-else
      ref="tree"
      class="jv-tree mono"
      :class="{ virtual }"
      @scroll="onTreeScroll"
    >
      <div v-if="virtual" class="jv-spacer" :style="{ height: startIndex * ROW_H + 'px' }" />
      <div
        v-for="item in renderRows"
        :key="item.index"
        class="jv-line"
        :data-line="item.index"
        :style="{ paddingLeft: item.line.depth * 14 + 'px' }"
      >
        <button
          v-if="isOpen(item.line)"
          class="jv-caret"
          :class="{ open: !isCollapsed(item.line.path) }"
          :title="isCollapsed(item.line.path) ? '展开节点' : '收起节点'"
          @click="toggle(item.line.path)"
        />
        <span v-else class="jv-caret-space" />

        <template v-if="item.line.key !== null">
          <span class="jv-key" :title="virtual ? item.line.key : undefined">"<span
            v-for="(segment, si) in keySegments(item.line, item.row)"
            :key="si"
            :class="{ 'jv-hit': segment.hit >= 0, current: segment.hit === activeHit }"
          >{{ segment.text }}</span>"</span><span class="jv-punc">: </span>
        </template>

        <template v-if="isOpen(item.line)">
          <span class="jv-punc">{{ item.line.kind === 'open-array' ? '[' : '{' }}</span>
          <span v-if="isCollapsed(item.line.path)" class="jv-folded">
            … {{ item.line.count }} {{ item.line.kind === 'open-array' ? '项' : '个字段' }}
            <span class="jv-punc">{{ item.line.kind === 'open-array' ? ']' : '}' }}</span>
          </span>
        </template>
        <span v-else-if="item.line.kind.startsWith('close')" class="jv-punc">
          {{ item.line.kind === 'close-array' ? ']' : '}' }}
        </span>
        <span
          v-else
          class="jv-value"
          :class="`jv-${item.line.valueType}`"
          :title="virtual ? item.line.text : undefined"
        ><span
          v-for="(segment, si) in valueSegments(item.line, item.row)"
          :key="si"
          :class="{ 'jv-hit': segment.hit >= 0, current: segment.hit === activeHit }"
        >{{ segment.text }}</span></span>

        <span v-if="showComma(item.line)" class="jv-punc">,</span>
      </div>
      <div
        v-if="virtual"
        class="jv-spacer"
        :style="{ height: (lines.length - endIndex) * ROW_H + 'px' }"
      />
    </div>
  </div>
</template>
