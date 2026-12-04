<script setup lang="ts">
import { computed } from 'vue'
import { LEVEL_LABELS } from '../types'
import { setNotice, store } from '../stores/session'

const entry = computed(() => store.selected)

/** 级别类只声明 --lv / --lv-bg，徽标与原文配色都由 CSS 变量取用。 */
function levelClass(level: string): string {
  return `lv-${level === '?' ? 'unknown' : level.toLowerCase()}`
}

async function copyRaw(): Promise<void> {
  if (!entry.value) return
  try {
    await navigator.clipboard.writeText(entry.value.raw)
    setNotice('已复制原始日志')
  } catch {
    setNotice('复制失败，请手动选中下方文本')
  }
}
</script>

<template>
  <!--
    底部停靠栏：日志列表在上、详情在下。选中行才显示字段与原文，未选中时保留一行引导，
    这样布局不跳；原来的右侧抽屉会压住表格，长堆栈也不好读。
  -->
  <section class="detail-dock" aria-label="日志详情">
    <header class="detail-dock-head">
      <span v-if="entry" class="badge-level" :class="levelClass(entry.level)">{{ entry.level }}</span>
      <strong>日志详情</strong>
      <span v-if="entry" class="muted mono">#{{ entry.index }}</span>
      <span v-else class="muted">点击上方日志行查看完整内容</span>
      <div class="spacer" />
      <template v-if="entry">
        <button class="btn btn-sm" @click="copyRaw">复制原始行</button>
        <button class="btn btn-ghost btn-sm" @click="store.selected = null">收起</button>
      </template>
    </header>

    <div v-if="entry" class="detail-dock-body">
      <dl class="detail-fields">
        <div class="detail-field"><dt>级别</dt><dd>{{ LEVEL_LABELS[entry.level] ?? entry.level }}</dd></div>
        <div class="detail-field"><dt>时间</dt><dd class="mono">{{ entry.timestamp || '—' }}</dd></div>
        <div class="detail-field"><dt>Tag</dt><dd class="mono">{{ entry.tag || '—' }}</dd></div>
        <div class="detail-field"><dt>PID / TID</dt><dd class="mono">{{ entry.pid || '—' }} / {{ entry.tid || '—' }}</dd></div>
        <div class="detail-field"><dt>包名</dt><dd class="mono">{{ entry.package || '—' }}</dd></div>
        <div class="detail-field"><dt>组件类名</dt><dd class="mono">{{ entry.component || '—' }}</dd></div>
        <div class="detail-field"><dt>附加行</dt><dd>{{ entry.continuation }}</dd></div>
        <div class="detail-field"><dt>解析状态</dt><dd>{{ entry.parseOk ? '已识别' : '未识别（原样保留）' }}</dd></div>
      </dl>
      <div class="detail-raw-wrap">
        <div class="side-title">原始内容（含堆栈等续行）</div>
        <pre class="raw-box" :class="levelClass(entry.level)">{{ entry.raw }}</pre>
      </div>
    </div>
    <div v-else class="detail-dock-empty">
      <span>选中一条日志后，这里会显示字段明细与原始内容（含堆栈续行）。</span>
    </div>
  </section>
</template>
