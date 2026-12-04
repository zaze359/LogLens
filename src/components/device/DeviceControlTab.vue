<script setup lang="ts">
import { ref } from 'vue'
import DeviceActivityPanel from './DeviceActivityPanel.vue'
import DeviceAppsPanel from './DeviceAppsPanel.vue'
import DeviceFilesPanel from './DeviceFilesPanel.vue'
import DeviceOverviewPanel from './DeviceOverviewPanel.vue'
import DeviceRecordingPanel from './DeviceRecordingPanel.vue'
import DeviceScreenshotPanel from './DeviceScreenshotPanel.vue'
import DeviceShellPanel from './DeviceShellPanel.vue'

/**
 * 设备控制工具的外壳。七个面板都常驻挂载（v-show），切回来时终端历史、当前目录、
 * 应用筛选都还在；只有真正的设备操作才发 IPC，切标签本身不产生 adb 调用
 * （截图面板首次显示时会自己截一张，属于它自己的状态初始化）。
 *
 * 结构化面板覆盖常用操作，Shell 终端兜住 adb 的其余能力 —— 不必为每条 adb 子命令
 * 都做一个界面。
 */
const props = defineProps<{ serial: string; connected: boolean; active: boolean }>()

type Section = 'overview' | 'screenshot' | 'recording' | 'apps' | 'files' | 'activity' | 'shell'
const section = ref<Section>('overview')
const recording = ref<InstanceType<typeof DeviceRecordingPanel> | null>(null)

const sections: { id: Section; label: string; hint: string }[] = [
  { id: 'overview', label: '设备信息', hint: '属性 / 存储 / 内存 / 电池 / 屏幕' },
  { id: 'screenshot', label: '截图', hint: '设备屏幕直接显示在面板里，可旋转、复制、保存' },
  { id: 'recording', label: '录像', hint: '录制设备屏幕为 MP4，到时自动保存到本地' },
  { id: 'apps', label: '应用管理', hint: '安装、卸载、启动、停止、清除数据' },
  { id: 'files', label: '文件管理', hint: '浏览设备目录、推送 / 拉取文件' },
  { id: 'activity', label: 'Activity', hint: '前台页面 / 任务栈（dumpsys activity）' },
  { id: 'shell', label: 'Shell 终端', hint: '任意 adb 命令或设备 shell 命令' }
]

/** 关闭设备工作区时把设备侧录像收掉，面板切到哪儿都不影响这条清理路径。 */
async function shutdown(): Promise<void> {
  await recording.value?.shutdown()
}
defineExpose({ shutdown })
</script>

<template>
  <section class="device-control">
    <div class="device-control-head">
      <nav class="device-control-tabs">
        <button
          v-for="item in sections"
          :key="item.id"
          class="device-control-tab"
          :class="{ on: section === item.id }"
          :title="item.hint"
          @click="section = item.id"
        >{{ item.label }}</button>
      </nav>
      <span v-if="!props.connected" class="device-control-offline">
        设备未连接 · 请先在上方设备栏重新连接
      </span>
    </div>
    <div class="device-control-body">
      <DeviceOverviewPanel
        v-show="section === 'overview'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'overview'"
      />
      <DeviceScreenshotPanel
        v-show="section === 'screenshot'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'screenshot'"
      />
      <DeviceRecordingPanel
        ref="recording"
        v-show="section === 'recording'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'recording'"
      />
      <DeviceAppsPanel
        v-show="section === 'apps'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'apps'"
      />
      <DeviceFilesPanel
        v-show="section === 'files'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'files'"
      />
      <DeviceActivityPanel
        v-show="section === 'activity'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'activity'"
      />
      <DeviceShellPanel
        v-show="section === 'shell'"
        :serial="props.serial"
        :connected="props.connected"
        :active="props.active && section === 'shell'"
      />
    </div>
  </section>
</template>
