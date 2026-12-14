<script setup lang="ts">
import { onBeforeUnmount, ref, watch } from 'vue'
import { LEVELS, LEVEL_LABELS } from '../types'
import type { SearchHistoryEntry } from '../types'
import {
  applySearchHistory,
  clearRule,
  clearSearchHistory,
  deleteSearchHistory,
  exportFilteredFile,
  groupSummary,
  resetFilter,
  store,
  updateFilter,
  updateSearch
} from '../stores/session'

import SearchableSelect from './SearchableSelect.vue'
import RulePickerDialog from './RulePickerDialog.vue'

const search = ref(store.filter.search)
const exclude = ref(store.filter.exclude)
/** 规则库改为按需打开，不再常驻日志面板左侧。 */
const ruleDialogOpen = ref(false)

/* --------------------------------------------------- search history UI ---- */

const historyOpen = ref(false)
const historyRoot = ref<HTMLElement | null>(null)

function toggleHistory(): void {
  historyOpen.value = !historyOpen.value
}

function useHistory(entry: SearchHistoryEntry): void {
  applySearchHistory(entry)
  historyOpen.value = false
}

function onDocClick(e: MouseEvent): void {
  if (historyOpen.value && historyRoot.value && !historyRoot.value.contains(e.target as Node)) {
    historyOpen.value = false
  }
}

document.addEventListener('click', onDocClick)
onBeforeUnmount(() => document.removeEventListener('click', onDocClick))

function historyModeLabel(entry: SearchHistoryEntry): string {
  const bits: string[] = [entry.mode === 'find' ? '查找' : '筛选']
  if (entry.isRegex) bits.push('正则')
  if (entry.caseSensitive) bits.push('区分大小写')
  return bits.join(' · ')
}

function historyTime(ts: number): string {
  return new Date(ts).toLocaleString('zh-CN', {
    month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', hour12: false
  })
}

// Keep local inputs in sync when a filter is reset or a rule changes the spec.
watch(() => store.filter.search, (v) => { if (v !== search.value) search.value = v })
watch(() => store.filter.exclude, (v) => { if (v !== exclude.value) exclude.value = v })

watch(search, (v) => updateSearch(v))
watch(exclude, (v) => updateFilter({ exclude: v }, true))

function toggleLevel(level: string): void {
  const next = store.filter.levels.includes(level)
    ? store.filter.levels.filter((l) => l !== level)
    : [...store.filter.levels, level]
  updateFilter({ levels: next })
}

function onTagSelect(tag: string): void {
  if (!tag || store.filter.tags.includes(tag)) return
  updateFilter({ tags: [...store.filter.tags, tag] })
}

function onPackageSelect(pkg: string): void {
  if (!pkg || store.filter.packages.includes(pkg)) return
  updateFilter({ packages: [...store.filter.packages, pkg] })
}

function removePackage(pkg: string): void {
  updateFilter({ packages: store.filter.packages.filter((p) => p !== pkg) })
}

function onPidSelect(pid: string): void {
  if (!pid || store.filter.pids.includes(pid)) return
  updateFilter({ pids: [...store.filter.pids, pid] })
}

function removeTag(tag: string): void {
  updateFilter({ tags: store.filter.tags.filter((t) => t !== tag) })
}

/** 手动输入的 Tag 片段，对整行做包含匹配。空值/重复值忽略。 */
function addTagContains(value: string): void {
  const tag = value.trim()
  if (!tag || store.filter.tagContains.includes(tag)) return
  updateFilter({ tagContains: [...store.filter.tagContains, tag] })
}

function removeTagContains(tag: string): void {
  updateFilter({ tagContains: store.filter.tagContains.filter((t) => t !== tag) })
}

function removePid(pid: string): void {
  updateFilter({ pids: store.filter.pids.filter((p) => p !== pid) })
}

function onRegex(e: Event): void {
  updateFilter({ isRegex: (e.target as HTMLInputElement).checked })
}

function onCaseSensitive(e: Event): void {
  updateFilter({ caseSensitive: (e.target as HTMLInputElement).checked })
}

function onGroupLogic(e: Event): void {
  updateFilter({ groupLogic: (e.target as HTMLSelectElement).value })
}

function toggleOrder(): void {
  updateFilter({ order: store.filter.order === 'asc' ? 'desc' : 'asc' })
}
</script>

<template>
  <div class="filterbar">
    <div class="filter-row">
      <span class="filter-label">级别</span>
      <button
        v-for="level in LEVELS"
        :key="level"
        class="chip level-chip"
        :class="{ on: store.filter.levels.includes(level) }"
        :title="LEVEL_LABELS[level]"
        @click="toggleLevel(level)"
      >{{ level }}</button>

      <div class="divider-v" />
      <span class="filter-label">包名</span>
      <SearchableSelect
        width="186px"
        placeholder="+ 添加包名"
        :options="store.fileInfo?.packages ?? []"
        fragment-hint="+ 精确匹配"
        @select="onPackageSelect"
        @fragment="onPackageSelect"
      />
      <span v-for="pkg in store.filter.packages" :key="pkg" class="chip on" :title="pkg">
        {{ pkg }} <button class="btn btn-ghost btn-sm x" style="height:16px;padding:0 3px" @click="removePackage(pkg)">×</button>
      </span>

      <div class="divider-v" />
      <span class="filter-label">Tag</span>
      <SearchableSelect
        width="186px"
        placeholder="+ 添加 Tag / 片段"
        :options="store.fileInfo?.tags ?? []"
        fragment-hint="≈ 按片段匹配"
        @select="onTagSelect"
        @fragment="addTagContains"
      />
      <span v-for="tag in store.filter.tags" :key="tag" class="chip on">
        {{ tag }} <button class="btn btn-ghost btn-sm x" style="height:16px;padding:0 3px" @click="removeTag(tag)">×</button>
      </span>
      <span
        v-for="tag in store.filter.tagContains"
        :key="`contains-${tag}`"
        class="chip on tag-contains-chip"
        title="Tag 片段包含匹配（整行）"
      >
        ≈{{ tag }} <button class="btn btn-ghost btn-sm x" style="height:16px;padding:0 3px" @click="removeTagContains(tag)">×</button>
      </span>

      <span class="filter-label" style="margin-left:4px">PID</span>
      <SearchableSelect
        width="108px"
        placeholder="+ 添加 PID"
        :options="store.fileInfo?.pids ?? []"
        fragment-hint="+ 精确匹配"
        @select="onPidSelect"
        @fragment="onPidSelect"
      />
      <span v-for="pid in store.filter.pids" :key="pid" class="chip on">
        {{ pid }} <button class="btn btn-ghost btn-sm x" style="height:16px;padding:0 3px" @click="removePid(pid)">×</button>
      </span>
    </div>

    <div class="filter-row">
      <span class="filter-label">筛选</span>
      <input
        v-model="search"
        class="input search-input mono"
        title="筛选关键字：匹配整行，只显示命中的行"
        placeholder="关键字 / 正则，匹配整行（含堆栈）"
      />

      <div ref="historyRoot" class="search-history-root">
        <button
          class="btn btn-sm"
          :class="{ 'history-on': historyOpen }"
          title="搜索历史"
          @click="toggleHistory"
        >历史</button>
        <div v-if="historyOpen" class="search-history-panel">
          <div class="search-history-head">
            <span>搜索历史</span>
            <span class="spacer" />
            <button
              v-if="store.searchHistory.length"
              class="btn btn-ghost btn-sm"
              @click="clearSearchHistory"
            >清空</button>
          </div>
          <div v-if="!store.searchHistory.length" class="search-history-empty">暂无历史记录</div>
          <div v-else class="search-history-list">
            <div v-for="(entry, i) in store.searchHistory" :key="`${entry.ts}-${i}`" class="search-history-item">
              <button class="sh-item-main" :title="`点击复用：${entry.keyword}`" @click="useHistory(entry)">
                <span class="sh-keyword mono">{{ entry.keyword }}</span>
                <span class="sh-meta">{{ historyModeLabel(entry) }} · {{ historyTime(entry.ts) }}</span>
              </button>
              <button class="sh-del" title="删除这条" @click="deleteSearchHistory(i)">×</button>
            </div>
          </div>
        </div>
      </div>

      <label class="check"><input type="checkbox" :checked="store.filter.isRegex" @change="onRegex" />正则</label>
      <label class="check"><input type="checkbox" :checked="store.filter.caseSensitive" @change="onCaseSensitive" />区分大小写</label>

      <div class="divider-v" />
      <span class="filter-label">排除</span>
      <input v-model="exclude" class="input mini-input" placeholder="逗号分隔" />

      <div class="divider-v" />
      <button class="btn btn-sm" @click="toggleOrder">
        {{ store.filter.order === 'asc' ? '↑ 正序' : '↓ 倒序' }}
      </button>
    </div>

    <div class="filter-row">
      <button class="btn btn-sm" title="打开规则库，搜索并选择一条规则" @click="ruleDialogOpen = true">
        添加规则
      </button>
      <template v-if="store.filter.group">
        <span class="active-rule">规则已应用 · {{ groupSummary(store.filter.group) }}</span>
        <span class="filter-label">与快捷筛选</span>
        <select class="select" :value="store.filter.groupLogic" @change="onGroupLogic">
          <option value="AND">AND（取交集）</option>
          <option value="OR">OR（取并集）</option>
        </select>
        <button class="btn btn-ghost btn-sm" @click="clearRule">移除规则</button>
      </template>
      <span v-else class="muted">未应用规则：点「添加规则」从规则库选择，也可只使用上方快捷筛选</span>
      <!-- These act on the current filter/result set, so they belong to the log panel (this
           bar) rather than the always-on top bar; they hide with the panel. -->
      <div class="spacer" />
      <button class="btn btn-sm btn-muted" @click="resetFilter">清空筛选</button>
      <button class="btn btn-sm" :disabled="!store.fileInfo" @click="exportFilteredFile">
        导出命中结果
      </button>
    </div>

    <RulePickerDialog v-if="ruleDialogOpen" @close="ruleDialogOpen = false" />
  </div>
</template>
