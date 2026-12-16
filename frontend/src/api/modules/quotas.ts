import { requestJson } from '../request'

export type CycleMode = 'manual' | 'daily' | 'weekly' | 'monthly'
export type PolicyMode = 'inherit_default' | 'custom' | 'exempt'
export type ResetReason = 'initial' | 'manual_plugin' | 'native_reenable' | 'scheduled_cycle' | 'cli'
export type LimitDimension = 'cost_usd' | 'total_tokens' | 'requests'
export type AccountQuotaStatus = 'unlimited' | 'exempt' | 'normal' | 'warning' | 'exceeded'
export type UnknownCostMode = 'warn_only' | 'fallback_per_1m_tokens'

export interface PluginConfig {
  autoDisableOnLimit: boolean
  autoResetOnNativeReenable: boolean
  enforceOnPinnedSession: boolean
  warningPercent: number
  stopPercent: number
  timezoneOffsetMinutes: number
  defaultCycle: CycleMode
  defaultMaxCostUsd: string | null
  defaultMaxTotalTokens: number | null
  defaultMaxRequests: number | null
  unknownCostMode: UnknownCostMode
  fallbackUsdPer1MTokens: string
}

export interface CustomQuotaPolicy {
  cycle: CycleMode
  maxCostUsd: string | null
  maxTotalTokens: number | null
  maxRequests: number | null
  stopPercent: number | null
}

export interface EffectivePolicy {
  mode: PolicyMode
  cycle: CycleMode
  maxCostUsd: string | null
  maxTotalTokens: number | null
  maxRequests: number | null
  stopPercent: number
  warningPercent: number
}

export interface AccountQuotaView {
  accountId: string
  providerId: string
  name: string
  email: string | null
  enabled: boolean
  credentialState: string
  policyMode: PolicyMode
  customPolicy: CustomQuotaPolicy | null
  effectivePolicy: EffectivePolicy
  cycleKey: string
  cycleStartedAtMs: number
  nextResetAtMs: number | null
  lastResetAtMs: number
  lastResetReason: ResetReason
  resetCount: number
  usedCostUsd: string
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
  reconciledUntilMs: number
  updatedAtMs: number
}

export interface OverviewSummary {
  totalApiAccounts: number
  enforcedAccounts: number
  warningAccounts: number
  exceededAccounts: number
  autoDisabledAccounts: number
  exemptAccounts: number
  unknownCostRequests: number
}

export interface OverviewResponse {
  pluginVersion: string
  generatedAtMs: number
  config: PluginConfig
  summary: OverviewSummary
  accounts: AccountQuotaView[]
}

export interface UpdatePolicyPayload {
  accountId: string
  policyMode: PolicyMode
  cycle?: CycleMode | null
  maxCostUsd?: string | null
  maxTotalTokens?: number | null
  maxRequests?: number | null
  stopPercent?: number | null
}

export interface SyncReport {
  checkedAccounts: number
  absorbedRecords: number
  autoResetAccounts: number
  nativeReenableResets: number
  autoDisabledAccounts: number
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
