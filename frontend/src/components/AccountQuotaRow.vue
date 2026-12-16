<script setup lang="ts">
import type {
  AccountQuotaView,
  CycleMode,
  LimitDimension,
  PolicyMode,
  ResetReason,
  UpdatePolicyPayload,
} from '../api/modules/quotas'
import { computed, reactive, ref, watch } from 'vue'

const props = defineProps<{
  account: AccountQuotaView
  busy: boolean
  autoResetOnNativeReenable: boolean
}>()

const emit = defineEmits<{
  savePolicy: [payload: UpdatePolicyPayload]
  resetQuota: [accountId: string, reenable: boolean]
  toggleEnabled: [accountId: string, enabled: boolean]
}>()

const editorOpen = ref(false)
const confirmResetOpen = ref(false)
const reenableOnReset = ref(true)
const validationError = ref('')

const draft = reactive<{
  policyMode: PolicyMode
  cycle: CycleMode
  maxCostUsd: string
  maxTotalTokens: string
  maxRequests: string
  stopPercent: string
}>({
  policyMode: 'inherit_default',
  cycle: 'manual',
  maxCostUsd: '',
  maxTotalTokens: '',
  maxRequests: '',
  stopPercent: '',
})

function syncDraftFromAccount() {
  const acc = props.account
  draft.policyMode = acc.policyMode
  draft.cycle = acc.customPolicy?.cycle ?? acc.effectivePolicy.cycle
  draft.maxCostUsd = acc.customPolicy?.maxCostUsd ?? ''
  draft.maxTotalTokens = acc.customPolicy?.maxTotalTokens != null ? String(acc.customPolicy.maxTotalTokens) : ''
  draft.maxRequests = acc.customPolicy?.maxRequests != null ? String(acc.customPolicy.maxRequests) : ''
  draft.stopPercent = acc.customPolicy?.stopPercent != null ? String(acc.customPolicy.stopPercent) : ''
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

function submitPolicy() {
  validationError.value = ''
  const payload: UpdatePolicyPayload = {
    accountId: props.account.accountId,
    policyMode: draft.policyMode,
  }

  if (draft.policyMode === 'custom') {
    const costRaw = draft.maxCostUsd.trim()
    if (costRaw !== '' && !/^\d+(?:\.\d{1,9})?$/.test(costRaw)) {
      validationError.value = 'USD 金额上限必须是非负十进制数字（最多 9 位小数）'
      return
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
    payload.maxCostUsd = costRaw === '' ? null : costRaw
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
    case 'exempt':
      return { label: '已豁免', cls: 'aq-badge-neutral' }
    default:
      return { label: '未设上限', cls: 'aq-badge-neutral' }
  }
})

const policyModeLabel = computed(() => {
  switch (props.account.policyMode) {
    case 'custom':
      return '自定义限额'
    case 'exempt':
      return '豁免不限'
    default:
      return '继承默认'
  }
})

const cycleLabel = computed(() => {
  switch (props.account.effectivePolicy.cycle) {
    case 'daily':
      return '每日自动重置'
    case 'weekly':
      return '每周自动重置'
    case 'monthly':
      return '每月自动重置'
    default:
      return '手动重置（充值包）'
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
    case 'cost_usd':
      return 'USD 金额'
    case 'total_tokens':
      return '总 Token'
    case 'requests':
      return '请求次数'
  }
}

function calcRatio(used: number, limit: number | null): number {
  if (!limit || limit <= 0)
    return 0
  return Math.min(100, Math.round((used / limit) * 1000) / 10)
}

const costPercent = computed(() => {
  const limit = props.account.effectivePolicy.maxCostUsd
  if (!limit)
    return 0
  const usedNum = Number(props.account.usedCostUsd)
  const limitNum = Number(limit)
  if (!Number.isFinite(usedNum) || !Number.isFinite(limitNum) || limitNum <= 0)
    return 0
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
        </div>
        <div class="account-meta">
          <span class="aq-mono">{{ account.accountId }}</span>
          <span v-if="account.email">· {{ account.email }}</span>
          <span>· {{ policyModeLabel }}</span>
          <span>· {{ cycleLabel }}</span>
          <span v-if="account.effectivePolicy.stopPercent < 100">
            · 提前止损 {{ account.effectivePolicy.stopPercent }}%
          </span>
        </div>
      </div>

      <div class="account-actions">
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

    <div v-if="account.exceeded" class="exceeded-callout">
      已触发限额停止（维度：{{ account.exceededReasons.map(dimensionLabel).join('、') }}）。
      <span v-if="account.autoDisabledByPlugin && autoResetOnNativeReenable">
        您可点击上方「重置额度」，或直接在宿主「账号管理 → 更多操作」中点击「启用 / 重置状态」自动清零并恢复。
      </span>
      <span v-else>
        请点击上方「重置额度」清零本周期用量，或调高该账号限额后恢复调度。
      </span>
    </div>

    <div class="metrics-grid">
      <div class="metric-box">
        <div class="metric-head">
          <span>USD 金额</span>
          <span class="aq-mono metric-num">
            ${{ account.usedCostUsd }}
            <template v-if="account.effectivePolicy.maxCostUsd">
              / ${{ account.effectivePolicy.maxCostUsd }}
            </template>
            <template v-else> / 不限</template>
          </span>
        </div>
        <div class="progress-track">
          <div
            class="progress-fill"
            :class="barColorClass(costPercent, 'cost_usd')"
            :style="{ width: account.effectivePolicy.maxCostUsd ? `${costPercent}%` : '0%' }"
          />
        </div>
        <div class="metric-foot">
          <span v-if="account.effectivePolicy.maxCostUsd">{{ costPercent }}%</span>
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

    <div class="account-footer-meta">
      <span>上次重置：{{ formatTime(account.lastResetAtMs) }}（{{ reasonLabel(account.lastResetReason) }}，累计 {{ account.resetCount }} 次）</span>
      <span v-if="account.nextResetAtMs">下次自动重置：{{ formatTime(account.nextResetAtMs) }}</span>
      <span>对账水位：{{ formatTime(account.reconciledUntilMs) }}</span>
    </div>

    <!-- 内联重置确认面板（留在文档流内，避免脱离文档流浮层在长 iframe 中偏移） -->
    <div v-if="confirmResetOpen" class="inline-panel inline-panel-warn">
      <div class="inline-panel-title">确认重置该账号的本周期已用额度？</div>
      <p class="inline-panel-desc">
        将把 <strong class="aq-mono">{{ account.accountId }}</strong> 的 USD 金额、Token 和请求次数清零，并把统计起点推进至当前时刻（重置前延迟落盘的旧记录不会倒灌）。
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

    <!-- 内联限额编辑面板 -->
    <div v-if="editorOpen" class="inline-panel">
      <div class="inline-panel-title">配置账号额度策略</div>
      <div class="form-grid">
        <label class="field">
          <span>策略模式</span>
          <select v-model="draft.policyMode" class="aq-select">
            <option value="inherit_default">继承插件全局默认策略</option>
            <option value="custom">自定义独立限额</option>
            <option value="exempt">豁免（该账号不限额）</option>
          </select>
        </label>

        <template v-if="draft.policyMode === 'custom'">
          <label class="field">
            <span>重置周期</span>
            <select v-model="draft.cycle" class="aq-select">
              <option value="manual">手动重置（充值包总额度）</option>
              <option value="daily">每日自动重置</option>
              <option value="weekly">每周一自动重置</option>
              <option value="monthly">每月 1 日自动重置</option>
            </select>
          </label>

          <label class="field">
            <span>USD 金额上限（留空或 0 不限）</span>
            <input
              v-model="draft.maxCostUsd"
              class="aq-input aq-mono"
              type="text"
              placeholder="例如 20 或 12.5"
            />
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

.form-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(190px, 1fr));
  gap: 10px;
}

.field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
  color: var(--aq-text-2);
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
