<script setup lang="ts">
import { ref, watch } from 'vue'
import { open as openDialog, confirm as confirmDialog } from '@tauri-apps/plugin-dialog'
import { errorMessage, ipc } from '../../lib/ipc'
import type { DeviceFile } from '../../types'

/**
 * 设备文件浏览 + 推送 / 拉取。目录列表由后端用一段固定格式的 shell 脚本生成，
 * 不解析 `ls -l`（ toybox / busybox 的列宽和日期格式都不一样）。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const SHORTCUTS = ['/sdcard', '/sdcard/Download', '/data/local/tmp', '/']
const path = ref('/sdcard')
const files = ref<DeviceFile[]>([])
const loading = ref(false)
const busy = ref('')
const error = ref('')
const notice = ref('')
const newFolder = ref('')

function shellQuote(value: string): string {
  return "'" + value.replace(/'/g, "'\\''") + "'"
}

function joinRemote(dir: string, name: string): string {
  return dir.endsWith('/') ? `${dir}${name}` : `${dir}/${name}`
}

function baseName(p: string): string {
  return p.split(/[\\/]/).pop() || 'file'
}

function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`
}

function firstLine(text: string): string {
  return text.split('\n').map((line) => line.trim()).find(Boolean) ?? ''
}

async function load(): Promise<void> {
  if (!props.connected || loading.value) return
  loading.value = true
  error.value = ''
  try {
    files.value = await ipc.adbListDir(props.serial, path.value)
  } catch (e) {
    files.value = []
    error.value = errorMessage(e)
  } finally {
    loading.value = false
  }
}

function go(target: string): void {
  path.value = target || '/'
  void load()
}

function up(): void {
  const trimmed = path.value.replace(/\/+$/, '')
  const at = trimmed.lastIndexOf('/')
  go(at <= 0 ? '/' : trimmed.slice(0, at))
}

async function upload(): Promise<void> {
  if (!props.connected || busy.value) return
  let picked: string | string[] | null
  try {
    picked = await openDialog({ multiple: false, directory: false, title: '选择要推送到设备的文件' })
  } catch {
    return
  }
  if (typeof picked !== 'string') return
  busy.value = '推送文件'
  error.value = ''
  try {
    const target = joinRemote(path.value, baseName(picked))
    await ipc.adbPush(props.serial, picked, target, 600_000)
    notice.value = `已推送到 ${target}`
    await load()
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

async function download(file: DeviceFile): Promise<void> {
  if (!props.connected || busy.value) return
  let picked: string | string[] | null
  try {
    picked = await openDialog({ multiple: false, directory: true, title: '选择本地保存目录' })
  } catch {
    return
  }
  if (typeof picked !== 'string') return
  busy.value = file.name
  error.value = ''
  try {
    const target = joinRemote(picked, file.name)
    await ipc.adbPull(props.serial, file.path, target, 600_000)
    notice.value = `已保存到 ${target}`
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

async function remove(file: DeviceFile): Promise<void> {
  if (!props.connected || busy.value) return
  let ok = false
  try {
    ok = await confirmDialog(`删除设备上的 ${file.path}？此操作不可撤销。`, {
      title: '删除设备文件',
      kind: 'warning'
    })
  } catch {
    return
  }
  if (!ok) return
  busy.value = file.name
  error.value = ''
  try {
    const out = await ipc.adbShell(props.serial, `rm -rf ${shellQuote(file.path)}`, 30_000)
    if (out.exitCode !== 0) {
      error.value = `删除失败: ${firstLine(out.stderr) || '命令执行失败'}`
      return
    }
    notice.value = `已删除 ${file.name}`
    await load()
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

async function mkdir(): Promise<void> {
  const name = newFolder.value.trim()
  if (!name || !props.connected || busy.value) return
  busy.value = '新建目录'
  error.value = ''
  try {
    const out = await ipc.adbShell(
      props.serial,
      `mkdir -p ${shellQuote(joinRemote(path.value, name))}`,
      30_000
    )
    if (out.exitCode !== 0) {
      error.value = `新建目录失败: ${firstLine(out.stderr) || '命令执行失败'}`
      return
    }
    newFolder.value = ''
    notice.value = `已创建 ${name}`
    await load()
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

watch(
  () => [props.active, props.connected, props.serial] as const,
  ([active, connected]) => {
    if (active && connected && files.value.length === 0) void load()
  },
  { immediate: true }
)
</script>

<template>
  <div class="device-control-panel">
    <div class="device-control-toolbar">
      <button class="btn btn-sm" :disabled="path === '/'" @click="up">↑ 上级</button>
      <input v-model="path" class="input device-path-input" placeholder="设备目录，如 /sdcard" @keydown.enter="load" />
      <button class="btn btn-sm" :disabled="!props.connected || loading" @click="load">
        {{ loading ? '读取中…' : '进入' }}
      </button>
      <select v-model="path" class="select" title="快捷目录" @change="load">
        <option v-for="shortcut in SHORTCUTS" :key="shortcut" :value="shortcut">{{ shortcut }}</option>
      </select>
      <div class="spacer" />
      <input v-model="newFolder" class="input device-new-folder" placeholder="新建目录名" @keydown.enter="mkdir" />
      <button class="btn btn-sm" :disabled="!props.connected || !!busy || !newFolder.trim()" @click="mkdir">新建</button>
      <button class="btn btn-primary btn-sm" :disabled="!props.connected || !!busy" @click="upload">
        {{ busy === '推送文件' ? '推送中…' : '推送文件' }}
      </button>
    </div>
    <div class="device-control-shortcuts">
      <button v-for="shortcut in SHORTCUTS" :key="shortcut" class="chip" @click="go(shortcut)">{{ shortcut }}</button>
    </div>
    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="notice" class="device-control-notice">{{ notice }}</p>

    <div class="device-file-table">
      <div class="device-file-row device-file-head">
        <span>名称</span><span>大小</span><span>类型</span><span>操作</span>
      </div>
      <div
        v-for="file in files"
        :key="file.path"
        class="device-file-row"
        :class="{ 'device-file-dir': file.kind === 'd' }"
        @dblclick="file.kind === 'd' && go(file.path)"
      >
        <button class="device-file-name" :title="file.path" @click="file.kind === 'd' && go(file.path)">
          <span class="device-file-kind">{{ file.kind === 'd' ? 'DIR' : file.kind === 'l' ? 'LNK' : 'FILE' }}</span>
          {{ file.name }}
        </button>
        <span class="mono">{{ file.kind === 'd' ? '—' : formatSize(file.size) }}</span>
        <span class="muted">{{ file.kind === 'd' ? '目录' : file.kind === 'l' ? '链接' : '文件' }}</span>
        <span class="device-file-actions">
          <button class="btn btn-ghost btn-sm" :disabled="!props.connected || !!busy" @click="download(file)">拉取</button>
          <button class="btn btn-ghost btn-sm device-app-danger" :disabled="!props.connected || !!busy" @click="remove(file)">删除</button>
        </span>
      </div>
      <p v-if="!loading && files.length === 0" class="muted device-app-empty">目录为空或不可读</p>
    </div>
  </div>
</template>
