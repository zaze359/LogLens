<script setup lang="ts">
import { computed, ref } from 'vue'
import {
  activateTab,
  closeDeviceWorkspace,
  closeTab,
  deviceBySerial,
  deviceOp,
  openDevicePicker,
  openErrorLog,
  openJsonPanel,
  openProxyPanel,
  openUpdatePanel,
  pickAndLoadFile,
  setDeviceOp,
  showDeviceWorkspace,
  store
} from '../stores/session'
import type { SessionTab } from '../stores/session'
import { DEVICE_OPERATIONS } from './device/operations'

/**
 * 左侧导航：快捷入口 + 工作区。工作区就是「一台设备」或「一个日志文件」，设备下面的
 * 控制 / 日志 / 抓包是这台设备的工具，不是另外的工作区，所以跟着设备一起展开和关闭。
 */
const newMenuOpen = ref(false)
const filterOpen = ref(false)
const workspaceQuery = ref('')

const fileTabs = computed<SessionTab[]>(() => store.tabs.filter((tab) => !tab.info.device))
const proxyLive = computed<boolean>(() => !!store.proxyServer?.running)

const updateTitle = computed<string>(() => {
  const found = store.update.available
  return found ? `发现新版本 ${found.version}，点击查看` : '查看版本并检查更新'
})

function matches(label: string): boolean {
  return label.toLowerCase().includes(workspaceQuery.value.trim().toLowerCase())
}

const visibleDevices = computed<string[]>(() =>
  store.deviceWorkspaces.filter((serial) => matches(deviceLabel(serial)) || matches('设备'))
)

const visibleFiles = computed<SessionTab[]>(() =>
  fileTabs.value.filter((tab) => matches(tab.title) || matches('文件'))
)

const noMatches = computed<boolean>(
  () => !!workspaceQuery.value.trim() && !visibleDevices.value.length && !visibleFiles.value.length
)

function deviceLabel(serial: string): string {
  return deviceBySerial(serial)?.model || serial
}

function tabBadge(tab: SessionTab): string {
  if (tab.stream) return '接收中'
  if (tab.source === 'stream') return '已停止'
  return `${tab.info.totalLines.toLocaleString()} 行`
}

function isDeviceActive(serial: string): boolean {
  return store.deviceView && store.activeSerial === serial
}

function openFile(): void {
  newMenuOpen.value = false
  void pickAndLoadFile()
}

function openDevice(): void {
  newMenuOpen.value = false
  openDevicePicker()
}
</script>

<template>
  <aside class="app-sidebar">
    <div class="side-brand">
      <span class="brand-mark side-brand-mark" aria-hidden="true">L</span>
      <strong>LogLens</strong>
    </div>

    <div class="side-new-wrap">
      <button
        class="side-new"
        :aria-expanded="newMenuOpen"
        title="新建工作区：打开日志文件或连接设备"
        @click="newMenuOpen = !newMenuOpen"
      >
        <span aria-hidden="true">＋</span> 新工作区 <span class="side-caret" aria-hidden="true">⌄</span>
      </button>
      <div v-if="newMenuOpen" class="side-menu">
        <button :disabled="!!store.importTask" @click="openFile">
          {{ store.importTask ? '导入中…' : '打开日志文件' }}
        </button>
        <button v-if="store.tauriReady" @click="openDevice">连接设备</button>
      </div>
    </div>

    <nav class="side-quick" aria-label="快捷入口">
      <button class="side-entry" @click="openJsonPanel()">
        <svg viewBox="0 0 20 20" aria-hidden="true">
          <path d="M7.5 3 4 5v4l3 2-3 2v4l3.5 2M12.5 3 16 5v4l-3 2 3 2v4l-3.5 2" />
        </svg>
        <span>JSON 格式化</span>
      </button>
      <button class="side-entry" :class="{ on: proxyLive }" @click="openProxyPanel">
        <svg viewBox="0 0 20 20" aria-hidden="true">
          <circle cx="10" cy="10" r="6.5" />
          <path d="M3.5 10h13M10 3.5c2 2.2 2 10.8 0 13M10 3.5c-2 2.2-2 10.8 0 13" />
        </svg>
        <span>网络代理</span>
        <span v-if="proxyLive" class="live-dot" />
        <span v-else-if="store.tauriReady" class="side-entry-hint">未开启</span>
      </button>
      <button class="side-entry" @click="openErrorLog">
        <svg viewBox="0 0 20 20" aria-hidden="true">
          <path d="M10 3 2.8 16h14.4L10 3Z" stroke-linejoin="round" />
          <path d="M10 8v4M10 14h.01" stroke-linecap="round" />
        </svg>
        <span>诊断日志</span>
        <span v-if="store.errorLogUnread" class="side-count warn">
          {{ store.errorLogUnread > 99 ? '99+' : store.errorLogUnread }}
        </span>
      </button>
      <button class="side-entry" :title="updateTitle" @click="openUpdatePanel">
        <svg viewBox="0 0 20 20" aria-hidden="true">
          <path d="M16 7a6.5 6.5 0 1 0 .4 5M16 3.5V7h-3.5" stroke-linecap="round" stroke-linejoin="round" />
        </svg>
        <span>检查更新</span>
        <span v-if="store.update.available" class="update-dot" />
      </button>
    </nav>

    <div class="side-section-head">
      <span>工作区</span>
      <div class="side-section-actions">
        <button
          class="side-icon-btn"
          :class="{ on: filterOpen }"
          title="筛选工作区"
          aria-label="筛选工作区"
          @click="filterOpen = !filterOpen"
        >
          <svg viewBox="0 0 20 20" aria-hidden="true">
            <circle cx="9" cy="9" r="5" /><path d="m13 13 4 4" stroke-linecap="round" />
          </svg>
        </button>
        <button class="side-icon-btn" title="新建工作区" aria-label="新建工作区" @click="newMenuOpen = !newMenuOpen">
          <svg viewBox="0 0 20 20" aria-hidden="true">
            <path d="M10 4v12M4 10h12" stroke-linecap="round" />
          </svg>
        </button>
      </div>
    </div>
    <input
      v-if="filterOpen"
      v-model="workspaceQuery"
      class="input side-filter"
      placeholder="筛选设备或文件"
      aria-label="筛选设备或文件"
    />

    <div class="side-list">
      <div v-for="serial in visibleDevices" :key="serial" class="workspace-group">
        <div class="side-workspace" :class="{ on: isDeviceActive(serial) }">
          <button
            class="side-workspace-main"
            :title="`设备工作区：${deviceLabel(serial)}（${serial}）`"
            @click="showDeviceWorkspace(serial)"
          >
            <svg viewBox="0 0 20 20" aria-hidden="true">
              <rect x="6" y="2.5" width="8" height="15" rx="1.8" />
              <path d="M9 5h2M9 15h2" stroke-linecap="round" />
            </svg>
            <span class="side-workspace-name">{{ deviceLabel(serial) }}</span>
            <span class="side-workspace-badge">设备</span>
          </button>
          <button
            class="side-workspace-close"
            title="关闭设备工作区（连同它的日志一起关闭）"
            aria-label="关闭设备工作区"
            @click="closeDeviceWorkspace(serial)"
          >×</button>
        </div>
        <div v-if="isDeviceActive(serial)" class="side-subitems">
          <button
            v-for="op in DEVICE_OPERATIONS"
            :key="op.id"
            class="side-subitem"
            :class="{ on: deviceOp(serial) === op.id }"
            :title="op.hint"
            @click="setDeviceOp(serial, op.id)"
          >
            <svg v-if="op.id === 'log'" viewBox="0 0 20 20" aria-hidden="true">
              <path d="M3.5 4.5h13M3.5 8h9M3.5 11.5h11M3.5 15h6" stroke-linecap="round" />
            </svg>
            <svg v-else-if="op.id === 'network'" viewBox="0 0 20 20" aria-hidden="true">
              <circle cx="10" cy="10" r="6.5" />
              <path d="M3.6 10h12.8M10 3.5c2 2 2 11 0 13M10 3.5c-2 2-2 11 0 13" />
            </svg>
            <svg v-else viewBox="0 0 20 20" aria-hidden="true">
              <rect x="5.5" y="2.5" width="9" height="15" rx="2" />
              <path d="M8.5 5h3M8 14l1.8-1.8L8 10.4M11.5 14h1.5" stroke-linecap="round" stroke-linejoin="round" />
            </svg>
            <span>{{ op.label }}</span>
          </button>
        </div>
      </div>

      <div
        v-for="tab in visibleFiles"
        :key="tab.id"
        class="side-workspace"
        :class="{ on: !store.deviceView && tab.id === store.activeId }"
      >
        <button
          class="side-workspace-main"
          :title="`${tab.title}\n${tab.info.path}\n${tabBadge(tab)}`"
          @click="activateTab(tab.id)"
        >
          <svg viewBox="0 0 20 20" aria-hidden="true">
            <path d="M5.5 3h6l3 3v11h-9V3Z" stroke-linejoin="round" />
            <path d="M11.5 3v3.5h3" stroke-linejoin="round" />
          </svg>
          <span class="side-workspace-name">{{ tab.title }}</span>
          <span class="side-workspace-badge">{{ tabBadge(tab) }}</span>
        </button>
        <button class="side-workspace-close" title="关闭工作区" aria-label="关闭工作区" @click="closeTab(tab.id)">×</button>
      </div>

      <button
        v-if="!store.deviceWorkspaces.length && !fileTabs.length && !workspaceQuery.trim()"
        class="side-workspace side-default"
        title="打开一份日志，创建第一个工作区"
        @click="openFile"
      >
        <svg viewBox="0 0 20 20" aria-hidden="true">
          <rect x="3.5" y="4.5" width="13" height="11" rx="2" />
          <path d="M3.5 8h13" />
        </svg>
        <span>默认工作区</span>
      </button>

      <p v-if="noMatches" class="side-empty">没有匹配的工作区</p>
    </div>

    <div class="side-footer">
      <button class="side-version" :title="updateTitle" @click="openUpdatePanel">
        <span class="mono">v{{ store.appVersion || '—' }}</span>
        <span v-if="store.update.available" class="update-dot" />
      </button>
      <span class="side-footer-note">日志仅在本地解析</span>
    </div>
  </aside>
</template>
