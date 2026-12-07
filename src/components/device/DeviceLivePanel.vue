<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { errorMessage, ipc } from '../../lib/ipc'
import type { LiveFrame, LiveInputAction, LiveMirrorStatus } from '../../types'

/**
 * 类 Android Studio Running Devices 的实时面板：设备 H264 裸流经 WebCodecs 解码到 canvas，
 * 指针与工具栏直接发 adb input 命令。画质切换会重启镜像，因为 screenrecord 的 --size
 * 只能在启动时给定；切走面板自动停止，避免锁屏 / 离开工作区后仍在设备上录屏。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const QUALITIES = [
  { dimension: 480, bitrate: 1_200_000, label: '流畅 480' },
  { dimension: 720, bitrate: 2_000_000, label: '标清 720' },
  { dimension: 1080, bitrate: 4_000_000, label: '高清 1080' }
] as const
const SYSTEM_KEYS = [
  { label: '返回', code: 4 },
  { label: '主页', code: 3 },
  { label: '最近任务', code: 187 },
  { label: '电源', code: 26 },
  { label: '音量+', code: 24 },
  { label: '音量-', code: 25 }
] as const

const canvas = ref<HTMLCanvasElement | null>(null)
const running = ref(false)
const starting = ref(false)
const error = ref('')
const codec = ref('')
const width = ref(0)
const height = ref(0)
const fps = ref(0)
const quality = ref<number>(720)
const text = ref('')

const webcodecsOk = typeof VideoDecoder !== 'undefined' && typeof EncodedVideoChunk !== 'undefined'
const statusLabel = computed(() => {
  if (error.value) return '已中断'
  if (starting.value) return '连接中…'
  return running.value ? '实时中' : '未启动'
})

let decoder: VideoDecoder | null = null
let unlistenFrame: (() => void) | null = null
let unlistenStatus: (() => void) | null = null
let generation = 0
let frameCount = 0
let fpsTimer: ReturnType<typeof setInterval> | null = null
let disposed = false

type PointerStart = {
  id: number
  x: number
  y: number
  at: number
  moved: boolean
}
let pointer: PointerStart | null = null

function base64ToBytes(value: string): Uint8Array {
  const binary = atob(value)
  const bytes = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i)
  return bytes
}

function clearCanvas(): void {
  const c = canvas.value
  if (!c) return
  c.getContext('2d')?.clearRect(0, 0, c.width, c.height)
}

function closeDecoder(): void {
  if (!decoder) return
  try {
    decoder.close()
  } catch {
    // 已关闭的解码器无需再处理；停止路径不能因为重复 close 失败。
  }
  decoder = null
}

function onVideoFrame(frame: VideoFrame): void {
  const c = canvas.value
  if (c && !disposed) {
    const w = frame.displayWidth || frame.codedWidth
    const h = frame.displayHeight || frame.codedHeight
    if (w > 0 && h > 0) {
      if (c.width !== w || c.height !== h) {
        c.width = w
        c.height = h
        width.value = w
        height.value = h
      }
      c.getContext('2d')?.drawImage(frame, 0, 0, w, h)
    }
  }
  frame.close()
}

function configureDecoder(frame: LiveFrame): void {
  if (!webcodecsOk) return
  if (!decoder) {
    decoder = new VideoDecoder({
      output: onVideoFrame,
      error: (e) => {
        if (disposed) return
        error.value = `视频解码失败: ${e.message || e}`
        void stop()
      }
    })
  }
  decoder.configure({
    codec: frame.codec || 'avc1.42E01E',
    description: base64ToBytes(frame.description),
    optimizeForLatency: true
  })
}

function handleFrame(frame: LiveFrame): void {
  if (disposed || frame.serial !== props.serial || !running.value) return
  try {
    if (frame.configChanged || !decoder) configureDecoder(frame)
    if (!decoder) return
    // 解码队列堆积说明本机跟不上设备帧率，丢帧比让画面越拖越久更好。
    if (decoder.decodeQueueSize > 3) return
    decoder.decode(
      new EncodedVideoChunk({
        type: frame.key ? 'key' : 'delta',
        timestamp: frame.timestampUs,
        data: base64ToBytes(frame.data)
      })
    )
    frameCount += 1
  } catch (e) {
    error.value = `视频解码失败: ${errorMessage(e)}`
    void stop()
  }
}

function handleStatus(status: LiveMirrorStatus): void {
  if (disposed || status.serial !== props.serial || !running.value) return
  if (!status.running) {
    if (status.error) error.value = status.error
    void stop()
  }
}

async function start(): Promise<void> {
  if (!props.connected || starting.value || running.value) return
  if (!webcodecsOk) {
    error.value = '当前 WebView 不支持 WebCodecs，无法显示实时画面。请升级系统 WebView 或使用较新版本客户端。'
    return
  }
  const seq = ++generation
  const preset = QUALITIES.find((q) => q.dimension === quality.value) ?? QUALITIES[1]
  starting.value = true
  error.value = ''
  try {
    const status = await ipc.startLiveMirror(props.serial, preset.dimension, preset.bitrate)
    if (seq !== generation) {
      // 期间切走 / 换设备：后端已经启动的镜像要由这次调用负责收掉。
      await ipc.stopLiveMirror(props.serial).catch(() => undefined)
      return
    }
    running.value = true
    codec.value = status.codec
    width.value = status.width
    height.value = status.height
    frameCount = 0
    fpsTimer = setInterval(() => {
      fps.value = frameCount
      frameCount = 0
    }, 1000)
  } catch (e) {
    if (seq === generation) error.value = errorMessage(e)
  } finally {
    if (seq === generation) starting.value = false
  }
}

async function stop(): Promise<void> {
  generation += 1
  running.value = false
  starting.value = false
  if (fpsTimer) {
    clearInterval(fpsTimer)
    fpsTimer = null
  }
  fps.value = 0
  closeDecoder()
  clearCanvas()
  codec.value = ''
  try {
    await ipc.stopLiveMirror(props.serial)
  } catch {
    // 设备可能已拔线；后端仍有进程级清理，这里不把重复停止变成可见错误。
  }
}

/** DevicePage 关闭工作区时调用，和录像面板走同一条清理入口。 */
async function shutdown(): Promise<void> {
  await stop()
}
defineExpose({ shutdown })

async function changeQuality(value: number): Promise<void> {
  if (quality.value === value) return
  quality.value = value
  if (running.value || starting.value) {
    await stop()
    await start()
  }
}

async function send(action: LiveInputAction): Promise<void> {
  if (!running.value) return
  try {
    await ipc.liveInput(props.serial, action)
  } catch (e) {
    error.value = errorMessage(e)
  }
}

function devicePoint(event: PointerEvent): { x: number; y: number } {
  const c = canvas.value
  if (!c) return { x: 0, y: 0 }
  const rect = c.getBoundingClientRect()
  const sx = rect.width ? (event.clientX - rect.left) / rect.width : 0
  const sy = rect.height ? (event.clientY - rect.top) / rect.height : 0
  return {
    x: Math.round(Math.min(1, Math.max(0, sx)) * (width.value || c.width)),
    y: Math.round(Math.min(1, Math.max(0, sy)) * (height.value || c.height))
  }
}

function onPointerDown(event: PointerEvent): void {
  if (!running.value || !canvas.value) return
  canvas.value.setPointerCapture(event.pointerId)
  const point = devicePoint(event)
  pointer = { id: event.pointerId, x: point.x, y: point.y, at: Date.now(), moved: false }
}

function onPointerMove(event: PointerEvent): void {
  if (!pointer || pointer.id !== event.pointerId) return
  const point = devicePoint(event)
  if (Math.abs(point.x - pointer.x) > 6 || Math.abs(point.y - pointer.y) > 6) {
    pointer.moved = true
  }
}

function onPointerUp(event: PointerEvent): void {
  if (!pointer || pointer.id !== event.pointerId) return
  const start = pointer
  pointer = null
  const end = devicePoint(event)
  const elapsed = Math.max(1, Date.now() - start.at)
  if (start.moved && (Math.abs(end.x - start.x) > 4 || Math.abs(end.y - start.y) > 4)) {
    void send({
      kind: 'swipe',
      x1: start.x,
      y1: start.y,
      x2: end.x,
      y2: end.y,
      durationMs: Math.min(3000, elapsed)
    })
  } else if (elapsed > 500) {
    // 同一坐标给一个长 duration，Android 会把它当长按而不是点击。
    void send({ kind: 'swipe', x1: start.x, y1: start.y, x2: start.x, y2: start.y, durationMs: 650 })
  } else {
    void send({ kind: 'tap', x: start.x, y: start.y })
  }
}

async function sendText(): Promise<void> {
  const value = text.value.trim()
  if (!value) return
  await send({ kind: 'text', value })
  text.value = ''
}

watch(
  () => [props.serial, props.connected, props.active] as const,
  ([serial, connected, active], previous) => {
    if (previous && serial !== previous[0]) {
      void stop()
      error.value = ''
    }
    if (active && connected && !running.value && !starting.value) {
      void start()
    } else if ((!active || !connected) && (running.value || starting.value)) {
      void stop()
    }
  },
  { immediate: true }
)

onMounted(() => {
  void Promise.all([ipc.onLiveFrame(handleFrame), ipc.onLiveStatus(handleStatus)]).then(
    ([offFrame, offStatus]) => {
      if (disposed) {
        offFrame()
        offStatus()
        return
      }
      unlistenFrame = offFrame
      unlistenStatus = offStatus
    }
  )
})

onBeforeUnmount(() => {
  disposed = true
  unlistenFrame?.()
  unlistenStatus?.()
  void shutdown()
})
</script>

<template>
  <div class="device-control-panel device-live-panel">
    <div class="device-control-toolbar">
      <select
        class="select"
        :value="quality"
        aria-label="实时画面画质"
        @change="changeQuality(Number(($event.target as HTMLSelectElement).value))"
      >
        <option v-for="preset in QUALITIES" :key="preset.dimension" :value="preset.dimension">
          {{ preset.label }}
        </option>
      </select>
      <button
        class="btn btn-sm"
        :class="running ? 'btn-danger-ghost' : 'btn-primary'"
        :disabled="!props.connected || starting"
        @click="running || starting ? stop() : start()"
      >
        {{ starting ? '连接中…' : running ? '停止' : '开始实时操控' }}
      </button>
      <span class="device-live-dot" :class="{ on: running, warn: !!error }" />
      <span class="device-live-state">{{ statusLabel }}</span>
      <div class="spacer" />
      <span v-if="running" class="muted mono">{{ fps }} fps · {{ width }}×{{ height }}</span>
    </div>

    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="!props.connected" class="device-control-error">设备未连接，无法开始实时操控</p>
    <p v-else-if="!webcodecsOk" class="device-control-error">
      当前 WebView 不支持 WebCodecs，无法显示实时画面
    </p>

    <div class="device-live-stage">
      <canvas
        ref="canvas"
        class="device-live-canvas"
        :class="{ on: running }"
        width="720"
        height="1280"
        @pointerdown="onPointerDown"
        @pointermove="onPointerMove"
        @pointerup="onPointerUp"
        @pointercancel="onPointerUp"
      />
      <div v-if="!running" class="device-live-empty">
        {{ starting ? '正在连接设备屏幕…' : '点「开始实时操控」后，设备屏幕会实时显示在这里' }}
      </div>
    </div>

    <div class="device-live-controls">
      <button
        v-for="key in SYSTEM_KEYS"
        :key="key.code"
        class="btn btn-ghost btn-sm"
        :disabled="!running"
        @click="send({ kind: 'key', code: key.code })"
      >
        {{ key.label }}
      </button>
      <span class="device-live-divider" />
      <span class="muted">旋转</span>
      <button
        v-for="angle in [0, 90, 180, 270]"
        :key="angle"
        class="btn btn-ghost btn-sm"
        :disabled="!running"
        @click="send({ kind: 'rotate', rotation: angle })"
      >
        {{ angle }}°
      </button>
    </div>

    <div class="device-live-text">
      <input
        v-model="text"
        class="input"
        type="text"
        placeholder="输入英文 / 数字后发送到设备（暂不支持中文）"
        @keyup.enter="sendText"
      />
      <button class="btn btn-sm" :disabled="!running || !text.trim()" @click="sendText">发送文本</button>
    </div>

    <p class="muted device-live-tip">
      在画面上单击、拖动或长按即可操作设备；停止后设备旋转设置会恢复到启动前的值。
      <span v-if="codec">当前编码 {{ codec }}。</span>
    </p>
  </div>
</template>
