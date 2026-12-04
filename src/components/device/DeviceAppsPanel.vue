<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { open as openDialog, confirm as confirmDialog } from '@tauri-apps/plugin-dialog'
import { errorMessage, ipc } from '../../lib/ipc'
import type { AdbExecOutput, InstalledApp } from '../../types'

/**
 * 应用管理：列表 / 版本 / 安装 / 卸载 / 启动 / 停止 / 清数据。
 *
 * `pm list packages` 只给包名，`dumpsys package` 每个包都要跑一遍；所以版本默认不取，
 * 要看时点「读取版本」用一条设备端 shell 循环一次性拿回来，避免上百次 IPC 往返。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const apps = ref<InstalledApp[]>([])
const versions = ref<Record<string, string>>({})
const query = ref('')
const includeSystem = ref(false)
const loading = ref(false)
const busy = ref('')
const error = ref('')
const notice = ref('')
const detail = ref('')
const detailPackage = ref('')

const filtered = computed(() => {
  const q = query.value.trim().toLowerCase()
  if (!q) return apps.value
  return apps.value.filter((app) => app.package.toLowerCase().includes(q))
})

function firstLine(text: string): string {
  return text.split('\n').map((line) => line.trim()).find(Boolean) ?? ''
}

function report(output: AdbExecOutput, label: string): boolean {
  if (output.exitCode === 0) {
    error.value = ''
    notice.value = `${label}成功`
    return true
  }
  error.value = `${label}失败: ${firstLine(output.stderr) || `退出码 ${output.exitCode}`}`
  return false
}

async function load(): Promise<void> {
  if (!props.connected || loading.value) return
  loading.value = true
  error.value = ''
  try {
    apps.value = await ipc.adbListApps(props.serial, includeSystem.value)
    versions.value = {}
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    loading.value = false
  }
}

async function loadVersions(): Promise<void> {
  if (!props.connected || busy.value) return
  busy.value = '读取版本'
  error.value = ''
  try {
    const script = includeSystem.value
      ? 'for p in $(pm list packages | sed "s/^package://"); do v=$(dumpsys package "$p" | grep -m1 versionName= | cut -d= -f2); echo "$p|$v"; done'
      : 'for p in $(pm list packages -3 | sed "s/^package://"); do v=$(dumpsys package "$p" | grep -m1 versionName= | cut -d= -f2); echo "$p|$v"; done'
    const output = await ipc.adbShell(props.serial, script, 120_000)
    if (output.exitCode !== 0) {
      error.value = `读取版本失败: ${firstLine(output.stderr) || '命令执行失败'}`
      return
    }
    const next: Record<string, string> = {}
    for (const line of output.stdout.split('\n')) {
      const at = line.indexOf('|')
      if (at <= 0) continue
      next[line.slice(0, at).trim()] = line.slice(at + 1).trim()
    }
    versions.value = next
    notice.value = `已读取 ${Object.keys(next).length} 个应用的版本`
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

async function install(): Promise<void> {
  if (!props.connected || busy.value) return
  let picked: string | string[] | null
  try {
    picked = await openDialog({
      multiple: false,
      directory: false,
      title: '选择要安装的 APK',
      filters: [{ name: 'Android 应用', extensions: ['apk'] }]
    })
  } catch {
    return
  }
  if (typeof picked !== 'string') return
  busy.value = '安装应用'
  error.value = ''
  try {
    // 直接用 argv 传路径，路径带空格也安全；安装大包给 5 分钟预算。
    const out = await ipc.adbExec(props.serial, ['install', '-r', picked], 300_000)
    if (report(out, '安装')) await load()
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

async function act(app: InstalledApp, label: string, run: () => Promise<AdbExecOutput>): Promise<void> {
  if (!props.connected || busy.value) return
  busy.value = app.package
  error.value = ''
  try {
    const out = await run()
    if (!report(out, label)) return
    if (label === '卸载') {
      apps.value = apps.value.filter((item) => item.package !== app.package)
      if (detailPackage.value === app.package) detail.value = ''
    }
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

async function startApp(app: InstalledApp): Promise<void> {
  await act(app, '启动', () =>
    ipc.adbShell(
      props.serial,
      `monkey -p ${app.package} -c android.intent.category.LAUNCHER 1`,
      30_000
    )
  )
}

async function stopApp(app: InstalledApp): Promise<void> {
  await act(app, '停止', () => ipc.adbShell(props.serial, `am force-stop ${app.package}`, 30_000))
}

async function clearApp(app: InstalledApp): Promise<void> {
  let ok = false
  try {
    ok = await confirmDialog(
      `清除 ${app.package} 的全部数据？应用的登录态和本地文件都会被删除。`,
      { title: '清除应用数据', kind: 'warning' }
    )
  } catch {
    return
  }
  if (!ok) return
  await act(app, '清除数据', () => ipc.adbShell(props.serial, `pm clear ${app.package}`, 30_000))
}

async function uninstall(app: InstalledApp): Promise<void> {
  let ok = false
  try {
    ok = await confirmDialog(`卸载 ${app.package}？此操作不可撤销。`, {
      title: '卸载应用',
      kind: 'warning'
    })
  } catch {
    return
  }
  if (!ok) return
  await act(app, '卸载', () => ipc.adbExec(props.serial, ['uninstall', app.package], 120_000))
}

async function showDetail(app: InstalledApp): Promise<void> {
  if (!props.connected || busy.value) return
  if (detailPackage.value === app.package && detail.value) {
    detail.value = ''
    return
  }
  busy.value = app.package
  error.value = ''
  try {
    const out = await ipc.adbShell(props.serial, `dumpsys package ${app.package}`, 60_000)
    if (out.exitCode !== 0) {
      error.value = `读取详情失败: ${firstLine(out.stderr) || '命令执行失败'}`
      return
    }
    detailPackage.value = app.package
    detail.value = out.stdout || '（无输出）'
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    busy.value = ''
  }
}

watch(
  () => [props.active, props.connected, props.serial] as const,
  ([active, connected]) => {
    if (active && connected && apps.value.length === 0) void load()
  },
  { immediate: true }
)
</script>

<template>
  <div class="device-control-panel">
    <div class="device-control-toolbar">
      <input v-model="query" class="input device-app-search" placeholder="搜索包名" />
      <label class="check">
        <input v-model="includeSystem" type="checkbox" @change="load" />
        含系统应用
      </label>
      <span class="muted">{{ filtered.length }} / {{ apps.length }} 个应用</span>
      <div class="spacer" />
      <button class="btn btn-sm" :disabled="loading || !props.connected || !!busy" @click="load">
        {{ loading ? '读取中…' : '刷新' }}
      </button>
      <button class="btn btn-sm" :disabled="!props.connected || !!busy" @click="loadVersions">
        {{ busy === '读取版本' ? '读取中…' : '读取版本' }}
      </button>
      <button class="btn btn-primary btn-sm" :disabled="!props.connected || !!busy" @click="install">
        {{ busy === '安装应用' ? '安装中…' : '安装 APK' }}
      </button>
    </div>
    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="notice" class="device-control-notice">{{ notice }}</p>

    <div class="device-app-table">
      <div class="device-app-row device-app-head">
        <span>包名</span><span>版本</span><span>来源</span><span>操作</span>
      </div>
      <div v-for="app in filtered" :key="app.package" class="device-app-row">
        <span class="mono device-app-name" :title="app.package">{{ app.package }}</span>
        <span class="mono device-app-version">{{ versions[app.package] || '—' }}</span>
        <span class="muted">{{ app.system ? '系统' : '第三方' }}</span>
        <span class="device-app-actions">
          <button class="btn btn-ghost btn-sm" :disabled="!!busy || !props.connected" @click="startApp(app)">启动</button>
          <button class="btn btn-ghost btn-sm" :disabled="!!busy || !props.connected" @click="stopApp(app)">停止</button>
          <button class="btn btn-ghost btn-sm" :disabled="!!busy || !props.connected" @click="showDetail(app)">
            {{ detailPackage === app.package && detail ? '收起' : '详情' }}
          </button>
          <button class="btn btn-ghost btn-sm" :disabled="!!busy || !props.connected" title="清除数据" @click="clearApp(app)">清数据</button>
          <button class="btn btn-ghost btn-sm device-app-danger" :disabled="!!busy || !props.connected" @click="uninstall(app)">卸载</button>
        </span>
      </div>
      <p v-if="!loading && filtered.length === 0" class="muted device-app-empty">
        {{ apps.length ? '没有匹配的包名' : '尚未读取应用列表' }}
      </p>
    </div>
    <pre v-if="detail" class="device-detail-output">{{ detail }}</pre>
  </div>
</template>
