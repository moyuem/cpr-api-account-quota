<script setup lang="ts">
import type {
  AccountQuotaView,
  CycleMode,
  PolicyMode,
  UpdatePolicyPayload,
  UpstreamVendor,
} from '../api/modules/quotas'
import { computed, reactive, ref, watch } from 'vue'
import { computeFirstResetPreview } from '../utils/format'

const props = defineProps<{
  account: AccountQuotaView
  busy: boolean
  defaultProbeIntervalMinutes: number
  timezoneOffsetMinutes: number
  onSavePolicy: (payload: UpdatePolicyPayload) => Promise<boolean>
}>()

const emit = defineEmits<{
  close: []
}>()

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

watch(() => props.account.accountId, () => {
  syncDraftFromAccount()
}, { immediate: true })

const firstResetPreview = computed(() =>
  computeFirstResetPreview(
    draft.policyMode,
    draft.cycle,
    draft.firstCycleDays,
    props.timezoneOffsetMinutes,
  ),
)

function parseBoundedInt(
  raw: string,
  min: number,
  max: number,
  formatMsg: string,
  rangeMsg: string,
): { ok: true, value: number | null } | { ok: false, error: string } {
  const trimmed = raw.trim()
  if (trimmed === '')
    return { ok: true, value: null }
  if (!/^\d+$/.test(trimmed))
    return { ok: false, error: formatMsg }
  const parsed = Number(trimmed)
  if (!Number.isSafeInteger(parsed) || parsed < min || parsed > max)
    return { ok: false, error: rangeMsg }
  return { ok: true, value: parsed }
}

async function submitPolicy() {
  validationError.value = ''

  const intervalRes = parseBoundedInt(
    draft.probeIntervalMinutes,
    5,
    1440,
    '上游探测间隔必须是 5-1440 的整数（分钟）',
    '上游探测间隔必须在 5 到 1440 分钟之间',
  )
  if (!intervalRes.ok) {
    validationError.value = intervalRes.error
    return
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
      intervalMinutes: intervalRes.value,
      autoAdjustLimitByRatio: draft.autoAdjustLimitByRatio,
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
    if (draft.cycle !== 'manual') {
      const daysRes = parseBoundedInt(
        draft.firstCycleDays,
        1,
        365,
        '首个周期剩余天数必须是 1-365 的正整数',
        '首个周期剩余天数必须在 1 到 365 天之间',
      )
      if (!daysRes.ok) {
        validationError.value = daysRes.error
        return
      }
      firstCycleDays = daysRes.value
    }

    const tokensRes = parseBoundedInt(
      draft.maxTotalTokens,
      0,
      Number.MAX_SAFE_INTEGER,
      '总 Token 上限必须是非负整数',
      '总 Token 上限超出安全整数范围',
    )
    if (!tokensRes.ok) {
      validationError.value = tokensRes.error
      return
    }

    const reqRes = parseBoundedInt(
      draft.maxRequests,
      0,
      Number.MAX_SAFE_INTEGER,
      '请求次数上限必须是非负整数',
      '请求次数上限超出安全整数范围',
    )
    if (!reqRes.ok) {
      validationError.value = reqRes.error
      return
    }

    const stopRes = parseBoundedInt(
      draft.stopPercent,
      50,
      100,
      '停止比例必须是 50-100 的整数',
      '停止比例必须在 50 到 100 之间',
    )
    if (!stopRes.ok) {
      validationError.value = stopRes.error
      return
    }

    payload.cycle = draft.cycle
    payload.firstCycleDays = firstCycleDays
    payload.maxAmount = amountRaw === '' ? null : amountRaw
    payload.maxTotalTokens = tokensRes.value
    payload.maxRequests = reqRes.value
    payload.stopPercent = stopRes.value
  }

  // 保存成功后再关闭面板，避免请求失败丢失用户输入
  const ok = await props.onSavePolicy(payload)
  if (ok) {
    emit('close')
  }
}
</script>

<template>
  <div class="inline-panel">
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
      <button type="button" class="aq-btn aq-btn-sm" :disabled="busy" @click="emit('close')">
        取消
      </button>
      <button type="button" class="aq-btn aq-btn-sm aq-btn-primary" :disabled="busy" @click="submitPolicy">
        {{ busy ? '保存中...' : '保存限额策略' }}
      </button>
    </div>
  </div>
</template>

<style scoped>
.inline-panel {
  border: 1px solid var(--aq-border);
  background: var(--aq-subtle);
  border-radius: 8px;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.inline-panel-title {
  font-size: 13px;
  font-weight: 600;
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
