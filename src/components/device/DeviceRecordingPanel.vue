<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { save as saveDialog } from '@tauri-apps/plugin-dialog'
import { errorMessage, ipc } from '../../lib/ipc'
import { setNotice } from '../../stores/session'
import type { ScreenRecordResult, ScreenRecordStatus } from '../../types'

/**
 * 设备录像：adb shell screenrecord 把视频写在设备上，停止时由后端优雅结束并拉取到
 * 开始前选定的本地 MP4。面板只负责时长、状态轮询与保存到哪，不在前端碰文件和进程。
 *
 * 面板常驻挂载：切到应用管理 / 终端时录像仍在继续，所以轮询不依赖 active，只有设备
 * 断开才停；回到面板时状态还在。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const DURATIONS = [30, 60, 180]
const duration = ref(60)
const status = ref<ScreenRecordStatus | null>(null)
const result = ref<ScreenRecordResult | null>(null)
const error = ref('')
const busy = ref(false)

let timer: ReturnType<typeof setInterval> | null = null
let polling = false

const running = computed(() => status.value?.running ?? false)
const finished = computed(() => status.value?.finished ?? false)
const activeRecording = computed(() => running.value || finished.value)
const elapsed = computed(() => formatElapsed(status.value?.elapsedSeconds ?? 0))
const progress = computed(() => {
  const total = status.value?.durationSeconds ?? 0
  if (!total) return 0
  return Math.min(100, Math.round(((status.value?.elapsedSeconds ?? 0) / total) * 100))
})

function formatElapsed(seconds: number): string {
  const m = Math.floor(seconds / 60)
  return `${String(m).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`
}

function formatBytes(bytes: number): string {
  return bytes < 1024 * 1024
    ? `${(bytes / 1024).toFixed(2)} KB`
    : `${(bytes / 1024 / 1024).toFixed(2)} MB`
}

function defaultName(): string {
  const stamp = new Date().toISOString().replace(/[:.]/g, '-').slice(0, 19)
  const safeSerial = props.serial.replace(/[^a-zA-Z0-9_-]/g, '_').slice(0, 32)
  return `record-${safeSerial}-${stamp}.mp4`
}

async function poll(): Promise<void> {
  if (!props.connected || polling) return
  const serial = props.serial
  polling = true
  try {
    const next = await ipc.pollScreenRecording(serial)
    // 换设备后旧轮询结果不能落到新设备的面板上。
    if (serial !== props.serial) return
    status.value = next.running || next.finished ? next : null
    if (next.error) error.value = next.error
    // 到达时长上限后进程已经退出但文件还在设备上：自动拉取，用户不必再点一次。
    if (next.finished && !next.error && !busy.value) void finalize()
  } catch {
    // 轮询属于后台状态探测：失败留在下一次成功的 poll 里，不弹全局错误。
  } finally {
    polling = false
  }
}

async function start(): Promise<void> {
  if (!props.connected || busy.value || activeRecording.value) return
  const dest = await saveDialog({
    title: '保存设备录像',
    defaultPath: defaultName(),
    filters: [{ name: 'MP4 视频', extensions: ['mp4'] }]
  })
  if (!dest) return
  const serial = props.serial
  busy.value = true
  error.value = ''
  result.value = null
  try {
    status.value = await ipc.startScreenRecording(serial, dest, duration.value)
    setNotice(`已开始录像，最长 ${duration.value} 秒，结束后保存到 ${dest}`)
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    if (serial === props.serial) busy.value = false
  }
}

/** 停止并保存。到时自动结束也走这里，后端对已退出的进程是幂等的。 */
async function finalize(): Promise<void> {
  if (busy.value || !activeRecording.value) return
  const serial = props.serial
  busy.value = true
  error.value = ''
  try {
    const saved = await ipc.stopScreenRecording(serial)
    if (serial !== props.serial) return
    result.value = saved
    status.value = null
    setNotice(`录像已保存：${saved.path}`)
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    if (serial === props.serial) busy.value = false
    void poll()
  }
}

async function cancel(): Promise<void> {
  if (busy.value || !activeRecording.value) return
  const serial = props.serial
  busy.value = true
  error.value = ''
  try {
    await ipc.cancelScreenRecording(serial)
    if (serial !== props.serial) return
    status.value = null
    setNotice('录像已取消，设备上的临时文件已删除')
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    if (serial === props.serial) busy.value = false
    void poll()
  }
}

/** 关闭工作区时由 DevicePage 调用：即使切到了别的面板，也不把录像留在设备上。 */
async function shutdown(): Promise<void> {
  if (!activeRecording.value) return
  try {
    await ipc.stopScreenRecording(props.serial)
  } catch {
    // 关闭路径是 best-effort：后端退出钩子仍会兜底清理。
  }
}
defineExpose({ shutdown })

onMounted(() => {
  void poll()
  timer = setInterval(() => void poll(), 500)
})
onBeforeUnmount(() => {
  if (timer) clearInterval(timer)
})

watch(
  () => [props.serial, props.connected] as const,
  ([serial, connected], previous) => {
    if (previous && serial !== previous[0]) {
      status.value = null
      result.value = null
      error.value = ''
      duration.value = 60
      busy.value = false
    }
    if (connected) void poll()
  }
)
</script>

<template>
  <div class="device-control-panel device-record-panel">
    <div class="device-control-toolbar">
      <label class="device-record-duration">
        时长
        <select v-model.number="duration" class="input" :disabled="activeRecording || busy">
          <option v-for="option in DURATIONS" :key="option" :value="option">{{ option }} 秒</option>
        </select>
      </label>
      <button
        v-if="!activeRecording"
        class="btn btn-sm btn-primary"
        :disabled="!props.connected || busy"
        @click="start"
      >
        {{ busy ? '启动中…' : '开始录像（先选保存位置）' }}
      </button>
      <template v-else>
        <button class="btn btn-sm btn-primary" :disabled="busy" @click="finalize">
          {{ busy ? '保存中…' : '停止并保存' }}
        </button>
        <button class="btn btn-sm btn-danger-ghost" :disabled="busy" @click="cancel">
          取消录像
        </button>
      </template>
      <span v-if="status?.destPath" class="device-record-dest mono" :title="status.destPath">
        {{ status.destPath }}
      </span>
    </div>

    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="!props.connected" class="device-control-error">设备未连接，无法录像</p>

    <div class="device-record-stage" :class="{ live: running }">
      <div class="device-record-head">
        <span class="device-record-dot" :class="{ live: running }" />
        <span class="device-record-state">
          {{ busy ? '处理中…' : running ? '正在录像' : finished ? '录像已结束，等待保存' : '未开始' }}
        </span>
        <span class="mono">{{ elapsed }}</span>
        <span v-if="activeRecording" class="muted">/ {{ status?.durationSeconds }} 秒</span>
      </div>
      <div class="device-record-meter">
        <div class="device-record-fill" :style="{ width: `${progress}%` }" />
      </div>
      <p v-if="!activeRecording && !result" class="device-record-empty">
        选择时长后点「开始录像」，先选好本地 MP4 保存位置；录制到时会自动保存到那里。
      </p>
    </div>

    <div v-if="result" class="device-record-result">
      <span>已保存 {{ formatBytes(result.bytes) }} · {{ formatElapsed(result.elapsedSeconds) }}</span>
      <span class="mono" :title="result.path">{{ result.path }}</span>
    </div>
    <p class="muted device-record-tip">
      录像使用设备的 screenrecord，录制期间请保持屏幕点亮。视频先写到设备临时目录，停止后拉取到本地并自动删除临时文件；部分受保护内容可能录成黑屏。
    </p>
  </div>
</template>
