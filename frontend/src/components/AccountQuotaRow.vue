<script setup lang="ts">
import type {
  AccountQuotaView,
  LimitDimension,
  UpdatePolicyPayload,
} from '../api/modules/quotas'
import { computed, ref } from 'vue'
import {
  calcRatio,
  cycleLabel,
  dimensionLabel,
  formatNumber,
  formatTime,
  probeStatusBadge,
  reasonLabel,
  statusBadge,
  vendorLabel,
} from '../utils/format'
import PolicyEditorPanel from './PolicyEditorPanel.vue'

const props = defineProps<{
  account: AccountQuotaView
  busy: boolean
  probing: boolean
  autoResetOnNativeReenable: boolean
  defaultProbeIntervalMinutes: number
  timezoneOffsetMinutes: number
  onSavePolicy: (payload: UpdatePolicyPayload) => Promise<boolean>
  onResetQuota: (accountId: string, reenable: boolean) => Promise<boolean>
}>()

const emit = defineEmits<{
  toggleEnabled: [accountId: string, enabled: boolean]
  probeUpstream: [accountId: string]
}>()

const editorOpen = ref(false)
const confirmResetOpen = ref(false)
const reenableOnReset = ref(true)

function toggleEditor() {
  confirmResetOpen.value = false
  editorOpen.value = !editorOpen.value
}

function toggleResetConfirm() {
  editorOpen.value = false
  reenableOnReset.value = true
  confirmResetOpen.value = !confirmResetOpen.value
}

async function submitReset() {
  const ok = await props.onResetQuota(props.account.accountId, reenableOnReset.value)
  if (ok) {
    confirmResetOpen.value = false
  }
}

const statusMeta = computed(() => statusBadge(props.account.status))

const policyModeLabel = computed(() =>
  props.account.policyMode === 'custom' ? '自定义限额' : '不限额',
)

const activeCycleLabel = computed(() =>
  cycleLabel(props.account.policyMode, props.account.effectivePolicy.cycle),
)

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
          <span>· {{ activeCycleLabel }}</span>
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
        <span v-else-if="account.probeSnapshot.effectiveRatio" class="probe-kv">
          沿用倍率：<strong class="aq-mono">{{ account.probeSnapshot.effectiveRatio }}x</strong>
          <span v-if="account.probeSnapshot.effectiveRatioSource" class="probe-muted">
            （{{ account.probeSnapshot.effectiveRatioSource }}）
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
          {{ busy ? '重置中...' : '确认重置额度' }}
        </button>
      </div>
    </div>

    <!-- 内联限额与上游探测编辑面板 -->
    <PolicyEditorPanel
      v-if="editorOpen"
      :account="account"
      :busy="busy"
      :default-probe-interval-minutes="defaultProbeIntervalMinutes"
      :timezone-offset-minutes="timezoneOffsetMinutes"
      :on-save-policy="onSavePolicy"
      @close="editorOpen = false"
    />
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

.checkbox-row {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 13px;
  cursor: pointer;
}

.inline-panel-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
}
</style>
