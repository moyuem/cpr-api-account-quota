<script setup lang="ts">
import type {
  AccountQuotaStatus,
  AccountQuotaView,
  OverviewResponse,
  UpdatePolicyPayload,
} from './api/modules/quotas'
import { computed, onMounted, onUnmounted, ref } from 'vue'
import {
  fetchOverview,
  probeAccountUpstream,
  resetAccountQuota,
  syncAccountsUsage,
  toggleAccountEnabled,
  updateAccountPolicy,
} from './api/modules/quotas'
import AccountQuotaRow from './components/AccountQuotaRow.vue'
import SummaryCards from './components/SummaryCards.vue'
import { providerDisplayName } from './utils/format'

const DEFAULT_PROVIDERS = ['openai', 'xai', 'antigravity']

const loading = ref(true)
const syncing = ref(false)
const busyAccountId = ref<string | null>(null)
const probingAccountId = ref<string | null>(null)
const errorMessage = ref('')
const noticeMessage = ref('')
const overview = ref<OverviewResponse | null>(null)

const search = ref('')
const providerFilter = ref<string>('all')
const statusFilter = ref<'all' | AccountQuotaStatus>('all')

function syncThemeFromHost() {
  const theme = window.codexProxyPlugin?.theme
  if (theme === 'light' || theme === 'dark') {
    document.documentElement.dataset.theme = theme
    document.documentElement.style.colorScheme = theme
  }
}

function handleThemeEvent(event: Event) {
  const custom = event as CustomEvent<{ theme?: string }>
  const next = custom.detail?.theme
  if (next === 'light' || next === 'dark') {
    document.documentElement.dataset.theme = next
    document.documentElement.style.colorScheme = next
  }
}

async function loadOverview() {
  loading.value = true
  errorMessage.value = ''
  try {
    overview.value = await fetchOverview()
  }
  catch (err) {
    errorMessage.value = err instanceof Error ? err.message : '加载 API 账号额度失败'
  }
  finally {
    loading.value = false
  }
}

function replaceAccount(updated: AccountQuotaView) {
  if (!overview.value)
    return
  const idx = overview.value.accounts.findIndex(item => item.accountId === updated.accountId)
  if (idx >= 0) {
    overview.value.accounts.splice(idx, 1, updated)
  }
}

async function runAccountAction(
  busyRef: typeof busyAccountId,
  accountId: string,
  action: () => Promise<AccountQuotaView>,
  onNotice: (updated: AccountQuotaView) => string,
  fallbackError: string,
): Promise<boolean> {
  busyRef.value = accountId
  errorMessage.value = ''
  noticeMessage.value = ''
  try {
    const updated = await action()
    replaceAccount(updated)
    noticeMessage.value = onNotice(updated)
    await loadOverview()
    return true
  }
  catch (err) {
    errorMessage.value = err instanceof Error ? err.message : fallbackError
    return false
  }
  finally {
    busyRef.value = null
  }
}

function handleSavePolicy(payload: UpdatePolicyPayload): Promise<boolean> {
  return runAccountAction(
    busyAccountId,
    payload.accountId,
    () => updateAccountPolicy(payload),
    updated => `已保存账号 ${updated.name || updated.accountId} 的额度策略`,
    '保存额度策略失败',
  )
}

function handleResetQuota(accountId: string, reenable: boolean): Promise<boolean> {
  return runAccountAction(
    busyAccountId,
    accountId,
    () => resetAccountQuota(accountId, reenable),
    updated => `已重置账号 ${updated.name || updated.accountId} 的本周期额度${reenable ? '并恢复启用' : ''}`,
    '重置额度失败',
  )
}

function handleToggleEnabled(accountId: string, enabled: boolean): Promise<boolean> {
  return runAccountAction(
    busyAccountId,
    accountId,
    () => toggleAccountEnabled(accountId, enabled),
    updated => `账号 ${updated.name || updated.accountId} 已${enabled ? '启用' : '停用'}`,
    '切换账号状态失败',
  )
}

function handleProbeUpstream(accountId: string): Promise<boolean> {
  return runAccountAction(
    probingAccountId,
    accountId,
    () => probeAccountUpstream(accountId),
    (updated) => {
      const snap = updated.probeSnapshot
      const label = updated.name || updated.accountId
      if (snap?.status === 'ok' || snap?.status === 'partial') {
        const parts: string[] = []
        if (snap.unlimitedQuota)
          parts.push('无限额度')
        else if (snap.remainingBalance)
          parts.push(`剩余 ${snap.remainingBalance}`)
        if (snap.empiricalRatio)
          parts.push(`实测倍率 ${snap.empiricalRatio}x`)
        else if (snap.effectiveRatio ?? snap.detectedRatio)
          parts.push(`倍率 ${snap.effectiveRatio ?? snap.detectedRatio}x`)
        if (snap.adjustedLimitAmount)
          parts.push(`已自动调整金额上限至 ${snap.adjustedLimitAmount}`)
        return `账号 ${label} 上游探测完成${parts.length > 0 ? `：${parts.join('，')}` : ''}`
      }
      return `账号 ${label} 上游探测返回：${snap?.message ?? snap?.status ?? '未知状态'}`
    },
    '上游余额/倍率探测失败',
  )
}

async function handleSyncAll() {
  syncing.value = true
  errorMessage.value = ''
  noticeMessage.value = ''
  try {
    const report = await syncAccountsUsage()
    noticeMessage.value = `对账完成：检查 ${report.checkedAccounts} 个已配置账号，补入 ${report.absorbedRecords} 条用量，周期重置 ${report.autoResetAccounts} 个，触顶停用 ${report.autoDisabledAccounts} 个，恢复启用 ${report.reenabledAccounts} 个，原生联动重置 ${report.nativeReenableResets} 个${report.failedAccounts > 0 ? `，${report.failedAccounts} 个账号对账失败（详见宿主日志）` : ''}。`
    await loadOverview()
  }
  catch (err) {
    errorMessage.value = err instanceof Error ? err.message : '对账同步失败'
  }
  finally {
    syncing.value = false
  }
}

const providerOptions = computed(() => {
  const seen = new Set<string>(DEFAULT_PROVIDERS)
  for (const item of overview.value?.accounts ?? []) {
    if (item.providerId)
      seen.add(item.providerId)
  }
  return Array.from(seen)
})

const filteredAccounts = computed(() => {
  const list = overview.value?.accounts ?? []
  const kw = search.value.trim().toLowerCase()
  return list.filter((item) => {
    if (providerFilter.value !== 'all' && item.providerId !== providerFilter.value)
      return false
    if (statusFilter.value !== 'all' && item.status !== statusFilter.value)
      return false
    if (kw.length > 0) {
      const hay = `${item.name} ${item.accountId} ${item.email ?? ''}`.toLowerCase()
      if (!hay.includes(kw))
        return false
    }
    return true
  })
})

const globalSummaryText = computed(() => {
  const cfg = overview.value?.config
  if (!cfg)
    return ''
  return `触顶自动停用：${cfg.autoDisableOnLimit ? '开' : '关'} · 原生启用联动重置：${cfg.autoResetOnNativeReenable ? '开' : '关'} · 预警 ${cfg.warningPercent}% / 停止 ${cfg.stopPercent}% · 上游默认探测间隔：${cfg.upstreamProbeIntervalMinutes} 分钟`
})

onMounted(() => {
  syncThemeFromHost()
  window.addEventListener('codex-proxy-themechange', handleThemeEvent)
  void loadOverview()
})

onUnmounted(() => {
  window.removeEventListener('codex-proxy-themechange', handleThemeEvent)
})
</script>

<template>
  <main class="aq-page">
    <div v-if="errorMessage" class="aq-banner aq-banner-error" role="alert">
      <span>{{ errorMessage }}</span>
      <button type="button" class="aq-btn aq-btn-sm" @click="errorMessage = ''">关闭</button>
    </div>

    <div v-if="noticeMessage" class="aq-banner aq-banner-success" role="status">
      <span>{{ noticeMessage }}</span>
      <button type="button" class="aq-btn aq-btn-sm" @click="noticeMessage = ''">关闭</button>
    </div>

    <div v-if="overview" class="aq-banner aq-banner-info">
      <span>{{ globalSummaryText }}</span>
      <div class="toolbar-actions">
        <button type="button" class="aq-btn aq-btn-sm" :disabled="syncing || loading" @click="handleSyncAll">
          {{ syncing ? '对账中...' : '立即对账同步' }}
        </button>
        <button type="button" class="aq-btn aq-btn-sm aq-btn-primary" :disabled="loading" @click="loadOverview">
          {{ loading ? '加载中...' : '刷新' }}
        </button>
      </div>
    </div>

    <SummaryCards v-if="overview" :summary="overview.summary" />

    <section class="aq-card filter-bar" aria-label="筛选账号">
      <input
        v-model="search"
        class="aq-input filter-search"
        type="search"
        placeholder="搜索 API 账号名称、ID 或邮箱"
      />
      <select v-model="providerFilter" class="aq-select filter-select" aria-label="按平台筛选">
        <option value="all">全部平台</option>
        <option v-for="provider in providerOptions" :key="provider" :value="provider">
          {{ providerDisplayName(provider) }}
        </option>
      </select>
      <select v-model="statusFilter" class="aq-select filter-select" aria-label="按状态筛选">
        <option value="all">全部状态</option>
        <option value="exceeded">已触顶停止</option>
        <option value="warning">接近上限</option>
        <option value="normal">受限正常</option>
        <option value="unlimited">不限额</option>
      </select>
    </section>

    <div v-if="loading && !overview" class="aq-card empty-state">
      正在加载 API Key 账号列表与额度状态...
    </div>

    <div v-else-if="filteredAccounts.length === 0" class="aq-card empty-state">
      <template v-if="(overview?.accounts.length ?? 0) === 0">
        当前网关中尚未添加任何 API Key 类型账号（<code class="aq-mono">authentication_kind = "api_key"</code>）。
      </template>
      <template v-else>
        没有匹配当前筛选条件的 API 账号。
      </template>
    </div>

    <section v-else class="accounts-list" aria-label="API 账号额度列表">
      <AccountQuotaRow
        v-for="item in filteredAccounts"
        :key="item.accountId"
        :account="item"
        :busy="busyAccountId === item.accountId"
        :probing="probingAccountId === item.accountId"
        :auto-reset-on-native-reenable="overview?.config.autoResetOnNativeReenable ?? false"
        :default-probe-interval-minutes="overview?.config.upstreamProbeIntervalMinutes ?? 15"
        :timezone-offset-minutes="overview?.config.timezoneOffsetMinutes ?? 480"
        :on-save-policy="handleSavePolicy"
        :on-reset-quota="handleResetQuota"
        @toggle-enabled="handleToggleEnabled"
        @probe-upstream="handleProbeUpstream"
      />
    </section>
  </main>
</template>

<style scoped>
.toolbar-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  flex-shrink: 0;
}

.filter-bar {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
  align-items: center;
}

.filter-search {
  flex: 1 1 240px;
}

.filter-select {
  width: 150px;
  flex: 0 0 auto;
}

.accounts-list {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.empty-state {
  text-align: center;
  padding: 32px 16px;
  color: var(--aq-text-3);
}
</style>
