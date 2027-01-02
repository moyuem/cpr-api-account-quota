import type {
  AccountQuotaStatus,
  CycleMode,
  LimitDimension,
  PolicyMode,
  ProbeStatus,
  ResetReason,
} from '../api/modules/quotas'

const numberFormatter = new Intl.NumberFormat('zh-CN')

export function formatNumber(n: number): string {
  return numberFormatter.format(n)
}

export function formatTime(ms: number | null): string {
  if (ms === null || ms <= 0)
    return '—'
  return new Date(ms).toLocaleString('zh-CN', { hour12: false })
}

export function calcRatio(used: number, limit: number | null): number {
  if (!limit || limit <= 0)
    return 0
  return Math.min(100, Math.round((used / limit) * 1000) / 10)
}

export function statusBadge(status: AccountQuotaStatus): { label: string, cls: string } {
  switch (status) {
    case 'exceeded':
      return { label: '已触顶停止', cls: 'aq-badge-danger' }
    case 'warning':
      return { label: '接近上限', cls: 'aq-badge-warning' }
    case 'normal':
      return { label: '受限正常', cls: 'aq-badge-success' }
    default:
      return { label: '不限额', cls: 'aq-badge-neutral' }
  }
}

export function cycleLabel(mode: PolicyMode, cycle: CycleMode): string {
  if (mode !== 'custom')
    return '不自动重置'
  switch (cycle) {
    case 'daily':
      return '每日（24小时）'
    case 'weekly':
      return '每周（7天）'
    case 'monthly':
      return '每月（自然月）'
    default:
      return '手动重置'
  }
}

export function reasonLabel(reason: ResetReason): string {
  switch (reason) {
    case 'manual_plugin':
      return '管理页手动重置'
    case 'native_reenable':
      return '原生账号选项联动重置'
    case 'scheduled_cycle':
      return '定时周期自动重置'
    case 'cli':
      return 'CLI 命令重置'
    default:
      return '初始建立'
  }
}

export function dimensionLabel(dim: LimitDimension): string {
  switch (dim) {
    case 'amount':
      return '金额'
    case 'total_tokens':
      return '总 Token'
    case 'requests':
      return '请求次数'
  }
}

export function vendorLabel(vendor: string | null): string {
  switch (vendor) {
    case 'newapi':
      return 'New API / One API'
    case 'sub2api':
      return 'Sub2API'
    case 'cpr':
      return '上游 CPR'
    case 'openai':
      return 'OpenAI 官方'
    case 'openai_compat':
      return 'OpenAI 兼容账单'
    default:
      return '未知上游'
  }
}

export function probeStatusBadge(status: ProbeStatus): { label: string, cls: string } {
  switch (status) {
    case 'ok':
      return { label: '探测成功', cls: 'aq-badge-success' }
    case 'partial':
      return { label: '部分命中', cls: 'aq-badge-warning' }
    case 'unsupported':
      return { label: '上游不支持', cls: 'aq-badge-neutral' }
    case 'account_disabled':
      return { label: '账号已停用', cls: 'aq-badge-warning' }
    default:
      return { label: '探测失败', cls: 'aq-badge-danger' }
  }
}

export function providerDisplayName(providerId: string): string {
  switch (providerId) {
    case 'openai':
      return 'OpenAI'
    case 'xai':
      return 'xAI'
    case 'antigravity':
      return 'Antigravity'
    default:
      return providerId
  }
}

export function computeFirstResetPreview(
  policyMode: PolicyMode,
  cycle: CycleMode,
  firstCycleDaysRaw: string,
  timezoneOffsetMinutes: number,
  nowMs: number = Date.now(),
): string {
  if (policyMode !== 'custom' || cycle === 'manual')
    return ''
  const dayMs = 86_400_000
  const rawDays = firstCycleDaysRaw.trim()
  if (rawDays !== '') {
    if (!/^\d+$/.test(rawDays))
      return ''
    const days = Number(rawDays)
    if (days >= 1 && days <= 365) {
      return formatTime(nowMs + days * dayMs)
    }
    return ''
  }
  if (cycle === 'daily')
    return formatTime(nowMs + dayMs)
  if (cycle === 'weekly')
    return formatTime(nowMs + 7 * dayMs)
  // 自然月：按配置时区推算下个月 1 日 00:00
  const offsetMs = timezoneOffsetMinutes * 60_000
  const local = new Date(nowMs + offsetMs)
  const nextMonthStartUtc = Date.UTC(local.getUTCFullYear(), local.getUTCMonth() + 1, 1, 0, 0, 0) - offsetMs
  return formatTime(nextMonthStartUtc)
}
