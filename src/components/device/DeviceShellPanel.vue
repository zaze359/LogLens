<script setup lang="ts">
import { ref } from 'vue'
import { errorMessage, ipc } from '../../lib/ipc'
import type { AdbExecOutput } from '../../types'

/**
 * adb 终端。两种模式：
 *  - adb：输入子命令（如 `install -r /tmp/a.apk`），后端分词并自动绑定当前 serial；
 *  - shell：整串交给设备 shell，支持管道、重定向等 shell 语法。
 *
 * 都是单次执行 —— 交互式 `adb shell` 需要各自的终端模拟器，不是这个面板的职责。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

type Mode = 'adb' | 'shell'
interface HistoryItem { mode: Mode; line: string }

const mode = ref<Mode>('shell')
const line = ref('')
const timeoutMs = ref(15_000)
const output = ref<AdbExecOutput | null>(null)
const error = ref('')
const running = ref(false)
const history = ref<HistoryItem[]>([])

const QUICK: { label: string; mode: Mode; line: string }[] = [
  { label: '全部属性', mode: 'shell', line: 'getprop' },
  { label: '电量', mode: 'shell', line: 'dumpsys battery' },
  { label: '存储', mode: 'shell', line: 'df -h /data' },
  { label: '进程', mode: 'shell', line: 'ps -A | head -50' },
  { label: '第三方应用', mode: 'shell', line: 'pm list packages -3' },
  { label: '设备截屏', mode: 'shell', line: 'screencap -p /sdcard/screen.png' },
  { label: '设备列表', mode: 'adb', line: 'devices -l' },
  { label: 'adb 版本', mode: 'adb', line: 'version' }
]

async function run(): Promise<void> {
  const command = line.value.trim()
  if (!command || running.value || !props.connected) return
  running.value = true
  error.value = ''
  try {
    const result = mode.value === 'shell'
      ? await ipc.adbShell(props.serial, command, timeoutMs.value)
      : await ipc.adbRunLine(props.serial, command, timeoutMs.value)
    output.value = result
    history.value = [{ mode: mode.value, line: command }, ...history.value].slice(0, 50)
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    running.value = false
  }
}

function recall(item: HistoryItem): void {
  mode.value = item.mode
  line.value = item.line
}

function useQuick(item: { mode: Mode; line: string }): void {
  mode.value = item.mode
  line.value = item.line
}
</script>

<template>
  <div class="device-control-panel device-shell-panel">
    <div class="device-control-toolbar">
      <span class="muted">模式</span>
      <select v-model="mode" class="select" title="adb 子命令或设备 shell 命令">
        <option value="shell">设备 shell</option>
        <option value="adb">adb 命令</option>
      </select>
      <span class="mono muted device-shell-prefix">{{ mode === 'shell' ? 'adb shell' : 'adb -s ' + props.serial }}</span>
      <div class="spacer" />
      <span class="muted">超时</span>
      <select v-model.number="timeoutMs" class="select">
        <option :value="15_000">15 秒</option>
        <option :value="60_000">60 秒</option>
        <option :value="300_000">5 分钟</option>
      </select>
    </div>

    <div class="device-shell-input-row">
      <input
        v-model="line"
        class="input mono device-shell-command"
        :placeholder="mode === 'shell' ? '例如: pm list packages -3' : '例如: install -r /tmp/app.apk'"
        :disabled="running"
        @keydown.enter="run"
      />
      <button class="btn btn-primary" :disabled="running || !line.trim() || !props.connected" @click="run">
        {{ running ? '执行中…' : '执行' }}
      </button>
    </div>

    <div class="device-control-shortcuts">
      <button v-for="item in QUICK" :key="item.label" class="chip" @click="useQuick(item)">{{ item.label }}</button>
    </div>
    <p class="muted device-shell-tip">
      命令在当前设备上执行，不经电脑的 shell；需要交互的 shell 会话请用系统终端。
    </p>
    <p v-if="error" class="device-control-error">{{ error }}</p>

    <div v-if="output" class="device-shell-output">
      <div class="device-shell-meta">
        退出码 {{ output.exitCode }} · 耗时 {{ output.elapsedMs }} ms
      </div>
      <pre v-if="output.stdout">{{ output.stdout }}</pre>
      <pre v-if="output.stderr" class="device-shell-stderr">{{ output.stderr }}</pre>
    </div>

    <div v-if="history.length" class="device-shell-history">
      <div class="muted device-shell-history-title">最近命令（点击回填）</div>
      <button v-for="(item, index) in history" :key="index" class="device-shell-history-item mono" @click="recall(item)">
        <span class="device-shell-history-mode">{{ item.mode === 'shell' ? '$' : 'adb' }}</span>
        {{ item.line }}
      </button>
    </div>
  </div>
</template>
