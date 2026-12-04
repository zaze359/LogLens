<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted } from 'vue'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import AppSidebar from './components/AppSidebar.vue'
import WelcomePanel from './components/WelcomePanel.vue'
import LogPane from './components/LogPane.vue'
import LogDetail from './components/LogDetail.vue'
import DevicePage from './components/device/DevicePage.vue'
import DeviceWorkbenchHead from './components/device/DeviceWorkbenchHead.vue'
import DeviceCaptureBar from './components/device/DeviceCaptureBar.vue'
import DevicePickerDialog from './components/device/DevicePickerDialog.vue'
import LogCaptureTab from './components/device/LogCaptureTab.vue'
import ImportOverlay from './components/ImportOverlay.vue'
import ErrorLogPanel from './components/ErrorLogPanel.vue'
import JsonFormatPanel from './components/JsonFormatPanel.vue'
import ProxyServerPanel from './components/ProxyServerPanel.vue'
import UpdatePanel from './components/UpdatePanel.vue'
import { DEVICE_OPERATIONS } from './components/device/operations'
import { deviceBySerial, deviceOp, init, loadFile, store } from './stores/session'

let unlistenDrop: (() => void) | null = null

/** 当前设备里选中的工具；不在设备工作区时为空。 */
const currentOp = computed<string>(() =>
  store.deviceView && store.activeSerial ? deviceOp(store.activeSerial) : ''
)

/**
 * 没有任何工作区时给一个清爽的入口页，而不是直接摊开空日志面板。导入中要等标签真正建好
 * 再让位，否则导入卡片延迟出现的那几百毫秒会露出空面板。
 */
const welcomeVisible = computed<boolean>(
  () =>
    !store.deviceView &&
    store.tabs.length === 0 &&
    store.deviceWorkspaces.length === 0
)

/**
 * 日志面板什么时候可见：本地文件工作区一直在看它（除了入口页）；设备工作区里只有选中
 * 「设备日志」工具、且这台设备已经有日志时看它。隐藏时只是 `v-show`，实时流与滚动位置都留着。
 */
const logVisible = computed<boolean>(() => {
  if (!store.deviceView) return !welcomeVisible.value
  return currentOp.value === 'log' && !needCapture.value
})

const deviceHasLog = computed<boolean>(() =>
  store.tabs.some((tab) => tab.info.device === store.activeSerial)
)

/** 选了「设备日志」工具但这台设备还没有日志：显示「抓一份」的入口。 */
const needCapture = computed<boolean>(
  () =>
    store.deviceView &&
    !!store.activeSerial &&
    currentOp.value === 'log' &&
    !deviceHasLog.value
)

const deviceReady = computed<boolean>(
  () => store.devices.find((d) => d.serial === store.activeSerial)?.state === 'device'
)

/** 设备页只在选中非「设备日志」工具时显示；日志工具的内容是共用的日志面板。 */
function deviceToolVisible(serial: string): boolean {
  if (!store.deviceView || store.activeSerial !== serial) return false
  return deviceOp(serial) !== 'log'
}

/* ---- 右侧标题栏：把旧顶栏的文件元信息收进当前工作区的标题行 ---- */
const device = computed(() => deviceBySerial(store.activeSerial))
const headTitle = computed<string>(() => {
  if (store.deviceView) return device.value?.model || store.activeSerial || '设备工作区'
  return store.fileInfo?.fileName || '未打开日志'
})
const readableSize = computed<string>(() => {
  const bytes = store.fileInfo?.sizeBytes ?? 0
  if (bytes <= 0) return ''
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`
})
const deviceState = computed<string>(() => device.value?.state || '')
const currentOpLabel = computed<string>(
  () => DEVICE_OPERATIONS.find((op) => op.id === currentOp.value)?.label || ''
)
const sourceBadge = computed<string>(() =>
  store.fileInfo?.source === 'stream' ? '实时' : ''
)
const sourceTitle = computed<string>(() => {
  if (!store.fileInfo) return ''
  if (store.fileInfo.source === 'file') return store.fileInfo.path
  const adb = store.fileInfo.streaming ? '正在通过 adb logcat 实时抓取' : '已结束的 adb logcat 实时抓取'
  return `${adb}（${store.fileInfo.device}）`
})

onMounted(async () => {
  await init()
  if (!store.tauriReady) return
  try {
    // Native drag & drop gives us real absolute paths (HTML5 File objects do not).
    unlistenDrop = await getCurrentWebview().onDragDropEvent((event: unknown) => {
      const payload = (event as { payload?: { type?: string; paths?: string[] } } | null)?.payload
      if (payload?.type === 'drop' && payload.paths && payload.paths.length > 0) {
        void loadFile(payload.paths[0])
      }
    })
  } catch {
    // Drag & drop is an enhancement; the file picker remains available.
  }
})

onBeforeUnmount(() => {
  unlistenDrop?.()
})
</script>

<template>
  <div class="app-shell">
    <AppSidebar />

    <main class="app-main">
      <header class="workspace-head">
        <strong class="workspace-head-title" :title="sourceTitle || headTitle">{{ headTitle }}</strong>
        <div v-if="store.deviceView" class="workspace-head-meta">
          <span class="mono">{{ store.activeSerial }}</span>
          <span class="device-page-state" :class="{ warn: deviceState !== 'device' }">
            {{ deviceState === 'device' ? '已连接' : deviceState || '未连接' }}
          </span>
          <span v-if="currentOpLabel">{{ currentOpLabel }}</span>
        </div>
        <div v-else-if="store.fileInfo" class="workspace-head-meta">
          <span v-if="readableSize">{{ readableSize }}</span>
          <span>{{ store.fileInfo.totalLines.toLocaleString() }} 行</span>
          <span>{{ store.fileInfo.entryCount.toLocaleString() }} 条</span>
          <span v-if="store.fileInfo.unparsedLines > 0" class="muted">
            未识别 {{ store.fileInfo.unparsedLines }}
          </span>
        </div>
        <div v-else class="workspace-head-meta muted">尚未载入日志 · 从左侧新建工作区或直接拖入文件</div>
        <div class="spacer" />
        <span v-if="sourceBadge" class="source-badge" :class="{ live: store.fileInfo?.source === 'stream' }">
          <span v-if="store.fileInfo?.source === 'stream'" class="live-dot" />
          {{ sourceBadge }}
        </span>
      </header>

      <div v-if="store.error" class="banner">
        <span>{{ store.error }}</span>
        <div class="spacer" />
        <button class="btn btn-ghost btn-sm" @click="store.error = ''">关闭</button>
      </div>
      <div v-else-if="!store.tauriReady" class="banner info">
        浏览器预览模式：界面可查看，本地文件读写、设备抓取与规则持久化请在 Tauri 客户端中运行（npm run tauri dev）。
      </div>

      <!--
        内容区：设备工具的切换留在左侧工作区下面，这里只负责显示当前工作区的内容。
        日志面板与每台设备页面常驻挂载（v-show），切工具不会打断正在跑的采集。
      -->
      <section class="content-stage">
        <DeviceWorkbenchHead
          v-if="store.deviceView && store.activeSerial"
          :serial="store.activeSerial"
        />
        <DeviceCaptureBar v-show="store.deviceView && logVisible" :serial="store.activeSerial" />

        <WelcomePanel v-if="welcomeVisible" />

        <LogPane v-show="logVisible" />

        <div v-show="needCapture" class="capture-empty">
          <div class="capture-empty-card">
            <p class="capture-empty-title">这台设备还没有日志</p>
            <LogCaptureTab :serial="store.activeSerial" :device-ready="deviceReady" />
          </div>
        </div>

        <DevicePage
          v-for="serial in store.deviceWorkspaces"
          :key="serial"
          v-show="deviceToolVisible(serial)"
          :serial="serial"
        />
      </section>

      <!-- 日志详情固定在右侧下半区，不再以抽屉盖住日志表格 -->
      <LogDetail />

      <DevicePickerDialog v-if="store.devicePicker" />

      <ErrorLogPanel v-if="store.errorLogOpen" />

      <JsonFormatPanel v-if="store.jsonPanel.open" />

      <!-- 独立代理不属于任何设备，所以挂在应用层，而不是设备工作区里 -->
      <ProxyServerPanel v-if="store.proxyPanelOpen" />

      <UpdatePanel v-if="store.updateOpen" />

      <Transition name="fade">
        <ImportOverlay v-if="store.importTask?.visible" />
      </Transition>

      <div v-if="store.notice" class="toast">{{ store.notice }}</div>
    </main>
  </div>
</template>
