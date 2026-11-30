/**
 * 主线程侧的工作线程封装：每次解析起一个独立 worker，结束后立即回收；
 * 传入 AbortSignal 可在原文变化时取消旧任务，避免大文本排队拖慢新内容。
 */
import type { JsonLine } from './json'

export interface JsonParsePayload {
  ok: boolean
  formatted: string
  error: string
  lines: JsonLine[]
}

function aborted(): Error {
  const error = new Error('解析已取消')
  error.name = 'AbortError'
  return error
}

export function parseJsonAsync(text: string, signal?: AbortSignal): Promise<JsonParsePayload> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(aborted())
      return
    }

    const worker = new Worker(new URL('../workers/json.worker.ts', import.meta.url), {
      type: 'module'
    })
    const cleanup = () => {
      signal?.removeEventListener('abort', onAbort)
      worker.terminate()
    }
    const onAbort = () => {
      cleanup()
      reject(aborted())
    }

    worker.onmessage = (event: MessageEvent<JsonParsePayload>) => {
      cleanup()
      resolve(event.data)
    }
    worker.onerror = (event: ErrorEvent) => {
      cleanup()
      reject(new Error(event.message || 'JSON 解析线程出错'))
    }
    signal?.addEventListener('abort', onAbort, { once: true })
    worker.postMessage(text)
  })
}
