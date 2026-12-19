import { requestJson } from '../request'

export type CycleMode = 'manual' | 'daily' | 'weekly' | 'monthly'
export type PolicyMode = 'unlimited' | 'custom'
export type ResetReason = 'initial' | 'manual_plugin' | 'native_reenable' | 'scheduled_cycle' | 'cli'
export type LimitDimension = 'amount' | 'total_tokens' | 'requests'
export type AccountQuotaStatus = 'unlimited' | 'normal' | 'warning' | 'exceeded'
export type UnknownCostMode = 'warn_only' | 'fallback_per_1m_tokens'
export type UpstreamVendor = 'auto' | 'newapi' | 'sub2api' | 'cpr' | 'openai'
export type ProbeStatus = 'ok' | 'partial' | 'unsupported' | 'account_disabled' | 'error'

export interface PluginConfig {
  autoDisableOnLimit: boolean
  autoResetOnNativeReenable: boolean
  enforceOnPinnedSession: boolean
  warningPercent: number
  stopPercent: number
  timezoneOffsetMinutes: number
  unknownCostMode: UnknownCostMode
  fallbackAmountPer1MTokens: string
  upstreamProbeIntervalMinutes: number
}

export interface CustomQuotaPolicy {
  cycle: CycleMode
  maxAmount: string | null
  baseAmount: string | null
  maxTotalTokens: number | null
  maxRequests: number | null
  stopPercent: number | null
}

export interface EffectivePolicy {
  mode: PolicyMode
  cycle: CycleMode
  maxAmount: string | null
  baseAmount: string | null
  autoUpstreamLimit: boolean
  effectiveRatio: string | null
  ratioIsDefault: boolean
  maxTotalTokens: number | null
  maxRequests: number | null
  stopPercent: number
  warningPercent: number
}

export interface ProbeConfig {
  enabled: boolean
  vendor: UpstreamVendor
  intervalMinutes: number | null
  autoAdjustLimitByRatio: boolean
  useUpstreamGrantAsBase: boolean
  groupHint: string | null
}

export interface ProbeSnapshot {
  probedAtMs: number
  status: ProbeStatus
  detectedVendor: string | null
  remainingBalance: string | null
  totalGranted: string | null
  totalUsed: string | null
  unlimitedQuota: boolean | null
  detectedGroup: string | null
  detectedRatio: string | null
  ratioSource: string | null
  /** 按倍率实时折算出的生效金额上限（派生值，不持久化） */
  adjustedLimitAmount: string | null
  lastGoodRatio: string | null
  /** 由 Δ上游已用 ÷ Δ本地计价 实测反推出的真实倍率 */
  empiricalRatio: string | null
  effectiveRatio: string | null
  effectiveRatioSource: string | null
  message: string | null
}

export interface AccountQuotaView {
  accountId: string
  providerId: string
  name: string
  email: string | null
  enabled: boolean
  credentialState: string
  /** 是否已为该账号保存过策略；未配置的账号不追踪用量 */
  configured: boolean
  policyMode: PolicyMode
  customPolicy: CustomQuotaPolicy | null
  effectivePolicy: EffectivePolicy
  cycleKey: string
  cycleStartedAtMs: number
  nextResetAtMs: number | null
  lastResetAtMs: number
  lastResetReason: ResetReason
  resetCount: number
  usedAmount: string
  usedTotalTokens: number
  usedInputTokens: number
  usedOutputTokens: number
  usedRequests: number
  unknownCostRequests: number
  status: AccountQuotaStatus
  exceeded: boolean
  exceededReasons: LimitDimension[]
  autoDisabledByPlugin: boolean
  autoDisabledAtMs: number | null
  /** 管理员已在本周期手动启用触顶账号：插件不再自动停用，调度过滤仍生效 */
  nativeOverride: boolean
  probeConfig: ProbeConfig
  probeSnapshot: ProbeSnapshot | null
  reconciledUntilMs: number
  livePendingEvents: number
  updatedAtMs: number
  stateError: string | null
}

export interface OverviewSummary {
  totalApiAccounts: number
  enforcedAccounts: number
  unlimitedAccounts: number
  warningAccounts: number
  exceededAccounts: number
  autoDisabledAccounts: number
  unknownCostRequests: number
}

export interface OverviewResponse {
  pluginVersion: string
  generatedAtMs: number
  config: PluginConfig
  summary: OverviewSummary
  accounts: AccountQuotaView[]
}

export interface ProbeConfigPayload {
  enabled: boolean
  vendor: UpstreamVendor
  intervalMinutes?: number | null
  autoAdjustLimitByRatio: boolean
  useUpstreamGrantAsBase?: boolean
  groupHint?: string | null
}

export interface UpdatePolicyPayload {
  accountId: string
  policyMode: PolicyMode
  cycle?: CycleMode | null
  firstCycleDays?: number | null
  firstResetAtMs?: number | null
  maxAmount?: string | null
  maxTotalTokens?: number | null
  maxRequests?: number | null
  stopPercent?: number | null
  probeConfig?: ProbeConfigPayload
}

export interface SyncReport {
  checkedAccounts: number
  absorbedRecords: number
  autoResetAccounts: number
  nativeReenableResets: number
  nativeOverrides: number
  autoDisabledAccounts: number
  reenabledAccounts: number
  probedAccounts: number
  skippedProbes: number
  failedAccounts: number
}

export function fetchOverview(provider?: string): Promise<OverviewResponse> {
  const query = provider ? `provider=${encodeURIComponent(provider)}` : ''
  return requestJson<OverviewResponse>({
    method: 'GET',
    path: 'api/overview',
    query,
  })
}

export async function updateAccountPolicy(payload: UpdatePolicyPayload): Promise<AccountQuotaView> {
  const res = await requestJson<{ account: AccountQuotaView }>({
    method: 'POST',
    path: 'api/accounts/policy',
    body: payload,
  })
  return res.account
}

export async function resetAccountQuota(accountId: string, reenable = true): Promise<AccountQuotaView> {
  const res = await requestJson<{ account: AccountQuotaView }>({
    method: 'POST',
    path: 'api/accounts/reset',
    body: { accountId, reenable },
  })
  return res.account
}

export async function syncAccountsUsage(accountId?: string): Promise<SyncReport> {
  const res = await requestJson<{ report: SyncReport }>({
    method: 'POST',
    path: 'api/accounts/sync',
    body: accountId ? { accountId } : {},
  })
  return res.report
}

export async function toggleAccountEnabled(accountId: string, enabled: boolean): Promise<AccountQuotaView> {
  const res = await requestJson<{ account: AccountQuotaView }>({
    method: 'POST',
    path: 'api/accounts/toggle',
    body: { accountId, enabled },
  })
  return res.account
}

export async function probeAccountUpstream(accountId: string): Promise<AccountQuotaView> {
  const res = await requestJson<{ account: AccountQuotaView }>({
    method: 'POST',
    path: 'api/accounts/probe',
    body: { accountId },
  })
  return res.account
}
