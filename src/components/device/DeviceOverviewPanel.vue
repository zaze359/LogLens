<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { errorMessage, ipc } from '../../lib/ipc'
import type { DeviceOverview } from '../../types'

/**
 * 设备只读概览。一条 `getprop` + 几条 dumpsys/df 命令一次取回；单项命令失败只让
 * 对应卡片显示原因，不会让整页空掉。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

const KEY_PROPS = [
  { key: 'ro.product.brand', label: '品牌' },
  { key: 'ro.product.model', label: '型号' },
  { key: 'ro.build.version.release', label: 'Android 版本' },
  { key: 'ro.build.version.sdk', label: 'SDK' },
  { key: 'ro.build.display.id', label: '构建号' },
  { key: 'ro.product.cpu.abi', label: 'CPU 架构' },
  { key: 'ro.serialno', label: '序列号' }
] as const

const overview = ref<DeviceOverview | null>(null)
const loading = ref(false)
const error = ref('')
const showAllProps = ref(false)

const keyValues = computed(() => {
  const propsList = overview.value?.props ?? []
  const byKey = new Map(propsList.map((p) => [p.key, p.value]))
  return KEY_PROPS.map((item) => ({ label: item.label, value: byKey.get(item.key) || '—' }))
})

const rawSections = computed(() => {
  const data = overview.value
  if (!data) return []
  return [
    { title: '存储', text: data.storage },
    { title: '内存', text: data.memory },
    { title: '电池', text: data.battery },
    { title: '屏幕', text: data.display }
  ]
})

async function load(): Promise<void> {
  if (!props.connected || loading.value) return
  loading.value = true
  error.value = ''
  try {
    overview.value = await ipc.adbDeviceOverview(props.serial)
  } catch (e) {
    error.value = errorMessage(e)
  } finally {
    loading.value = false
  }
}

// 切到这个面板且设备在线时取一次。之后靠手动刷新，避免 800ms 轮询把设备 shell 打满。
watch(
  () => [props.active, props.connected, props.serial] as const,
  ([active, connected]) => {
    if (active && connected && !overview.value) void load()
  },
  { immediate: true }
)
</script>

<template>
  <div class="device-control-panel">
    <div class="device-control-toolbar">
      <span class="muted">设备只读概览</span>
      <div class="spacer" />
      <button class="btn btn-sm" :disabled="loading || !props.connected" @click="load">
        {{ loading ? '读取中…' : '刷新' }}
      </button>
    </div>
    <p v-if="error" class="device-control-error">{{ error }}</p>
    <p v-else-if="!props.connected" class="device-control-error">设备未连接，无法读取设备信息</p>

    <div v-if="overview" class="device-overview">
      <div class="device-overview-card">
        <h4>基本信息</h4>
        <div class="device-kv-grid">
          <div v-for="item in keyValues" :key="item.label" class="device-kv">
            <span class="muted">{{ item.label }}</span>
            <span class="mono" :title="item.value">{{ item.value }}</span>
          </div>
        </div>
        <button class="btn btn-ghost btn-sm device-prop-toggle" @click="showAllProps = !showAllProps">
          {{ showAllProps ? '收起全部属性' : `查看全部 ${overview.props.length} 项属性` }}
        </button>
        <div v-if="showAllProps" class="device-prop-table">
          <div v-for="prop in overview.props" :key="prop.key" class="device-prop-row">
            <span class="mono device-prop-key">{{ prop.key }}</span>
            <span class="mono device-prop-value">{{ prop.value }}</span>
          </div>
        </div>
      </div>

      <div v-for="section in rawSections" :key="section.title" class="device-overview-card">
        <h4>{{ section.title }}</h4>
        <pre class="device-raw-output">{{ section.text || '无输出' }}</pre>
      </div>
    </div>
  </div>
</template>
