<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref } from 'vue'

const props = defineProps<{
  options: string[]
  placeholder: string
  width: string
  /**
   * 输入的文字不在候选里时，面板底部追加的提交项文案（如「按片段匹配整行」/「精确筛选此包名」）。
   * 空字符串表示不提供该出口。
   */
  fragmentHint: string
}>()
const emit = defineEmits<{
  select: [value: string]
  fragment: [value: string]
}>()

const open = ref(false)
const query = ref('')
const activeIndex = ref(0)
const root = ref<HTMLElement | null>(null)
const searchInput = ref<HTMLInputElement | null>(null)

// 空输入显示全部候选；否则大小写不敏感的包含匹配。
const filtered = computed(() => {
  const needle = query.value.trim().toLowerCase()
  if (!needle) return props.options
  return props.options.filter((option) => option.toLowerCase().includes(needle))
})

/* 额外提交项：输入的文字不在候选里时，多给一条出口，让用户能提交候选之外的值。
   恰好等于某个候选时不出这一项，让精确匹配优先。 */
const fragmentValue = computed(() => query.value.trim())
const showFragment = computed(
  () =>
    props.fragmentHint.length > 0
    && fragmentValue.value.length > 0
    && !props.options.includes(fragmentValue.value)
)
const itemCount = computed(() => filtered.value.length + (showFragment.value ? 1 : 0))

function openPanel(): void {
  if (open.value) return
  open.value = true
  query.value = ''
  activeIndex.value = 0
  // 展开即聚焦搜索框，用户不用再点一次就能直接输入。
  nextTick(() => searchInput.value?.focus())
}

function closePanel(): void {
  open.value = false
  query.value = ''
  activeIndex.value = 0
}

function choose(value: string): void {
  emit('select', value)
  closePanel()
}

function chooseFragment(): void {
  if (!showFragment.value) return
  emit('fragment', fragmentValue.value)
  closePanel()
}

function onKeydown(e: KeyboardEvent): void {
  if (e.key === 'Escape') {
    e.preventDefault()
    closePanel()
    return
  }
  if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault()
    const count = itemCount.value
    if (!count) return
    const step = e.key === 'ArrowDown' ? 1 : -1
    activeIndex.value = (activeIndex.value + step + count) % count
    return
  }
  if (e.key === 'Enter') {
    e.preventDefault()
    if (activeIndex.value >= filtered.value.length) {
      if (showFragment.value) chooseFragment()
      return
    }
    const value = filtered.value[activeIndex.value]
    if (value !== undefined) choose(value)
  }
}

// 点击面板外部关闭。监听器挂在 document 上，卸载时必须解绑。
function onDocClick(e: MouseEvent): void {
  if (open.value && root.value && !root.value.contains(e.target as Node)) closePanel()
}
document.addEventListener('click', onDocClick)
onBeforeUnmount(() => document.removeEventListener('click', onDocClick))
</script>

<template>
  <div ref="root" class="combo-select" :style="{ width }">
    <button
      type="button"
      class="input combo-trigger"
      :title="placeholder"
      @click="open ? closePanel() : openPanel()"
    >{{ placeholder }}<span class="combo-caret">▾</span></button>

    <div v-if="open" class="combo-panel">
      <input
        ref="searchInput"
        v-model="query"
        class="input combo-search"
        placeholder="输入过滤候选…"
        aria-label="输入过滤候选"
        @input="activeIndex = 0"
        @keydown="onKeydown"
      />
      <div class="combo-list">
        <button
          v-for="(option, i) in filtered"
          :key="option"
          type="button"
          class="combo-option"
          :class="{ on: i === activeIndex }"
          :title="option"
          @mouseenter="activeIndex = i"
          @click="choose(option)"
        >{{ option }}</button>
        <button
          v-if="showFragment"
          type="button"
          class="combo-option combo-fragment"
          :class="{ on: activeIndex === filtered.length }"
          :title="`${fragmentHint}「${fragmentValue}」`"
          @mouseenter="activeIndex = filtered.length"
          @click="chooseFragment"
        >{{ fragmentHint }}「{{ fragmentValue }}」</button>
        <div v-if="!filtered.length && !showFragment" class="combo-empty">无匹配项</div>
      </div>
    </div>
  </div>
</template>
