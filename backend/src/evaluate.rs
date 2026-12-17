//! 生效策略推导与限额评估（纯函数，不写状态）

use serde::{Deserialize, Serialize};

use crate::{
    config::PluginConfig,
    cycle::{CycleMode, CycleSchedule, advance_cycle_if_due},
    ledger::LiveDelta,
    model::{LedgerRecord, LimitDimension, PolicyMode, PolicyRecord, ProbeRecord, UsageTotals},
    money::AmountNano,
    upstream_probe::compute_ratio_adjusted_limit,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectivePolicy {
    pub mode: PolicyMode,
    pub cycle: CycleMode,
    /// 实际生效的金额上限（开启倍率自动调整时为 基准金额 ÷ 上游倍率）
    pub max_amount: Option<AmountNano>,
    /// 折算基准金额（用户输入，或显式允许时取自上游总额度）
    pub base_amount: Option<AmountNano>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: u8,
    pub warning_percent: u8,
}

impl EffectivePolicy {
    #[must_use]
    pub const fn has_any_limit(&self) -> bool {
        matches!(self.mode, PolicyMode::Custom)
            && (self.max_amount.is_some()
                || self.max_total_tokens.is_some()
                || self.max_requests.is_some())
    }

    /// 金额上限是否由倍率折算得出（与基准金额不同）
    #[must_use]
    pub fn ratio_adjusted_amount(&self) -> Option<AmountNano> {
        match (self.max_amount, self.base_amount) {
            (Some(max), Some(base)) if max != base => Some(max),
            (Some(max), None) => Some(max),
            _ => None,
        }
    }
}

/// 一个账号在某一时刻的只读视图
#[derive(Debug, Clone, Copy)]
pub struct AccountView<'a> {
    pub policy: Option<&'a PolicyRecord>,
    pub ledger: Option<&'a LedgerRecord>,
    pub probe: Option<&'a ProbeRecord>,
    pub live: &'a LiveDelta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub policy: EffectivePolicy,
    pub usage: UsageTotals,
    pub exceeded: bool,
    pub warning: bool,
    pub reasons: Vec<LimitDimension>,
    /// 周期已到期但尚未落库翻转；此时用量按新周期（清零）评估
    pub pending_rollover: Option<CycleSchedule>,
}

#[must_use]
pub fn effective_policy(
    policy: Option<&PolicyRecord>,
    probe: Option<&ProbeRecord>,
    config: &PluginConfig,
) -> EffectivePolicy {
    let unlimited = EffectivePolicy {
        mode: PolicyMode::Unlimited,
        cycle: CycleMode::Manual,
        max_amount: None,
        base_amount: None,
        max_total_tokens: None,
        max_requests: None,
        stop_percent: config.stop_percent,
        warning_percent: config.warning_percent,
    };
    let Some(record) = policy else {
        return unlimited;
    };
    let (PolicyMode::Custom, Some(custom)) = (record.policy_mode, &record.custom_policy) else {
        return unlimited;
    };

    let user_amount = custom.max_amount.filter(|v| !v.is_zero());
    let mut max_amount = user_amount;
    let mut base_amount = user_amount;
    if record.probe_config.auto_adjust_limit_by_ratio
        && let Some(probe) = probe
        && let Some(ratio) = probe.effective_ratio()
        && let Some((adjusted, anchor)) = compute_ratio_adjusted_limit(
            user_amount,
            ratio,
            &probe.snapshot,
            record.probe_config.use_upstream_grant_as_base,
        )
    {
        max_amount = Some(adjusted);
        base_amount = Some(anchor);
    }

    EffectivePolicy {
        mode: PolicyMode::Custom,
        cycle: custom.cycle,
        max_amount,
        base_amount,
        max_total_tokens: custom.max_total_tokens.filter(|&v| v > 0),
        max_requests: custom.max_requests.filter(|&v| v > 0),
        stop_percent: custom
            .stop_percent
            .unwrap_or(config.stop_percent)
            .clamp(50, 100),
        warning_percent: config.warning_percent,
    }
}

/// 若周期已到期，返回应切换到的新周期排期
#[must_use]
pub fn due_rollover(
    policy: &PolicyRecord,
    config: &PluginConfig,
    now_ms: i64,
) -> Option<CycleSchedule> {
    advance_cycle_if_due(
        policy.active_cycle_mode(),
        policy.cycle.next_reset_at_ms,
        now_ms,
        config.timezone_offset_minutes,
    )
}

/// 当前周期的有效用量：属于本周期的权威账本 + 进程内实时增量
#[must_use]
pub fn current_usage(view: &AccountView<'_>) -> UsageTotals {
    let Some(policy) = view.policy else {
        return UsageTotals::default();
    };
    let mut usage = view
        .ledger
        .filter(|l| l.cycle_key == policy.cycle.cycle_key)
        .map(|l| l.durable)
        .unwrap_or_default();
    usage.add(&view.live.totals(policy.cycle.started_at_ms));
    usage
}

#[must_use]
pub fn evaluate(view: &AccountView<'_>, config: &PluginConfig, now_ms: i64) -> Evaluation {
    let policy = effective_policy(view.policy, view.probe, config);
    let pending_rollover = view.policy.and_then(|p| due_rollover(p, config, now_ms));
    let usage = if pending_rollover.is_some() {
        UsageTotals::default()
    } else {
        current_usage(view)
    };
    let (exceeded, warning, reasons) = check_limits(&policy, &usage);
    Evaluation {
        policy,
        usage,
        exceeded,
        warning,
        reasons,
        pending_rollover,
    }
}

fn check_limits(
    policy: &EffectivePolicy,
    usage: &UsageTotals,
) -> (bool, bool, Vec<LimitDimension>) {
    if !policy.has_any_limit() {
        return (false, false, Vec::new());
    }
    let stop = policy.stop_percent;
    let warn = policy.warning_percent;
    let amount_hit = |pct: u8| {
        policy.max_amount.is_some_and(|limit| {
            let threshold = limit.apply_percent(pct);
            !threshold.is_zero() && usage.amount >= threshold
        })
    };
    let count_hit = |limit: Option<u64>, used: u64, pct: u8| {
        limit.is_some_and(|limit| {
            let threshold = scale_u64_percent(limit, pct);
            threshold > 0 && used >= threshold
        })
    };

    let mut reasons = Vec::new();
    if amount_hit(stop) {
        reasons.push(LimitDimension::Amount);
    }
    if count_hit(policy.max_total_tokens, usage.total_tokens, stop) {
        reasons.push(LimitDimension::TotalTokens);
    }
    if count_hit(policy.max_requests, usage.requests, stop) {
        reasons.push(LimitDimension::Requests);
    }
    let exceeded = !reasons.is_empty();
    let warning = !exceeded
        && (amount_hit(warn)
            || count_hit(policy.max_total_tokens, usage.total_tokens, warn)
            || count_hit(policy.max_requests, usage.requests, warn));
    (exceeded, warning, reasons)
}

#[must_use]
fn scale_u64_percent(limit: u64, percent: u8) -> u64 {
    if percent >= 100 {
        return limit;
    }
    let scaled = u128::from(limit).saturating_mul(u128::from(percent)) / 100;
    u64::try_from(scaled).unwrap_or(u64::MAX).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ledger::LiveDelta,
        model::{CustomQuotaPolicy, PendingUsageEvent, ProbeSnapshot, ProbeStatus},
    };

    fn custom(amount: Option<&str>, requests: Option<u64>) -> PolicyRecord {
        let mut p = PolicyRecord::new("a".into(), 1_000);
        p.policy_mode = PolicyMode::Custom;
        p.custom_policy = Some(CustomQuotaPolicy {
            cycle: CycleMode::Manual,
            max_amount: amount.map(|a| AmountNano::parse_decimal(a).unwrap()),
            max_total_tokens: None,
            max_requests: requests,
            stop_percent: None,
        });
        p
    }

    fn event(id: &str, amount: &str) -> PendingUsageEvent {
        PendingUsageEvent {
            request_id: id.into(),
            completed_at_ms: 1_100,
            amount: AmountNano::parse_decimal(amount).unwrap(),
            total_tokens: 10,
            input_tokens: 5,
            output_tokens: 5,
            unknown_cost: false,
        }
    }

    fn probe(ratio: Option<&str>, granted: Option<&str>) -> ProbeRecord {
        ProbeRecord::from_snapshot(
            "a".into(),
            ProbeSnapshot {
                probed_at_ms: 1,
                status: ProbeStatus::Ok,
                detected_vendor: None,
                remaining_balance: None,
                total_granted: granted.map(str::to_owned),
                total_used: None,
                unlimited_quota: None,
                detected_group: None,
                detected_ratio: ratio.map(str::to_owned),
                ratio_source: None,
                message: None,
            },
            None,
        )
    }

    #[test]
    fn multi_dimension_warning_and_exceeded() {
        let cfg = PluginConfig::default();
        let policy = custom(Some("1.0"), Some(3));
        let ledger = LedgerRecord::fresh("a", &policy.cycle, 1_000);
        let mut live = LiveDelta::default();
        let view = |live: &LiveDelta| {
            evaluate(
                &AccountView {
                    policy: Some(&policy),
                    ledger: Some(&ledger),
                    probe: None,
                    live,
                },
                &cfg,
                2_000,
            )
        };
        live.accept(event("r1", "0.4"), &ledger, 1_000);
        assert!(!view(&live).warning);
        live.accept(event("r2", "0.45"), &ledger, 1_000);
        assert!(view(&live).warning);
        live.accept(event("r3", "0.2"), &ledger, 1_000);
        let e = view(&live);
        assert!(e.exceeded);
        assert_eq!(
            e.reasons,
            vec![LimitDimension::Amount, LimitDimension::Requests]
        );
    }

    #[test]
    fn ratio_limit_is_derived_not_persisted() {
        let cfg = PluginConfig::default();
        let mut policy = custom(Some("10"), None);
        policy.probe_config.auto_adjust_limit_by_ratio = true;
        let p = probe(Some("0.5"), Some("100"));
        let eff = effective_policy(Some(&policy), Some(&p), &cfg);
        assert_eq!(eff.max_amount.unwrap().to_decimal_string(), "20");
        assert_eq!(eff.base_amount.unwrap().to_decimal_string(), "10");
        // 用户策略本身未被修改
        assert_eq!(
            policy
                .custom_policy
                .as_ref()
                .unwrap()
                .max_amount
                .unwrap()
                .to_decimal_string(),
            "10"
        );
    }

    #[test]
    fn upstream_anchor_requires_explicit_opt_in() {
        let cfg = PluginConfig::default();
        let mut policy = custom(None, None);
        policy.probe_config.auto_adjust_limit_by_ratio = true;
        let p = probe(Some("0.5"), Some("100"));
        assert!(
            effective_policy(Some(&policy), Some(&p), &cfg)
                .max_amount
                .is_none()
        );
        policy.probe_config.use_upstream_grant_as_base = true;
        assert_eq!(
            effective_policy(Some(&policy), Some(&p), &cfg)
                .max_amount
                .unwrap()
                .to_decimal_string(),
            "200"
        );
    }

    #[test]
    fn failed_probe_keeps_last_good_ratio() {
        let first = probe(Some("0.5"), None);
        let mut failed = first.snapshot.clone();
        failed.detected_ratio = None;
        failed.status = ProbeStatus::Error;
        let second = ProbeRecord::from_snapshot("a".into(), failed, Some(&first));
        assert_eq!(second.effective_ratio().unwrap().to_decimal_string(), "0.5");
    }

    #[test]
    fn due_cycle_is_evaluated_as_fresh_without_writing() {
        let cfg = PluginConfig::default();
        let mut policy = custom(None, Some(1));
        policy.custom_policy.as_mut().unwrap().cycle = CycleMode::Daily;
        policy.cycle.next_reset_at_ms = Some(5_000);
        let ledger = LedgerRecord::fresh("a", &policy.cycle, 1_000);
        let mut live = LiveDelta::default();
        live.accept(event("r1", "0"), &ledger, 1_000);
        let view = AccountView {
            policy: Some(&policy),
            ledger: Some(&ledger),
            probe: None,
            live: &live,
        };
        assert!(evaluate(&view, &cfg, 4_000).exceeded);
        let after = evaluate(&view, &cfg, 6_000);
        assert!(!after.exceeded);
        assert!(after.pending_rollover.is_some());
    }
}
