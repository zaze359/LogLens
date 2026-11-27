<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { confirm as confirmDialog } from '@tauri-apps/plugin-dialog'
import {
  clearDeviceStream,
  nextHit,
  prevHit,
  store,
  updateFind,
  updateFindFlags
} from '../stores/session'

/**
 * 查找条：紧贴日志表格上方。它只在高亮/定位，不改结果集 —— 位置贴近表格，
 * 视觉上和「在哪一行」绑在一起，而筛选条件留在上面的 FilterBar。
 */
const find = ref(store.filter.find)

const canJump = computed(() => (store.searchHits?.indices.length ?? 0) > 0)

// 「清空已抓日志」也放这一条：它紧贴表格、且本条不横向滚动，按钮不会被统计条里的
// 高频 Tag 顶出可视区。判断用面板实际渲染的 store.entries，不用后端 entryCount。
const canClear = computed<boolean>(
  () => store.fileInfo?.source === 'stream' && store.entries.length > 0
)
const clearing = ref(false)

async function clear(): Promise<void> {
  if (clearing.value || !canClear.value) return
  // 用 Tauri 原生 confirm，不用 window.confirm：后者在 Tauri 里被改成返回 Promise，
  // `!window.confirm()` 恒为 false，且拒绝会落进全局 unhandledrejection 变成诊断日志。
  let ok = false
  try {
    ok = await confirmDialog(
      `确定清空这台设备面板上的 ${store.entries.length.toLocaleString()} 条日志？\n\n抓取不会中断，清空后只显示新进来的日志；已清内容不可恢复。`,
      { title: '清空已抓日志', kind: 'warning' }
    )
  } catch {
    return
  }
  if (!ok) return
  clearing.value = true
  try {
    await clearDeviceStream()
  } finally {
    clearing.value = false
  }
}

const hitLabel = computed(() => {
  if (!store.filter.find) return '输入查找词'
  const hits = store.searchHits
  if (!hits) return store.searchError ? '查找失败' : '查找中…'
  if (hits.total === 0) return '无匹配'
  // 光标为空（比如原来是第 5 条，换筛选后那条没了）：只报总数，不假装停在第一条。
  if (store.searchCursor < 0) return `${hits.total} 处`
  const more = hits.truncated ? '+' : ''
  return `${store.searchCursor + 1} / ${hits.total}${more}`
})

/** Enter（Shift+Enter 反向）跳到下一条命中。 */
function onFindEnter(e: KeyboardEvent): void {
  e.preventDefault()
  if (e.shiftKey) prevHit()
  else nextHit()
}

function onFindRegex(e: Event): void {
  updateFindFlags({ findIsRegex: (e.target as HTMLInputElement).checked })
}

function onFindCaseSensitive(e: Event): void {
  updateFindFlags({ findCaseSensitive: (e.target as HTMLInputElement).checked })
}

watch(() => store.filter.find, (v) => { if (v !== find.value) find.value = v })
watch(find, (v) => updateFind(v))
</script>

<template>
  <div class="findbar">
    <span class="find-label">查找</span>
    <input
      v-model="find"
      class="input find-input mono"
      title="在上方筛选结果里高亮 + 跳转，不改变列表"
      placeholder="在结果中查找（高亮 + 跳转）"
      @keydown.enter="onFindEnter"
    />
    <span class="hit-count" :class="{ empty: !canJump }">{{ hitLabel }}</span>
    <button class="btn btn-sm" :disabled="!canJump" title="上一个（Shift+Enter）" @click="prevHit">↑</button>
    <button class="btn btn-sm" :disabled="!canJump" title="下一个（Enter）" @click="nextHit">↓</button>
    <span v-if="store.searchError" class="hit-error">{{ store.searchError }}</span>

    <div class="divider-v" />
    <label class="check"><input type="checkbox" :checked="store.filter.findIsRegex" @change="onFindRegex" />正则</label>
    <label class="check"><input type="checkbox" :checked="store.filter.findCaseSensitive" @change="onFindCaseSensitive" />区分大小写</label>
    <div class="spacer" />
    <button
      v-if="canClear"
      class="btn btn-sm btn-warning"
      :disabled="clearing"
      title="清空已抓日志（抓取不中断，之后只显示新日志）"
      @click="clear"
    >
      {{ clearing ? '清空中…' : '清空日志' }}
    </button>
    <span class="find-hint muted">在上方筛选结果中定位 · 不改变列表</span>
  </div>
</template>
