import { computed, reactive } from 'vue'
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog'
import { getVersion } from '@tauri-apps/api/app'
import { check as checkForUpdate } from '@tauri-apps/plugin-updater'
import type { Update } from '@tauri-apps/plugin-updater'
import { relaunch } from '@tauri-apps/plugin-process'
import { errorMessage, ipc, isTauri } from '../lib/ipc'
import { reportClientFlow, reportClientError } from '../lib/error-report'
import { UNCATEGORIZED } from '../types'
import type {
  AdbDevice,
  AdbStatus,
  DeviceCaptureOptions,
  ErrorRecord,
  FileInfo,
  FilterSpec,
  LogEntry,
  QueryResult,
  Rule,
  RuleCategory,
  SearchHistoryEntry,
  RuleGroup,
  RulesView,
  ProxyServerStatus,
  SearchHits,
  StreamStatus,
  TimeTimeline
} from '../types'

export const PAGE_SIZE = 400

/**
 * 时间轴的分桶数。96 桶在常见宽度下每桶仍有 4px 以上，既够看出密集区，又不用按窗口
 * 宽度重新请求数据。
 */
export const TIMELINE_BINS = 96

/** How often a live capture is polled. Fast enough to feel live, cheap enough to ignore. */
const STREAM_POLL_MS = 800

/**
 * How long an import runs before the progress card appears. Below this, the import is faster
 * than the card can be read, and flashing it reads as a glitch rather than as progress.
 */
const IMPORT_CARD_DELAY_MS = 250

/**
 * Tabs are capped to the backend's `MAX_OPEN_SESSIONS` (4). Going past it would make Rust
 * evict the oldest session behind the UI's back, leaving a tab whose every query fails.
 */
export const MAX_TABS = 4

/** A running `adb logcat` capture, mirrored in the UI. */
export interface DeviceStreamInfo {
  sessionId: string
  serial: string
  label: string
  running: boolean
  error: string
  /** 开始抓取的时刻（epoch ms）。用来显示「已抓 03:21」，切工具来回也不会重置。 */
  startedAt: number
}

/**
 * 设备下能做的事。加一项功能 = 这里加一个值、`operations.ts` 加一条、`DevicePage` 加一个
 * `v-show` 区块。
 */
export type DeviceOpId = 'log' | 'network' | 'control'

/** 新设备工作区的落点：先看设备信息，设备日志由用户主动选。 */
export const DEFAULT_DEVICE_OP: DeviceOpId = 'control'

/**
 * One open log source. Each tab owns a backend session (same id) plus its own view state,
 * so switching tabs never mixes two logs' filters, scroll positions or live captures.
 *
 * `entries` / `result` are snapshots taken when the tab is switched **away**; a background
 * tab keeps receiving log lines in its backend session, not here — see `catchUp()`.
 */
export interface SessionTab {
  id: string
  /** Tab label: the file name, or `<device> · 实时 logcat`. */
  title: string
  /** `file` | `stream` */
  source: string
  info: FileInfo
  filter: FilterSpec
  result: QueryResult | null
  entries: LogEntry[]
  /** 命中结果当时间轴上的分布；跟着 `result` 一起快照，切回来不会闪一下旧图。 */
  timeline: TimeTimeline | null
  selected: LogEntry | null
  activeRuleId: string
  testCount: number | null
  scrollTop: number
  /** Non-null while this tab's `adb logcat` child is still attached. */
  stream: DeviceStreamInfo | null
  /** Guards the 800ms tick against stacking two background polls on one tab. */
  polling: boolean
}

/**
 * A file import in flight.
 *
 * It lives outside `tabs` because the tab does not exist until the parse finishes — the whole
 * point is to show something during that wait. `visible` stays false for the first
 * `IMPORT_CARD_DELAY_MS` so a small log does not flash a card for one frame.
 */
export interface ImportTask {
  /** Echoed by every progress event; only matching events are applied. */
  requestId: string
  path: string
  fileName: string
  bytesRead: number
  totalBytes: number
  entries: number
  /** `parsing` | `indexing` */
  phase: string
  visible: boolean
  cancelling: boolean
}

export function emptyFilter(): FilterSpec {
  return {
    levels: [],
    tags: [],
    tagContains: [],
    pids: [],
    packages: [],
    search: '',
    find: '',
    findIsRegex: false,
    findCaseSensitive: false,
    isRegex: false,
    caseSensitive: false,
    exclude: '',
    timeFrom: '',
    timeTo: '',
    group: null,
    groupLogic: 'AND',
    order: 'asc'
  }
}

/** 一次更新检查的结果：`available` 非空表示远端有比当前更新的版本。 */
export interface UpdateInfo {
  version: string
  notes: string
  date: string
}

/**
 * 更新检查与安装的进度。`downloaded` / `total` 只服务于下载进度条，`total` 为 0 时
 * 说明服务器没给 Content-Length，按不确定进度显示。
 */
export interface UpdateStatus {
  checking: boolean
  /** 至少完成过一次检查：面板打开时据此决定要不要自动再查。 */
  checked: boolean
  available: UpdateInfo | null
  downloading: boolean
  downloaded: number
  total: number
  /** 包已下载完成，等待用户确认安装；与 `installed` 分开，避免自动下载直接重启应用。 */
  ready: boolean
  /** 已下载并安装，等待重启生效。 */
  installed: boolean
  error: string
  /** 失败发生在哪一步，左下角据此区分「检查失败 / 下载失败 / 安装失败」。 */
  errorScope: '' | 'check' | 'download' | 'install'
}

export interface AppState {
  tauriReady: boolean
  /** 客户端版本号，启动时从 Tauri 读取；浏览器预览里为空。 */
  appVersion: string
  /** 更新面板是否打开。 */
  updateOpen: boolean
  update: UpdateStatus
  /** Open tabs, in strip order. Empty means "no log open". */
  tabs: SessionTab[]
  /** Session id of the tab whose state the flat mirror fields below currently hold. */
  activeId: string
  // ---- mirror of the active tab, so every component can keep reading `store.xxx` ----
  fileInfo: FileInfo | null
  filter: FilterSpec
  result: QueryResult | null
  entries: LogEntry[]
  /** 时间轴分布，与 `entries` 同步刷新；`null` 表示还没有结果或日志没有时间戳。 */
  timeline: TimeTimeline | null
  activeRuleId: string
  selected: LogEntry | null
  loading: boolean
  loadingMore: boolean
  error: string
  notice: string
  testCount: number | null
  /** Scroll offset of the active tab's log table. */
  scrollTop: number
  /** Non-null while the active tab is still receiving live lines. */
  deviceStream: DeviceStreamInfo | null
  /** Non-null while a log file is being read and parsed. */
  importTask: ImportTask | null
  // ---- "find" — a search on top of the filtered set, not a filter ----
  /** Where the term appears inside the filtered set; `null` until a find has run. */
  searchHits: SearchHits | null
  /** Position inside `searchHits.indices`, `-1` when nothing is selected yet. */
  searchCursor: number
  searchError: string
  /** Persisted, reusable keywords. Global — shared across tabs, not snapshotted. */
  searchHistory: SearchHistoryEntry[]
  /** Display row (index into `entries`, not the global index) to bring into view. `seq` forces a scroll even to the same row. */
  scrollTarget: { index: number; seq: number } | null
  // ---- global (shared by every tab) ----
  templates: Rule[]
  rules: Rule[]
  categories: RuleCategory[]
  ruleSearch: string
  /** Category id -> collapsed. Ignored while a search is active. */
  collapsed: Record<string, boolean>
  rulesPath: string
  /** Global adb state: whether adb exists, and every device it can see. */
  adbStatus: AdbStatus | null
  devices: AdbDevice[]
  devicesLoading: boolean
  /**
   * Device workspaces, one per connected device — the same idea as one tab per log file.
   * They live in the tab strip next to the log workspaces.
   */
  deviceWorkspaces: string[]
  /** Serial of the device workspace on screen. '' when none. */
  activeSerial: string
  /** `true` while a device workspace is visible; the log area is hidden but stays mounted. */
  deviceView: boolean
  /**
   * 「新建工作区」面板。客户端冷启动（没有工作区）时默认显示的就是它，左侧「新工作区」
   * 按钮也切到同一个面板；打开文件 / 连接设备 / 点选任一工作区后自动关闭。
   */
  newWorkspaceView: boolean
  /**
   * 每台设备当前选中的工具（设备控制 / 设备日志 / 网络请求）。放在全局是因为它有两个读者：左侧工具栏显示
   * 哪个图标亮着，内容区决定显示日志面板还是工具自己的页面。
   */
  deviceOps: Record<string, DeviceOpId>
  /** The device picker: connect / switch device. Only needed when adding a device. */
  devicePicker: boolean
  /**
   * 独立的通用 JSON 格式化面板。open 控制显隐；text 是待查看 / 可编辑的原文；
   * label 是来源（如「响应体」），从抓包带过来时显示，独立打开时为空。
   */
  jsonPanel: { open: boolean; text: string; label: string }
  /**
   * 每台设备记住自己的抓取偏好（缓冲区 / 是否先清空），按 serial 隔离。
   * 设备工作区与设备一一绑定，偏好也必须跟着设备走：全局单例会把 A 的设置串到 B，
   * 甚至让「重新开始」拿旧 serial 去抓（后端报「设备已不在连接列表」）。
   */
  capturePrefs: Record<string, DeviceCaptureOptions>
  /**
   * 网络代理面板（不属于任何设备）：本地开一个 HTTP 代理，接收所有把代理指向它的客户端。
   * 它和设备里的「开始原生采集」分开——后者只是自动帮某台设备设好代理。
   */
  proxyPanelOpen: boolean
  /**
   * 网络代理的运行状态。放在 store 而不是面板组件里：侧栏要常驻显示它，面板关掉后
   * 状态也不能丢（面板关掉只是不看了，代理还在跑）。
   */
  proxyServer: ProxyServerStatus | null
  // ---- client self-diagnostics (this app's own failures, not analysed logs) ----
  errorLogOpen: boolean
  errorLog: ErrorRecord[]
  errorLogLoading: boolean
  errorLogPath: string
  /** Records added since the panel was last opened; drives the top-bar badge. */
  errorLogUnread: number
}

export const store = reactive<AppState>({
  tauriReady: false,
  appVersion: '',
  updateOpen: false,
  update: {
    checking: false,
    checked: false,
    available: null,
    downloading: false,
    downloaded: 0,
    total: 0,
    ready: false,
    installed: false,
    error: '',
    errorScope: ''
  },
  tabs: [],
  activeId: '',
  fileInfo: null,
  filter: emptyFilter(),
  result: null,
  entries: [],
  timeline: null,
  activeRuleId: '',
  selected: null,
  loading: false,
  loadingMore: false,
  error: '',
  notice: '',
  testCount: null,
  scrollTop: 0,
  deviceStream: null,
  importTask: null,
  searchHits: null,
  searchCursor: -1,
  searchError: '',
  searchHistory: [],
  scrollTarget: null,
  templates: [],
  rules: [],
  categories: [],
  ruleSearch: '',
  collapsed: {},
  rulesPath: '',
  adbStatus: null,
  devices: [],
  devicesLoading: false,
  activeSerial: '',
  deviceWorkspaces: [],
  deviceView: false,
  newWorkspaceView: false,
  deviceOps: {},
  devicePicker: false,
  jsonPanel: { open: false, text: '', label: '' },
  capturePrefs: {},
  proxyPanelOpen: false,
  proxyServer: null,
  errorLogOpen: false,
  errorLog: [],
  errorLogLoading: false,
  errorLogPath: '',
  errorLogUnread: 0
})

/** 没有显式选过工具的工作区也按新默认值走，避免旧状态把用户带回设备日志页。 */
export function deviceOp(serial: string): DeviceOpId {
  return store.deviceOps[serial] ?? DEFAULT_DEVICE_OP
}

function clone<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T
}

let noticeTimer: ReturnType<typeof setTimeout> | null = null
/** 网络代理运行期间刷新侧栏状态（来源数会变化）；不跑的时候为 null。 */
let proxyServerTimer: ReturnType<typeof setInterval> | null = null
export function setNotice(text: string, recordFlow = true): void {
  store.notice = text
  // A notice is a user-visible milestone; persisting it here means every workflow that
  // already reports success/failure through the UI automatically leaves a trail.
  if (recordFlow) reportClientFlow('ui.notice', text)
  if (noticeTimer) clearTimeout(noticeTimer)
  noticeTimer = setTimeout(() => {
    store.notice = ''
    noticeTimer = null
  }, 4500)
}

/** 在系统文件管理器中打开超大响应体的落盘目录。两处快捷入口共用。 */
export async function openBodyDir(): Promise<void> {
  try {
    await ipc.openBodyDir()
  } catch (e) {
    setNotice(`打开响应体目录失败: ${errorMessage(e)}`)
  }
}

/** 在系统文件管理器中定位并选中指定请求的响应体文件。 */
export async function revealBodyFile(bodyId: string): Promise<void> {
  if (!bodyId) return
  try {
    await ipc.revealBodyFile(bodyId)
  } catch (e) {
    setNotice(`定位响应体文件失败: ${errorMessage(e)}`)
  }
}

/* ------------------------------------------------- client error log -------- */

/** Only failures newer than this are "unread", so an old record does not badge every launch. */
const ERROR_LOG_SEEN_KEY = 'loglens.errorLog.lastSeen'

function lastSeenTs(): number {
  try {
    return Number(localStorage.getItem(ERROR_LOG_SEEN_KEY)) || 0
  } catch {
    return 0
  }
}

function markErrorLogSeen(): void {
  try {
    localStorage.setItem(ERROR_LOG_SEEN_KEY, String(Date.now()))
  } catch {
    // Private mode / disabled storage: the badge simply updates less precisely.
  }
}

/** Newest first, mirroring the Rust list command. */
export async function refreshErrorLog(): Promise<void> {
  if (!store.tauriReady) return
  store.errorLogLoading = true
  try {
    const [records, path] = await Promise.all([ipc.listErrorLog(), ipc.errorLogLocation()])
    store.errorLog = records ?? []
    store.errorLogPath = path
    if (!store.errorLogOpen) {
      const seen = lastSeenTs()
      // `info` records are capture-flow checkpoints, not failures: they must not light
      // the badge every time a poll advances a counter.
      store.errorLogUnread = store.errorLog.filter(
        (r) => r.ts > seen && r.level !== 'info'
      ).length
    }
  } catch (e) {
    store.error = errorMessage(e)
  } finally {
    store.errorLogLoading = false
  }
}

/**
 * Opening marks everything read. `refreshErrorLog` only recomputes unread while closed,
 * so a failure landing between the click and the IPC reply cannot re-light the badge.
 */
export function openErrorLog(): void {
  markErrorLogSeen()
  store.errorLogOpen = true
  store.errorLogUnread = 0
  void refreshErrorLog()
}

export function closeErrorLog(): void {
  store.errorLogOpen = false
}

export function openProxyPanel(): void {
  store.proxyPanelOpen = true
}

export function closeProxyPanel(): void {
  store.proxyPanelOpen = false
  // Closing the panel only hides it: the proxy keeps running, so the top-bar status must
  // keep tracking it.
  syncProxyServerTimer()
}

/**
 * 插件返回的 Update 带 native 句柄，不能放进 reactive state；面板只读 store 里的纯数据，
 * 下载/安装时再用这个变量。
 */
let pendingUpdate: Update | null = null

/** 下载进度百分比。服务器没给 Content-Length 时返回 0，由 UI 按不确定进度显示。 */
export const updatePercent = computed<number>(() => {
  const { downloaded, total } = store.update
  if (!total) return 0
  return Math.min(100, Math.round((downloaded / total) * 100))
})

/** 更新面板与左下角版本处共用的进度文案，避免两处对同一个状态给出不同说法。 */
export const updateProgressText = computed<string>(() => {
  const { downloaded, total, ready, installed } = store.update
  if (installed) return '安装中…'
  if (ready && !total) return '已下载完成'
  if (!total) return '下载中…'
  const mb = (bytes: number) => `${(bytes / 1024 / 1024).toFixed(1)} MB`
  const text = `${mb(downloaded)} / ${mb(total)} · ${updatePercent.value}%`
  return ready ? `已下载完成（${text}）` : text
})

const UPDATE_CHECK_DELAY_MS = 3000
const UPDATE_CHECK_INTERVAL_MS = 30 * 60 * 1000
let firstCheckTimer: number | null = null
let checkIntervalTimer: number | null = null

/**
 * 启动后错开首屏检查一次，之后每半小时复查。下载失败时下一次复查会重试同一个版本，
 * 不需要用户重新点「检查更新」。两个句柄留在这里，模块与窗口同生命周期。
 */
function startUpdateChecks(): void {
  if (firstCheckTimer !== null || checkIntervalTimer !== null) return
  firstCheckTimer = window.setTimeout(() => {
    firstCheckTimer = null
    void checkUpdate(false)
  }, UPDATE_CHECK_DELAY_MS)
  checkIntervalTimer = window.setInterval(() => void checkUpdate(false), UPDATE_CHECK_INTERVAL_MS)
}

export function openUpdatePanel(): void {
  store.updateOpen = true
  if (!store.update.checked && !store.update.checking) void checkUpdate(true)
}

export function closeUpdatePanel(): void {
  store.updateOpen = false
}

/**
 * 检查更新。`manual` 区分「用户点的」和「定时静默跑的」：手动检查要把结果说清楚
 * （已是最新 / 失败原因），静默检查只在发现新版本时留下记录。发现新版本后直接触发
 * 后台下载；安装和重启仍由用户确认，绝不在用户看日志时把应用重启掉。
 */
export async function checkUpdate(manual: boolean): Promise<void> {
  if (!store.tauriReady || store.update.checking || store.update.downloading || store.update.installed) return
  store.update.checking = true
  store.update.error = ''
  store.update.errorScope = ''
  try {
    const found = await checkForUpdate()
    store.update.checked = true
    if (found) {
      const sameVersion = !!pendingUpdate && store.update.available?.version === found.version
      if (!sameVersion) {
        // 换版本时释放上一个 native 句柄及其下载缓存；兼容手点的重复检查，同版本不打断下载。
        if (pendingUpdate) void pendingUpdate.close().catch(() => {})
        pendingUpdate = found
        store.update.ready = false
        store.update.installed = false
        store.update.downloaded = 0
        store.update.total = 0
      }
      store.update.available = {
        version: found.version,
        notes: found.body ?? '',
        date: found.date ?? ''
      }
      reportClientFlow('app.update.check', `发现新版本 ${found.version}`, '')
      void downloadUpdate()
    } else {
      if (pendingUpdate) void pendingUpdate.close().catch(() => {})
      pendingUpdate = null
      store.update.available = null
      store.update.ready = false
      store.update.installed = false
      if (manual) setNotice('当前已是最新版本')
    }
  } catch (e) {
    // 还没发过 Release、离线、TLS 失败都会走到这里。静默检查不写错误日志：否则每次
    // 启动都会给诊断日志加一条未读，离线用户会被反复打扰。
    const message = errorMessage(e)
    if (manual) {
      store.update.error = message
      store.update.errorScope = 'check'
      reportClientError('warn', 'update', 'app.update.check', message)
    }
  } finally {
    store.update.checking = false
  }
}

/** 后台下载挂起的更新。下载失败只留界面提示和流程日志，不制造诊断日志未读。 */
export async function downloadUpdate(): Promise<void> {
  if (!store.tauriReady || !pendingUpdate || store.update.downloading || store.update.ready || store.update.installed) return
  store.update.downloading = true
  store.update.error = ''
  store.update.errorScope = ''
  store.update.downloaded = 0
  store.update.total = 0
  try {
    await pendingUpdate.download((event) => {
      if (event.event === 'Started') {
        store.update.total = event.data.contentLength ?? 0
      } else if (event.event === 'Progress') {
        store.update.downloaded += event.data.chunkLength
      }
    })
    store.update.ready = true
    reportClientFlow('app.update.download', `已下载 ${store.update.available?.version ?? '新版本'}`)
  } catch (e) {
    const message = errorMessage(e)
    store.update.error = message
    store.update.errorScope = 'download'
    reportClientFlow('app.update.download', `下载失败：${message}`)
  } finally {
    store.update.downloading = false
  }
}

/** 安装已下载（或先补下载）的更新，完成后重启客户端使新版本生效。 */
export async function installUpdate(): Promise<void> {
  if (!store.tauriReady || !pendingUpdate || store.update.downloading || store.update.installed) return
  if (!store.update.ready) await downloadUpdate()
  if (!store.update.ready) return
  store.update.installed = true
  store.update.error = ''
  store.update.errorScope = ''
  try {
    await pendingUpdate.install()
    reportClientFlow('app.update.install', `已安装 ${store.update.available?.version ?? '新版本'}`)
    await relaunch()
  } catch (e) {
    store.update.installed = false
    store.update.error = errorMessage(e)
    store.update.errorScope = 'install'
    reportClientError('error', 'update', 'app.update.install', errorMessage(e))
  }
}

/**
 * Mirror the standalone proxy's state into the store. Cheap enough to call on demand, and
 * the only way the top bar can show it while the panel is closed.
 */
export async function refreshProxyServer(): Promise<void> {
  if (!store.tauriReady) return
  try {
    store.proxyServer = await ipc.proxyServerStatus()
  } catch {
    // A status probe is decoration; a failure must not surface as an app error.
    store.proxyServer = null
  }
  syncProxyServerTimer()
}

/** 代理监听端口：与后端 `commands.rs` 的 `PROXY_PORT` 默认值保持一致。 */
export const DEFAULT_PROXY_PORT = 18999
const PROXY_PORT_KEY = 'loglens.proxy.port'

/** 读取用户上次指定的端口；非法或缺失时回退到默认端口。 */
export function loadProxyPort(): number {
  try {
    const raw = localStorage.getItem(PROXY_PORT_KEY)
    if (raw === null) return DEFAULT_PROXY_PORT
    const n = Number(raw)
    return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : DEFAULT_PROXY_PORT
  } catch {
    return DEFAULT_PROXY_PORT
  }
}

/** 记住用户指定的端口，下次启动直接沿用。 */
export function saveProxyPort(port: number): void {
  try {
    localStorage.setItem(PROXY_PORT_KEY, String(port))
  } catch {
    // 隐私模式 / 存储不可用：端口只在本次会话生效，不影响代理本身。
  }
}

/**
 * 开启代理。`port` 由用户手动指定（0 视为默认值，兼容旧调用）。
 * 端口是否被占用由后端决定：被占用时后端会退到系统分配端口并在 status.port 回报，
 * 面板据此识别「指定端口 ≠ 实际端口」并提示用户换端口。
 */
export async function startProxyServer(port: number = DEFAULT_PROXY_PORT): Promise<void> {
  const wanted = port === 0 ? DEFAULT_PROXY_PORT : port
  const status = await ipc.startProxyServer(wanted)
  store.proxyServer = status
  syncProxyServerTimer()
  reportClientFlow('proxy.server', '网络代理已开启', `endpoint=${status.endpoint} want=${wanted} actual=${status.port}`)
}

export async function stopProxyServer(): Promise<void> {
  await ipc.stopProxyServer()
  store.proxyServer = null
  syncProxyServerTimer()
  reportClientFlow('proxy.server', '网络代理已关闭', '')
}

/** Stop the mirror poll so it does not outlive the window or pile up. */
export function stopProxyServerTimer(): void {
  if (proxyServerTimer !== null) {
    clearInterval(proxyServerTimer)
    proxyServerTimer = null
  }
}

/** Keep polling only while something is actually running. */
function syncProxyServerTimer(): void {
  if (store.proxyServer?.running) {
    if (proxyServerTimer === null) {
      proxyServerTimer = setInterval(() => void refreshProxyServer(), 2000)
    }
  } else {
    stopProxyServerTimer()
  }
}

export async function clearErrorLog(): Promise<void> {
  if (!store.tauriReady) return
  try {
    await ipc.clearErrorLog()
    store.errorLog = []
    store.errorLogUnread = 0
    setNotice('已清空诊断日志', false)
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export async function exportErrorLogFile(): Promise<void> {
  if (!store.tauriReady) return
  try {
    const dest = await saveDialog({
      title: '导出诊断日志',
      defaultPath: 'loglens-error-log.txt',
      filters: [{ name: '文本文件', extensions: ['txt', 'log'] }]
    })
    if (!dest) return
    await ipc.exportErrorLog(dest)
    setNotice(`已导出诊断日志到 ${dest}`)
  } catch (e) {
    store.error = errorMessage(e)
  }
}

/** Every mutating rules IPC now returns the full bundle, so one call refreshes both lists. */
export function applyRuleBundle(view: RulesView): void {
  store.categories = view.categories ?? []
  store.rules = view.rules ?? []
}

export async function init(): Promise<void> {
  store.tauriReady = isTauri()
  if (!store.tauriReady) return
  window.addEventListener('loglens-client-error', () => {
    // Panel open -> its own list refresh handles it; closed -> just update the badge.
    void refreshErrorLog()
  })
  try {
    const [templates, bundle, history] = await Promise.all([
      ipc.listBuiltinTemplates(),
      ipc.listRuleBundle().catch(() => ({ categories: [], rules: [] } as RulesView)),
      ipc.listSearchHistory().catch(() => [] as SearchHistoryEntry[])
    ])
    store.templates = templates
    applyRuleBundle(bundle)
    store.searchHistory = history
    reportClientFlow('app.init', '应用数据加载完成', JSON.stringify({
      templates: templates.length,
      rules: store.rules.length,
      categories: store.categories.length,
      searches: history.length
    }))
    void ipc.rulesLocation().then((p) => (store.rulesPath = p)).catch(() => {})
    // A failure from the previous session must still be visible as a badge.
    void refreshErrorLog()
    // Learn which devices exist without blocking the UI: the top bar can then show the
    // active device immediately, so connecting is a one-click affair instead of a detour.
    // Quiet: no adb installed is a normal state for someone who only analyses log files.
    void refreshDevices(true)
    // The proxy lives in the backend, so it may still be running from before a reload.
    void refreshProxyServer()
    void getVersion().then((v) => (store.appVersion = v)).catch(() => {})
    // 启动后自动检查并下载更新：不阻塞首屏，失败也不打扰（离线、还没发版都算正常）。
    startUpdateChecks()
  } catch (e) {
    store.error = errorMessage(e)
  }
}

/* --------------------------------------------------------------- tabs ---- */

export const activeTab = computed<SessionTab | null>(
  () => store.tabs.find((tab) => tab.id === store.activeId) ?? null
)

/** Copy the live view state into the tab being left, so nothing is lost on a switch. */
function snapshotActive(): void {
  const tab = activeTab.value
  if (!tab) return
  // `filter` is deep-cloned: `updateFilter` mutates `store.filter` in place, and two tabs
  // must never end up sharing one object.
  tab.filter = clone(store.filter)
  tab.result = store.result
  tab.entries = store.entries
  tab.timeline = store.timeline
  tab.selected = store.selected
  tab.activeRuleId = store.activeRuleId
  tab.testCount = store.testCount
  tab.scrollTop = store.scrollTop
  tab.stream = store.deviceStream
}

function clearView(): void {
  store.activeId = ''
  store.fileInfo = null
  store.filter = emptyFilter()
  store.result = null
  store.entries = []
  store.timeline = null
  store.selected = null
  store.activeRuleId = ''
  store.testCount = null
  store.scrollTop = 0
  store.deviceStream = null
  store.error = ''
  store.loading = false
  store.loadingMore = false
}

/**
 * 切到一份日志时，视图该落在哪里由**它属于谁**决定：
 * · 设备的日志 —— 进那台设备的工作区、选中「设备日志」工具（日志是设备的一部分，不是隔壁标签）
 * · 本地文件 —— 离开设备区
 */
function followTabOwner(tab: SessionTab): void {
  const serial = tab.info.device
  if (serial && store.deviceWorkspaces.includes(serial)) {
    store.activeSerial = serial
    store.deviceView = true
    store.deviceOps[serial] = 'log'
  } else {
    store.deviceView = false
  }
}

/**
 * Focus a log tab. Cheap: everything it needs was snapshotted on the way out.
 *
 * 必须先算「它属于谁」再判断是否早退 —— 点当前已经在看的日志，也应当把视图带回它的
 * 工作区（比如刚从设备页的「网络请求」切回来）。
 */
export function activateTab(id: string): void {
  const target = store.tabs.find((tab) => tab.id === id) ?? null
  if (!target) return
  followTabOwner(target)
  // 点选已经打开的工作区也要退出「新建工作区」面板，所以在 early return 之前清。
  store.newWorkspaceView = false
  if (id === store.activeId) return

  snapshotActive()
  // Responses still in flight belong to the tab being left; make them unlandable.
  requestSeq++
  timelineSeq++
  paging = false

  store.fileInfo = target.info
  store.filter = clone(target.filter)
  store.result = target.result
  store.entries = target.entries
  store.timeline = target.timeline
  store.selected = target.selected
  store.activeRuleId = target.activeRuleId
  store.testCount = target.testCount
  store.scrollTop = target.scrollTop
  store.deviceStream = target.stream
  store.error = ''
  store.loading = false
  store.loadingMore = false
  // Find results belong to the tab being left; the new tab may carry a `find` term that has
  // to be resolved against its own session.
  clearFind()
  // Set last: `LogTable` watches it to restore the scroll offset.
  store.activeId = id
  reportClientFlow('ui.tab', '切换日志标签', JSON.stringify({ id, title: target.title }))

  syncTimers()
  if (store.filter.find) scheduleFind()
  if (target.stream) {
    // A background tab was not rendering its deltas, so pull them now — otherwise the
    // user comes back to a list that stops mid-burst.
    void syncStream().then(catchUp)
  }
}

export function closeTab(id: string): void {
  const index = store.tabs.findIndex((tab) => tab.id === id)
  if (index < 0) return
  const closing = store.tabs[index]
  const wasActive = id === store.activeId

  // Drop the tab first so the strip reacts instantly; the backend session (and that tab's
  // `adb logcat` child) is released in the background.
  store.tabs.splice(index, 1)
  reportClientFlow('ui.tab', '关闭日志标签', JSON.stringify({ id, title: closing.title }))
  void ipc.closeSession(id).catch(() => {})

  if (!wasActive) {
    syncTimers()
    return
  }

  // 关掉的是当前设备里的一份日志：留在设备里（没有别的日志就显示「去抓一份」），不要把
  // 用户甩到另一个工作区去。
  const owner = closing.info.device
  if (owner && store.deviceView && store.activeSerial === owner) {
    const sibling = store.tabs.find((tab) => tab.info.device === owner) ?? null
    if (sibling) activateTab(sibling.id)
    else {
      clearView()
      syncTimers()
    }
    return
  }

  const next = store.tabs[index] ?? store.tabs[index - 1] ?? null
  if (next) {
    activateTab(next.id)
  } else {
    clearView()
    syncTimers()
  }
}

/** Open a session as a new tab and focus it. `stream` is set for live captures.
 *
 *  `filter` / `activeRuleId` are only supplied when a capture is being restarted: the old
 *  tab is closed first, and its view state must survive into the new session.
 */
async function openTab(
  info: FileInfo,
  stream: DeviceStreamInfo | null,
  filter: FilterSpec | null = null,
  activeRuleId = ''
): Promise<void> {
  const tab: SessionTab = {
    id: info.sessionId,
    title: info.fileName,
    source: info.source,
    info,
    filter: filter ? clone(filter) : emptyFilter(),
    result: null,
    entries: [],
    timeline: null,
    selected: null,
    activeRuleId,
    testCount: null,
    scrollTop: 0,
    stream,
    polling: false
  }
  store.tabs.push(tab)
  activateTab(tab.id)
  store.loading = true
  await refresh()
  store.loading = false
}

export async function loadFile(path: string): Promise<void> {
  if (!store.tauriReady) {
    setNotice('请在 Tauri 客户端中打开日志文件')
    return
  }
  // Same file already open? Focus that tab — a second session would show identical data
  // and burn one of the four slots.
  const existing = store.tabs.find((tab) => tab.source === 'file' && tab.info.path === path)
  if (existing) {
    activateTab(existing.id)
    setNotice(`该文件已在新标签中打开：${existing.title}`)
    return
  }
  if (store.tabs.length >= MAX_TABS) {
    setNotice(`最多同时打开 ${MAX_TABS} 个日志，先关掉一个标签再打开`)
    return
  }
  // One import at a time: two cards would share the screen and the second import would
  // steal the tab the first one just opened.
  if (store.importTask) {
    setNotice(`正在导入 ${store.importTask.fileName}，等它完成再打开下一个`)
    return
  }
  store.error = ''
  const requestId = `open-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
  const fileName = path.split(/[\\/]/).pop() || path
  store.importTask = {
    requestId,
    path,
    fileName,
    bytesRead: 0,
    totalBytes: 0,
    entries: 0,
    phase: 'parsing',
    visible: false,
    cancelling: false
  }
  reportClientFlow('file.open', '开始导入日志', JSON.stringify({ requestId, fileName }))
  // Small files finish before the card would even be readable, so hold it back briefly.
  const revealTimer = setTimeout(() => {
    const task = store.importTask
    if (task && task.requestId === requestId) task.visible = true
  }, IMPORT_CARD_DELAY_MS)
  let unlisten: (() => void) | null = null
  let cancelled = false
  try {
    // Subscribe before invoking, otherwise the first events (which carry the total size)
    // are gone by the time the listener exists.
    unlisten = await ipc.onOpenProgress((progress) => {
      const task = store.importTask
      if (!task || task.requestId !== progress.requestId) return
      task.bytesRead = progress.bytesRead
      task.totalBytes = progress.totalBytes || task.totalBytes
      task.entries = progress.entries
      task.phase = progress.phase
    })
    const info = await ipc.openLogFile(path, requestId)
    // A device capture can take the last tab slot while a slow import runs. Opening it
    // anyway would make the backend evict the oldest session behind the UI's back.
    if (store.tabs.length >= MAX_TABS) {
      void ipc.closeSession(info.sessionId).catch(() => {})
      setNotice(`标签已达上限（${MAX_TABS}），${info.fileName} 未打开`)
      return
    }
    await openTab(info, null)
    setNotice(`已在新标签中载入 ${info.fileName}：${info.totalLines} 行 / ${info.entryCount} 条`)
  } catch (e) {
    cancelled = store.importTask?.cancelling ?? false
    if (cancelled) setNotice(`已取消导入 ${store.importTask?.fileName ?? ''}`.trim())
    else store.error = errorMessage(e)
  } finally {
    clearTimeout(revealTimer)
    unlisten?.()
    // Only clear the task we own: a cancelled import resolves after this one may have
    // already been replaced.
    if (store.importTask?.requestId === requestId) store.importTask = null
  }
}

/** Aborts the current import. The backend stops between chunks and registers no session. */
export function cancelImport(): void {
  const task = store.importTask
  if (!task || task.cancelling) return
  task.cancelling = true
  void ipc.cancelOpenLog(task.requestId).catch(() => {})
}

export async function pickAndLoadFile(): Promise<void> {
  if (!store.tauriReady) {
    setNotice('请在 Tauri 客户端中使用文件选择')
    return
  }
  try {
    const picked = await openDialog({ multiple: false, directory: false, title: '选择日志文件' })
    if (typeof picked === 'string' && picked.length > 0) {
      await loadFile(picked)
    }
  } catch (e) {
    store.error = errorMessage(e)
  }
}

/** The device behind a workspace tab, or null when it has been unplugged. */
export function deviceBySerial(serial: string): AdbDevice | null {
  return store.devices.find((d) => d.serial === serial) || null
}

/** adb 状态文案：选择器、设备头部、工作区列表共用一处，避免三份措辞各自漂移。 */
export function deviceStateLabel(device: AdbDevice | null): string {
  if (!device) return '已断开'
  switch (device.state) {
    case 'device':
      return '已授权'
    case 'unauthorized':
      return '未授权'
    case 'offline':
      return '离线'
    case 'no permissions':
      return '无权限'
    default:
      return device.state || '未知'
  }
}

/**
 * 连续插拔时会有多个刷新在飞；只有最后一次的结果允许落到 store，
 * 否则较慢的旧快照会把新状态写回去，也会重复弹提示。
 */
let deviceRefreshSeq = 0

/**
 * Reads adb status and the device list into the global store. Runs on startup, whenever
 * the picker opens / `刷新设备` is clicked, and when adb reports a device change.
 *
 * It never changes `activeSerial`: which workspace is on screen is the user's decision, not
 * something a refresh may silently repoint (that would swap the content under their feet).
 * Returns whether this result actually landed (false = a newer refresh superseded it).
 */
export async function refreshDevices(quiet = false): Promise<boolean> {
  if (!store.tauriReady) return false
  const seq = ++deviceRefreshSeq
  store.devicesLoading = true
  try {
    const status = await ipc.adbStatus()
    const devices = status.available ? await ipc.listAdbDevices() : []
    if (seq !== deviceRefreshSeq) return false
    store.adbStatus = status
    store.devices = devices
    return true
  } catch (e) {
    if (seq !== deviceRefreshSeq) return false
    store.adbStatus = null
    store.devices = []
    if (!quiet) store.error = errorMessage(e)
    return false
  } finally {
    if (seq === deviceRefreshSeq) store.devicesLoading = false
  }
}

/**
 * 订阅 adb 设备变化。事件只当作「列表变了」的信号 —— track-devices 的 serial 带前缀，
 * 不能用来匹配工作区；权威列表一律由 refreshDevices 重新拉取。
 * 只对已打开工作区的设备提示断开 / 恢复，返回 unlisten。
 */
export async function startDevicePresenceWatch(): Promise<() => void> {
  let unlisten: (() => void) | null = null
  try {
    unlisten = await ipc.onDevicePresence(() => {
      const before = new Map(store.devices.map((d) => [d.serial, d.state]))
      void refreshDevices(true).then((applied) => {
        if (applied) announceDevicePresenceChanges(before)
      })
    })
  } catch {
    // 非 Tauri 环境（纯 Vite dev）没有事件通道；手动刷新仍是完整可用的路径。
  }
  return () => unlisten?.()
}

/** 只对工作区里的设备、且真的跨越「可用 / 不可用」边界时提示，避免刷屏。 */
function announceDevicePresenceChanges(before: Map<string, string>): void {
  const after = new Map(store.devices.map((d) => [d.serial, d]))
  for (const serial of store.deviceWorkspaces) {
    const previous = before.get(serial)
    const next = after.get(serial) ?? null
    // 拔线后设备会从列表消失，插回时 before 里没有旧状态；按「可用 / 不可用」跨界判断
    // 才能同时覆盖「device → 消失」和「消失 → device」。
    const wasReady = previous === 'device'
    const isReady = next?.state === 'device'
    if (wasReady === isReady) continue
    const label = next?.model || serial
    setNotice(
      isReady
        ? `${label} 已重新连接`
        : next
          ? `${label} 已断开（${deviceStateLabel(next)}）`
          : `${label} 已断开`
    )
    return
  }
}

/**
 * Re-check adb for a device whose workspace is still open. The workspace, tab and
 * `activeSerial` are bound to the serial and survive an unplug, so reconnecting is just a
 * fresh device scan — no trip through the picker to re-select the same device. Reports a
 * concrete next step when it still isn't ready, rather than a generic failure.
 * Returns true once the device is usable again.
 */
export async function reconnectDevice(serial: string): Promise<boolean> {
  await refreshDevices()
  const device = deviceBySerial(serial)
  if (!device) {
    setNotice(`还没检测到 ${serial}：插好数据线、打开 USB 调试后再点「重连」`)
    return false
  }
  if (device.state !== 'device') {
    const labels: Record<string, string> = {
      unauthorized: '未授权',
      offline: '离线',
      'no permissions': '无权限'
    }
    const hint =
      device.state === 'unauthorized'
        ? '解锁手机，在「允许 USB 调试吗？」弹窗点允许'
        : device.state === 'offline'
          ? '重新插拔数据线，或执行 adb reconnect'
          : '检查 USB 调试授权'
    setNotice(`${serial} 当前是「${labels[device.state] ?? device.state}」：${hint}`)
    return false
  }
  setNotice(`${serial} 已重新连接`)
  return true
}

/**
 * 「设备」入口：选完设备就为它开一个工作区标签。
 *
 * One workspace per device, like one tab per log file. Picking a device that already has a
 * workspace focuses it instead of opening a duplicate.
 */
/** 切到「新建工作区」面板：与客户端冷启动时的默认面板是同一个。 */
export function showNewWorkspace(): void {
  store.newWorkspaceView = true
}

export function openDeviceWorkspace(serial: string): void {
  if (!serial) return
  if (!store.deviceWorkspaces.includes(serial)) {
    store.deviceWorkspaces.push(serial)
    store.deviceOps[serial] = DEFAULT_DEVICE_OP
  }
  showDeviceWorkspace(serial)
}

/** Switch to an already open device workspace. */
export function showDeviceWorkspace(serial: string): void {
  if (!store.deviceWorkspaces.includes(serial)) return
  store.newWorkspaceView = false
  store.activeSerial = serial
  store.deviceView = true
  if (deviceOp(serial) === 'log') focusDeviceLog(serial)
}

/**
 * 让日志面板对准这台设备的日志。
 *
 * 没有日志时**不清空视图** —— 日志面板此刻是不可见的（界面显示「去抓一份」），而清空会
 * 顺手把 `deviceStream` 置空，让设备采集条上的「停止抓取」在该设备不再抓取时消失。
 */
function focusDeviceLog(serial: string): void {
  const current = store.tabs.find((tab) => tab.id === store.activeId)
  if (current?.info.device === serial) return
  const tab = store.tabs.find((candidate) => candidate.info.device === serial)
  if (tab) activateTab(tab.id)
}

/**
 * 在当前设备里切工具（设备控制 / 设备日志 / 网络请求）。左栏图标和设备页的内容共用这一个状态，所以从
 * 别处点「网络请求」能直接回到这台设备的那个工具，而不是两处各记一份。
 */
export function setDeviceOp(serial: string, op: DeviceOpId): void {
  store.deviceOps[serial] = op
  if (!store.deviceWorkspaces.includes(serial)) return
  store.newWorkspaceView = false
  store.activeSerial = serial
  store.deviceView = true
  if (op === 'log') focusDeviceLog(serial)
}

/**
 * Device workspaces register their cleanup per serial, because they can be closed from the
 * tab strip, where no device component is reachable. Closing must stop captures and give the
 * device its proxy back — not just hide a view.
 */
const deviceCleanups = new Map<string, () => Promise<void>>()

export function registerDeviceCleanup(serial: string, fn: (() => Promise<void>) | null): void {
  if (fn) deviceCleanups.set(serial, fn)
  else deviceCleanups.delete(serial)
}

export async function closeDeviceWorkspace(serial: string): Promise<void> {
  // 先记下来：下面关日志标签时 `activateTab` 可能把 `activeSerial` 挪到别的设备去。
  const wasActive = store.activeSerial === serial
  const stillShowing = store.deviceView && wasActive
  // 日志属于这台设备，不是独立文件：关掉工作区就把它的日志一起关掉（停掉 adb 子进程、
  // 释放后端会话）。否则标签条上会留下一条「设备已经没了」的日志。
  for (const tab of store.tabs.filter((tab) => tab.info.device === serial)) closeTab(tab.id)

  const cleanup = deviceCleanups.get(serial)
  deviceCleanups.delete(serial)
  if (cleanup) {
    try {
      await cleanup()
    } catch {
      // The Rust side (ProxyGuard::drop + journal) is the final safety net.
    }
  }
  const index = store.deviceWorkspaces.indexOf(serial)
  if (index < 0) return
  store.deviceWorkspaces.splice(index, 1)
  delete store.deviceOps[serial]
  delete store.capturePrefs[serial]
  if (!wasActive) return
  // Focus a neighbour, or fall back to the log view when no device workspace is left.
  // `deviceView` is decided last: closing the tabs above may already have switched views.
  const next = store.deviceWorkspaces[index] ?? store.deviceWorkspaces[index - 1] ?? ''
  store.activeSerial = next
  store.deviceView = stillShowing && !!next
}

/**
 * 连接 / 切换设备的唯一入口。
 *
 * 先刷新一次 adb，判断用的是当前状态：若只有一台可用设备、且它已经有工作区（之前选过），
 * 直接切过去，省掉「唯一设备还要再点一次」的多余步骤；其余情况才打开选择器。
 */
let pickerOpening = false
export async function openDevicePicker(): Promise<void> {
  if (!store.tauriReady) {
    setNotice('请在 Tauri 客户端中连接设备')
    return
  }
  if (pickerOpening) return
  pickerOpening = true
  try {
    await refreshDevices()
    const ready = store.devices.filter((device) => device.state === 'device')
    if (ready.length === 1 && store.deviceWorkspaces.includes(ready[0].serial)) {
      showDeviceWorkspace(ready[0].serial)
      return
    }
    store.devicePicker = true
  } finally {
    pickerOpening = false
  }
}

export function closeDevicePicker(): void {
  store.devicePicker = false
}

/** 打开通用 JSON 面板：可从抓包正文带文本进来，也可空着打开让用户粘贴。 */
export function openJsonPanel(text = '', label = ''): void {
  store.jsonPanel = { open: true, text, label }
}

export function closeJsonPanel(): void {
  store.jsonPanel.open = false
}

/** Follow new device lines until the user stops or adb exits. Opens in its own tab. */
export async function startDeviceStream(options: DeviceCaptureOptions): Promise<boolean> {
  if (!store.tauriReady) {
    setNotice('请在 Tauri 客户端中连接设备')
    return false
  }
  // One device, one live capture. Two `adb logcat` children read the same ring buffer, and
  // "先清空缓冲区" on the second would wipe what the first is still collecting. Point at the
  // tab that already owns it instead of just refusing.
  const busy = store.tabs.find(
    (tab) => tab.stream && tab.info.source === 'stream' && tab.info.device === options.serial
  )
  if (busy) {
    activateTab(busy.id)
    setNotice(`设备 ${options.serial} 已经在实时抓取，先停掉再重新开始`)
    return false
  }
  // 设备日志不在左侧工作区列表里单列（它属于设备工作区，见 AppSidebar），设备页一次也只显示
  // 一份日志。上一次停止后留下的标签已经不可达，却仍占着 4 个名额中的一个；反复
  // 「开始 / 停止」会攒出看不见的标签，用户看到的就是「只有 2 个窗口却显示 4/4」。
  // 开始新抓取就丢掉这台设备的旧日志，保证一个设备只占一个名额。
  // 但先留住旧日志上的筛选：关掉当前标签会走 clearView() 把 store.filter 清空，
  // 新标签再按空筛选打开，用户点「重新开始」就等于被强制清掉了所有筛选条件。
  const previousTabs = store.tabs.filter((tab) => tab.info.device === options.serial)
  const carryTab = previousTabs.find((tab) => tab.id === store.activeId) ?? previousTabs[0] ?? null
  const carriedFilter = carryTab
    ? clone(carryTab.id === store.activeId ? store.filter : carryTab.filter)
    : null
  const carriedRuleId = carryTab
    ? carryTab.id === store.activeId
      ? store.activeRuleId
      : carryTab.activeRuleId
    : ''
  for (const previous of previousTabs) {
    closeTab(previous.id)
  }
  if (store.tabs.length >= MAX_TABS) {
    setNotice(`最多同时打开 ${MAX_TABS} 个日志，先关掉一个再开始抓取`)
    return false
  }
  store.error = ''
  // 后端拒绝「同设备第二份抓取」时，正常情况前端已经有那个标签（上面的 busy 分支会
  // 激活它）。但 webview 重载后内存 store 归零、后端流还在租约期内时，会出现「后端在
  // 抓、本地无标签」的死结。确认本地确实没有标签后，强制释放后端残留再重试一次。
  const attempt = async (allowRecovery: boolean): Promise<boolean> => {
    try {
      // 按设备记偏好：重新开始 / 再开抓面板时只认这台设备自己的设置。
      store.capturePrefs[options.serial] = { ...options }
      const info = await ipc.startDeviceStream(options)
      reportClientFlow('device.stream', '实时抓取已启动', JSON.stringify({
        sessionId: info.sessionId,
        serial: options.serial,
        entries: info.entryCount
      }))
      const stream: DeviceStreamInfo = {
        sessionId: info.sessionId,
        serial: options.serial,
        label: info.fileName,
        running: true,
        error: '',
        startedAt: Date.now()
      }
      await openTab(info, stream, carriedFilter, carriedRuleId)
      syncTimers()
      // `adb logcat` replays the existing buffer first, so a non-empty start is normal and
      // means "these lines already happened" — worth saying out loud once.
      const replayed = info.entryCount > 0 ? `（含设备缓冲区已有的 ${info.entryCount} 条）` : ''
      setNotice(`已在这台设备的「设备日志」工具里开始实时抓取${replayed}，切到别的工具也会继续接收`)
      return true
    } catch (e) {
      const message = errorMessage(e)
      const stillNoLocalTab = !store.tabs.some(
        (tab) =>
          tab.stream && tab.info.source === 'stream' && tab.info.device === options.serial
      )
      const refusedAsBusy =
        message.includes('另一份日志正在实时抓取') ||
        message.includes('已经在一个会话里实时抓取')
      if (allowRecovery && refusedAsBusy && stillNoLocalTab) {
        reportClientFlow('device.stream', '强制释放残留流后重试', JSON.stringify({
          serial: options.serial
        }))
        await ipc.releaseDeviceStream(options.serial).catch(() => {})
        return attempt(false)
      }
      store.error = message
      reportClientFlow('device.stream.error', '启动实时抓取失败', JSON.stringify({
        serial: options.serial,
        error: message
      }))
      return false
    }
  }
  return attempt(true)
}

let streamTimer: ReturnType<typeof setInterval> | null = null

/** The poller exists exactly while at least one tab is still receiving live lines. */
function syncTimers(): void {
  const needed = store.tabs.some((tab) => tab.stream)
  if (needed && !streamTimer) {
    streamTimer = setInterval(tickStreams, STREAM_POLL_MS)
  } else if (!needed && streamTimer) {
    clearInterval(streamTimer)
    streamTimer = null
  }
}

/** One tick covers every tab: the visible one repaints, the hidden ones only drain. */
function tickStreams(): void {
  for (const tab of [...store.tabs]) {
    if (!tab.stream) continue
    if (tab.id === store.activeId) void syncStream()
    else void pollInBackground(tab)
  }
}

/** Guards the "fetch the next page" offset against two concurrent callers (stream poll
 *  tick + scroll-triggered `loadMore`) both asking for the same offset. Shared by all tabs:
 *  switching tabs resets it, and a stale call only ever sees its own discarded response. */
let paging = false

/** Bumped whenever the visible session or filter changes, so slow responses cannot land on
 *  a tab they no longer belong to. */
let requestSeq = 0

/**
 * 清空已抓日志时递增：清空前发出的 poll / query 结果不得落地，否则旧日志会回填。
 * 与 `requestSeq`（筛选/分页）分开——清空不是筛选变化，但要作废的是同一批在途请求。
 */
let clearEpoch = 0

/** 时间轴有自己的序号：它是一次独立请求，不能借用 `requestSeq` 去改写查询的结果状态。 */
let timelineSeq = 0

/** Append newly matched entries. New lines always land at the end, so ascending order can
 *  keep the already-loaded page and just continue from `entries.length`. Descending order
 *  puts them on top, where a cheap re-query of page 0 is the correct move. */
async function appendNewMatches(): Promise<void> {
  const info = store.fileInfo
  if (!info || paging) return
  if (store.filter.order === 'desc') {
    await refresh()
    return
  }
  paging = true
  const loaded = store.entries.length
  const seq = requestSeq
  const epoch = clearEpoch
  try {
    const result = await ipc.queryLogs(info.sessionId, store.filter, loaded, PAGE_SIZE)
    // A filter change, another page load, or a clear landed while this query was in flight.
    // Without the epoch check an in-flight query started at offset 0 would restore the
    // just-cleared rows (loaded === 0 defeats the length guard).
    if (epoch !== clearEpoch || seq !== requestSeq || store.entries.length !== loaded) return
    if (result.matched > loaded) {
      store.entries = store.entries.concat(result.entries)
    }
    store.result = result
    // 实时日志会不断往轴上追加，密度图要跟着走。
    void refreshTimeline()
    // New lines can add hits; keep the counter honest without moving the cursor.
    if (store.filter.find) scheduleFind(false)
  } finally {
    paging = false
  }
}

/** Rebuild a returning tab's list when lines arrived while it was hidden.
 *
 *  Bounded on purpose: a long absence should not turn one tab switch into dozens of
 *  queries. Whatever is left over is still reachable by scrolling (`loadMore`). */
async function catchUp(): Promise<void> {
  for (let round = 0; round < 12; round++) {
    const matched = store.result?.matched ?? 0
    const loaded = store.entries.length
    if (loaded >= matched) return
    await appendNewMatches()
    if (store.entries.length === loaded) return
  }
}

/** Mirror the counters (and, when they changed, the filter facets) onto the file info. */
function applyStreamStatus(info: FileInfo, status: StreamStatus): void {
  info.totalLines = status.totalLines
  info.entryCount = status.entryCount
  info.unparsedLines = status.unparsedLines
  if (!status.running) {
    reportClientFlow('device.stream', '实时抓取已结束', JSON.stringify({
      sessionId: info.sessionId,
      entries: status.entryCount,
      unparsed: status.unparsedLines,
      error: status.error
    }))
  }
  if (status.facetsUpdated) {
    info.levels = status.levels
    info.tags = status.tags
    info.pids = status.pids
    info.packages = status.packages
  }
}

/** Pull the visible tab's live deltas into the table. */
async function syncStream(): Promise<void> {
  const info = store.fileInfo
  const device = store.deviceStream
  const tab = store.tabs.find((candidate) => candidate.id === info?.sessionId)
  // Same per-tab guard as `pollInBackground`: a slow poll must not stack another one.
  if (!info || !device || !tab || tab.polling) return
  tab.polling = true
  const sessionId = info.sessionId
  const epoch = clearEpoch
  try {
    const status: StreamStatus = await ipc.pollDeviceStream(sessionId)
    // 清空前发出的 poll：后端 generation 已丢弃它这批 pending，前端也不能让它的
    // 计数 / facets 落地，否则条目数会从 0 又跳回旧值。
    if (epoch !== clearEpoch) return
    // `info` and `device` belong to this tab, so writing them is safe even if the user
    // switched away mid-call. The flat mirror fields are not — those get a guard.
    applyStreamStatus(info, status)
    if (store.fileInfo?.sessionId !== sessionId) return
    await appendNewMatches()

    if (!status.running) {
      device.running = false
      info.streaming = false
      tab.stream = null
      store.deviceStream = null
      await ipc.stopDeviceStream(sessionId).catch(() => {})
      syncTimers()
      // Always name the tab: with several open, "抓取已结束" alone is ambiguous.
      setNotice(
        status.error
          ? `${device.label}：${status.error}`
          : `${device.label} 实时抓取已结束，共 ${status.entryCount} 条`
      )
    }
  } catch (e) {
    // 清空引起的在途 poll 报错不能当成抓取结束——否则会把正在跑的流停掉。
    // 下一轮 poll 会用清空后的新 generation 正常工作。
    if (epoch !== clearEpoch) return
    // The tab was closed, or the backend already cleaned the stream up. Both poll errors
    // mean the capture is over, so make sure no stale stream record blocks the device.
    tab.stream = null
    void ipc.stopDeviceStream(sessionId).catch(() => {})
    if (store.fileInfo?.sessionId === sessionId) {
      store.deviceStream = null
      store.error = errorMessage(e)
    }
    syncTimers()
  } finally {
    tab.polling = false
  }
}

/** Drain a hidden tab's stream so its backend buffer never grows unbounded, without
 *  touching the visible table. `activateTab` catches the table up on the way back in. */
async function pollInBackground(tab: SessionTab): Promise<void> {
  if (tab.polling || !tab.stream) return
  tab.polling = true
  try {
    const status = await ipc.pollDeviceStream(tab.id)
    applyStreamStatus(tab.info, status)
    if (!status.running) {
      tab.stream = null
      tab.info.streaming = false
      // Drop the backend entry as well: a device with a stale stream record would refuse
      // to start a new capture ("同一台设备同时只能有一个实时抓取") until the tab is closed.
      void ipc.stopDeviceStream(tab.id).catch(() => {})
      setNotice(
        status.error ? `${tab.title}：${status.error}` : `${tab.title} 实时抓取已结束`
      )
      syncTimers()
    }
  } catch (e) {
    tab.stream = null
    tab.info.streaming = false
    void ipc.stopDeviceStream(tab.id).catch(() => {})
    setNotice(`${tab.title}：${errorMessage(e)}`)
    syncTimers()
  } finally {
    tab.polling = false
  }
}

/** User-initiated stop for the visible tab: drain what is left, then kill the adb child. */
export async function stopDeviceStream(): Promise<void> {
  const info = store.fileInfo
  const tab = activeTab.value
  if (!info) {
    store.deviceStream = null
    return
  }
  try {
    const status = await ipc.pollDeviceStream(info.sessionId).catch(() => null)
    if (status) {
      applyStreamStatus(info, status)
      await appendNewMatches()
    }
    await ipc.stopDeviceStream(info.sessionId)
  } catch (e) {
    store.error = errorMessage(e)
  } finally {
    info.streaming = false
    store.deviceStream = null
    if (tab) tab.stream = null
    syncTimers()
    setNotice('已停止实时抓取，已收到的日志仍可继续筛选与导出')
  }
}

/**
 * 清空当前实时日志会话已抓到的内容：抓取不中断，之后只显示新进来的行。
 * 先作废在途请求、再乐观清视图，最后让后端清 session entries 与 reader pending 两半。
 */
export async function clearDeviceStream(): Promise<void> {
  const info = store.fileInfo
  const tab = activeTab.value
  // 已停止的抓取仍可清空（tab.stream 已置 null），但只认实时流会话——文件日志没有清空语义。
  if (!info || info.source !== 'stream' || !tab) return
  const sessionId = info.sessionId

  clearEpoch += 1
  const epoch = clearEpoch

  // 视图与 tab 快照一起清，切走再切回来也不会看到旧数据。
  store.entries = []
  store.result = null
  store.timeline = null
  store.selected = null
  store.scrollTop = 0
  clearFind()
  tab.entries = []
  tab.result = null
  tab.timeline = null
  tab.selected = null
  tab.scrollTop = 0
  // 计数立即归零，不等下一轮 poll（否则状态条在 800ms 内还显示旧条数）。
  info.entryCount = 0

  try {
    await ipc.clearDeviceStream(sessionId)
    if (epoch !== clearEpoch) return
    setNotice('已清空已抓日志，抓取继续')
  } catch (e) {
    if (epoch !== clearEpoch) return
    store.error = errorMessage(e)
    reportClientFlow('device.stream.clear.error', '清空已抓日志失败', JSON.stringify({
      sessionId,
      error: errorMessage(e)
    }))
  }
}

export async function refresh(): Promise<void> {
  if (!store.fileInfo) {
    store.result = null
    store.entries = []
    store.timeline = null
    return
  }
  const seq = ++requestSeq
  const epoch = clearEpoch
  store.loading = true
  try {
    const result = await ipc.queryLogs(store.fileInfo.sessionId, store.filter, 0, PAGE_SIZE)
    // A slower older request must not overwrite the result of a newer filter, and a
    // clear that landed mid-query must not restore the just-cleared rows.
    if (epoch !== clearEpoch || seq !== requestSeq) return
    store.result = result
    store.entries = result.entries
    store.error = ''
    // 表格先出来，时间轴随后补上：两者互不阻塞，图慢半拍也不会让列表空等。
    void refreshTimeline()
    // 「查找」不改变结果集，但命中位置依赖结果集 —— 换筛选/换规则后必须重算，
    // 否则「3 / 27」会停在上一套条件上。不自动跳转，避免把用户在看的位置拽走。
    if (store.filter.find) scheduleFind(false)
  } catch (e) {
    if (epoch !== clearEpoch || seq !== requestSeq) return
    store.error = errorMessage(e)
  } finally {
    if (seq === requestSeq) store.loading = false
  }
}

/**
 * 刷新时间轴分布。失败时保留上一张图 —— 它只是导航辅助，不值得为一次失败清空界面，
 * 也不该把错误横幅推给用户。
 */
async function refreshTimeline(): Promise<void> {
  const info = store.fileInfo
  if (!info) {
    store.timeline = null
    return
  }
  const seq = ++timelineSeq
  const epoch = clearEpoch
  try {
    const timeline = await ipc.logTimeline(info.sessionId, store.filter, TIMELINE_BINS)
    if (epoch !== clearEpoch || seq !== timelineSeq) return
    store.timeline = timeline
  } catch {
    // 见函数注释：静默保留旧图。
  }
}

export async function loadMore(): Promise<void> {
  if (!store.fileInfo || store.loadingMore || store.loading || paging) return
  const loaded = store.entries.length
  const matched = store.result?.matched ?? 0
  if (loaded >= matched) return
  const seq = requestSeq
  const epoch = clearEpoch
  store.loadingMore = true
  try {
    const result = await ipc.queryLogs(store.fileInfo.sessionId, store.filter, loaded, PAGE_SIZE)
    // Discard pages that belong to an older filter, were superseded, or predate a clear.
    if (epoch !== clearEpoch || seq !== requestSeq || store.entries.length !== loaded) return
    store.entries = store.entries.concat(result.entries)
  } catch (e) {
    if (epoch !== clearEpoch) return
    store.error = errorMessage(e)
  } finally {
    store.loadingMore = false
  }
}

/** 一次「跳到最新」最多补到多少条。再大就不值得整份塞进 webview（内存与渲染都会炸）。 */
const TAIL_MAX_ENTRIES = 100_000
/** 单次点击的补页预算。超时停在已加载处，绝不无限空转。 */
const TAIL_BUDGET_MS = 15_000

/** 是否有分页 / 刷新请求正在途中。 */
function pageInFlight(): boolean {
  return store.loading || store.loadingMore || paging
}

/** 让出一帧，给在途请求落地。 */
function breathe(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 16))
}

/**
 * 把当前结果集剩下的分页补齐，供「跳到最新」一次落到表尾。
 *
 * 「这轮没拿到新页」有两个完全不同的原因，必须分开对待：
 *  - **有请求在途**（刷新、滚动触发的续页、查找的翻页）：`loadMore` 的并发守卫会直接
 *    返回，这不是「到底了」。等它落地再试——否则一次点击只多出那 400 条，用户得反复点，
 *    正是「点一下加载一些、又提示点跳到最新」的成因。
 *  - **真取不到新页**（后端返回空 / 筛选在途中变了）：收手，绝不空转。
 *
 * 收尾只有三种：翻完了、撞上条数上限、超时。后两种停在已加载处并如实提示，不假装到底。
 *
 * @returns 是否真的补到了结果集末尾。调用方据此决定要不要继续显示「跳到最新」。
 */
export async function loadRemainingEntries(): Promise<boolean> {
  // 实时流的 matched 会一边补一边涨，给它更短的预算：追不上就不追，让轮询继续把新行送进来。
  const deadline = Date.now() + (store.deviceStream ? 3_000 : TAIL_BUDGET_MS)
  for (;;) {
    const matched = store.result?.matched ?? 0
    const loaded = store.entries.length
    if (loaded >= matched) return true
    if (loaded >= TAIL_MAX_ENTRIES || Date.now() > deadline) break
    await loadMore()
    if (store.entries.length > loaded) continue
    if (pageInFlight()) {
      await breathe()
      continue
    }
    // 没有在途请求却也没拿到新页：后端给不出更多了（或筛选刚变），收手。
    return false
  }
  const matched = store.result?.matched ?? 0
  if (store.entries.length >= matched) return true
  // 实时流的积压由轮询一页页继续追加，不需要「继续下滑」这种文件日志的提示。
  if (store.deviceStream) return false
  setNotice(
    `日志共命中 ${matched} 条，已定位到第 ${store.entries.length} 条；继续下滑可加载更多`
  )
  return false
}

let refreshTimer: ReturnType<typeof setTimeout> | null = null
export function scheduleRefresh(): void {
  if (refreshTimer) clearTimeout(refreshTimer)
  refreshTimer = setTimeout(() => {
    refreshTimer = null
    void refresh()
  }, 220)
}

export function updateFilter(partial: Partial<FilterSpec>, debounce = false): void {
  Object.assign(store.filter, partial)
  if (debounce) scheduleRefresh()
  else void refresh()
}

/* --------------------------------------------------- search vs. filter ---- */

/**
 * 两个独立关键字，可同时填写、叠加生效：
 *
 * - `search`（筛选）：参与 `compute_matches`，只显示匹配的行，命中数跟着变。
 * - `find`（查找）：不进过滤条件，只通过 `search_hits` 拿到命中位置，用于高亮和跳转。
 *   查找始终在 `search` 筛完的结果里进行 —— 「先收窄再找」是主要用法。
 *
 * 拆成两个字段而不是一个开关，是因为「筛选着 A、同时在结果里找 B」是真实需求。
 */
const SEARCH_DEBOUNCE_MS = 250
/** 命中位置最多取这么多条；再多也没人逐个跳，`total` 仍然准确。 */
const SEARCH_HIT_LIMIT = 5000

let findTimer: ReturnType<typeof setTimeout> | null = null
let findSeq = 0

/** 筛选关键字入口：收窄结果集。 */
export function updateSearch(term: string): void {
  updateFilter({ search: term }, true)
  scheduleRemember(term, 'filter')
}

/** 查找关键字入口：只定位，不改结果集；与筛选关键字并存。 */
export function updateFind(term: string): void {
  store.filter.find = term
  scheduleFind()
  scheduleRemember(term, 'find')
}

/** 查找条的正则/大小写开关：不碰筛选结果集，只重算查找命中。 */
export function updateFindFlags(partial: Partial<Pick<FilterSpec, 'findIsRegex' | 'findCaseSensitive'>>): void {
  Object.assign(store.filter, partial)
  scheduleFind()
}

/* --------------------------------------------------- search history ---- */

/**
 * Remember the keyword once it settles, not on every keystroke — a 600ms debounce means
 * typing "abc" records "abc" once instead of "a", "ab", "abc". Empty input is ignored
 * (clearing the box is not something worth recalling).
 */
const REMEMBER_DELAY_MS = 600
let rememberTimer: ReturnType<typeof setTimeout> | null = null

function scheduleRemember(term: string, mode: 'filter' | 'find'): void {
  if (rememberTimer) clearTimeout(rememberTimer)
  rememberTimer = setTimeout(() => {
    rememberTimer = null
    void rememberSearchNow(term, mode)
  }, REMEMBER_DELAY_MS)
}

async function rememberSearchNow(term: string, mode: 'filter' | 'find'): Promise<void> {
  const keyword = term.trim()
  if (!keyword || !store.tauriReady) return
  // history 条目的 mode 决定这组标志属于哪个框。
  const isRegex = mode === 'find' ? store.filter.findIsRegex : store.filter.isRegex
  const caseSensitive = mode === 'find' ? store.filter.findCaseSensitive : store.filter.caseSensitive
  try {
    store.searchHistory = await ipc.rememberSearch(keyword, mode, isRegex, caseSensitive)
  } catch {
    // History is a convenience; a failed write must not surface as an error to the user.
  }
}

export async function deleteSearchHistory(index: number): Promise<void> {
  try {
    store.searchHistory = await ipc.deleteSearchHistory(index)
  } catch {
    // best-effort: leave the in-memory list unchanged on failure
  }
}

export async function clearSearchHistory(): Promise<void> {
  try {
    store.searchHistory = await ipc.clearSearchHistory()
  } catch {
    // best-effort
  }
}

/**
 * Apply a remembered search. Restores the keyword into its own box (`filter` → 筛选,
 * `find` → 查找) plus the shared flags, then goes through the normal entry points.
 */
export function applySearchHistory(entry: SearchHistoryEntry): void {
  const mode: 'filter' | 'find' = entry.mode === 'find' ? 'find' : 'filter'
  // 按 mode 把标志写回对应的一组：查找条自己的开关与筛选那组互不影响。
  // 统一走 updateFilter，refresh() 在 find 非空时自己会 scheduleFind(false)。
  const flags = mode === 'find'
    ? { findIsRegex: entry.isRegex, findCaseSensitive: entry.caseSensitive }
    : { isRegex: entry.isRegex, caseSensitive: entry.caseSensitive }
  updateFilter({ [mode]: entry.keyword, ...flags } as Partial<FilterSpec>, false)
  // Reuse is itself an explicit search — bump it to the front of history.
  scheduleRemember(entry.keyword, mode)
}

export function clearFind(): void {
  findSeq++
  if (findTimer) {
    clearTimeout(findTimer)
    findTimer = null
  }
  store.searchHits = null
  store.searchCursor = -1
  store.searchError = ''
}

export function scheduleFind(autoJump = true): void {
  if (findTimer) clearTimeout(findTimer)
  findTimer = setTimeout(() => {
    findTimer = null
    void runFind(autoJump)
  }, SEARCH_DEBOUNCE_MS)
}

/**
 * `autoJump` is true when the user just typed (jump to the first hit). It is false when the
 * result set changed underneath a find — a live capture appending lines, a filter edit — in
 * which case the cursor must stay where it is, or streaming would yank the view back to hit 1
 * every 800ms.
 */
async function runFind(autoJump: boolean): Promise<void> {
  const info = store.fileInfo
  const term = store.filter.find
  if (!info || !term) {
    clearFind()
    return
  }
  const previous = currentHitIndex.value
  const seq = ++findSeq
  try {
    const hits = await ipc.searchHits(info.sessionId, store.filter, SEARCH_HIT_LIMIT)
    if (seq !== findSeq) return
    store.searchHits = hits
    store.searchError = ''
    if (autoJump) {
      store.searchCursor = -1
      // 有命中就直接停在第一个，省得用户再按一次。
      if (hits.total > 0) await gotoHit(0)
    } else {
      // 沿用原来的位置；那一行被筛掉时退回「未选中」，但不要自己跳走。
      store.searchCursor = previous < 0 ? -1 : hits.indices.indexOf(previous)
    }
  } catch (e) {
    if (seq !== findSeq) return
    store.searchHits = null
    store.searchError = errorMessage(e)
  }
}

/**
 * 把命中携带的「全局 index」（entry.index，在 session.entries 里的位置）换算成它在当前
 * 结果集 store.entries 里的显示下标——虚拟列表正是按这个下标布局的（第 k 行 → k*ROW_H）。
 * 两者只在「无过滤 + asc」时才恰好相等；一旦有筛选条件或 desc，全局 index 会远大于显示
 * 下标，直接拿去算 scrollTop 就会滚出列表、被 clamp 到底部，看起来就是「定位错了」。
 *
 * 目标行可能还没加载（分页），按需翻页直到它出现在 store.entries 中；返回 -1 表示到底
 * 也找不到（例如期间 filter 变了）。
 */
async function resolveDisplayRow(globalIndex: number): Promise<number> {
  let guard = 0
  while (guard < 500) {
    const pos = store.entries.findIndex((e) => e.index === globalIndex)
    if (pos >= 0) return pos
    const before = store.entries.length
    await loadMore()
    guard += 1
    if (store.entries.length > before) continue
    // 被在途请求（刷新 / 另一页）挡住不等于「到底了」：等它落地再试，否则查找会停在半路。
    if (pageInFlight()) {
      await breathe()
      continue
    }
    // 确实到底了，或期间 filter 变了导致这页取不回来 —— 别死循环。
    break
  }
  return -1
}

/** 跳到第 `pos` 个命中（环形，支持 `-1` 表示上一个）。 */
export async function gotoHit(pos: number): Promise<void> {
  const hits = store.searchHits
  if (!hits || hits.indices.length === 0) return
  const size = hits.indices.length
  const next = ((pos % size) + size) % size
  store.searchCursor = next
  const displayRow = await resolveDisplayRow(hits.indices[next])
  if (displayRow < 0) return
  // `seq` 让同一行的重复跳转也能触发滚动。index 用显示下标，不是全局 index。
  store.scrollTarget = { index: displayRow, seq: (store.scrollTarget?.seq ?? 0) + 1 }
}

export function nextHit(): void {
  void gotoHit(store.searchCursor + 1)
}

export function prevHit(): void {
  void gotoHit(store.searchCursor - 1)
}

/** 当前高亮的那一行（不是已加载条目里的序号，是 entries 的 index）。 */
export const currentHitIndex = computed(() => {
  const hits = store.searchHits
  const cursor = store.searchCursor
  if (!hits || cursor < 0 || cursor >= hits.indices.length) return -1
  return hits.indices[cursor]
})

export function resetFilter(): void {
  const findTerm = store.filter.find
  const findIsRegex = store.filter.findIsRegex
  const findCaseSensitive = store.filter.findCaseSensitive
  store.filter = emptyFilter()
  // 「查找」不属于筛选：清空筛选连筛选关键字 + 筛选标志一起清掉，但保留查找词与标志。
  store.filter.find = findTerm
  store.filter.findIsRegex = findIsRegex
  store.filter.findCaseSensitive = findCaseSensitive
  store.activeRuleId = ''
  clearFind()
  void refresh()
  if (findTerm) scheduleFind()
}

export function applyRule(rule: Rule): void {
  store.filter.group = clone(rule.group)
  store.activeRuleId = rule.id
  void refresh()
}

export function clearRule(): void {
  store.filter.group = null
  store.activeRuleId = ''
  void refresh()
}

export function newRule(categoryId: string = UNCATEGORIZED): Rule {
  const now = Date.now()
  return {
    id: `custom-${now}`,
    name: '新规则',
    description: '',
    color: '#38bdf8',
    builtin: false,
    categoryId,
    group: {
      logic: 'AND',
      conditions: [
        {
          id: `c-${now}`,
          field: 'message',
          op: 'contains',
          value: '',
          caseSensitive: false,
          negate: false
        }
      ]
    }
  }
}

export function ruleFromTemplate(template: Rule): Rule {
  const copy = clone(template)
  copy.id = `custom-${Date.now()}`
  copy.builtin = false
  copy.name = `${copy.name}（副本）`
  // Keep the template's category so the copy lands next to it in the sidebar.
  return copy
}

export function newCategory(): RuleCategory {
  return {
    id: '',
    name: '',
    description: '',
    color: '#34d399',
    builtin: false
  }
}

export async function saveRule(rule: Rule): Promise<void> {
  try {
    applyRuleBundle(await ipc.saveCustomRule(rule))
    setNotice(`已保存规则「${rule.name}」`)
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export async function deleteRule(id: string): Promise<void> {
  try {
    applyRuleBundle(await ipc.deleteCustomRule(id))
    if (store.activeRuleId === id) clearRule()
    setNotice('规则已删除')
  } catch (e) {
    store.error = errorMessage(e)
  }
}

/** Returns the saved category id (generated by Rust for new ones), or null on failure. */
export async function saveCategory(category: RuleCategory): Promise<string | null> {
  const before = new Set(store.categories.map((c) => c.id))
  try {
    const view = await ipc.saveRuleCategory(category)
    applyRuleBundle(view)
    const created = view.categories.find((c) => !before.has(c.id) && !c.builtin)
    const id = category.id || created?.id || ''
    setNotice(`已保存分组「${category.name}」`)
    return id
  } catch (e) {
    store.error = errorMessage(e)
    return null
  }
}

export async function deleteCategory(id: string): Promise<void> {
  try {
    applyRuleBundle(await ipc.deleteRuleCategory(id))
    setNotice('分组已删除，组内规则已移到「未分组」')
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export async function testRule(rule: Rule): Promise<void> {
  if (!store.fileInfo) {
    setNotice('请先打开日志文件再测试规则')
    return
  }
  const filter: FilterSpec = { ...emptyFilter(), group: clone(rule.group) }
  try {
    const result = await ipc.queryLogs(store.fileInfo.sessionId, filter, 0, 0)
    store.testCount = result.matched
    setNotice(`规则「${rule.name}」命中 ${result.matched} / ${result.total} 条`)
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export async function exportFilteredFile(): Promise<void> {
  if (!store.fileInfo || !store.tauriReady) return
  try {
    const base = store.fileInfo.fileName.replace(/\.[^.]+$/, '')
    const stamp = new Date().toISOString().replace(/[:.]/g, '-').slice(0, 19)
    const dest = await saveDialog({
      title: '导出筛选结果',
      defaultPath: `${base}-filtered-${stamp}.log`,
      filters: [{ name: '日志文件', extensions: ['log', 'txt'] }]
    })
    if (!dest) return
    const count = await ipc.exportFiltered(store.fileInfo.sessionId, store.filter, dest)
    setNotice(`已导出 ${count} 条日志到 ${dest}`)
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export async function exportRulesFile(): Promise<void> {
  if (!store.tauriReady) return
  try {
    const dest = await saveDialog({
      title: '导出自定义规则与分组',
      defaultPath: 'loglens-rules.json',
      filters: [{ name: 'JSON', extensions: ['json'] }]
    })
    if (!dest) return
    const count = await ipc.exportRulesToFilePath(dest)
    setNotice(`已导出 ${count} 条自定义规则（含分组）`)
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export async function importRulesFile(): Promise<void> {
  if (!store.tauriReady) return
  try {
    const picked = await openDialog({
      multiple: false,
      directory: false,
      title: '导入自定义规则与分组',
      filters: [{ name: 'JSON', extensions: ['json'] }]
    })
    if (typeof picked !== 'string' || !picked) return
    applyRuleBundle(await ipc.importRulesFromFilePath(picked))
    setNotice('规则与分组导入完成')
  } catch (e) {
    store.error = errorMessage(e)
  }
}

export function groupSummary(group: RuleGroup | null): string {
  if (!group || group.conditions.length === 0) return ''
  return `${group.conditions.length} 个条件 · ${group.logic}`
}

/* ---------------- grouping, search and collapse ---------------- */

export interface RuleSection {
  id: string
  name: string
  description: string
  color: string
  builtin: boolean
  /** Rules visible after applying the search query. */
  rules: Rule[]
  /** Rules in the section before searching. */
  total: number
}

export const uncategorisedCategory: RuleCategory = {
  id: UNCATEGORIZED,
  name: '未分组',
  description: '尚未归入任何分组的规则',
  color: '#64748b',
  builtin: false
}

function ruleHaystack(rule: Rule, category: RuleCategory): string {
  const parts: string[] = [
    category.name,
    category.description,
    rule.name,
    rule.description,
    rule.builtin ? '内置 模板 template builtin' : '自定义 规则 custom'
  ]
  for (const c of rule.group?.conditions ?? []) {
    parts.push(c.field, c.op, c.value)
  }
  return parts.join(' ').toLowerCase()
}

/** All whitespace-separated terms must match (AND). Searches names, descriptions,
 *  category names and condition values — not just the rule title. */
export function matchesQuery(rule: Rule, category: RuleCategory, query: string): boolean {
  const terms = query.toLowerCase().trim().split(/\s+/).filter(Boolean)
  if (terms.length === 0) return true
  const haystack = ruleHaystack(rule, category)
  return terms.every((term) => haystack.includes(term))
}

export const searching = computed<boolean>(() => store.ruleSearch.trim().length > 0)

export const totalRuleCount = computed<number>(
  () => store.templates.length + store.rules.length
)

export const visibleSections = computed<RuleSection[]>(() => {
  const all = [...store.templates, ...store.rules]
  const categories = [...store.categories, uncategorisedCategory]
  const query = store.ruleSearch.trim()

  const sections: RuleSection[] = categories.map((category) => {
    const inSection = all.filter((r) => (r.categoryId || UNCATEGORIZED) === category.id)
    return {
      id: category.id,
      name: category.name,
      description: category.description,
      color: category.color,
      builtin: category.builtin,
      total: inSection.length,
      rules: inSection.filter((r) => matchesQuery(r, category, query))
    }
  })

  // Built-in categories first, then user categories by name, uncategorised last.
  const rank = (s: RuleSection): number =>
    s.id === UNCATEGORIZED ? 2 : s.builtin ? 0 : 1
  return sections
    .filter((s) =>
      query ? s.rules.length > 0 : s.total > 0 || (!s.builtin && s.id !== UNCATEGORIZED)
    )
    .sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name, 'zh-Hans-CN'))
})

export const visibleRuleCount = computed<number>(() =>
  visibleSections.value.reduce((sum, s) => sum + s.rules.length, 0)
)

export function isCollapsed(id: string): boolean {
  // A search always expands matching sections, otherwise results look hidden.
  return !searching.value && store.collapsed[id] === true
}

export function toggleCategory(id: string): void {
  store.collapsed[id] = !store.collapsed[id]
}

export function expandAll(): void {
  store.collapsed = {}
}
