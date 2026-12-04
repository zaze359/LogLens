import type { DeviceOpId } from '../../stores/session'

export interface DeviceOperation {
  id: DeviceOpId
  label: string
  hint: string
}

/**
 * 一台设备下能做的事。这一层是「设备」和「它的内容（日志、请求表…）」之间的那一层：
 * 左侧工作区里的设备工具按这份列表渲染，`DevicePage` 按同一份列表决定显示哪个功能体。
 *
 * 加一项功能：这里加一条 → `DevicePage` 加一个 `v-show` 区块 → 会留在设备上的状态写进
 * `shutdownOperations()`。
 */
export const DEVICE_OPERATIONS: DeviceOperation[] = [
  {
    id: 'control',
    label: '设备控制',
    hint: '设备信息、应用管理、文件传输与 adb shell 终端（新设备默认落在这里）'
  },
  {
    id: 'log',
    label: '设备日志',
    hint: '实时跟随 adb logcat，日志成为这台设备的子标签'
  },
  { id: 'network', label: '网络请求', hint: 'H5 / 原生接口采集，或导入 HAR' }
]
