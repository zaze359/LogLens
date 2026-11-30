/**
 * JSON 解析工作线程：大文本在后台完成解析、格式化与摊平，主线程只负责渲染。
 * 只回传可结构化克隆的纯数据（不回传 JsonNumber 实例）。
 */
import { flattenJson, parseJsonBody } from '../lib/json'
import type { JsonLine, JsonValue } from '../lib/json'

export interface JsonWorkerResult {
  ok: boolean
  formatted: string
  error: string
  lines: JsonLine[]
}

// tsconfig 只加载 DOM lib，没有 WebWorker 的全局类型；这里给出实际用到的最小接口。
const scope = self as unknown as {
  onmessage: ((event: MessageEvent<string>) => void) | null
  postMessage: (message: JsonWorkerResult) => void
}

scope.onmessage = (event) => {
  const parsed = parseJsonBody(event.data)
  scope.postMessage({
    ok: parsed.ok,
    formatted: parsed.formatted,
    error: parsed.error,
    // 顶层是 null 时 value 也是 null，但仍是合法 JSON，要给出那一行。
    lines: parsed.ok ? flattenJson(parsed.value as JsonValue) : []
  })
}
