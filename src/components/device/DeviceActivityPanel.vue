<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { errorMessage, ipc } from '../../lib/ipc'
import type { ActivityDump } from '../../types'

/**
 * Activity 分析：一次 `dumpsys activity activities`，后端解析成前台页面 + 任务栈。
 * 只在切到面板且设备在线时抓一次，之后靠手动刷新 —— 800ms 轮询会把设备 shell 打满。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const dump = ref<ActivityDump | null>(null)
const loading = ref(false)
const error = ref('')
const query = ref('')
const showRaw = ref(false)

const filteredTasks = computed(() => {
  const tasks = dump.value?.tasks ?? []
  const q = query.value.trim().toLowerCase()
  if (!q) return tasks
  return tasks.filter(
    (task) =>
      task.package.toLowerCase().includes(q) ||
      task.activities.some((a) => a.component.toLowerCase().includes(q))
  )
})

function shortName(component: string): string {
  if (!component) return '—'
  const [pkg, cls] = component.split('/')
  if (!cls) return pkg
  // `com.foo/.MainActivity` → `.MainActivity`；完整类名保留类名部分
  if (cls.startsWith('.')) return cls
  return cls.startsWith(`${pkg}.`) ? cls.slice(pkg.length) : cls
}

async function load(): Promise<void> {
  if (!props.connected || loading.value) return
  loading.value = true
  error.value = ''
  try {
    dump.value = await ipc.adbActivityDump(props.serial)
    showRaw.value = false
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    loading.value = false
  }
}

watch(
  () => [props.active, props.connected, props.serial] as const,
  ([active, connected]) => {
    if (active && connected && !dump.value) void load()
  },
  { immediate: true }
)
</script>

<template>
  <div class="device-control-panel">
    <div class="device-control-toolbar">
      <span class="muted">前台 Activity / 任务栈</span>
      <input v-model="query" class="input device-activity-search" placeholder="按包名或页面筛选" />
      <span v-if="dump" class="muted">{{ dump.tasks.length }} 个任务</span>
      <div class="spacer" />
      <button class="btn btn-sm" :disabled="loading || !props.connected" @click="load">
        {{ loading ? '读取中…' : '刷新' }}
      </button>
      <button v-if="dump" class="btn btn-ghost btn-sm" @click="showRaw = !showRaw">
        {{ showRaw ? '收起原始输出' : '原始输出' }}
      </button>
    </div>
    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="!props.connected" class="device-control-error">设备未连接，无法读取 Activity</p>

    <template v-if="dump">
      <p v-if="dump.warning" class="device-activity-warning">{{ dump.warning }}</p>

      <div class="device-activity-foreground">
        <span class="device-activity-label">当前前台</span>
        <template v-if="dump.foreground.component">
          <span class="mono device-activity-component" :title="dump.foreground.component">
            {{ dump.foreground.component }}
          </span>
          <span class="muted">任务 #{{ dump.foreground.taskId || '—' }}</span>
        </template>
        <span v-else class="muted">未识别到前台页面</span>
      </div>

      <div class="device-activity-tasks">
        <div v-for="task in filteredTasks" :key="task.id" class="device-activity-task">
          <div class="device-activity-task-head">
            <span class="device-activity-task-title">
              <span class="mono">#{{ task.id || '—' }}</span>
              <span class="mono" :title="task.package">{{ task.package || '未知应用' }}</span>
              <span v-if="task.resumed" class="device-activity-live">前台</span>
            </span>
            <span class="muted">{{ task.activities.length }} 个页面 · {{ task.display }}</span>
          </div>
          <div v-if="task.activities.length" class="device-activity-stack">
            <div
              v-for="(activity, index) in task.activities"
              :key="`${activity.component}-${index}`"
              class="device-activity-row"
              :class="{ top: index === 0 }"
            >
              <span class="device-activity-order">{{ index === 0 ? '栈顶' : index }}</span>
              <span class="mono device-activity-name" :title="activity.component">
                {{ shortName(activity.component) }}
              </span>
              <span class="muted">{{ activity.package }}</span>
            </div>
          </div>
          <p v-else class="muted device-activity-empty">这个任务里没有识别到页面</p>
        </div>
        <p v-if="!filteredTasks.length" class="muted device-activity-empty">
          {{ query ? '没有匹配的任务' : '尚未识别到任务栈' }}
        </p>
      </div>

      <div v-if="showRaw" class="device-activity-raw">
        <div class="device-activity-raw-head">dumpsys activity activities 原始输出</div>
        <pre class="device-raw-output">{{ dump.raw || '（无输出）' }}</pre>
      </div>
    </template>
    <p v-else-if="!loading && !error && props.connected" class="muted device-activity-empty">
      尚未读取 Activity，点「刷新」开始
    </p>
  </div>
</template>
