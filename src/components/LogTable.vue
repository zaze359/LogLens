<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { currentHitIndex, loadMore, loadRemainingEntries, store } from '../stores/session'
import type { LogEntry } from '../types'

const ROW_H = 26
/** Cell padding plus a little breathing room, so the last glyph never touches the edge. */
const MSG_PADDING = 26
/** Room for the "+N 行" chip on entries that collapsed a stack trace. */
const CONT_BADGE = 70
/** Sanity cap: one 50k-char JSON payload must not make the table 400 000px wide. */
const MAX_MSG_PX = 20000
/** Within this many pixels of the bottom the view counts as "at the tail". */
const TAIL_SLACK = 48

const viewport = ref<HTMLElement | null>(null)
const scrollTop = ref(0)
/** Horizontal offset, mirrored onto the header so the labels stay above their columns. */
const scrollLeft = ref(0)
const viewportHeight = ref(600)
/** Live tail: keep the newest rows in view unless the user scrolled up on purpose. */
const follow = ref(true)
let observer: ResizeObserver | null = null
let resizeRaf = 0

const startIndex = computed(() => Math.max(0, Math.floor(scrollTop.value / ROW_H) - 6))
const endIndex = computed(() =>
  Math.min(store.entries.length, startIndex.value + Math.ceil(viewportHeight.value / ROW_H) + 14)
)
const visible = computed(() => store.entries.slice(startIndex.value, endIndex.value))
const offsetY = computed(() => startIndex.value * ROW_H)
const spacerHeight = computed(() => Math.max(store.entries.length * ROW_H, viewportHeight.value))

/* ------------------------------------------------------- message column ---- */

let measureCtx: CanvasRenderingContext2D | null = null

/**
 * Real glyph width for the table font. `1ch` is only correct for characters that render at
 * the monospace advance, and log payloads mix CJK, emoji and ASCII; measuring the actual
 * string avoids a column that is too narrow (still ellipsising) or absurdly wide.
 */
function measure(text: string): number {
  if (!measureCtx) {
    measureCtx = document.createElement('canvas').getContext('2d')
    if (measureCtx) {
      measureCtx.font =
        '12px ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace'
    }
  }
  if (!measureCtx) return text.length * 7.2
  return measureCtx.measureText(text).width
}

/**
 * Width of the message column: the widest **first line** among the loaded entries.
 *
 * Rows are single-line by design (fixed 26px height is what makes virtual scrolling cheap),
 * so the only way to show a long line in full is to let the table scroll sideways. Sizing the
 * column from the data — instead of a per-row `max-content` — keeps the width stable while
 * scrolling, since the browser would otherwise recompute it from whichever rows happen to be
 * rendered and the horizontal scrollbar would jump on every scroll.
 *
 * Measured incrementally: 「跳到最新」can append a hundred pages in one go, and re-measuring
 * every entry per page would mean hundreds of thousands of `measureText` calls. Only the newly
 * appended tail is measured; the cached width is dropped when the prefix is no longer the same
 * entry objects (a new filter, a new tab, a cleared stream).
 */
let measuredCount = 0
let measuredTail: LogEntry | null = null
let measuredWorst = 0

function worstMessageWidth(entries: LogEntry[]): number {
  const prefixIntact =
    measuredCount > 0 && entries.length >= measuredCount && entries[measuredCount - 1] === measuredTail
  if (!prefixIntact) {
    measuredCount = 0
    measuredWorst = 0
  }
  for (let i = measuredCount; i < entries.length; i++) {
    const entry = entries[i]
    const nl = entry.message.indexOf('\n')
    const line = nl < 0 ? entry.message : entry.message.slice(0, nl)
    const width = measure(line) + (entry.continuation > 0 ? CONT_BADGE : 0)
    if (width > measuredWorst) measuredWorst = width
  }
  measuredCount = entries.length
  measuredTail = measuredCount > 0 ? entries[measuredCount - 1] : null
  return measuredWorst
}

const msgWidth = computed(() => {
  const needed = Math.ceil(worstMessageWidth(store.entries)) + MSG_PADDING
  // Never narrower than what is left of the viewport, so short logs still fill the width.
  return Math.min(Math.max(needed, 240), MAX_MSG_PX)
})

const tableStyle = computed(
  () => ({ '--msg-w': `${msgWidth.value}px` }) as Record<string, string>
)

/** Last real client height; 0 while the pane is hidden with `v-show`. */
let lastHeight = 0

onMounted(() => {
  const el = viewport.value
  if (!el) return
  lastHeight = el.clientHeight
  viewportHeight.value = el.clientHeight || 600
  observer = new ResizeObserver(() => {
    // Writing viewportHeight synchronously here changes the virtual row count and spacer
    // height, which re-lays out this element and re-fires the observer in the same frame —
    // the browser then reports "ResizeObserver loop completed with undelivered notifications".
    // Coalesce to one read+write per animation frame (and skip no-op writes) to break it.
    if (resizeRaf) return
    resizeRaf = requestAnimationFrame(() => {
      resizeRaf = 0
      const raw = el.clientHeight
      // 隐藏时（入口页 / 切到别的工具）这个元素是 0 高，scrollHeight 与 clientHeight 都是 0，
      // 那时算出来的「在表尾」毫无意义 —— 冷启动打开文件正好落在这个窗口里。第一次拿到
      // 真实高度才是滚动几何成立的时刻，在这里重算一次，否则「跳到最新」浮标永远不出现。
      if (raw > 0 && lastHeight === 0) follow.value = distanceToBottom(el) < TAIL_SLACK
      lastHeight = raw
      const next = raw || 600
      if (next !== viewportHeight.value) viewportHeight.value = next
    })
  })
  observer.observe(el)
})

onBeforeUnmount(() => {
  if (resizeRaf) cancelAnimationFrame(resizeRaf)
  observer?.disconnect()
})

function distanceToBottom(el: HTMLElement): number {
  return el.scrollHeight - el.scrollTop - el.clientHeight
}

/**
 * 补齐分页后主动把 `scrollTop` 拉到底会派发一次 scroll 事件，它和「用户滑到底」长得一模一样，
 * 会顺手再续一页 —— 刚落到表尾的视图又被顶下去、浮标重现，看着就是「点了没反应，还在加载」。
 * 程序性滚动后的这段时间里不自动续页；200ms 足够盖掉这次事件，用户真再滑一下就恢复。
 */
let autoLoadMutedUntil = 0

function onScroll(e: Event): void {
  const el = e.target as HTMLElement
  scrollTop.value = el.scrollTop
  // The header is a sibling of the scroll container, so it has to be translated by hand to
  // stay above its columns while the table is scrolled sideways.
  scrollLeft.value = el.scrollLeft
  // Remembered per tab, so switching away and back lands on the same line.
  store.scrollTop = el.scrollTop
  const distance = distanceToBottom(el)
  // Scrolling up opts out of auto-follow until the user comes back to the bottom.
  follow.value = distance < TAIL_SLACK
  if (distance < 320 && performance.now() >= autoLoadMutedUntil) void loadMore()
}

/** 点击「跳到最新」后正在补分页：按钮这段时间不可再点，免得叠几只翻页循环。 */
const jumping = ref(false)

/**
 * 定位到最后一条。
 *
 * 文件日志是分页加载的，`scrollTop = scrollHeight` 只能停在**已加载**的那一页末尾 —— 剩下的
 * 得靠继续滚动续页。所以先把剩余分页补齐，再落表尾。
 */
async function jumpToLatest(): Promise<void> {
  if (jumping.value) return
  jumping.value = true
  try {
    // 补齐到结果集末尾才算「已是最新」。撞上限 / 超时时仍停在已加载表尾，浮标留着，
    // 用户可以再点一次继续补，而不是被骗「已经到底」。
    const reachedEnd = await loadRemainingEntries()
    await nextTick()
    const el = viewport.value
    if (!el) return
    autoLoadMutedUntil = performance.now() + 200
    el.scrollTop = el.scrollHeight
    scrollTop.value = el.scrollTop
    store.scrollTop = el.scrollTop
    follow.value = reachedEnd
  } finally {
    // 补齐过程中每一页都会触发 entries watcher。让它排队的那几轮都看到 `jumping`，
    // 跳过对 `follow` 的重算——落点已经由这次跳转定好了，别被中间态改回去。
    requestAnimationFrame(() => {
      jumping.value = false
    })
  }
}

// New entries always append at the end, so a live capture looks frozen when the viewport
// sits at the top. Follow the tail while streaming, and stop as soon as the user scrolls up.
// Outside a live capture the same signal decides whether to offer「跳到最新」: a filter that
// shortens the list clamps the offset, and the pill must not stay glued to the bottom.
watch(
  () => store.entries.length,
  async () => {
    // 「跳到最新」正在补齐分页：落点由它决定，中间每一页都不该来回改 `follow`。
    if (jumping.value || !viewport.value) return
    await nextTick()
    const el = viewport.value
    if (!el || jumping.value) return
    if (store.deviceStream && follow.value) {
      el.scrollTop = el.scrollHeight
      return
    }
    follow.value = distanceToBottom(el) < TAIL_SLACK
  }
)

// Each tab remembers where you were. `activeId` changes after the new entries are in place,
// so read the offset here rather than trying to restore it from the tab strip.
watch(
  () => store.activeId,
  async () => {
    await nextTick()
    const el = viewport.value
    if (!el) return
    const max = Math.max(0, el.scrollHeight - el.clientHeight)
    const top = Math.min(store.scrollTop, max)
    el.scrollTop = top
    scrollTop.value = top
    // A narrower tab clamps the offset without emitting a scroll event; resync so the
    // header does not stay shifted by the previous tab's horizontal position.
    scrollLeft.value = el.scrollLeft
    follow.value = max - top < TAIL_SLACK
  }
)

// A "find" jump asks the table to bring one row into view. `seq` makes repeated jumps to the
// same row work, and the row may have been paged in only just now — hence `nextTick`.
watch(
  () => store.scrollTarget,
  async (target) => {
    if (!target) return
    await nextTick()
    const el = viewport.value
    if (!el) return
    const top = Math.max(0, target.index * ROW_H - Math.round(viewportHeight.value / 3))
    el.scrollTop = Math.min(top, el.scrollHeight)
    scrollTop.value = el.scrollTop
    store.scrollTop = el.scrollTop
    follow.value = false
  }
)

function levelClass(level: string): string {
  return `lv-${level === '?' ? 'unknown' : level.toLowerCase()}`
}

interface Segment {
  text: string
  hit: boolean
}

function segments(entry: LogEntry): Segment[] {
  const line = entry.message.split('\n')[0] ?? ''
  const term = store.filter.find
  if (!term.trim() || store.filter.findIsRegex) return [{ text: line, hit: false }]
  const hay = store.filter.findCaseSensitive ? line : line.toLowerCase()
  const needle = store.filter.findCaseSensitive ? term : term.toLowerCase()
  const out: Segment[] = []
  let pos = 0
  for (;;) {
    const idx = hay.indexOf(needle, pos)
    if (idx < 0) {
      out.push({ text: line.slice(pos), hit: false })
      break
    }
    if (idx > pos) out.push({ text: line.slice(pos, idx), hit: false })
    out.push({ text: line.slice(idx, idx + needle.length), hit: true })
    pos = idx + needle.length
  }
  return out
}
</script>

<template>
  <div class="table-head" :style="tableStyle">
    <div class="table-head-inner" :style="{ transform: `translateX(${-scrollLeft}px)` }">
      <span style="text-align:right">#</span>
      <span>级别</span>
      <span>时间</span>
      <span>PID</span>
      <span>TID</span>
      <span>包名</span>
      <span>Tag</span>
      <span>消息 · 左右滚动看全文</span>
    </div>
  </div>

  <div class="table-viewport">
  <div ref="viewport" class="table-body" :style="tableStyle" @scroll="onScroll">
    <div v-if="store.entries.length === 0" class="table-empty">
      <template v-if="store.loading">正在解析并筛选日志…</template>
      <template v-else-if="!store.fileInfo">
        尚未打开日志文件。点击右上角「打开日志文件」，或直接把文件拖进窗口。
      </template>
      <template v-else-if="store.deviceStream">
        实时抓取中，正在等待设备产生日志。在手机上操作一下，新日志会自动出现在这里。
      </template>
      <template v-else>当前筛选条件下没有匹配的日志。试试清空筛选或换一个模板。</template>
    </div>

    <div v-else class="table-spacer" :style="{ height: spacerHeight + 'px' }">
      <div class="table-rows" :style="{ transform: `translateY(${offsetY}px)` }">
        <div
          v-for="entry in visible"
          :key="entry.index"
          class="log-row"
          :class="[
            levelClass(entry.level),
            {
              selected: store.selected?.index === entry.index,
              hit: currentHitIndex === entry.index,
              unparsed: !entry.parseOk
            }
          ]"
          @click="store.selected = entry"
        >
          <span class="cell cell-index">{{ entry.index + 1 }}</span>
          <span class="badge-level">{{ entry.level }}</span>
          <span class="cell cell-time">{{ entry.timestamp || '—' }}</span>
          <span class="cell cell-pid">{{ entry.pid || '—' }}</span>
          <span class="cell cell-pid">{{ entry.tid || '—' }}</span>
          <span class="cell cell-pkg" :title="entry.package">{{ entry.package || '—' }}</span>
          <span class="cell cell-tag" :title="entry.tag">{{ entry.tag || '—' }}</span>
          <span class="cell cell-msg">
            <template v-for="(seg, i) in segments(entry)" :key="i">
              <mark v-if="seg.hit">{{ seg.text }}</mark>
              <template v-else>{{ seg.text }}</template>
            </template>
            <span v-if="entry.continuation > 0" class="cont">+{{ entry.continuation }} 行</span>
          </span>
        </div>
      </div>
    </div>
  </div>

  <!-- Outside the scrolling `.table-body`: a sticky overlay inside the same scroller gets
       painted under `.table-rows`' compositor layer in WKWebView, so the pill was intermittently
       hidden behind log lines. Absolute within the non-scrolling wrapper avoids that entirely. -->
  <div v-if="!follow && store.entries.length > 0" class="follow-jump">
    <button
      class="btn btn-sm"
      :disabled="jumping"
      :title="store.deviceStream
        ? '回到最新一条日志'
        : '跳到最新一条日志（先补齐未加载的分页）'"
      @click="jumpToLatest"
    >{{ jumping ? '定位中…' : '↓ 跳到最新' }}</button>
  </div>
  </div>
</template>
