//! 管理页与 CLI 的只读视图：不写状态、不启停账号。
//! 到期未落库的周期按「虚拟翻转」后的新周期展示，真正落库由对账完成。

use gateway_plugin_sdk::{PluginFault, call::host::AuthRuntimeAccount, client::HostClient};
use serde::Serialize;

use super::{QuotaEngine, is_api_account, now_utc_ms};
use crate::{
    config::PluginConfig,
    cycle::CycleMode,
    evaluate::{EffectivePolicy, evaluate},
    host_api::list_accounts,
    ledger::LiveDelta,
    model::{LimitDimension, PolicyMode, PolicyRecord, ProbeConfig, ProbeSnapshot, ResetReason},
    money::AmountNano,
    store::{Entry, Slot},
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewResponse {
    pub plugin_version: String,
    pub generated_at_ms: i64,
    pub config: PluginConfig,
    pub summary: OverviewSummary,
    pub accounts: Vec<AccountQuotaView>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewSummary {
    pub total_api_accounts: usize,
    pub enforced_accounts: usize,
    pub unlimited_accounts: usize,
    pub warning_accounts: usize,
    pub exceeded_accounts: usize,
    pub auto_disabled_accounts: usize,
    pub unknown_cost_requests: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountQuotaStatus {
    Unlimited,
    Normal,
    Warning,
    Exceeded,
}

/// 用户配置的自定义限额（`baseAmount` 与 `maxAmount` 均为用户输入，保留旧字段以兼容前端）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomPolicyView {
    pub cycle: CycleMode,
    pub max_amount: Option<AmountNano>,
    pub base_amount: Option<AmountNano>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeSnapshotView {
    #[serde(flatten)]
    pub snapshot: ProbeSnapshot,
    /// 按倍率实时折算出的生效金额上限（派生值，不持久化）
    pub adjusted_limit_amount: Option<String>,
    pub last_good_ratio: Option<String>,
    /// 由 Δ上游已用 ÷ Δ本地计价 实测反推出的真实倍率
    pub empirical_ratio: Option<String>,
    /// 当前实际用于计算限额的倍率（实测优先于静态接口探测）
    pub effective_ratio: Option<String>,
    pub effective_ratio_source: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaView {
    pub account_id: String,
    pub provider_id: String,
    pub name: String,
    pub email: Option<String>,
    pub enabled: bool,
    pub credential_state: String,
    /// 是否已为该账号保存过策略（未配置的账号不追踪用量）
    pub configured: bool,
    pub policy_mode: PolicyMode,
    pub custom_policy: Option<CustomPolicyView>,
    pub effective_policy: EffectivePolicy,
    pub cycle_key: String,
    pub cycle_started_at_ms: i64,
    pub next_reset_at_ms: Option<i64>,
    pub last_reset_at_ms: i64,
    pub last_reset_reason: ResetReason,
    pub reset_count: u64,
    pub used_amount: String,
    pub used_total_tokens: u64,
    pub used_input_tokens: u64,
    pub used_output_tokens: u64,
    pub used_requests: u64,
    pub unknown_cost_requests: u64,
    pub status: AccountQuotaStatus,
    pub exceeded: bool,
    pub exceeded_reasons: Vec<LimitDimension>,
    pub auto_disabled_by_plugin: bool,
    pub auto_disabled_at_ms: Option<i64>,
    /// 管理员已在本周期手动启用触顶账号：不再自动停用，调度过滤仍生效
    pub native_override: bool,
    pub probe_config: ProbeConfig,
    pub probe_snapshot: Option<ProbeSnapshotView>,
    pub reconciled_until_ms: i64,
    /// 尚未被权威对账吸收的进程内实时事件数
    pub live_pending_events: usize,
    pub updated_at_ms: i64,
    /// 读取该账号状态失败时的错误信息（其余字段为默认值）
    pub state_error: Option<String>,
}

#[must_use]
pub fn build_view(
    account: &AuthRuntimeAccount,
    entry: Option<&Entry>,
    config: &PluginConfig,
    now_ms: i64,
    state_error: Option<String>,
) -> AccountQuotaView {
    let empty_live = LiveDelta::default();
    let placeholder;
    let (policy, configured) = match entry.and_then(Entry::policy) {
        Some(p) => (p, true),
        None => {
            placeholder = PolicyRecord::new(account.account_id.clone(), now_ms);
            (&placeholder, false)
        }
    };
    let view = entry.map_or(
        crate::evaluate::AccountView {
            policy: None,
            ledger: None,
            probe: None,
            live: &empty_live,
        },
        Entry::view,
    );
    let eval = evaluate(&view, config, now_ms);

    // 到期未落库：展示虚拟翻转后的新周期
    let mut cycle = policy.cycle.clone();
    let mut reconciled_until_ms = entry
        .and_then(|e| e.current_ledger(now_ms))
        .map_or(cycle.started_at_ms, |l| l.reconciled_until_ms);
    let mut override_active =
        policy.enforcement.native_override_cycle_key.as_deref() == Some(cycle.cycle_key.as_str());
    if let Some(schedule) = &eval.pending_rollover {
        cycle.started_at_ms = schedule.start_ms;
        cycle.next_reset_at_ms = schedule.next_reset_at_ms;
        cycle.last_reset_at_ms = schedule.start_ms;
        cycle.last_reset_reason = ResetReason::ScheduledCycle;
        cycle.reset_count = cycle.reset_count.saturating_add(1);
        cycle.cycle_key.clone_from(&schedule.cycle_key);
        reconciled_until_ms = schedule.start_ms;
        override_active = false;
    }

    let status = if !eval.policy.has_any_limit() {
        AccountQuotaStatus::Unlimited
    } else if eval.exceeded {
        AccountQuotaStatus::Exceeded
    } else if eval.warning {
        AccountQuotaStatus::Warning
    } else {
        AccountQuotaStatus::Normal
    };
    let probe_snapshot = entry.and_then(Entry::probe).map(|p| ProbeSnapshotView {
        snapshot: p.snapshot.clone(),
        adjusted_limit_amount: eval
            .policy
            .ratio_adjusted_amount()
            .map(AmountNano::to_decimal_string),
        last_good_ratio: p.last_good_ratio.clone(),
        empirical_ratio: p.empirical_ratio.clone(),
        effective_ratio: p.effective_ratio().map(AmountNano::to_decimal_string),
        effective_ratio_source: p.effective_ratio_source().map(str::to_owned),
    });

    AccountQuotaView {
        account_id: account.account_id.clone(),
        provider_id: account.provider_id.clone(),
        name: account.name.clone(),
        email: account.email.clone(),
        enabled: account.enabled,
        credential_state: account.credential_state.clone(),
        configured,
        policy_mode: policy.policy_mode,
        custom_policy: policy.custom_policy.as_ref().map(|cp| CustomPolicyView {
            cycle: cp.cycle,
            max_amount: cp.max_amount,
            base_amount: cp.max_amount,
            max_total_tokens: cp.max_total_tokens,
            max_requests: cp.max_requests,
            stop_percent: cp.stop_percent,
        }),
        effective_policy: eval.policy.clone(),
        cycle_key: cycle.cycle_key,
        cycle_started_at_ms: cycle.started_at_ms,
        next_reset_at_ms: cycle.next_reset_at_ms,
        last_reset_at_ms: cycle.last_reset_at_ms,
        last_reset_reason: cycle.last_reset_reason,
        reset_count: cycle.reset_count,
        used_amount: eval.usage.amount.to_decimal_string(),
        used_total_tokens: eval.usage.total_tokens,
        used_input_tokens: eval.usage.input_tokens,
        used_output_tokens: eval.usage.output_tokens,
        used_requests: eval.usage.requests,
        unknown_cost_requests: eval.usage.unknown_cost_requests,
        status,
        exceeded: eval.exceeded,
        exceeded_reasons: eval.reasons,
        auto_disabled_by_plugin: policy.enforcement.auto_disabled_by_plugin,
        auto_disabled_at_ms: policy.enforcement.auto_disabled_at_ms,
        native_override: override_active,
        probe_config: policy.probe_config.clone(),
        probe_snapshot,
        reconciled_until_ms,
        live_pending_events: entry.map_or(0, |e| e.live.len()),
        updated_at_ms: policy.updated_at_ms,
        state_error,
    }
}

impl QuotaEngine {
    /// 管理页 / CLI 总览（只读）
    pub async fn get_overview(
        &self,
        host: &HostClient,
        provider_filter: Option<&str>,
    ) -> Result<OverviewResponse, PluginFault> {
        let now_ms = now_utc_ms();
        let accounts: Vec<AuthRuntimeAccount> = list_accounts(host, provider_filter)
            .await?
            .into_iter()
            .filter(is_api_account)
            .collect();
        let mut summary = OverviewSummary {
            total_api_accounts: accounts.len(),
            ..OverviewSummary::default()
        };
        let mut views = Vec::with_capacity(accounts.len());
        for account in &accounts {
            let view = match self.store().ensure_loaded(host, &account.account_id).await {
                Ok(slot) => self.account_view(account, &slot),
                Err(fault) => build_view(account, None, self.config(), now_ms, Some(fault.message)),
            };
            if view.effective_policy.has_any_limit() {
                summary.enforced_accounts += 1;
            } else {
                summary.unlimited_accounts += 1;
            }
            match view.status {
                AccountQuotaStatus::Warning => summary.warning_accounts += 1,
                AccountQuotaStatus::Exceeded => summary.exceeded_accounts += 1,
                AccountQuotaStatus::Unlimited | AccountQuotaStatus::Normal => {}
            }
            if view.auto_disabled_by_plugin {
                summary.auto_disabled_accounts += 1;
            }
            summary.unknown_cost_requests = summary
                .unknown_cost_requests
                .saturating_add(view.unknown_cost_requests);
            views.push(view);
        }
        Ok(OverviewResponse {
            plugin_version: env!("CARGO_PKG_VERSION").to_owned(),
            generated_at_ms: now_ms,
            config: self.config().clone(),
            summary,
            accounts: views,
        })
    }

    pub(crate) fn account_view(
        &self,
        account: &AuthRuntimeAccount,
        slot: &Slot,
    ) -> AccountQuotaView {
        let now_ms = now_utc_ms();
        slot.read(|entry| build_view(account, Some(entry), self.config(), now_ms, None))
    }
}
