<script setup lang="ts">
import type { OverviewSummary } from '../api/modules/quotas'

defineProps<{
  summary: OverviewSummary
}>()
</script>

<template>
  <section class="summary-grid" aria-label="额度概览">
    <div class="aq-card summary-item">
      <div class="summary-label">API 账号总数</div>
      <div class="summary-value">{{ summary.totalApiAccounts }}</div>
      <div class="summary-hint">已生效限额 {{ summary.enforcedAccounts }} · 豁免 {{ summary.exemptAccounts }}</div>
    </div>

    <div class="aq-card summary-item">
      <div class="summary-label">预警中</div>
      <div class="summary-value summary-warning">{{ summary.warningAccounts }}</div>
      <div class="summary-hint">已达到全局预警比例</div>
    </div>

    <div class="aq-card summary-item">
      <div class="summary-label">已触顶停用</div>
      <div class="summary-value summary-danger">{{ summary.exceededAccounts }}</div>
      <div class="summary-hint">其中已自动停用原生账号 {{ summary.autoDisabledAccounts }}</div>
    </div>

    <div class="aq-card summary-item">
      <div class="summary-label">无定价请求</div>
      <div class="summary-value" :class="summary.unknownCostRequests > 0 ? 'summary-warning' : ''">
        {{ summary.unknownCostRequests }}
      </div>
      <div class="summary-hint">本周期上游/宿主未返回 USD 费用</div>
    </div>
  </section>
</template>

<style scoped>
.summary-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
  gap: 12px;
}

.summary-item {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.summary-label {
  font-size: 12px;
  color: var(--aq-text-3);
}

.summary-value {
  font-size: 24px;
  font-weight: 650;
  line-height: 1.2;
  font-variant-numeric: tabular-nums;
}

.summary-warning {
  color: var(--aq-warning);
}

.summary-danger {
  color: var(--aq-danger);
}

.summary-hint {
  font-size: 12px;
  color: var(--aq-text-3);
}
</style>
