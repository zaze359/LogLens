<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import {
  closeProxyPanel,
  DEFAULT_PROXY_PORT,
  loadProxyPort,
  openBodyDir,
  refreshProxyServer,
  saveProxyPort,
  startProxyServer,
  stopProxyServer,
  store
} from '../stores/session'
import { errorMessage, ipc } from '../lib/ipc'
import type { NetworkRequest } from '../types'

/**
 * 网络代理：本机开一个普通 HTTP 代理，不绑定任何设备、不碰 adb。
 *
 * 与设备里的「开始原生接口采集」分工：那边是把「开代理 + 给这台设备设代理」打包成一步
 * 自动化；这里只负责开代理，任何客户端（另一台手机、模拟器、已手动配好代理的 App）
 * 只要把代理指向这里显示的地址，请求就会出现在下面，按来源 IP 分组。
 */
/**
 * 状态不放在组件里：侧栏要常驻显示，面板关掉后也要继续跟踪，所以唯一事实来源是
 * `store.proxyServer`，这里只读它。
 */
const status = computed(() => store.proxyServer)
/** 后端每次 poll 只返回新增的行，追加时要一个稳定的 key：后端没有全局序号。 */
let seq = 0
type Row = NetworkRequest & { key: number }
const rows = ref<Row[]>([])
const busy = ref(false)
const error = ref('')
const copied = ref(false)
/** 超大响应体的落盘目录，只读展示。 */
const bodyDir = ref('')

/** 用户手动指定的端口（默认 18999，记住上次的选择）。 */
const portInput = ref(String(loadProxyPort()))
const portError = ref('')
const guideOpen = ref(false)

const live = computed(() => !!status.value?.running)
const endpoint = computed(() => status.value?.endpoint ?? '')
const actualPort = computed(() => status.value?.port ?? 0)

/** 端口输入是否合法（1–65535 的整数）。 */
function validPortNumber(raw: string): number | null {
  const v = raw.trim()
  if (!/^\d+$/.test(v)) return null
  const n = Number(v)
  return n >= 1 && n <= 65535 ? n : null
}

const normalizedWanted = computed(() => String(validPortNumber(portInput.value) ?? DEFAULT_PROXY_PORT))
/**
 * 指定端口被占用时后端会退到系统分配端口：比较「用户指定端口」与「实际监听端口」即可识别，
 * 明确告知用户，而不是让地址悄悄变化。
 */
const portFellBack = computed(
  () => live.value && actualPort.value > 0 && String(actualPort.value) !== normalizedWanted.value
)

function onPortInput(): void {
  portError.value = validPortNumber(portInput.value) === null ? '端口需为 1–65535 之间的整数' : ''
}

/** 按来源地址分组：同一台客户端的所有请求归到一组，组内按时间先后。 */
const groups = computed(() => {
  const byDevice = new Map<string, Row[]>()
  for (const row of rows.value) {
    const key = row.device || '未知来源'
    const list = byDevice.get(key) ?? []
    list.push(row)
    byDevice.set(key, list)
  }
  return [...byDevice.entries()].map(([device, list]) => ({
    device,
    rows: list,
    last: list[list.length - 1]?.timeKey ?? ''
  }))
})
const activeSource = ref('')
/** 当前展示的分组：选中项仍在则用它，否则回落到第一组。 */
const activeGroup = computed(
  () => groups.value.find((g) => g.device === activeSource.value) ?? groups.value[0] ?? null
)
const shownRows = computed(() => activeGroup.value?.rows ?? [])

/** 状态色编码：2xx 绿 / 3xx 黄 / 4xx·5xx 红；错误行标红。 */
function statusClass(row: { status?: number | string; error?: string }): string {
  const code = Number(row.status)
  if (!code) return row.error ? 'px-st err' : ''
  if (code >= 200 && code < 300) return 'px-st ok'
  if (code >= 300 && code < 400) return 'px-st redir'
  return 'px-st err'
}

let timer: ReturnType<typeof setInterval> | null = null
let polling = false

function stopPolling(): void {
  if (timer !== null) {
    clearInterval(timer)
    timer = null
  }
}

async function poll(): Promise<void> {
  if (polling || !live.value) return
  polling = true
  try {
    const fresh = await ipc.pollProxyServer()
    if (fresh.length > 0) {
      rows.value = [...rows.value, ...fresh.map((row) => ({ ...row, key: ++seq }))]
      // 只保留最近 500 条：面板是临时取证用的，无限增长会拖慢整个窗口。
      if (rows.value.length > 500) rows.value = rows.value.slice(-500)
    }
    error.value = ''
  } catch (e) {
    // 采集还在跑时不因一次读取失败就停：与抓包表格同一套策略。
    error.value = `读取代理请求失败，正在重试：${errorMessage(e)}`
  } finally {
    polling = false
  }
}

function ensurePolling(): void {
  if (timer === null && live.value) timer = setInterval(() => void poll(), 800)
}

async function toggle(): Promise<void> {
  if (busy.value) return
  busy.value = true
  error.value = ''
  try {
    if (live.value) {
      await stopProxyServer()
      stopPolling()
    } else {
      const port = validPortNumber(portInput.value)
      if (port === null) {
        portError.value = '端口需为 1–65535 之间的整数'
        return
      }
      // 用户手动指定端口；记住这次选择，下次启动沿用。
      saveProxyPort(port)
      await startProxyServer(port)
      rows.value = []
      activeSource.value = ''
      ensurePolling()
    }
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = false
  }
}

async function copyEndpoint(): Promise<void> {
  if (!endpoint.value) return
  try {
    await navigator.clipboard.writeText(endpoint.value)
    copied.value = true
    setTimeout(() => (copied.value = false), 1600)
  } catch {
    error.value = '复制失败，请手动选中地址复制'
  }
}

function clearRows(): void {
  rows.value = []
  activeSource.value = ''
}

onMounted(async () => {
  // 面板是"查看"入口：状态store 里已有就先用，没有或过期才问一次后端。
  await refreshProxyServer()
  bodyDir.value = await ipc.bodyDirLocation()
  ensurePolling()
})

onBeforeUnmount(() => {
  // 面板关掉不等于代理关掉：用户可能正靠它抓别的设备。轮询停在这里，代理保持开启。
  stopPolling()
})
</script>

<template>
  <div class="modal-mask">
    <div class="modal proxy-modal">
      <div class="modal-head">
        <span>网络代理</span>
        <span class="badge" :class="{ 'proxy-on': live }">{{ live ? '运行中' : '未开启' }}</span>
        <div class="spacer" />
        <button class="btn btn-ghost btn-sm" title="关闭面板（不停止代理）" @click="closeProxyPanel">
          ×
        </button>
      </div>

      <div class="proxy-body">
        <!-- 状态英雄卡：状态 + 端口 + 地址 + 统计 + 主操作，一个焦点讲清 -->
        <section class="px-hero" :data-state="live ? 'on' : 'off'">
          <div class="px-hero-top">
            <div class="px-orb" aria-hidden="true">
              <svg viewBox="0 0 20 20"><circle cx="10" cy="10" r="7" /><path d="M3 10h14M10 3c2.2 2 2.2 12 0 14M10 3c-2.2 2-2.2 12 0 14" /></svg>
            </div>
            <div class="px-hero-text">
              <div class="px-state-line">
                <b>{{ live ? '代理正在运行' : '代理未开启' }}</b>
                <span class="px-kind">内建抓包代理</span>
              </div>
              <p class="px-state-desc">
                {{
                  live
                    ? '把任意设备的 HTTP 代理指向下面的地址，请求会实时出现在本页。'
                    : '指定端口并开启后，把设备代理指向显示的地址，即可抓取它的 HTTP 请求。'
                }}
              </p>
            </div>
          </div>

          <!-- 端口手动指定：运行时锁定，未运行时可改 -->
          <div class="px-port-row">
            <label class="px-port-label" for="px-port">监听端口</label>
            <input
              id="px-port"
              v-model="portInput"
              class="px-port-input mono"
              :class="{ bad: !!portError }"
              type="text"
              inputmode="numeric"
              maxlength="5"
              :disabled="live"
              aria-describedby="px-port-hint"
              @input="onPortInput"
            />
            <span id="px-port-hint" class="px-port-hint" :class="{ bad: !!portError }">
              {{ portError || `1–65535，默认 ${DEFAULT_PROXY_PORT} · 由你指定，不会自动改用其他端口` }}
            </span>
            <span v-if="live" class="px-lock">运行中不可修改</span>
          </div>

          <!-- 地址即操作：整块可点复制 -->
          <div
            v-if="live"
            class="px-addr"
            role="button"
            tabindex="0"
            title="点击复制代理地址"
            @click="copyEndpoint"
            @keydown.enter.prevent="copyEndpoint"
            @keydown.space.prevent="copyEndpoint"
          >
            <svg class="px-addr-ico" viewBox="0 0 20 20" aria-hidden="true"><circle cx="10" cy="10" r="6.5" /><path d="M3.5 10h13M10 3.5c2 2.2 2 10.8 0 13M10 3.5c-2 2-2 10.8 0 13" /></svg>
            <span class="px-addr-val mono">{{ endpoint }}</span>
            <span class="px-copy" :class="{ done: copied }">
              <svg viewBox="0 0 20 20" aria-hidden="true"><rect x="6.5" y="6.5" width="10" height="10" rx="2" /><path d="M13.5 6.5V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v6.5a2 2 0 0 0 2 2h1.5" /></svg>
              {{ copied ? '已复制' : '复制地址' }}
            </span>
          </div>

          <div v-if="live" class="px-metrics">
            <span class="px-metric"><i>监听</i><b class="mono">{{ status?.lan }}:{{ status?.port }}</b></span>
            <span class="px-metric"><i>来源</i><b class="mono">{{ status?.sources ?? 0 }} 个</b></span>
            <span class="px-metric"><i>请求</i><b class="mono">{{ rows.length }} 条</b></span>
          </div>

          <div class="px-actions">
            <button
              class="btn"
              :class="live ? 'btn-danger' : 'btn-primary'"
              :disabled="busy || (!live && !!portError)"
              @click="toggle"
            >
              {{ busy ? '处理中…' : live ? '停止代理' : '开启代理' }}
            </button>
            <button v-if="live" class="btn btn-ghost" title="响应体正文落盘目录" @click="openBodyDir">
              打开响应体目录
            </button>
          </div>
        </section>

        <!-- 端口退让提示：指定端口被占用、后端换了端口时，明确告知而非静默 -->
        <div v-if="portFellBack" class="px-notice warn">
          <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M10 3 2.8 16h14.4L10 3Z" /><path d="M10 8v4M10 14h.01" /></svg>
          <span>
            端口 <b class="mono">{{ normalizedWanted }}</b> 已被其他程序占用，当前实际监听在
            <b class="mono">{{ actualPort }}</b>。由于端口是你手动指定的，代理没有按预期工作——
            请停止后换一个端口重试，或关闭占用该端口的程序。
          </span>
        </div>

        <div v-if="error" class="px-notice err">
          <svg viewBox="0 0 20 20" aria-hidden="true"><circle cx="10" cy="10" r="7.5" /><path d="M10 6.5v4M10 13h.01" /></svg>
          <span>{{ error }}</span>
        </div>

        <!-- 响应体目录（保留入口，弱化为次要信息行） -->
        <div class="px-bodydir">
          <span class="px-bodydir-label">响应体目录</span>
          <input
            class="select mono"
            :value="bodyDir || '路径未知'"
            readonly
            title="响应体正文落盘于此，接口详情可按需读取全文"
          />
          <button class="btn btn-ghost btn-sm" title="在系统文件管理器中打开该目录" @click="openBodyDir">打开目录</button>
        </div>

        <!-- 使用指引（折叠降噪） -->
        <div class="px-guide" :class="{ open: guideOpen }">
          <button class="px-guide-head" :aria-expanded="guideOpen" @click="guideOpen = !guideOpen">
            <svg class="px-chev" viewBox="0 0 20 20" aria-hidden="true"><path d="m7 4 6 6-6 6" /></svg>
            如何使用这个代理（3 步）
          </button>
          <div v-if="guideOpen" class="px-guide-body">
            <div class="px-step"><span class="px-step-n">1</span><span>确保手机与电脑在<b>同一局域网</b>。</span></div>
            <div class="px-step"><span class="px-step-n">2</span><span>在手机 WLAN 详情里，把 <b>HTTP 代理</b> 手动设为上面的地址，请求会出现在下方。</span></div>
            <div class="px-step"><span class="px-step-n">3</span><span><b>完全退出并重新打开</b>被测 App——已运行的进程不会继承新代理。</span></div>
          </div>
        </div>

        <!-- 抓到的请求：按来源 IP 切换 -->
        <div class="px-sec-head">
          <h2>抓到的请求</h2>
          <span class="px-line" />
          <span class="px-meta">按来源 IP 分组</span>
        </div>
        <div v-if="groups.length > 1" class="px-sources">
          <button
            v-for="group in groups"
            :key="group.device"
            class="px-source"
            :class="{ on: group.device === activeGroup?.device }"
            @click="activeSource = group.device"
          >
            <span class="mono">{{ group.device }}</span>
            <span class="px-source-cnt">{{ group.rows.length }}</span>
          </button>
        </div>
        <div class="px-table-wrap">
          <table class="net-table">
            <thead>
              <tr><th style="width:96px">时间</th><th style="width:56px">方法</th><th>URL</th><th style="width:62px">状态</th><th style="width:78px">耗时</th></tr>
            </thead>
            <tbody>
              <tr v-for="row in shownRows" :key="row.key">
                <td class="mono">{{ row.timeKey || '—' }}</td>
                <td class="mono px-method">{{ row.method }}</td>
                <td class="mono net-url" :title="row.url">{{ row.url }}</td>
                <td class="mono" :class="statusClass(row)">{{ row.status || row.error || '—' }}</td>
                <td class="mono">{{ row.durationMs }} ms</td>
              </tr>
              <tr v-if="shownRows.length === 0">
                <td colspan="5" class="px-empty">
                  {{ live ? '等待客户端连接…（把设备代理指向上面的地址后，请求会自动出现在这里）' : '代理尚未开启。' }}
                </td>
              </tr>
            </tbody>
          </table>
        </div>

        <p class="px-foot">
          抓包内容按原文保存，含 token / Cookie 等凭据，请勿随意外发。关闭面板不会停止代理；停止后设备代理会自动还原为直连。
        </p>
      </div>

      <div class="modal-foot">
        <button class="btn btn-ghost btn-sm" :disabled="rows.length === 0" @click="clearRows">
          清空列表
        </button>
      </div>
    </div>
  </div>
</template>
