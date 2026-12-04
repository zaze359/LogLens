<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { save as saveDialog } from '@tauri-apps/plugin-dialog'
import { errorMessage, ipc } from '../../lib/ipc'
import { setNotice } from '../../stores/session'
import type { DeviceScreenshot } from '../../types'

/**
 * 设备截图：像 Android Studio 的 Screenshot 窗口一样，内容直接铺在面板里。
 *
 * 后端用 `adb exec-out screencap -p` 取 PNG 字节，不在设备上留临时文件，也不经过
 * 本地磁盘再读回来。切到面板自动截一张，之后靠「重新截图」手动刷新 —— 连续轮询会
 * 让每次切标签都触发一次 adb 调用，而且截图本来就是「这一刻」的快照。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const shot = ref<DeviceScreenshot | null>(null)
const capturing = ref(false)
const error = ref('')
/** 0 / 90 / 180 / 270，只影响显示，不动原始 PNG 字节。 */
const rotation = ref(0)
let captureSeq = 0

const dataUrl = computed(() =>
  shot.value ? `data:image/png;base64,${shot.value.data}` : ''
)
const sideways = computed(() => rotation.value === 90 || rotation.value === 270)
const shownWidth = computed(() =>
  sideways.value ? (shot.value?.height ?? 0) : (shot.value?.width ?? 0)
)
const shownHeight = computed(() =>
  sideways.value ? (shot.value?.width ?? 0) : (shot.value?.height ?? 0)
)
const imageStyle = computed(() => ({ transform: `rotate(${rotation.value}deg)` }))

function formatBytes(bytes: number): string {
  return bytes < 1024 * 1024
    ? `${(bytes / 1024).toFixed(2)} KB`
    : `${(bytes / 1024 / 1024).toFixed(2)} MB`
}

async function capture(): Promise<void> {
  if (!props.connected || capturing.value) return
  const seq = ++captureSeq
  const serial = props.serial
  capturing.value = true
  error.value = ''
  try {
    const result = await ipc.adbScreenshot(serial)
    // 截图期间拔线 / 换设备：这张图已经不属于当前面板，丢弃。
    if (seq !== captureSeq || serial !== props.serial || !props.connected) return
    shot.value = result
    rotation.value = 0
  } catch (e) {
    if (seq === captureSeq && serial === props.serial) error.value = errorMessage(e)
  } finally {
    if (seq === captureSeq) capturing.value = false
  }
}

function rotate(delta: number): void {
  rotation.value = (rotation.value + delta + 360) % 360
}

/** 截图本身可能很大，用原始 PNG 字节写剪贴板，避免把 data URL 当文本贴出去。 */
async function copyImage(): Promise<void> {
  if (!shot.value) return
  try {
    if (!navigator.clipboard?.write || typeof ClipboardItem === 'undefined') {
      setNotice('当前环境不支持复制图片，请点「保存」')
      return
    }
    const bytes = Uint8Array.from(atob(shot.value.data), (ch) => ch.charCodeAt(0))
    const item = new ClipboardItem({
      'image/png': new Blob([bytes], { type: 'image/png' })
    })
    await navigator.clipboard.write([item])
    setNotice('截图已复制到剪贴板')
  } catch (e) {
    setNotice(`复制失败：${errorMessage(e)}，请点「保存」`)
  }
}

async function save(): Promise<void> {
  if (!shot.value) return
  const stamp = new Date().toISOString().replace(/[:.]/g, '-').slice(0, 19)
  const safeSerial = props.serial.replace(/[^a-zA-Z0-9_-]/g, '_')
  try {
    const dest = await saveDialog({
      title: '保存设备截图',
      defaultPath: `screenshot-${safeSerial}-${stamp}.png`,
      filters: [{ name: 'PNG 图片', extensions: ['png'] }]
    })
    if (!dest) return
    await ipc.saveScreenshot(dest, shot.value.data)
    setNotice(`截图已保存到 ${dest}`)
  } catch (e) {
    error.value = errorMessage(e)
  }
}

watch(
  () => [props.active, props.connected, props.serial] as const,
  ([active, connected, serial], previous) => {
    if (previous && serial !== previous[2]) {
      // 换设备时作废旧请求，否则上一台手机的图会落到新设备的面板里。
      // 旧请求的 finally 看到 seq 变了就不会动 capturing，这里要自己复位。
      captureSeq += 1
      capturing.value = false
      shot.value = null
      rotation.value = 0
      error.value = ''
    }
    if (active && connected && !shot.value && !capturing.value) void capture()
  },
  { immediate: true }
)
</script>

<template>
  <div class="device-control-panel device-screenshot-panel">
    <div class="device-control-toolbar">
      <button class="btn btn-sm btn-primary" :disabled="!props.connected || capturing" @click="capture">
        {{ capturing ? '截图中…' : '重新截图' }}
      </button>
      <button class="btn btn-ghost btn-sm" :disabled="!shot" title="向左旋转 90°" @click="rotate(-90)">
        左转
      </button>
      <button class="btn btn-ghost btn-sm" :disabled="!shot" title="向右旋转 90°" @click="rotate(90)">
        右转
      </button>
      <button class="btn btn-ghost btn-sm" :disabled="!shot" @click="copyImage">复制到剪贴板</button>
      <div class="spacer" />
      <button class="btn btn-sm" :disabled="!shot" @click="save">保存</button>
    </div>
    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="!props.connected" class="device-control-error">设备未连接，无法截图</p>

    <div class="device-screenshot-stage">
      <img
        v-if="dataUrl"
        class="device-screenshot-image"
        :src="dataUrl"
        :style="imageStyle"
        alt="设备屏幕截图"
      />
      <div v-else class="device-screenshot-empty">
        {{ capturing ? '正在截取设备屏幕…' : '切到本面板会自动截取当前屏幕，点「重新截图」刷新' }}
      </div>
    </div>

    <div v-if="shot" class="device-screenshot-meta">
      <span class="mono">{{ props.serial }}</span>
      <span>{{ shownWidth }} × {{ shownHeight }} · PNG · {{ formatBytes(shot.bytes) }}</span>
      <span v-if="rotation" class="muted">已旋转 {{ rotation }}°</span>
    </div>
    <p class="muted device-screenshot-tip">
      截图直接在本面板显示，不会写到设备上；旋转只改变预览方向，保存的仍是原始截图。
    </p>
  </div>
</template>
