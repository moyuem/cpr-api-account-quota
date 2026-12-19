<script setup lang="ts">
import type {
  AccountQuotaView,
  CycleMode,
  LimitDimension,
  PolicyMode,
  ProbeStatus,
  ResetReason,
  UpdatePolicyPayload,
  UpstreamVendor,
} from '../api/modules/quotas'
import { computed, reactive, ref, watch } from 'vue'

const props = defineProps<{
  account: AccountQuotaView
  busy: boolean
  probing: boolean
  autoResetOnNativeReenable: boolean
  defaultProbeIntervalMinutes: number
  timezoneOffsetMinutes: number
}>()

const emit = defineEmits<{
  savePolicy: [payload: UpdatePolicyPayload]
  resetQuota: [accountId: string, reenable: boolean]
  toggleEnabled: [accountId: string, enabled: boolean]
  probeUpstream: [accountId: string]
}>()

const editorOpen = ref(false)
const confirmResetOpen = ref(false)
const reenableOnReset = ref(true)
const validationError = ref('')

const draft = reactive<{
  policyMode: PolicyMode
  cycle: CycleMode
  firstCycleDays: string
  maxAmount: string
  maxTotalTokens: string
  maxRequests: string
  stopPercent: string
  probeEnabled: boolean
  probeVendor: UpstreamVendor
  probeIntervalMinutes: string
  autoAdjustLimitByRatio: boolean
  groupHint: string
}>({
  policyMode: 'unlimited',
  cycle: 'manual',
  firstCycleDays: '',
  maxAmount: '',
  maxTotalTokens: '',
  maxRequests: '',
  stopPercent: '',
  probeEnabled: false,
  probeVendor: 'auto',
  probeIntervalMinutes: '',
  autoAdjustLimitByRatio: false,
  groupHint: '',
})

function syncDraftFromAccount() {
  const acc = props.account
  draft.policyMode = acc.policyMode
  draft.cycle = acc.customPolicy?.cycle ?? 'manual'
  draft.firstCycleDays = ''
  draft.maxAmount = acc.customPolicy?.maxAmount ?? ''
  draft.maxTotalTokens = acc.customPolicy?.maxTotalTokens != null ? String(acc.customPolicy.maxTotalTokens) : ''
  draft.maxRequests = acc.customPolicy?.maxRequests != null ? String(acc.customPolicy.maxRequests) : ''
  draft.stopPercent = acc.customPolicy?.stopPercent != null ? String(acc.customPolicy.stopPercent) : ''
  draft.probeEnabled = acc.probeConfig.enabled
  draft.probeVendor = acc.probeConfig.vendor
  draft.probeIntervalMinutes = acc.probeConfig.intervalMinutes != null ? String(acc.probeConfig.intervalMinutes) : ''
  draft.autoAdjustLimitByRatio = acc.probeConfig.autoAdjustLimitByRatio
  draft.groupHint = acc.probeConfig.groupHint ?? ''
  validationError.value = ''
}

watch(() => props.account, () => {
  if (!editorOpen.value)
    syncDraftFromAccount()
})

function toggleEditor() {
  confirmResetOpen.value = false
  if (!editorOpen.value)
    syncDraftFromAccount()
  editorOpen.value = !editorOpen.value
}

function toggleResetConfirm() {
  editorOpen.value = false
  reenableOnReset.value = true
  confirmResetOpen.value = !confirmResetOpen.value
}

const firstResetPreview = computed(() => {
  if (draft.policyMode !== 'custom' || draft.cycle === 'manual')
    return ''
  const now = Date.now()
  const dayMs = 86_400_000
  const rawDays = draft.firstCycleDays.trim()
  if (rawDays !== '') {
    if (!/^\d+$/.test(rawDays))
      return ''
    const days = Number(rawDays)
    if (days >= 1 && days <= 365) {
      return formatTime(now + days * dayMs)
    }
    return ''
  }
  if (draft.cycle === 'daily')
    return formatTime(now + dayMs)
  if (draft.cycle === 'weekly')
    return formatTime(now + 7 * dayMs)
  // 自然月：按配置时区推算下个月 1 日 00:00
  const offsetMs = props.timezoneOffsetMinutes * 60_000
  const local = new Date(now + offsetMs)
  const nextMonthStartUtc = Date.UTC(local.getUTCFullYear(), local.getUTCMonth() + 1, 1, 0, 0, 0) - offsetMs
  return formatTime(nextMonthStartUtc)
})

function submitPolicy() {
  validationError.value = ''

  let probeInterval: number | null = null
  const intervalRaw = draft.probeIntervalMinutes.trim()
  if (intervalRaw !== '') {
    if (!/^\d+$/.test(intervalRaw)) {
      validationError.value = '上游探测间隔必须是 5-1440 的整数（分钟）'
      return
    }
    probeInterval = Number(intervalRaw)
    if (probeInterval < 5 || probeInterval > 1440) {
      validationError.value = '上游探测间隔必须在 5 到 1440 分钟之间'
      return
    }
  }

  const groupHint = draft.groupHint.trim()
  if (groupHint.length > 64) {
    validationError.value = '上游分组名称提示不能超过 64 个字符'
    return
  }

  const payload: UpdatePolicyPayload = {
    accountId: props.account.accountId,
    policyMode: draft.policyMode,
    probeConfig: {
      enabled: draft.probeEnabled || draft.autoAdjustLimitByRatio,
      vendor: draft.probeVendor,
      intervalMinutes: probeInterval,
      autoAdjustLimitByRatio: draft.autoAdjustLimitByRatio,
      useUpstreamGrantAsBase: false,
      groupHint: groupHint === '' ? null : groupHint,
    },
  }

  if (draft.policyMode === 'custom') {
    const amountRaw = draft.autoAdjustLimitByRatio ? '' : draft.maxAmount.trim()
    if (amountRaw !== '' && !/^\d+(?:\.\d{1,9})?$/.test(amountRaw)) {
      validationError.value = '金额上限必须是非负十进制数字（最多 9 位小数）'
      return
    }

    let firstCycleDays: number | null = null
    const firstDaysRaw = draft.firstCycleDays.trim()
    if (draft.cycle !== 'manual' && firstDaysRaw !== '') {
      if (!/^\d+$/.test(firstDaysRaw)) {
        validationError.value = '首个周期剩余天数必须是 1-365 的正整数'
        return
      }
      firstCycleDays = Number(firstDaysRaw)
      if (firstCycleDays < 1 || firstCycleDays > 365) {
        validationError.value = '首个周期剩余天数必须在 1 到 365 天之间'
        return
      }
    }

    const tokensRaw = draft.maxTotalTokens.trim()
    let maxTotalTokens: number | null = null
    if (tokensRaw !== '') {
      if (!/^\d+$/.test(tokensRaw)) {
        validationError.value = '总 Token 上限必须是非负整数'
        return
      }
      maxTotalTokens = Number(tokensRaw)
      if (!Number.isSafeInteger(maxTotalTokens)) {
        validationError.value = '总 Token 上限超出安全整数范围'
        return
      }
    }

    const reqRaw = draft.maxRequests.trim()
    let maxRequests: number | null = null
    if (reqRaw !== '') {
      if (!/^\d+$/.test(reqRaw)) {
        validationError.value = '请求次数上限必须是非负整数'
        return
      }
      maxRequests = Number(reqRaw)
      if (!Number.isSafeInteger(maxRequests)) {
        validationError.value = '请求次数上限超出安全整数范围'
        return
      }
    }

    const stopRaw = draft.stopPercent.trim()
    let stopPercent: number | null = null
    if (stopRaw !== '') {
      if (!/^\d+$/.test(stopRaw)) {
        validationError.value = '停止比例必须是 50-100 的整数'
        return
      }
      stopPercent = Number(stopRaw)
      if (stopPercent < 50 || stopPercent > 100) {
        validationError.value = '停止比例必须在 50 到 100 之间'
        return
      }
    }

    payload.cycle = draft.cycle
    payload.firstCycleDays = firstCycleDays
    payload.maxAmount = amountRaw === '' ? null : amountRaw
    payload.maxTotalTokens = maxTotalTokens
    payload.maxRequests = maxRequests
    payload.stopPercent = stopPercent
  }

  emit('savePolicy', payload)
  editorOpen.value = false
}

function submitReset() {
  emit('resetQuota', props.account.accountId, reenableOnReset.value)
  confirmResetOpen.value = false
}

const statusMeta = computed(() => {
  switch (props.account.status) {
    case 'exceeded':
      return { label: '已触顶停止', cls: 'aq-badge-danger' }
    case 'warning':
      return { label: '接近上限', cls: 'aq-badge-warning' }
    case 'normal':
      return { label: '受限正常', cls: 'aq-badge-success' }
    default:
      return { label: '不限额', cls: 'aq-badge-neutral' }
  }
})

const policyModeLabel = computed(() =>
  props.account.policyMode === 'custom' ? '自定义限额' : '不限额',
)

const cycleLabel = computed(() => {
  if (props.account.policyMode !== 'custom')
    return '不自动重置'
  switch (props.account.effectivePolicy.cycle) {
    case 'daily':
      return '每日（24小时）'
    case 'weekly':
      return '每周（7天）'
    case 'monthly':
      return '每月（自然月）'
    default:
      return '手动重置'
  }
})

function reasonLabel(reason: ResetReason): string {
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

function dimensionLabel(dim: LimitDimension): string {
  switch (dim) {
    case 'amount':
      return '金额'
    case 'total_tokens':
      return '总 Token'
    case 'requests':
      return '请求次数'
  }
}

function vendorLabel(vendor: string | null): string {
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

function probeStatusBadge(status: ProbeStatus): { label: string, cls: string } {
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

function calcRatio(used: number, limit: number | null): number {
  if (!limit || limit <= 0)
    return 0
  return Math.min(100, Math.round((used / limit) * 1000) / 10)
}

const amountPercent = computed(() => {
  const limit = props.account.effectivePolicy.maxAmount
  if (limit === null)
    return 0
  const usedNum = Number(props.account.usedAmount)
  const limitNum = Number(limit)
  if (!Number.isFinite(usedNum) || !Number.isFinite(limitNum))
    return 0
  if (limitNum <= 0)
    return 100
  return Math.min(100, Math.round((usedNum / limitNum) * 1000) / 10)
})

const tokensPercent = computed(() =>
  calcRatio(props.account.usedTotalTokens, props.account.effectivePolicy.maxTotalTokens),
)

const requestsPercent = computed(() =>
  calcRatio(props.account.usedRequests, props.account.effectivePolicy.maxRequests),
)

function barColorClass(percent: number, dimension: LimitDimension): string {
  if (props.account.exceededReasons.includes(dimension))
    return 'bar-danger'
  if (percent >= props.account.effectivePolicy.warningPercent)
    return 'bar-warning'
  return 'bar-primary'
}

function formatNumber(n: number): string {
  return new Intl.NumberFormat('zh-CN').format(n)
}

function formatTime(ms: number | null): string {
  if (!ms)
    return '—'
  return new Date(ms).toLocaleString('zh-CN', { hour12: false })
}
</script>

<template>
  <article class="aq-card account-card" :class="{ 'account-card-exceeded': account.exceeded }">
    <div class="account-header">
      <div class="account-identity">
        <div class="account-title-row">
          <span class="account-name">{{ account.name || account.accountId }}</span>
          <span class="aq-badge aq-badge-primary">{{ account.providerId }}</span>
          <span class="aq-badge" :class="statusMeta.cls">{{ statusMeta.label }}</span>
          <span class="aq-badge" :class="account.enabled ? 'aq-badge-success' : 'aq-badge-danger'">
            {{ account.enabled ? '原生已启用' : '原生已停用' }}
          </span>
          <span v-if="account.autoDisabledByPlugin" class="aq-badge aq-badge-warning">
            由本插件触顶停用
          </span>
          <span v-if="account.nativeOverride" class="aq-badge aq-badge-warning">
            本周期已手动放行原生账号
          </span>
          <span v-if="!account.configured" class="aq-badge aq-badge-neutral">
            未配置（不追踪用量）
          </span>
          <span v-if="account.probeConfig.autoAdjustLimitByRatio" class="aq-badge aq-badge-primary">
            上游余额自动限额
          </span>
        </div>
        <div class="account-meta">
          <span class="aq-mono">{{ account.accountId }}</span>
          <span v-if="account.email">· {{ account.email }}</span>
          <span>· {{ policyModeLabel }}</span>
          <span>· {{ cycleLabel }}</span>
          <span v-if="account.policyMode === 'custom' && account.effectivePolicy.stopPercent < 100">
            · 提前止损 {{ account.effectivePolicy.stopPercent }}%
          </span>
        </div>
      </div>

      <div class="account-actions">
        <button
          type="button"
          class="aq-btn aq-btn-sm"
          :disabled="busy || probing"
          @click="emit('probeUpstream', account.accountId)"
        >
          {{ probing ? '探测中...' : '查余额/倍率' }}
        </button>
        <button type="button" class="aq-btn aq-btn-sm" :disabled="busy" @click="toggleEditor">
          {{ editorOpen ? '收起设置' : '设置限额' }}
        </button>
        <button
          type="button"
          class="aq-btn aq-btn-sm aq-btn-warning"
          :disabled="busy"
          @click="toggleResetConfirm"
        >
          重置额度
        </button>
        <button
          type="button"
          class="aq-btn aq-btn-sm"
          :class="account.enabled ? 'aq-btn-danger' : 'aq-btn-primary'"
          :disabled="busy"
          @click="emit('toggleEnabled', account.accountId, !account.enabled)"
        >
          {{ account.enabled ? '停用账号' : '启用账号' }}
        </button>
      </div>
    </div>

    <div v-if="account.stateError" class="exceeded-callout">
      读取该账号额度状态失败：{{ account.stateError }}（其余数据为默认值，请稍后刷新或查看宿主日志）
    </div>

    <div v-if="account.exceeded" class="exceeded-callout">
      已触发限额停止（维度：{{ account.exceededReasons.map(dimensionLabel).join('、') }}）。
      <span v-if="account.autoDisabledByPlugin && autoResetOnNativeReenable">
        您可点击上方「重置额度」，或直接在宿主「账号管理 → 更多操作」中点击「启用 / 重置状态」自动清零并恢复。
      </span>
      <span v-else-if="account.nativeOverride">
        原生账号已被手动启用，本周期插件不会再次停用它，但调度过滤仍会拦截新请求；请「重置额度」或调高限额以恢复调度。
      </span>
      <span v-else>
        请点击上方「重置额度」清零本周期用量，或调高该账号限额后恢复调度。
      </span>
    </div>

    <div class="metrics-grid">
      <div class="metric-box">
        <div class="metric-head">
          <span>金额</span>
          <span class="aq-mono metric-num">
            {{ account.usedAmount }}
            <template v-if="account.effectivePolicy.maxAmount !== null">
              / {{ account.effectivePolicy.maxAmount }}
            </template>
            <template v-else> / 不限</template>
          </span>
        </div>
        <div class="progress-track">
          <div
            class="progress-fill"
            :class="barColorClass(amountPercent, 'amount')"
            :style="{ width: account.effectivePolicy.maxAmount !== null ? `${amountPercent}%` : '0%' }"
          />
        </div>
        <div class="metric-foot">
          <span v-if="account.effectivePolicy.maxAmount !== null">
            {{ amountPercent }}%
            <template v-if="account.effectivePolicy.autoUpstreamLimit && account.effectivePolicy.baseAmount !== null">
              （余额 {{ account.effectivePolicy.baseAmount }} ÷ {{ account.effectivePolicy.effectiveRatio ?? '1' }}x<template v-if="account.effectivePolicy.ratioIsDefault"> 默认</template>）
            </template>
          </span>
          <span v-else-if="account.effectivePolicy.autoUpstreamLimit && account.probeSnapshot?.unlimitedQuota">
            上游无限额度
          </span>
          <span v-else-if="account.effectivePolicy.autoUpstreamLimit">
            等待上游余额探测
          </span>
          <span v-else>仅追踪统计</span>
          <span v-if="account.unknownCostRequests > 0" class="metric-warn">
            含 {{ account.unknownCostRequests }} 次无定价请求
          </span>
        </div>
      </div>

      <div class="metric-box">
        <div class="metric-head">
          <span>总 Token</span>
          <span class="aq-mono metric-num">
            {{ formatNumber(account.usedTotalTokens) }}
            <template v-if="account.effectivePolicy.maxTotalTokens">
              / {{ formatNumber(account.effectivePolicy.maxTotalTokens) }}
            </template>
            <template v-else> / 不限</template>
          </span>
        </div>
        <div class="progress-track">
          <div
            class="progress-fill"
            :class="barColorClass(tokensPercent, 'total_tokens')"
            :style="{ width: account.effectivePolicy.maxTotalTokens ? `${tokensPercent}%` : '0%' }"
          />
        </div>
        <div class="metric-foot">
          <span>输入 {{ formatNumber(account.usedInputTokens) }} · 输出 {{ formatNumber(account.usedOutputTokens) }}</span>
          <span v-if="account.effectivePolicy.maxTotalTokens">{{ tokensPercent }}%</span>
        </div>
      </div>

      <div class="metric-box">
        <div class="metric-head">
          <span>请求次数</span>
          <span class="aq-mono metric-num">
            {{ formatNumber(account.usedRequests) }}
            <template v-if="account.effectivePolicy.maxRequests">
              / {{ formatNumber(account.effectivePolicy.maxRequests) }}
            </template>
            <template v-else> / 不限</template>
          </span>
        </div>
        <div class="progress-track">
          <div
            class="progress-fill"
            :class="barColorClass(requestsPercent, 'requests')"
            :style="{ width: account.effectivePolicy.maxRequests ? `${requestsPercent}%` : '0%' }"
          />
        </div>
        <div class="metric-foot">
          <span v-if="account.effectivePolicy.maxRequests">{{ requestsPercent }}%</span>
          <span v-else>仅追踪统计</span>
          <span>周期起点 {{ formatTime(account.cycleStartedAtMs) }}</span>
        </div>
      </div>
    </div>

    <!-- 上游余额与倍率探测结果 -->
    <div v-if="account.probeSnapshot" class="probe-summary">
      <div class="probe-row">
        <span class="aq-badge" :class="probeStatusBadge(account.probeSnapshot.status).cls">
          {{ probeStatusBadge(account.probeSnapshot.status).label }}
        </span>
        <span v-if="account.probeSnapshot.detectedVendor" class="aq-badge aq-badge-neutral">
          {{ vendorLabel(account.probeSnapshot.detectedVendor) }}
        </span>
        <span v-if="account.probeSnapshot.unlimitedQuota" class="probe-kv">
          上游余额：<strong>无限额度</strong>
          <template v-if="account.probeSnapshot.totalUsed">
            （已用 <span class="aq-mono">{{ account.probeSnapshot.totalUsed }}</span>）
          </template>
        </span>
        <span v-else-if="account.probeSnapshot.remainingBalance !== null" class="probe-kv">
          上游剩余：<strong class="aq-mono">{{ account.probeSnapshot.remainingBalance }}</strong>
          <template v-if="account.probeSnapshot.totalGranted">
            / 总额 <span class="aq-mono">{{ account.probeSnapshot.totalGranted }}</span>
          </template>
          <template v-if="account.probeSnapshot.totalUsed">
            （已用 <span class="aq-mono">{{ account.probeSnapshot.totalUsed }}</span>）
          </template>
        </span>
        <span v-if="account.probeSnapshot.empiricalRatio" class="probe-kv">
          实测倍率：<strong class="aq-mono">{{ account.probeSnapshot.empiricalRatio }}x</strong>
          <span class="probe-muted">
            （实测校准<template v-if="account.probeSnapshot.detectedRatio && account.probeSnapshot.detectedRatio !== account.probeSnapshot.empiricalRatio"> · 接口 {{ account.probeSnapshot.detectedRatio }}x</template>）
          </span>
        </span>
        <span v-else-if="account.probeSnapshot.detectedRatio" class="probe-kv">
          上游倍率：<strong class="aq-mono">{{ account.probeSnapshot.detectedRatio }}x</strong>
          <span v-if="account.probeSnapshot.ratioSource" class="probe-muted">
            （{{ account.probeSnapshot.ratioSource }}）
          </span>
        </span>
        <span v-else-if="account.probeSnapshot.totalUsed !== null" class="probe-kv probe-muted">
          倍率：待消费 ≥ 0.01 后实测校准（当前默认 1x）
        </span>
        <span v-if="account.probeSnapshot.adjustedLimitAmount !== null" class="probe-adjusted">
          自动金额上限 → <strong class="aq-mono">{{ account.probeSnapshot.adjustedLimitAmount }}</strong>
        </span>
        <span class="probe-time">探测于 {{ formatTime(account.probeSnapshot.probedAtMs) }}</span>
      </div>
      <div v-if="account.probeSnapshot.message" class="probe-msg">
        {{ account.probeSnapshot.message }}
      </div>
    </div>

    <div class="account-footer-meta">
      <span>上次重置：{{ formatTime(account.lastResetAtMs) }}（{{ reasonLabel(account.lastResetReason) }}，累计 {{ account.resetCount }} 次）</span>
      <span v-if="account.nextResetAtMs">下次自动重置：{{ formatTime(account.nextResetAtMs) }}</span>
      <span>对账水位：{{ formatTime(account.reconciledUntilMs) }}</span>
      <span v-if="account.livePendingEvents > 0">待对账实时请求：{{ account.livePendingEvents }}</span>
      <span v-if="account.probeConfig.enabled">
        上游探测：每 {{ account.probeConfig.intervalMinutes ?? defaultProbeIntervalMinutes }} 分钟
      </span>
    </div>

    <!-- 内联重置确认面板 -->
    <div v-if="confirmResetOpen" class="inline-panel inline-panel-warn">
      <div class="inline-panel-title">确认重置该账号的本周期已用额度？</div>
      <p class="inline-panel-desc">
        将把 <strong class="aq-mono">{{ account.accountId }}</strong> 的金额、Token 和请求次数清零，并从当前时刻起重新开始新周期。
      </p>
      <label class="checkbox-row">
        <input v-model="reenableOnReset" type="checkbox" />
        <span>重置后同步将原生账号恢复为「已启用」状态</span>
      </label>
      <div class="inline-panel-actions">
        <button type="button" class="aq-btn aq-btn-sm" :disabled="busy" @click="confirmResetOpen = false">
          取消
        </button>
        <button type="button" class="aq-btn aq-btn-sm aq-btn-primary" :disabled="busy" @click="submitReset">
          确认重置额度
        </button>
      </div>
    </div>

    <!-- 内联限额与上游探测编辑面板 -->
    <div v-if="editorOpen" class="inline-panel">
      <div class="inline-panel-title">配置账号额度策略</div>
      <div class="form-grid">
        <label class="field">
          <span>策略模式</span>
          <select v-model="draft.policyMode" class="aq-select">
            <option value="custom">自定义限额</option>
            <option value="unlimited">不限额</option>
          </select>
        </label>

        <template v-if="draft.policyMode === 'custom'">
          <label class="field">
            <span>重置周期（从保存策略起算）</span>
            <select v-model="draft.cycle" class="aq-select">
              <option value="manual">手动重置（不自动清零）</option>
              <option value="daily">每日（24 小时）</option>
              <option value="weekly">每周（7 天）</option>
              <option value="monthly">每月（自然月）</option>
            </select>
          </label>

          <label v-if="draft.cycle !== 'manual'" class="field">
            <span>首个周期剩余天数（选填，例如剩 4 天填 4）</span>
            <input
              v-model="draft.firstCycleDays"
              class="aq-input aq-mono"
              type="text"
              placeholder="留空按完整周期；重设请填 1-365"
            />
            <span v-if="firstResetPreview" class="field-hint">
              保存后预计首次重置：{{ firstResetPreview }}
            </span>
          </label>

          <label class="field">
            <span>金额上限（留空或 0 不限）</span>
            <input
              v-model="draft.maxAmount"
              class="aq-input aq-mono"
              type="text"
              :disabled="draft.autoAdjustLimitByRatio"
              :placeholder="draft.autoAdjustLimitByRatio ? '已由上游余额 ÷ 倍率自动计算' : '例如 20 或 12.5'"
            />
            <span v-if="draft.autoAdjustLimitByRatio" class="field-hint">
              已启用上游自动限额：生效上限 = 探测时刻已用 + 上游剩余余额 ÷ 倍率（优先使用实测反推倍率，未校准时取接口倍率或默认 1x）
            </span>
          </label>

          <label class="field">
            <span>总 Token 上限（留空或 0 不限）</span>
            <input
              v-model="draft.maxTotalTokens"
              class="aq-input aq-mono"
              type="text"
              placeholder="例如 5000000"
            />
          </label>

          <label class="field">
            <span>请求次数上限（留空或 0 不限）</span>
            <input
              v-model="draft.maxRequests"
              class="aq-input aq-mono"
              type="text"
              placeholder="例如 1000"
            />
          </label>

          <label class="field">
            <span>停止比例 %（50-100，留空沿用全局）</span>
            <input
              v-model="draft.stopPercent"
              class="aq-input aq-mono"
              type="text"
              placeholder="例如 95"
            />
          </label>
        </template>
      </div>

      <div class="sub-section">
        <div class="inline-panel-title">上游余额与倍率探测（可选）</div>
        <div class="checkbox-group">
          <label class="checkbox-row">
            <input v-model="draft.probeEnabled" type="checkbox" />
            <span>开启定时查询 API Key 上游余额（支持 New API / One API / Sub2API / 上游 CPR / OpenAI 兼容）</span>
          </label>
          <label class="checkbox-row">
            <input v-model="draft.autoAdjustLimitByRatio" type="checkbox" />
            <span>按上游余额 ÷ 倍率自动计算金额上限（无需手填金额上限；自动按 Δ上游已用 ÷ Δ本地计价 实测校准真实倍率，未校准时默认 1x）</span>
          </label>
          <span v-if="draft.autoAdjustLimitByRatio && draft.policyMode !== 'custom'" class="field-hint">
            提示：当前为「不限额」模式，仅展示探测到的余额与倍率；切换为「自定义限额」后才会自动应用金额上限。
          </span>
        </div>

        <div v-if="draft.probeEnabled || draft.autoAdjustLimitByRatio" class="form-grid">
          <label class="field">
            <span>上游系统类型</span>
            <select v-model="draft.probeVendor" class="aq-select">
              <option value="auto">自动识别</option>
              <option value="newapi">New API / One API</option>
              <option value="sub2api">Sub2API</option>
              <option value="cpr">上游 CPR（/v1/usage）</option>
              <option value="openai">OpenAI 官方 / 兼容账单</option>
            </select>
          </label>

          <label class="field">
            <span>定时探测间隔（分钟，5-1440）</span>
            <input
              v-model="draft.probeIntervalMinutes"
              class="aq-input aq-mono"
              type="text"
              :placeholder="`留空使用默认 ${defaultProbeIntervalMinutes} 分钟`"
            />
          </label>

          <label class="field">
            <span>上游分组名提示（选填，供 New API 匹配 group_ratio）</span>
            <input
              v-model="draft.groupHint"
              class="aq-input"
              type="text"
              placeholder="例如 default 或 vip"
            />
          </label>
        </div>
      </div>

      <div v-if="validationError" class="field-error">{{ validationError }}</div>

      <div class="inline-panel-actions">
        <button type="button" class="aq-btn aq-btn-sm" :disabled="busy" @click="editorOpen = false">
          取消
        </button>
        <button type="button" class="aq-btn aq-btn-sm aq-btn-primary" :disabled="busy" @click="submitPolicy">
          保存限额策略
        </button>
      </div>
    </div>
  </article>
</template>

<style scoped>
.account-card {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.account-card-exceeded {
  border-color: var(--aq-danger);
}

.account-header {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: flex-start;
  gap: 12px;
}

.account-identity {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
  flex: 1 1 280px;
}

.account-title-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.account-name {
  font-size: 15px;
  font-weight: 600;
}

.account-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  font-size: 12px;
  color: var(--aq-text-3);
}

.account-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}

.exceeded-callout {
  padding: 8px 12px;
  border-radius: 8px;
  background: var(--aq-danger-soft);
  color: var(--aq-danger);
  font-size: 12px;
}

.metrics-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
  gap: 12px;
}

.metric-box {
  background: var(--aq-subtle);
  border-radius: 8px;
  padding: 10px 12px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.metric-head {
  display: flex;
  justify-content: space-between;
  align-items: baseline;
  gap: 8px;
  font-size: 12px;
  color: var(--aq-text-2);
}

.metric-num {
  color: var(--aq-text);
  font-weight: 600;
}

.progress-track {
  height: 7px;
  border-radius: 999px;
  background: var(--aq-border);
  overflow: hidden;
}

.progress-fill {
  height: 100%;
  border-radius: 999px;
  transition: width 0.2s ease;
}

.bar-primary {
  background: var(--aq-primary);
}

.bar-warning {
  background: var(--aq-warning);
}

.bar-danger {
  background: var(--aq-danger);
}

.metric-foot {
  display: flex;
  justify-content: space-between;
  gap: 8px;
  font-size: 11px;
  color: var(--aq-text-3);
}

.metric-warn {
  color: var(--aq-warning);
  font-weight: 500;
}

.probe-summary {
  background: var(--aq-subtle);
  border: 1px dashed var(--aq-border);
  border-radius: 8px;
  padding: 8px 12px;
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
}

.probe-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

.probe-kv {
  color: var(--aq-text-2);
}

.probe-muted {
  color: var(--aq-text-3);
}

.probe-adjusted {
  color: var(--aq-primary);
}

.probe-time {
  margin-left: auto;
  color: var(--aq-text-3);
  font-size: 11px;
}

.probe-msg {
  color: var(--aq-text-2);
}

.account-footer-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 12px;
  font-size: 12px;
  color: var(--aq-text-3);
}

.inline-panel {
  border: 1px solid var(--aq-border);
  background: var(--aq-subtle);
  border-radius: 8px;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.inline-panel-warn {
  border-color: var(--aq-warning);
}

.inline-panel-title {
  font-size: 13px;
  font-weight: 600;
}

.inline-panel-desc {
  margin: 0;
  font-size: 12px;
  color: var(--aq-text-2);
}

.sub-section {
  border-top: 1px solid var(--aq-border);
  padding-top: 10px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.checkbox-group {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.checkbox-row {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 13px;
  cursor: pointer;
}

.form-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(210px, 1fr));
  gap: 10px;
}

.field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
  color: var(--aq-text-2);
}

.field-hint {
  font-size: 11px;
  color: var(--aq-text-3);
}

.field-error {
  font-size: 12px;
  color: var(--aq-danger);
}

.inline-panel-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
}
</style>
