<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue'
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog'
import { openJsonPanel, openProxyPanel, refreshProxyServer, store } from '../../stores/session'
import { toCurl } from '../../lib/curl'
import { errorMessage, ipc } from '../../lib/ipc'
import { reportClientFlow } from '../../lib/error-report'
import { formatMillis, timeMillis } from '../../lib/time'
import type {
  MitmStatus,
  NetworkCaptureStatus,
  NetworkPollResult,
  NetworkRequest,
  NetworkSessionInfo,
  ProbeReport,
  ProxyState
} from '../../types'

/**
 * The app already knows which device is active (`store.activeSerial`) — this tab never asks
 * for one, it only consumes the serial it is handed. `active` gates the (slow) probe, so
 * opening the log tab does not run `dumpsys` for nothing. The component stays mounted
 * (v-show) so switching tabs never interrupts a running capture.
 */
const props = defineProps<{ serial: string; active: boolean; connected: boolean }>()

const report = ref<ProbeReport | null>(null)
const probing = ref(false)
const busy = ref(false)
/** 哪个通道正在启动/停止，让各通道的按钮只在自己的操作期间显示忙碌文案。 */
const busyChannel = ref<'cdp' | 'proxy' | 'mitm' | ''>('')
const error = ref('')

/** `NetworkSessionInfo` plus the device the capture was started on, so a stale record can be matched to this tab. */
type CapturedInfo = NetworkSessionInfo & { serial: string }
/** WebView and native captures may run together and are merged into one request table. */
const captures = ref<CapturedInfo[]>([])
const statuses = ref<Record<string, NetworkCaptureStatus>>({})
/**
 * 后端状态确认已经不存在的会话（例如 App 重启后，内存里的 id 指向一条早已不在的记录）。
 * 这类采集不再算作"运行中"：否则 `running` 一直为真，「开始采集」按钮永远置灰，
 * 只能关掉整个日志页才能重来。按通道（`proxy` / `cdp` / `mitm`）汇总，行上的「已停止」用它。
 */
const staleSources = computed<Record<string, true>>(() => {
  const stale: Record<string, true> = {}
  for (const c of captures.value) {
    if (statuses.value[c.id]?.running === false) stale[c.source] = true
  }
  return stale
})
const requests = ref<NetworkRequest[]>([])
const fileMode = ref(false)
const selected = ref<NetworkRequest | null>(null)
/** 详情抽屉里的当前页签；切换请求时保持不动，方便连续比对多个响应。 */
const detailTab = ref<'request' | 'response'>('request')
/**
 * 头部默认收起哪一段：看返回值的人远多于看响应头的人，所以响应头默认收起；
 * 请求头是「这条请求到底带了什么」的第一手证据，保持展开。状态跟着人走，不随选中行重置。
 */
const requestHeadersOpen = ref(true)
const responseHeadersOpen = ref(false)
const curlCopied = ref(false)
let curlTimer: ReturnType<typeof setTimeout> | null = null
/** 正文复制按钮的短暂反馈：'request' | 'response' | ''。 */
const bodyCopied = ref('')
let bodyTimer: ReturnType<typeof setTimeout> | null = null

const proxyInput = ref('')
const proxyState = ref<ProxyState | null>(null)
const showAdvanced = ref(false)

/** 外部 MITM 的本机环境状态；由面板打开 / 启动时拉取，不进全局 store。 */
const mitmStatus = ref<MitmStatus | null>(null)
const mitmLoading = ref(false)

/**
 * The device that currently owns the proxy / CDP forward. The dialog can switch its picker
 * while a capture is live, so cleanup must target the device the work was started on, not
 * whatever `props.serial` happens to be at teardown time — restoring the wrong device leaves
 * the real one pointing at a dead port.
 */
const boundSerial = ref('')
const restoreTarget = computed(() => boundSerial.value || props.serial)

/** Empty for CONNECT rows (undecrypted tunnels), which hide the copy button. */
const curlText = computed(() => (selected.value ? toCurl(selected.value) : ''))

/** 详情面板的结束时刻：与瀑布条用同一套算法，避免两处口径不一致。 */
const selectedEndLabel = computed(() => {
  const span = selected.value ? requestSpan(selected.value) : null
  return span ? formatMillis(span.end) : '—'
})

let timer: ReturnType<typeof setInterval> | null = null
/** 清空表格时递增：清空之前发出、清空之后才返回的轮询结果必须丢弃，否则历史会被回填。 */
let clearEpoch = 0
/** 是否有一次 `pollAll` 还没返回。间隔 800ms 比一次慢轮询短，不拦住就会叠出乱序结果。 */
let polling = false

/**
 * 抓包流程快照。只记计数与状态，不记 URL / 正文；写入同一个有上限的诊断日志，
 * 用 source=capture 过滤即可只看流程。签名没变时最多 5 秒记一次，避免 800ms 轮询刷屏。
 */
function traceFlow(scope: string, message: string, detail: Record<string, unknown>): void {
  reportClientFlow(scope, message, JSON.stringify(detail))
}
const POLL_HEARTBEAT_MS = 30_000
let lastPollSignature = ''
let lastPollTraceAt = 0
let lastUiHadRows = false

const cdpSocket = computed(() => report.value?.evidence.devtools[0]?.socket ?? '')
/** 体检与两条通道的启动都要走 adb；adb 断开后这些操作只会失败，直接禁用并说明。 */
const canProbe = computed(() => !!props.serial && props.connected && !probing.value)
/** 只有后端仍认定在跑的通道才算运行中；失效会话不能把「开始采集」一直锁死。 */
const cdpRunning = computed(() =>
  captures.value.some(
    (c) => c.source === 'cdp' && !staleSources.value[c.source] && statuses.value[c.id]?.running
  )
)
const proxyRunning = computed(() =>
  captures.value.some(
    (c) => c.source === 'proxy' && !staleSources.value[c.source] && statuses.value[c.id]?.running
  )
)
const mitmRunning = computed(() =>
  captures.value.some(
    (c) => c.source === 'mitm' && !staleSources.value[c.source] && statuses.value[c.id]?.running
  )
)
const running = computed(() => cdpRunning.value || proxyRunning.value || mitmRunning.value)
const events = computed(() =>
  Object.values(statuses.value).reduce((sum, s) => sum + s.events, 0)
)
const targets = computed(() =>
  Object.values(statuses.value)
    .map((s) => s.target)
    .filter(Boolean)
    .join(' · ')
)
/**
 * 已绑定但没有识别出 IP 的原生采集：它的请求会归入未绑定来源（独立代理页），
 * 本页收不到。不提示的话，用户会以为抓包没生效。
 */
const proxyWithoutIp = computed(() =>
  captures.value
    .filter((c) => c.source === 'proxy' && !c.deviceIp && statuses.value[c.id]?.running)
    .map((c) => c.device)
)
const canStartCdp = computed(
  () => !!props.serial && props.connected && !!cdpSocket.value && !cdpRunning.value && !busy.value
)
/** 「代理」面板里是否已经在监听：原生采集只是往这个代理上绑定设备，不能自己拉起监听。 */
const proxyLive = computed(() => !!store.proxyServer?.running)
const canStartProxy = computed(
  () =>
    !!props.serial &&
    props.connected &&
    proxyLive.value &&
    !proxyRunning.value &&
    !busy.value &&
    !proxyState.value?.active &&
    !mitmRunning.value
)
/**
 * 外部 MITM 与内建原生采集抢同一个设备全局代理，必须互斥；
 * 但 mitmdump 未安装时按钮仍可点，好让 installHint 在点击后直接呈现（AC1）。
 */
const mitmStartEnabled = computed(
  () =>
    !!props.serial &&
    props.connected &&
    !busy.value &&
    !proxyRunning.value &&
    !proxyState.value?.active
)
/** 体检得到的两条 MITM 信任路线，诚实呈现「哪一条不满足」，不谎称可看明文。 */
const mitmTrustRoutes = computed(() =>
  (report.value?.routes ?? []).filter((route) => route.id === 'mitm-root' || route.id === 'mitm-debug')
)
/** 空表引导文案只提当前在跑的通道，否则只开原生采集的人会被 H5 的说法带偏。 */
const emptyHint = computed(() => {
  if (!running.value) {
    return fileMode.value && requests.value.length === 0
      ? '这份抓包文件里没有解析出请求。'
      : '暂无请求。可以开始 H5 / 原生接口采集，或导入一份 HAR / JSONL 抓包文件。'
  }
  if (mitmRunning.value && !cdpRunning.value && !proxyRunning.value) {
    return '等待外部 MITM 请求…（证书条件不满足时只能看到失败行）'
  }
  if (cdpRunning.value && proxyRunning.value) {
    return '等待设备请求…（在 App 里触发接口调用或打开 H5 页面）'
  }
  // 原生采集只覆盖走系统代理的请求：WebView 里的 H5 不走系统代理，而部分 App 只在
  // 启动时读取一次代理 —— 这两点最容易让人以为"抓包没生效"。
  return cdpRunning.value
    ? '等待 H5 请求…（在 App 里打开一个 WebView 页面）'
    : '等待原生请求…（触发登录 / 提交等原生接口；H5 页面内的请求请用「开始 H5 采集」，部分 App 需要重启后才读取新代理）'
})
/**
 * 体检时调试通道在、但一个页面都没有：H5 采集收不到数据，值得单独说明。
 * 页面一旦打开、请求开始进来，这条诊断就该让位给真实数据。
 */
const h5NoPage = computed(() => {
  const devtools = report.value?.evidence.devtools[0]
  return cdpRunning.value && requests.value.length === 0 && !!devtools && devtools.pages === 0
})
/**
 * 按钮置灰时说明「为什么现在不支持」，否则用户只能看到一个点不动的按钮。
 * 空串表示可以开始，不需要额外解释。
 */
const cdpStartHint = computed(() => {
  if (!props.serial) return '先选择设备'
  if (!props.connected) return '设备已断开，重连后才能开始新的采集'
  if (cdpSocket.value) return ''
  return '未检测到 WebView 调试通道：App 需开启 WebView 调试，或当前没有 WebView 进程'
})
const proxyStartHint = computed(() => {
  if (!props.serial) return '先选择设备'
  if (!props.connected) return '设备已断开，重连后才能开始新的采集'
  // 代理是独立功能：没开启时引导用户先去开，而不是替用户偷偷拉起一个监听。
  if (!proxyLive.value) return '请先在顶栏点「代理」并开启代理，再开始原生接口采集'
  if (proxyState.value?.active) return '设备上已有手动代理，先在下方还原再开始'
  if (mitmRunning.value) return '外部 MITM 采集正在使用设备代理，请先停止'
  return ''
})
const mitmStartHint = computed(() => {
  if (!props.serial) return '先选择设备'
  if (!props.connected) return '设备已断开，重连后才能开始新的采集'
  if (proxyRunning.value) return '内建原生采集正在使用设备代理，请先停止'
  if (proxyState.value?.active) return '设备上已有手动代理，先在下方清空再开始'
  if (mitmStatus.value && !mitmStatus.value.available) return mitmStatus.value.installHint
  if (!mitmStatus.value) return '正在检测内置 mitmdump…'
  return ''
})

function formatSize(bytes: number): string {
  if (bytes <= 0) return '—'
  if (bytes < 1024) return `${bytes} B`
  return `${(bytes / 1024).toFixed(1)} KB`
}

function statusText(row: NetworkRequest): string {
  return String(row.status || row.error || row.statusText || '—')
}

function statusClass(row: NetworkRequest): string {
  if (row.error) return 'net-fail'
  if (row.method === 'CONNECT' && row.status === 0) return 'net-tunnel'
  if (row.status >= 400) return 'net-error'
  if (row.status >= 300) return 'net-redirect'
  return 'net-ok'
}

function sourceLabel(row: NetworkRequest): string {
  if (row.source === 'cdp') return 'H5'
  if (row.source === 'proxy') return '原生'
  if (row.source === 'mitm') return 'MITM'
  // The capture that produced this row is no longer live: after the last channel stops,
  // the table keeps showing what was captured and every row honestly reads "已停止".
  if (row.source && staleSources.value[row.source]) return '已停止'
  return '文件'
}

// ---------- 时间轴：请求按「开始 → 结束」的耗时区间排布，拖拽选区间过滤 ----------

interface RequestSpan {
  row: NetworkRequest
  start: number
  end: number
}

/** 一条请求占用的时间区间：开始取 timeKey，结束 = 开始 + 耗时（未收到响应时是一个点）。 */
function requestSpan(row: NetworkRequest): RequestSpan | null {
  const start = timeMillis(row.timeKey)
  if (start === null) return null
  return { row, start, end: start + Math.max(0, row.durationMs || 0) }
}

const spans = computed<RequestSpan[]>(() =>
  requests.value.map(requestSpan).filter((item): item is RequestSpan => item !== null)
)

/** 轴的跨度覆盖全部请求的开始与结束，过滤只改变表格，不压缩轴本身。 */
const timeBounds = computed(() => {
  const values = spans.value
  if (values.length === 0) return null
  const start = Math.min(...values.map((item) => item.start))
  const end = Math.max(...values.map((item) => item.end))
  // 全是零耗时的瞬间请求时给一个最小跨度，否则所有条会叠在最左侧。
  return { start, end: end > start ? end : start + 1000 }
})

/** 超过这个泳道数就复用最早结束的泳道，避免并发请求把轴撑得过高。 */
const MAX_TIMELINE_LANES = 6

/**
 * 瀑布条：left 是开始时刻，width 是耗时；按开始时刻贪心分配泳道，
 * 让同一时刻并发的请求各占一行，而不是糊成一根。
 */
const bars = computed(() => {
  const bounds = timeBounds.value
  if (!bounds) return []
  const span = bounds.end - bounds.start
  const laneEnds: number[] = []
  return [...spans.value]
    .sort((a, b) => a.start - b.start || a.end - b.end)
    .map(({ row, start, end }) => {
      let lane = laneEnds.findIndex((laneEnd) => laneEnd <= start)
      if (lane === -1) {
        if (laneEnds.length < MAX_TIMELINE_LANES) {
          lane = laneEnds.length
          laneEnds.push(end)
        } else {
          lane = laneEnds.indexOf(Math.min(...laneEnds))
          laneEnds[lane] = end
        }
      } else {
        laneEnds[lane] = end
      }
      return {
        row,
        lane,
        left: ((start - bounds.start) / span) * 100,
        width: ((end - start) / span) * 100,
        title: `${row.method} ${row.url}\n${sourceLabel(row)} · ${formatMillis(start)} → ${formatMillis(end)} · 耗时 ${row.durationMs} ms`
      }
    })
})

const timelineHeight = computed(() => {
  const lanes = bars.value.reduce((max, bar) => Math.max(max, bar.lane + 1), 0)
  return Math.max(26, lanes * 8 + 10)
})

/** 拖拽选中的时间区间（毫秒）；null 表示不按时间过滤。 */
const range = ref<{ start: number; end: number } | null>(null)

/** 关键字一次匹配 URL、域名与方法：粘贴完整 URL 或只输域名都能定位。 */
const keyword = ref('')
const methodFilter = ref('')
const statusFilter = ref('')
const slowOnly = ref(false)
const slowThresholdMs = 1000

/** 方法下拉只列当前数据里出现过的，避免给一堆永远为空的选项。 */
const methods = computed(() => {
  const seen = new Set<string>()
  for (const row of requests.value) {
    if (row.method) seen.add(row.method.toUpperCase())
  }
  return [...seen].sort()
})

const hasFilters = computed(
  () => !!(keyword.value.trim() || methodFilter.value || statusFilter.value || slowOnly.value)
)

function matchesFilters(row: NetworkRequest): boolean {
  const picked = range.value
  if (picked) {
    // 轴上的条表示「开始 → 结束」，圈选按区间重叠命中，而不是只看开始时刻。
    const span = requestSpan(row)
    if (!span || span.end < picked.start || span.start > picked.end) return false
  }
  const text = keyword.value.trim().toLowerCase()
  if (text && !`${row.url} ${row.host} ${row.method}`.toLowerCase().includes(text)) return false
  if (methodFilter.value && row.method.toUpperCase() !== methodFilter.value) return false
  switch (statusFilter.value) {
    case '2xx':
      if (row.status < 200 || row.status >= 300) return false
      break
    case '3xx':
      if (row.status < 300 || row.status >= 400) return false
      break
    case '4xx':
      if (row.status < 400 || row.status >= 500) return false
      break
    case '5xx':
      if (row.status < 500) return false
      break
    case 'fail':
      if (!row.error) return false
      break
  }
  if (slowOnly.value && row.durationMs < slowThresholdMs) return false
  return true
}

/** 表格里真正展示的行：时间轴区间与筛选条件在这里一次收敛。 */
const filteredRequests = computed(() => {
  if (!range.value && !hasFilters.value) return requests.value
  return requests.value.filter(matchesFilters)
})

// ---------- 列表 ↔ 时间轴联动 ----------

/** 行身份：source + index，表格行、瀑布条、选中态共用同一个键。 */
function rowKey(row: NetworkRequest): string {
  return `${row.source}-${row.index}`
}

/** 鼠标悬停在哪一行（或哪根条）上：两侧同时亮起，方便对位。 */
const hoveredRowKey = ref('')

const selectedKey = computed(() => (selected.value ? rowKey(selected.value) : ''))

/** 点时间轴上的条 = 选中该行，并把它滚到表格可见处，避免「选中了却找不到」。 */
function pickRow(row: NetworkRequest): void {
  selected.value = row
  followLatest.value = false
  void nextTick(() => {
    const el = tableWrap.value?.querySelector<HTMLElement>(`[data-row-key="${rowKey(row)}"]`)
    el?.scrollIntoView({ block: 'nearest' })
  })
}

function clearFilters(): void {
  keyword.value = ''
  methodFilter.value = ''
  statusFilter.value = ''
  slowOnly.value = false
}

/** 同时清掉区间与筛选，并恢复跟随：用在「清除筛选」和换采集通道时。 */
function resetView(): void {
  range.value = null
  clearFilters()
  followLatest.value = true
  stickToBottom()
}

const tableEmptyHint = computed(() => {
  if (requests.value.length === 0) return emptyHint.value
  if (hasFilters.value) return '没有符合筛选条件的请求。'
  return '此时间区间内没有请求。'
})

/** 过滤生效时同时给出「命中 / 总数」，避免误以为请求丢了。 */
const countLabel = computed(() =>
  filteredRequests.value.length === requests.value.length
    ? `${requests.value.length} 条请求`
    : `${filteredRequests.value.length} / ${requests.value.length} 条请求`
)

/** 实时跟踪：停在底部时新请求自动入镜；用户向上翻看历史时暂停，滚回底部自动恢复。 */
const followLatest = ref(true)
const tableWrap = ref<HTMLElement | null>(null)

function stickToBottom(): void {
  const el = tableWrap.value
  if (!el || !followLatest.value) return
  void nextTick(() => {
    el.scrollTop = el.scrollHeight
  })
}

function onTableScroll(): void {
  const el = tableWrap.value
  if (!el) return
  followLatest.value = el.scrollHeight - el.scrollTop - el.clientHeight < 8
}

watch(filteredRequests, stickToBottom)

function toggleFollow(): void {
  followLatest.value = !followLatest.value
  if (followLatest.value) stickToBottom()
}

/** 拖拽状态用 0–1 的轴比例保存，指针事件换算与渲染都只依赖百分比。 */
const strip = ref<HTMLElement | null>(null)
const dragFrom = ref<number | null>(null)
const dragTo = ref<number | null>(null)
/** 按下时落在哪根条上：几乎没拖动的「点击」用它把条和表格行对上。 */
let dragTarget: HTMLElement | null = null

function ratioAt(event: PointerEvent): number | null {
  const el = strip.value
  if (!el) return null
  const rect = el.getBoundingClientRect()
  if (rect.width <= 0) return null
  return Math.min(1, Math.max(0, (event.clientX - rect.left) / rect.width))
}

function onStripDown(event: PointerEvent): void {
  if (!timeBounds.value) return
  const ratio = ratioAt(event)
  if (ratio === null) return
  dragTarget = (event.target as HTMLElement | null)?.closest<HTMLElement>('.net-bar') ?? null
  ;(event.currentTarget as HTMLElement).setPointerCapture(event.pointerId)
  dragFrom.value = ratio
  dragTo.value = ratio
}

function onStripMove(event: PointerEvent): void {
  if (dragFrom.value === null) return
  dragTo.value = ratioAt(event)
}

function onStripUp(): void {
  const from = dragFrom.value
  const to = dragTo.value
  const bounds = timeBounds.value
  const hitBar = dragTarget
  dragFrom.value = null
  dragTo.value = null
  dragTarget = null
  if (from === null || to === null || !bounds) return
  // 点一下（几乎没拖动）：点在条上 = 选中该行，点空白 = 清除区间。
  const width = strip.value?.getBoundingClientRect().width ?? 0
  if (Math.abs(to - from) * width < 6) {
    const key = hitBar?.dataset.rowKey
    const row = key ? requests.value.find((item) => rowKey(item) === key) : null
    if (row) pickRow(row)
    else clearRange()
    return
  }
  const span = bounds.end - bounds.start
  range.value = {
    start: Math.round(bounds.start + Math.min(from, to) * span),
    end: Math.round(bounds.start + Math.max(from, to) * span)
  }
  // 看某一段历史时不该被新请求拽走。
  followLatest.value = false
}

function clearRange(): void {
  range.value = null
  followLatest.value = true
  stickToBottom()
}

const selectedBand = computed(() => {
  const bounds = timeBounds.value
  const picked = range.value
  if (!bounds || !picked) return null
  const span = bounds.end - bounds.start
  return {
    left: ((picked.start - bounds.start) / span) * 100,
    width: ((picked.end - picked.start) / span) * 100
  }
})

const dragBand = computed(() => {
  if (dragFrom.value === null || dragTo.value === null) return null
  const from = Math.min(dragFrom.value, dragTo.value) * 100
  const to = Math.max(dragFrom.value, dragTo.value) * 100
  return { left: from, width: to - from }
})

/** Re-running the probe is manual (it is slow), but switching devices invalidates it. */
async function runProbe(): Promise<void> {
  if (!canProbe.value) return
  probing.value = true
  error.value = ''
  report.value = null
  try {
    // A full dumpsys per package is slow; two dozen covers the apps people actually debug.
    const packages = await ipc.listCapturePackages(props.serial)
    report.value = await ipc.probeNetworkCapture(props.serial, packages.slice(0, 24))
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    probing.value = false
  }
}

function stopPolling(): void {
  if (timer !== null) {
    clearInterval(timer)
    timer = null
  }
}

/** Poll every live capture and merge by wall-clock key, so H5 and native traffic line up. */
async function pollAll(): Promise<void> {
  if (captures.value.length === 0 || fileMode.value) {
    stopPolling()
    return
  }
  // One poll at a time. A connection refused by a device that has been unplugged can take
  // longer than the 800ms cadence, and overlapping polls would then resolve out of order
  // and let an older snapshot overwrite a newer one.
  if (polling) return
  polling = true
  const epoch = clearEpoch
  let settled: PromiseSettledResult<NetworkPollResult>[]
  try {
    // 外部 MITM 的明文在停止时一次性回流，采集期间没有增量缓冲可 poll。
    // 走 queryNetworkRequests 取同一张会话表的快照，合并逻辑仍只有下面这一份。
    const pending: Promise<NetworkPollResult>[] = captures.value.map((c) => {
      if (c.source !== 'mitm') return ipc.pollNetworkCapture(c.id)
      return ipc.queryNetworkRequests(c.id).then((rows) => ({
        id: c.id,
        requests: rows,
        added: rows.length,
        status: {
          sessionId: c.id,
          running: statuses.value[c.id]?.running ?? false,
          entryCount: rows.length,
          events: 0,
          target: c.label,
          error: ''
        }
      }))
    })
    settled = await Promise.allSettled(pending)
  } finally {
    polling = false
  }
  // A poll that started before the table was cleared still carries the old history.
  if (epoch !== clearEpoch) return
  const next = { ...statuses.value }
  const merged: NetworkRequest[] = []
  const pollErrors: string[] = []
  let ok = 0
  settled.forEach((result, i) => {
    if (result.status !== 'fulfilled') {
      const id = captures.value[i]?.id ?? ''
      const reason = errorMessage(result.reason)
      pollErrors.push(reason)
      traceFlow('capture.ui.poll.error', '轮询采集失败', { id, error: reason })
      return
    }
    ok += 1
    next[result.value.id] = result.value.status
    merged.push(...result.value.requests)
  })
  statuses.value = next
  merged.sort((a, b) =>
    (a.timeKey || '99:99:99.999').localeCompare(b.timeKey || '99:99:99.999')
  )
  requests.value = merged
  // UI-side half of the trail: compare what the backend claims with what the table can
  // actually render. The wording names the boundary, so a screenshot-free report is enough.
  const snapshots = Object.values(next)
  const backendRows = snapshots.reduce((sum, s) => sum + s.entryCount, 0)
  const backendEvents = snapshots.reduce((sum, s) => sum + s.events, 0)
  const anyRunning = snapshots.some((s) => s.running)
  const errors = snapshots.map((s) => s.error).filter(Boolean)
  const visible = filteredRequests.value.length
  // Counts change on every row; using them in the signature would write one record per
  // request. Log state transitions instead, plus a 30s heartbeat that refreshes detail.
  const signature = [
    anyRunning,
    errors.join('|'),
    backendRows > 0,
    merged.length > 0,
    visible > 0
  ].join('/')
  let checkpoint = '轮询快照'
  if (backendRows > 0 && merged.length === 0) checkpoint = '⚠ 后端已有请求，UI 未收到'
  else if (merged.length > 0 && visible === 0) checkpoint = '⚠ 请求被筛选或时间区间隐藏'
  else if (backendEvents > 0 && backendRows === 0) checkpoint = '⚠ 有抓包事件，但还没有完整请求'
  else if (merged.length > 0 && !lastUiHadRows) checkpoint = 'UI 已收到请求'
  const traceAt = Date.now()
  if (
    signature !== lastPollSignature ||
    (anyRunning && traceAt - lastPollTraceAt >= POLL_HEARTBEAT_MS)
  ) {
    lastPollSignature = signature
    lastPollTraceAt = traceAt
    lastUiHadRows = merged.length > 0
    traceFlow('capture.ui.poll', checkpoint, {
      captures: captures.value.length,
      backendRows,
      backendEvents,
      received: merged.length,
      visible,
      running: anyRunning,
      fileMode: fileMode.value,
      filtered: hasFilters.value || !!range.value,
      errors
    })
  }
  // The drawer holds the object from a previous poll: once the request completes, swap in
  // the fresh copy or the response body would never appear while it is being watched.
  const picked = selected.value
  if (picked) {
    const fresh = merged.find(
      (row) => row.source === picked.source && row.index === picked.index
    )
    if (fresh) selected.value = fresh
  }
  // Stop only when a poll actually reached the backend and it says every channel finished.
  // Timing out once (`ok === 0`) must NOT stop the loop: the capture keeps running in Rust
  // and nothing restarted the timer, so the table stayed frozen at whatever it held while
  // requests kept arriving. `watch` on `captures` re-arms the loop if it is ever stopped
  // while a capture is still live.
  if (ok > 0 && Object.values(next).every((s) => !s.running)) {
    stopPolling()
    // Each channel's own line below the toolbar already says "已停止"; just drop the
    // transient retry banner so a finished capture does not look broken.
    if (pollErrors.length === 0) error.value = ''
    return
  }
  // Still capturing: keep retrying, but never silently. A device that dropped off the
  // network (connection refused / timed out) must show up as text, not as a frozen table.
  if (ok === 0 && pollErrors.length > 0) {
    error.value = `读取采集结果失败，正在重试：${pollErrors.join('；')}`
  }
}

/** 停止外部 MITM 时把回流的整批请求并入表格，键与轮询结果一致，不会重复。 */
function upsertRows(rows: NetworkRequest[]): void {
  if (rows.length === 0) return
  const byKey = new Map(requests.value.map((row) => [`${row.source}-${row.index}`, row]))
  for (const row of rows) byKey.set(`${row.source}-${row.index}`, row)
  requests.value = [...byKey.values()].sort((a, b) =>
    (a.timeKey || '99:99:99.999').localeCompare(b.timeKey || '99:99:99.999')
  )
}

async function refreshMitmStatus(): Promise<void> {
  mitmLoading.value = true
  try {
    mitmStatus.value = await ipc.mitmStatus()
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    mitmLoading.value = false
  }
}

function beginLive(info: NetworkSessionInfo): void {
  if (fileMode.value || captures.value.length === 0) {
    requests.value = []
    selected.value = null
    resetView()
  }
  fileMode.value = false
  captures.value = [...captures.value, { ...info, serial: props.serial }]
  statuses.value = {
    ...statuses.value,
    [info.id]: {
      sessionId: info.id,
      running: true,
      entryCount: 0,
      events: 0,
      target: '',
      error: ''
    }
  }
  ensurePolling()
  traceFlow('capture.ui.start', '开始接收采集', {
    id: info.id,
    source: info.source,
    serial: info.device,
    total: captures.value.length
  })
}

/** 开启（或重新拉起）轮询。开会话和恢复轮询是两件事，这里只管后者。 */
function ensurePolling(): void {
  if (timer === null && captures.value.length > 0 && !fileMode.value) {
    timer = setInterval(() => void pollAll(), 800)
  }
}

/**
 * 轮询是 UI 唯一的取数通道：后端采集还在跑，但定时器一旦被停掉，表格就永远停在停掉
 * 那一刻，之后抓到的请求一条都不会再出现——看起来和"抓不到包"一模一样。
 * 这里保证只要还有采集会话，轮询就在跑；停轮询只应发生在没有会话或采集确实结束之后。
 */
watch(
  () => [captures.value.length, fileMode.value] as const,
  () => {
    if (timer !== null || captures.value.length === 0 || fileMode.value) return
    traceFlow('capture.ui.poll', '轮询意外停止，已恢复', {
      captures: captures.value.length,
      rows: requests.value.length
    })
    ensurePolling()
  }
)

/**
 * Starting the first channel (or restarting after a stop) begins a fresh table. Starting
 * a second channel while one is live keeps both, which is the point of merging them.
 */
async function prepareLive(): Promise<void> {
  if (!running.value) {
    await closeAll()
    requests.value = []
    selected.value = null
    resetView()
  } else {
    // 面板切到另一台设备时，上一台留下的失效会话还挂在 captures 里；后端已经不认它，
    // 但同通道的检查会把它当成"运行中"而拒绝启动。清掉它再开新采集。
    const orphans = captures.value.filter(
      (c) => staleSources.value[c.source] && c.serial !== props.serial
    )
    if (orphans.length > 0) {
      captures.value = captures.value.filter((c) => !orphans.includes(c))
      const nextStatuses = { ...statuses.value }
      for (const c of orphans) {
        delete nextStatuses[c.id]
        const cleanup = c.source === 'mitm' ? ipc.stopMitmCapture(c.id) : ipc.closeNetworkCapture(c.id)
        void cleanup.catch(() => {})
      }
      statuses.value = nextStatuses
      traceFlow('capture.ui.close', '清理失效采集会话', { count: orphans.length })
    }
  }
  fileMode.value = false
  boundSerial.value = props.serial
}

async function startCdp(): Promise<void> {
  if (!canStartCdp.value) return
  busy.value = true
  busyChannel.value = 'cdp'
  error.value = ''
  try {
    await prepareLive()
    beginLive(await ipc.startCdpCapture({ serial: props.serial, socket: cdpSocket.value, port: 0 }))
  } catch (e) {
    error.value = errorMessage(e)
    traceFlow('capture.ui.start', '启动 H5 采集失败', { serial: props.serial, error: error.value })
  } finally {
    busy.value = false
    busyChannel.value = ''
  }
}

async function startProxy(): Promise<void> {
  if (!canStartProxy.value) return
  busy.value = true
  busyChannel.value = 'proxy'
  error.value = ''
  try {
    await prepareLive()
    const info = await ipc.startProxyCapture({ serial: props.serial, port: 0 })
    beginLive(info)
    traceFlow('capture.ui.start', '已提示重启被测 App', {
      id: info.id,
      reason: '运行中的进程不继承新代理，已有连接也会复用直连'
    })
  } catch (e) {
    error.value = errorMessage(e)
    traceFlow('capture.ui.start', '启动原生采集失败', { serial: props.serial, error: error.value })
  } finally {
    busy.value = false
    busyChannel.value = ''
  }
}

/** 每个通道的开始/停止在同一个按钮上切换；停掉一个不影响另一个。 */
async function stopSource(source: 'cdp' | 'proxy'): Promise<void> {
  const target = captures.value.filter((c) => c.source === source)
  if (target.length === 0) return
  busy.value = true
  busyChannel.value = source
  const failures: string[] = []
  try {
    for (const c of target) {
      try {
        await ipc.stopNetworkCapture(c.id)
      } catch (e) {
        // The app-level cleanup still runs on window close, but the user must know the
        // device may still point at the now-closed proxy and can use the manual restore.
        failures.push(errorMessage(e))
      }
    }
    const next = { ...statuses.value }
    for (const c of target) {
      const status = next[c.id]
      if (status) next[c.id] = { ...status, running: false }
    }
    statuses.value = next
    traceFlow('capture.ui.stop', '停止采集通道', {
      source,
      stopped: target.length,
      rows: requests.value.length,
      failures: failures.length
    })
    if (Object.values(next).every((s) => !s.running)) stopPolling()
    if (failures.length > 0) {
      const channel = source === 'proxy' ? '原生采集' : 'H5 采集'
      error.value = `停止${channel}时未能完成清理：${failures.join('；')}。可在设备代理区域检查并手动恢复。`
    }
  } finally {
    busy.value = false
    busyChannel.value = ''
  }
}

async function startMitm(): Promise<void> {
  // 内置 mitmdump 资源缺失时按钮仍可点：把 installHint 直接显示出来，让用户知道下一步做什么。
  if (mitmStatus.value && !mitmStatus.value.available && mitmStartEnabled.value) {
    error.value = mitmStatus.value.installHint
    return
  }
  if (!mitmStartEnabled.value) return
  busy.value = true
  busyChannel.value = 'mitm'
  error.value = ''
  try {
    await prepareLive()
    beginLive(await ipc.startMitmCapture({ serial: props.serial, port: 0 }))
    await refreshMitmStatus()
  } catch (e) {
    error.value = errorMessage(e)
    void refreshMitmStatus()
  } finally {
    busy.value = false
    busyChannel.value = ''
  }
}

async function stopMitm(): Promise<void> {
  const targets = captures.value.filter((c) => c.source === 'mitm')
  if (targets.length === 0) return
  busy.value = true
  busyChannel.value = 'mitm'
  const failures: string[] = []
  try {
    for (const c of targets) {
      try {
        const result = await ipc.stopMitmCapture(c.id)
        upsertRows(result.requests)
        statuses.value = { ...statuses.value, [c.id]: result.status }
      } catch (e) {
        // 解析失败时后端保留临时 JSONL 并把路径写进错误，原文展示给用户。
        failures.push(errorMessage(e))
        const current = statuses.value[c.id]
        if (current) statuses.value = { ...statuses.value, [c.id]: { ...current, running: false } }
      }
    }
    if (Object.values(statuses.value).every((s) => !s.running)) stopPolling()
    await refreshMitmStatus()
    if (failures.length > 0) {
      error.value = `停止外部 MITM 采集失败：${failures.join('；')}`
      traceFlow('capture.ui.stop', '外部 MITM 回流失败', { failures: failures.length })
    }
  } finally {
    busy.value = false
    busyChannel.value = ''
  }
}

async function exportCa(): Promise<void> {
  error.value = ''
  try {
    const dest = await saveDialog({
      title: '保存 mitmproxy CA 证书',
      defaultPath: 'mitmproxy-ca-cert.pem',
      filters: [{ name: '证书文件', extensions: ['pem', 'crt', 'cer'] }]
    })
    if (!dest) return
    await ipc.exportMitmCa(dest)
  } catch (e) {
    error.value = errorMessage(e)
  }
}

async function closeAll(): Promise<void> {
  stopPolling()
  const failures: string[] = []
  for (const c of captures.value) {
    try {
      // mitm 会话在后端另有进程托管，必须走 stop 才会撤代理 / 杀进程 / 删临时文件。
      if (c.source === 'mitm') await ipc.stopMitmCapture(c.id)
      else await ipc.closeNetworkCapture(c.id)
    } catch (e) {
      // Best effort; ProxyGuard::drop is the final safety net.
      failures.push(errorMessage(e))
    }
  }
  captures.value = []
  statuses.value = {}
  traceFlow('capture.ui.close', '关闭采集会话', {
    rows: requests.value.length,
    failures: failures.length
  })
  if (failures.length > 0) {
    error.value = `关闭采集时未能清空设备代理：${failures.join('；')}。可在设备代理区域手动清空。`
  }
}

async function pickCaptureFile(): Promise<void> {
  error.value = ''
  try {
    const picked = await openDialog({
      multiple: false,
      directory: false,
      title: '选择 HAR / JSONL 抓包文件',
      filters: [{ name: '抓包文件', extensions: ['har', 'json', 'jsonl', 'log', 'txt'] }]
    })
    if (typeof picked !== 'string' || picked.length === 0) return
    await closeAll()
    const info = await ipc.importNetworkCapture(picked)
    requests.value = await ipc.queryNetworkRequests(info.id)
    traceFlow('capture.file', '导入抓包文件', { id: info.id, rows: requests.value.length })
    fileMode.value = true
    selected.value = null
    resetView()
  } catch (e) {
    error.value = errorMessage(e)
  }
}

/**
 * 清空表格：先清界面再清后端会话缓冲，清空后只显示新进来的请求。
 * 采集（监听线程 / 设备代理）不受影响，所以不需要停下来再重开。
 */
async function clearRequests(): Promise<void> {
  if (requests.value.length === 0) return
  clearEpoch += 1
  const removed = requests.value.length
  requests.value = []
  selected.value = null
  resetView()
  traceFlow('capture.ui.clear', '清空请求列表', { removed, fileMode: fileMode.value })
  if (fileMode.value) return
  const settled = await Promise.allSettled(
    captures.value.map((c) => ipc.clearNetworkCapture(c.id))
  )
  const failed = settled.find((result) => result.status === 'rejected')
  if (failed?.status === 'rejected') {
    error.value = `清空请求失败：${errorMessage(failed.reason)}`
  }
}

async function configureProxy(): Promise<void> {
  error.value = ''
  try {
    proxyState.value = await ipc.configureDeviceProxy(props.serial, proxyInput.value)
    if (proxyState.value?.active) boundSerial.value = props.serial
  } catch (e) {
    error.value = errorMessage(e)
  }
}

async function restoreProxy(): Promise<void> {
  error.value = ''
  try {
    proxyState.value = await ipc.restoreDeviceProxy(restoreTarget.value)
    if (!proxyState.value?.active) boundSerial.value = ''
  } catch (e) {
    error.value = errorMessage(e)
  }
}

async function copyCurl(): Promise<void> {
  const text = curlText.value
  if (!text) return
  try {
    await navigator.clipboard.writeText(text)
    curlCopied.value = true
    if (curlTimer) clearTimeout(curlTimer)
    curlTimer = setTimeout(() => (curlCopied.value = false), 1600)
  } catch {
    error.value = '复制失败，请手动选中请求详情文本'
  }
}

/** 一键复制请求体 / 响应体原文。 */
async function copyBody(which: 'request' | 'response'): Promise<void> {
  const text = which === 'request' ? selected.value?.requestBody : selected.value?.responseBody
  if (!text) return
  try {
    await navigator.clipboard.writeText(text)
    bodyCopied.value = which
    if (bodyTimer) clearTimeout(bodyTimer)
    bodyTimer = setTimeout(() => (bodyCopied.value = ''), 1600)
  } catch {
    error.value = '复制失败，请手动选中文本'
  }
}

/**
 * Called by the device dialog before it closes: stop both channels and give the device its
 * proxy back. Kept separate from `onBeforeUnmount` so the dialog can await it and show the
 * result, while a hard unmount still tries the same cleanup.
 */
async function shutdown(): Promise<void> {
  // Do not leave a CDP forward, a LAN listener or a global proxy behind a closed dialog.
  await closeAll()
  // Nothing was ever applied on this device: skip the restore entirely rather than run
  // `settings` writes against a device this tab never touched.
  const target = boundSerial.value || (proxyState.value?.active ? props.serial : '')
  boundSerial.value = ''
  if (!target) return
  try {
    proxyState.value = await ipc.restoreDeviceProxy(target)
  } catch {
    // ProxyGuard::drop is the final safety net.
  }
}

/**
 * Only probe while this tab is visible: the probe runs `dumpsys` on two dozen packages and
 * can take seconds, which would otherwise be paid the moment the dialog opens on the log tab.
 * Re-probing on device switch is required — a stale report would offer buttons for another
 * device's sockets.
 */
watch(
  () => [props.serial, props.active, props.connected] as const,
  async ([serial, active, connected], previous) => {
    if (!active) return
    // 切到抓包工具时确认代理 / mitmdump 状态：两者都可能在别处刚变化。
    void refreshProxyServer()
    void refreshMitmStatus()
    if (!serial) {
      report.value = null
      return
    }
    const changed = previous?.[0] !== serial
    if (changed) {
      // Everything below belongs to the device we just left.
      report.value = null
      error.value = ''
      proxyState.value = null
      mitmStatus.value = null
      void refreshMitmStatus()
      // The open detail panel shows a request from the previous device.
      selected.value = null
    }
    // No adb → the probe (dumpsys) cannot run. Keep the last report if one exists: it was
    // taken while the device was attached and is still the best information we have.
    if (!connected) return
    // Re-attached after being disconnected: the old report may be stale, probe again.
    const reconnected = previous?.[2] === false && connected === true
    if (report.value && !changed && !reconnected) return
    await runProbe()
  },
  { immediate: true }
)

onBeforeUnmount(() => {
  stopPolling()
  if (curlTimer) clearTimeout(curlTimer)
  if (bodyTimer) clearTimeout(bodyTimer)
  // The component can be unmounted without going through shutdown() (window close,
  // store reset). Best effort only: an IPC may not get out while the webview is
  // being torn down. The Rust CloseRequested/Exit hooks and the proxy journal are
  // the real guarantee that the device is never left pointing at a dead port.
  const target = boundSerial.value || (proxyState.value?.active ? props.serial : '')
  void closeAll()
  if (target) void ipc.restoreDeviceProxy(target).catch(() => {})
})

defineExpose({ shutdown, isCapturing: running })

</script>

<template>
  <div class="device-tab-body net-body">
    <div class="net-main">
      <div class="net-toolbar">
        <!-- 用户只关心能不能采到：环境一行带过，采集路线的推理论证留在技术方案里 -->
        <span v-if="report" class="muted mono">
          Android {{ report.evidence.androidRelease }} / SDK {{ report.evidence.sdk }} ·
          {{ report.evidence.buildType }} ·
          {{ report.evidence.rootShell ? '有 root' : '无 root' }}
        </span>
        <span v-else-if="!connected" class="muted">设备已断开，无法读取环境；重新连接后会自动体检。</span>
        <span v-else class="muted">正在读取设备环境，用来判断两条采集通道是否可用。</span>
        <div class="spacer" />
        <button class="btn btn-sm" :disabled="!canProbe || busy" @click="runProbe">
          {{ probing ? '体检中…' : report ? '重新体检' : '运行环境体检' }}
        </button>
      </div>

      <p v-if="!serial" class="empty-hint warn">
        先在设备选择器里选一台已授权的设备，再回来体检并开始采集。
      </p>

      <template v-else>

        <!-- 代理自愈是异常状态，任何时候都要露出来，不能藏在折叠里 -->
        <p v-if="report?.healedProxy" class="probe-healed">
          已自动修复设备代理：{{ report.healedProxy }}
        </p>

        <!-- 采集控制：WebView 与原生可同时开，请求合并到同一张表 -->
        <div class="net-controls">
          <!-- 两个通道各自在同一个按钮上切换开始/停止；原生是高频主路径，未运行时保持 primary -->
          <button
            v-if="proxyRunning"
            class="btn btn-sm btn-danger-ghost"
            :disabled="busy"
            title="停止原生接口采集并将设备代理清空为直连"
            @click="stopSource('proxy')"
          >
            {{ busyChannel === 'proxy' ? '停止中…' : '停止原生采集' }}
          </button>
          <button
            v-else
            class="btn btn-primary btn-sm"
            :disabled="!canStartProxy"
            :title="proxyStartHint || undefined"
            @click="startProxy"
          >
            {{ busyChannel === 'proxy' ? '连接中…' : '开始原生接口采集' }}
          </button>
          <button
            v-if="cdpRunning"
            class="btn btn-sm btn-danger-ghost"
            :disabled="busy"
            title="停止 H5 采集"
            @click="stopSource('cdp')"
          >
            {{ busyChannel === 'cdp' ? '停止中…' : '停止 H5 采集' }}
          </button>
          <button
            v-else
            class="btn btn-sm"
            :disabled="!canStartCdp"
            :title="cdpStartHint || undefined"
            @click="startCdp"
          >
            {{ busyChannel === 'cdp' ? '连接中…' : '开始 H5 采集' }}
          </button>
          <button class="btn btn-sm" @click="pickCaptureFile">导入 HAR / JSONL</button>
          <div class="spacer" />
          <span v-if="running" class="live-hint">
            <span class="live-dot" />采集中 · {{ events }} 个事件
          </span>
          <span class="muted">{{ countLabel }}</span>
        </div>

        <!-- 未开启代理时，与其让按钮置灰，不如直接给一个能点的引导按钮 -->
        <p v-if="!proxyLive && !proxyRunning" class="net-start-hint">
          原生接口采集需要先用代理抓包。请先
          <button class="btn btn-sm btn-primary" @click="openProxyPanel">开启代理</button>
          ，再回来开始原生接口采集；开启后设备会连接到代理显示的那个地址。
        </p>

        <!-- 原生代理只影响新进程：已运行的 App 继续直连，是"开启后仍看不到"的常见原因 -->
        <p v-if="proxyRunning" class="net-start-hint">
          原生采集已开启。如果被测 App 在此之前已经在运行，请<b>完全退出并重新打开它</b>；
          已运行的进程不会继承新代理，继续请求仍会直连。
        </p>

        <!-- 用户只关心能力边界：每条通道一句话说清支持什么、不支持什么 -->
        <ul class="net-capability">
          <li>
            <b>原生接口</b>（内建代理）：支持 HTTP 明文全文；不支持 HTTPS 解密，
            只能拿到域名、SNI、耗时与字节数。采集结束会把设备代理清空为直连。
          </li>
          <li>
            <b>H5 采集</b>（WebView CDP）：支持 WebView 内的 HTTPS 明文；不支持 App 的原生接口请求，
            那部分请用原生抓包。
          </li>
          <li>
            <b>外部 MITM</b>（mitmdump）：可拿原生 HTTPS 明文，前提是设备信任 mitmproxy CA；
            与上面的内建原生采集互斥。
          </li>
        </ul>

        <!-- 外部 MITM 单一入口：环境自检 / CA / 信任条件 / 启停集中在一处 -->
        <div class="net-mitm">
          <div class="net-mitm-head">
            <b>外部 MITM 采集（原生 HTTPS 明文）</b>
            <span class="muted">
              {{
                mitmLoading
                  ? '检测中…'
                  : mitmStatus?.available
                    ? mitmStatus.version
                      ? `mitmdump ${mitmStatus.version}`
                      : 'mitmdump 已就绪'
                    : 'mitmdump 未安装'
              }}
            </span>
          </div>
          <div class="net-mitm-status">
            <span class="muted">mitmdump</span>
            <span :class="mitmStatus?.available ? 'mitm-ok' : 'mitm-warn'">
              {{
                mitmStatus?.available
                  ? mitmStatus.executable || '已找到'
                  : mitmStatus?.installHint || '正在检测…'
              }}
            </span>
            <span class="muted">CA 证书</span>
            <span :class="mitmStatus?.caExists ? 'mitm-ok' : 'mitm-warn'">
              {{
                mitmStatus?.caExists
                  ? mitmStatus.caPath
                  : '未生成；首次启动 mitmdump 会自动生成'
              }}
            </span>
            <span class="muted">设备代理</span>
            <span :class="mitmRunning ? 'mitm-ok' : 'muted'">
              {{
                mitmRunning
                  ? mitmStatus?.endpoint || '运行中'
                  : mitmStatus?.running
                    ? '检测到残留进程，点「开始」可自动清理'
                    : '未启用'
              }}
            </span>
          </div>

          <div class="net-mitm-actions">
            <button
              v-if="mitmRunning"
              class="btn btn-sm btn-danger-ghost"
              :disabled="busy"
              title="读取 JSONL 入会话并撤设备代理、结束 mitmdump、删除临时文件"
              @click="stopMitm"
            >
              {{ busyChannel === 'mitm' ? '停止中…' : '停止外部 MITM 采集' }}
            </button>
            <button
              v-else
              class="btn btn-sm"
              :class="{ 'btn-primary': mitmStatus?.available }"
              :disabled="!mitmStartEnabled || busy"
              :title="mitmStartHint || undefined"
              @click="startMitm"
            >
              {{ busyChannel === 'mitm' ? '启动中…' : '开始外部 MITM 采集' }}
            </button>
            <button
              class="btn btn-sm"
              :disabled="!mitmStatus?.caExists"
              title="导出到本机后按下面的步骤安装到设备"
              @click="exportCa"
            >
              导出 CA 证书
            </button>
            <button class="btn btn-ghost btn-sm" :disabled="mitmLoading" @click="refreshMitmStatus">
              刷新检测
            </button>
          </div>
          <p v-if="mitmStartHint" class="empty-hint warn">{{ mitmStartHint }}</p>

          <div v-if="mitmTrustRoutes.length" class="net-mitm-trust">
            <p class="empty-hint"><b>设备信任条件：</b>以下结论来自上面的环境体检。</p>
            <p
              v-for="route in mitmTrustRoutes"
              :key="route.id"
              class="empty-hint"
              :class="{ warn: !route.available || !route.httpsPlaintext }"
            >
              {{ route.label }}：{{ route.available ? (route.httpsPlaintext ? '条件已满足' : '条件待确认') : '条件不满足' }} — {{ route.reason }}
            </p>
            <p class="empty-hint warn">
              有证书固定（CertificatePinner）时即使放行也不会成功；条件不满足时不会看到 HTTPS 明文。
            </p>
          </div>
          <p v-else class="empty-hint">点「运行环境体检」可判断这台设备的 CA 信任条件。</p>
          <p class="empty-hint">
            用户 CA 安装：adb push 导出的 pem 到 /sdcard/ → 系统设置 → 安全 → 从存储安装 → 选择 CA 证书。
            Android 7+ release 包默认不信任用户 CA，还需 APK 声明 &lt;debug-overrides&gt;。
          </p>
          <p class="empty-hint">
            root 设备：按 subject_hash_old 重命名后写入 /system/etc/security/cacerts/（需自行执行，
            应用不会写系统分区）。停止采集后临时 JSONL 会自动删除，含 token / Cookie，请妥善保管导出文件。
          </p>
        </div>

        <!-- 请求筛选：与时间轴区间叠加生效，清空后只剩真实请求 -->
        <div v-if="requests.length > 0" class="net-filters">
          <input
            v-model="keyword"
            class="net-filter-input mono"
            type="search"
            placeholder="筛选 URL / 域名 / 方法"
            spellcheck="false"
          />
          <select v-model="methodFilter" class="net-filter-select" aria-label="方法">
            <option value="">全部方法</option>
            <option v-for="method in methods" :key="method" :value="method">{{ method }}</option>
          </select>
          <select v-model="statusFilter" class="net-filter-select" aria-label="状态">
            <option value="">全部状态</option>
            <option value="2xx">2xx</option>
            <option value="3xx">3xx</option>
            <option value="4xx">4xx</option>
            <option value="5xx">5xx</option>
            <option value="fail">失败</option>
          </select>
          <label class="net-filter-check">
            <input v-model="slowOnly" type="checkbox" />
            仅慢请求 ≥ 1s
          </label>
          <button
            v-if="hasFilters || range"
            class="btn btn-sm btn-muted"
            @click="resetView"
          >
            清除筛选
          </button>
          <!-- 清数据放在紧贴表格的筛选栏，不跟顶部采集/导入挤在一起；
               警示色与「清除筛选」拉开权重，避免误点把已抓请求全清掉。 -->
          <button
            class="btn btn-sm btn-warning"
            title="清空请求列表（采集不中断，之后只显示新请求）"
            @click="clearRequests"
          >
            清空
          </button>
        </div>

        <!-- 时间轴：横条 = 请求从开始到结束的耗时；拖拽选区间过滤，跟随最新可随时开关 -->
        <div v-if="requests.length > 0" class="net-timeline">
          <div class="net-timeline-head">
            <span class="muted">时间轴 · 条长 = 耗时</span>
            <span v-if="timeBounds" class="muted mono">
              {{ formatMillis(timeBounds.start) }} → {{ formatMillis(timeBounds.end) }}
            </span>
            <span class="muted">悬停条看开始 / 结束 / 耗时</span>
            <div class="spacer" />
            <span v-if="range" class="net-range-label mono">
              区间 {{ formatMillis(range.start) }} – {{ formatMillis(range.end) }} ·
              {{ filteredRequests.length }} / {{ requests.length }} 条
              <button class="btn btn-ghost btn-sm" @click="clearRange">清除区间</button>
            </span>
            <button
              class="btn btn-ghost btn-sm"
              :class="{ on: followLatest }"
              :title="followLatest ? '新请求自动入镜（点一下关闭）' : '点一下恢复：新请求自动入镜'"
              @click="toggleFollow"
            >
              {{ followLatest ? '跟随最新 · 开' : '跟随最新 · 关' }}
            </button>
          </div>
          <div
            ref="strip"
            class="net-timeline-strip"
            :style="{ height: timelineHeight + 'px' }"
            title="横条显示请求开始到结束；拖拽选择时间区间，点击空白处清除"
            @pointerdown="onStripDown"
            @pointermove="onStripMove"
            @pointerup="onStripUp"
            @pointercancel="onStripUp"
          >
            <span
              v-for="bar in bars"
              :key="rowKey(bar.row)"
              class="net-bar"
              :class="[
                bar.row.source,
                {
                  picked: selectedKey === rowKey(bar.row),
                  hot: hoveredRowKey === rowKey(bar.row),
                  dim: !!selectedKey && selectedKey !== rowKey(bar.row)
                }
              ]"
              :style="{
                left: bar.left + '%',
                width: bar.width + '%',
                top: bar.lane * 8 + 3 + 'px'
              }"
              :title="bar.title"
              :data-row-key="rowKey(bar.row)"
              @mouseenter="hoveredRowKey = rowKey(bar.row)"
              @mouseleave="hoveredRowKey = ''"
            />
            <span
              v-if="selectedBand"
              class="net-band"
              :style="{ left: selectedBand.left + '%', width: selectedBand.width + '%' }"
            />
            <span
              v-if="dragBand"
              class="net-band dragging"
              :style="{ left: dragBand.left + '%', width: dragBand.width + '%' }"
            />
          </div>
        </div>

        <!-- H5 通道专属提示：只开了原生采集时这条属于噪音 -->
        <p v-if="h5NoPage" class="empty-hint warn">
          调试通道已就绪，但当前没有打开的 H5 页面。请在 App 里进入一个 WebView 页面，请求会自动出现在这里。
        </p>
        <!-- 全应用只有一个代理，这台设备只是它上面的一条路由：说清楚端点是与独立代理共用的，
             避免再出现「代理是 18999、采集端点是 52523」这种看起来像两个代理的困惑 -->
        <p v-if="targets" class="empty-hint mono">
          采集端点：{{ targets }}（与「代理」面板共用同一个监听）
        </p>
        <!-- 设备 IP 读不到时它的流量会落到独立代理页；不提示的话，用户会以为抓包没生效 -->
        <p v-if="proxyWithoutIp.length > 0" class="empty-hint warn">
          未识别设备 IP（{{ proxyWithoutIp.join('、') }}）：请求会显示在顶栏「代理」面板里，
          不出现在本页。重新连接设备或重开采集可重新读取。
        </p>
        <p v-for="c in captures" :key="c.id" class="empty-hint mono">
          {{ c.label }} · {{ statuses[c.id]?.error || (statuses[c.id]?.running ? '运行中' : '已停止') }}
        </p>
        <p v-if="error" class="empty-hint error-text">{{ error }}</p>

        <!-- 请求列表：H5 + 原生按时间合并；点行在右侧面板看全文，不在行下展开 -->
        <div ref="tableWrap" class="net-table-wrap" @scroll="onTableScroll">
          <table class="net-table">
            <thead>
              <tr>
                <th style="width: 96px">时间</th>
                <th style="width: 48px">来源</th>
                <th style="width: 62px">方法</th>
                <th>URL</th>
                <th style="width: 190px">状态</th>
                <th style="width: 76px">耗时</th>
                <th style="width: 80px">大小</th>
              </tr>
            </thead>
            <tbody>
              <tr
                v-for="row in filteredRequests"
                :key="rowKey(row)"
                :data-row-key="rowKey(row)"
                :class="{
                  picked: selectedKey === rowKey(row),
                  hot: hoveredRowKey === rowKey(row)
                }"
                @click="selected = row"
                @mouseenter="hoveredRowKey = rowKey(row)"
                @mouseleave="hoveredRowKey = ''"
              >
                <td class="mono">{{ row.timeKey || row.startedAt || '—' }}</td>
                <td><span class="net-source" :class="row.source">{{ sourceLabel(row) }}</span></td>
                <td class="mono">{{ row.method }}</td>
                <td class="mono net-url" :title="row.url">{{ row.url }}</td>
                <td class="mono" :class="statusClass(row)">
                  <span class="net-status-text" :title="statusText(row)">{{ statusText(row) }}</span>
                </td>
                <td class="mono">{{ row.durationMs }} ms</td>
                <td class="mono">{{ formatSize(row.responseSize) }}</td>
              </tr>
              <tr v-if="filteredRequests.length === 0">
                <td colspan="7" class="net-empty">
                  {{ tableEmptyHint }}
                </td>
              </tr>
            </tbody>
          </table>
        </div>

        <!-- 手动代理：供外部 MITM 工具使用，与内建代理采集互斥 -->
        <div class="net-advanced">
          <button class="btn btn-ghost btn-sm" @click="showAdvanced = !showAdvanced">
            {{ showAdvanced ? '收起' : '展开' }} · 手动 MITM 代理设置（外部抓包工具）
          </button>
          <div v-if="showAdvanced" class="net-advanced-body">
            <div class="form-row">
              <span class="form-label">代理</span>
              <input v-model="proxyInput" class="select mono" style="flex: 1" placeholder="例如 10.0.0.2:8080" />
              <button class="btn btn-sm" :disabled="mitmRunning || !serial || !proxyInput" @click="configureProxy">设置</button>
              <button class="btn btn-sm" :disabled="mitmRunning || !proxyState?.active" @click="restoreProxy">清空</button>
            </div>
            <p class="empty-hint">
              这里是给 Charles / Fiddler 等外部工具手动指向设备用的；上面「原生接口采集」与「外部 MITM 采集」都会自动设置代理，停止时统一清空为直连，三者不要同时用。
              Android 7+ 的 release 包不信任用户 CA，HTTPS 明文仍取决于证书条件。
            </p>
            <p v-if="proxyState?.active" class="empty-hint warn mono">
              当前生效：{{ proxyState.proxy }}（此前设备代理：{{ proxyState.original || '无' }}）
            </p>
          </div>
        </div>
      </template>

      <p class="empty-hint net-foot-note">
        抓包内容按原文保存，含 token / Cookie 等凭据，请勿随意外发导出文件。
        <span v-if="running">关闭本面板会停止采集并将设备代理清空为直连。</span>
      </p>
    </div>

    <!--
      选中请求详情：与日志详情同一种交互 —— 点行在右侧看全文，不在行下展开。
      请求 / 响应分成两个页签，省掉在长列表里上下找段落的麻烦。
    -->
    <aside v-if="selected" class="net-drawer">
      <div class="net-drawer-head">
        <b class="mono">{{ selected.method }}</b>
        <span class="mono" :class="statusClass(selected)">{{ statusText(selected) }}</span>
        <div class="spacer" />
        <button
          v-if="curlText"
          class="btn btn-ghost btn-sm"
          :class="{ copied: curlCopied }"
          :title="selected.redacted ? '复制为 cURL 命令（敏感字段已脱敏）' : '复制为 cURL 命令'"
          @click="copyCurl"
        >
          {{ curlCopied ? '已复制' : '复制 cURL' }}
        </button>
        <button
          class="btn btn-ghost btn-sm"
          title="关闭请求详情"
          aria-label="关闭请求详情"
          @click="selected = null"
        >×</button>
      </div>
      <div class="net-drawer-body">
        <p class="net-drawer-url mono">{{ selected.url }}</p>
        <dl class="kv">
          <dt>来源</dt><dd>{{ sourceLabel(selected) }}</dd>
          <dt>开始</dt><dd class="mono">{{ selected.timeKey || selected.startedAt || '—' }}</dd>
          <dt>结束</dt><dd class="mono">{{ selectedEndLabel }}</dd>
          <dt>耗时</dt><dd class="mono">{{ selected.durationMs }} ms</dd>
          <dt>大小</dt><dd class="mono">{{ formatSize(selected.responseSize) }}</dd>
          <dt>类型</dt><dd class="mono">{{ selected.mimeType || '—' }}</dd>
          <template v-if="selected.error">
            <dt>错误</dt><dd class="empty-hint error-text">{{ selected.error }}</dd>
          </template>
        </dl>

        <div class="net-tabs">
          <button class="net-tab" :class="{ on: detailTab === 'request' }" @click="detailTab = 'request'">
            请求
          </button>
          <button class="net-tab" :class="{ on: detailTab === 'response' }" @click="detailTab = 'response'">
            响应
          </button>
          <div class="spacer" />
          <span v-if="selected.redacted" class="net-tag">敏感字段已隐藏</span>
        </div>

        <template v-if="detailTab === 'request'">
          <button
            class="net-section-toggle"
            :class="{ open: requestHeadersOpen }"
            :aria-expanded="requestHeadersOpen"
            @click="requestHeadersOpen = !requestHeadersOpen"
          >
            <span class="net-caret" />请求头
            <span class="muted">{{ selected.requestHeaders.length }}</span>
          </button>
          <template v-if="requestHeadersOpen">
            <p v-for="(h, i) in selected.requestHeaders" :key="i" class="mono net-header-line">
              {{ h.name }}: {{ h.value }}
            </p>
            <p v-if="!selected.requestHeaders.length" class="muted">—</p>
          </template>
          <p class="net-section-title">
            <span>请求体</span>
            <button
              v-if="selected.requestBody"
              class="btn btn-ghost btn-sm"
              :class="{ copied: bodyCopied === 'request' }"
              title="复制请求体原文"
              @click="copyBody('request')"
            >{{ bodyCopied === 'request' ? '已复制' : '复制' }}</button>
            <button
              v-if="selected.requestBody"
              class="btn btn-sm"
              title="在独立面板中格式化查看请求体"
              @click="openJsonPanel(selected.requestBody, '请求体')"
            >格式化</button>
          </p>
          <pre v-if="selected.requestBody" class="net-body-pre mono">{{ selected.requestBody }}</pre>
          <p v-else class="muted">无请求体（或不是文本内容）</p>
        </template>

        <template v-else>
          <button
            class="net-section-toggle"
            :class="{ open: responseHeadersOpen }"
            :aria-expanded="responseHeadersOpen"
            @click="responseHeadersOpen = !responseHeadersOpen"
          >
            <span class="net-caret" />响应头
            <span class="muted">{{ selected.responseHeaders.length }}</span>
          </button>
          <template v-if="responseHeadersOpen">
            <p v-for="(h, i) in selected.responseHeaders" :key="i" class="mono net-header-line">
              {{ h.name }}: {{ h.value }}
            </p>
            <p v-if="!selected.responseHeaders.length" class="muted">—</p>
          </template>
          <p class="net-section-title">
            <span>响应体</span>
            <span
              v-if="selected.responseTruncated"
              class="net-tag warn"
              title="响应体超过展示上限，只保存了前 2 MB"
            >已截断</span>
            <button
              v-if="selected.responseBody"
              class="btn btn-ghost btn-sm"
              :class="{ copied: bodyCopied === 'response' }"
              title="复制响应体原文"
              @click="copyBody('response')"
            >{{ bodyCopied === 'response' ? '已复制' : '复制' }}</button>
            <button
              v-if="selected.responseBody"
              class="btn btn-sm"
              :disabled="selected.responseTruncated"
              :title="selected.responseTruncated ? '响应体已截断，半截 JSON 无法格式化' : '在独立面板中格式化查看响应体'"
              @click="openJsonPanel(selected.responseBody, '响应体')"
            >格式化</button>
          </p>
          <pre v-if="selected.responseBody" class="net-body-pre mono">{{ selected.responseBody }}</pre>
          <p v-if="selected.responseTruncated" class="net-truncate-hint">
            响应体共 {{ formatSize(selected.responseSize) }}，仅保存前 2 MB 用于展示；截断的 JSON 无法格式化。转发给设备的内容不受影响。
          </p>
          <p v-if="!selected.responseBody" class="muted">
            {{ selected.method === 'CONNECT' ? 'HTTPS 隧道不解密，只有域名、SNI 与字节数' : '无响应体（或不是文本内容）' }}
          </p>
        </template>
      </div>
    </aside>
  </div>
</template>

