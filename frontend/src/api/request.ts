const decoder = new TextDecoder()

export class BridgeApiError extends Error {
  readonly status: number

  constructor(status: number, message: string) {
    super(message)
    this.name = 'BridgeApiError'
    this.status = status
  }
}

export async function requestJson<T>(input: {
  method: 'GET' | 'POST'
  path: string
  query?: string
  body?: unknown
}): Promise<T> {
  const bridge = window.codexProxyPlugin
  if (!bridge) {
    throw new BridgeApiError(0, '当前页面必须在 Codex Proxy RS 插件管理宿主的隔离窗口中打开')
  }

  const reply = await bridge.request({
    method: input.method,
    path: input.path,
    query: input.query,
    ...(input.method === 'POST'
      ? {
          contentType: 'application/json',
          body: JSON.stringify(input.body ?? {}),
        }
      : {}),
  })

  const text = decoder.decode(reply.body)
  let parsed: unknown = null
  if (text.trim().length > 0) {
    try {
      parsed = JSON.parse(text)
    }
    catch {
      if (reply.status < 200 || reply.status >= 300)
        throw new BridgeApiError(reply.status, `请求失败（HTTP ${reply.status}）`)
      throw new BridgeApiError(reply.status, '插件返回的 JSON 格式无效')
    }
  }

  if (reply.status < 200 || reply.status >= 300) {
    const message
      = typeof parsed === 'object' && parsed !== null && 'error' in parsed && typeof (parsed as { error?: unknown }).error === 'string'
        ? (parsed as { error: string }).error
        : `请求失败（HTTP ${reply.status}）`
    throw new BridgeApiError(reply.status, message)
  }

  return parsed as T
}
