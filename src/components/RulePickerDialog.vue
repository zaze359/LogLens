<script setup lang="ts">
import RuleSidebar from './RuleSidebar.vue'

/**
 * 「添加规则」的弹窗：规则库不再常驻占日志面板一栏，但搜索、分组、新建 / 编辑 /
 * 导入导出这些能力原样保留。选中规则（或清除当前规则）后立即关窗，让用户直接看到筛选结果。
 */
const emit = defineEmits<{ close: [] }>()

function close(): void {
  emit('close')
}
</script>

<template>
  <div class="modal-mask" @click.self="close">
    <div class="modal rule-picker-modal">
      <div class="modal-head">
        <span>添加规则</span>
        <span class="muted" style="font-weight: 400">从规则库选一条，收窄当前日志</span>
        <div class="spacer" />
        <button class="btn btn-ghost btn-sm" title="关闭" @click="close">×</button>
      </div>
      <div class="modal-body">
        <RuleSidebar @applied="close" />
      </div>
    </div>
  </div>
</template>
