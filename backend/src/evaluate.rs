//! 生效策略推导与限额评估（纯函数，不写状态）

use serde::{Deserialize, Serialize};

use crate::{
    config::PluginConfig,
    cycle::{CycleMode, CycleSchedule, advance_cycle_if_due},
    ledger::LiveDelta,
    model::{LedgerRecord, LimitDimension, PolicyMode, PolicyRecord, ProbeRecord, UsageTotals},
    money::AmountNano,
    upstream_probe::compute_anchored_upstream_limit,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectivePolicy {
    pub mode: PolicyMode,
    pub cycle: CycleMode,
    /// 实际生效的金额上限（开启自动限额时为 探测时刻已用 + 上游余额 ÷ 倍率）
    pub max_amount: Option<AmountNano>,
    /// 基准金额：手动模式为用户输入；自动模式为上游剩余余额
    pub base_amount: Option<AmountNano>,
    /// 是否由「上游余额 ÷ 倍率」自动计算金额上限
    pub auto_upstream_limit: bool,
    /// 自动模式实际采用的倍率（未探测到时默认 1）
    pub effective_ratio: Option<AmountNano>,
    /// 自动模式下是否回退使用了默认 1x 倍率
    pub ratio_is_default: bool,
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

    /// 自动模式下的生效金额上限（用于展示在探测结果卡片中）
    #[must_use]
    pub fn ratio_adjusted_amount(&self) -> Option<AmountNano> {
        self.auto_upstream_limit
            .then_some(self.max_amount)
            .flatten()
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
    cycle_rolled_over: bool,
) -> EffectivePolicy {
    let unlimited = EffectivePolicy {
        mode: PolicyMode::Unlimited,
        cycle: CycleMode::Manual,
        max_amount: None,
        base_amount: None,
        auto_upstream_limit: false,
        effective_ratio: None,
        ratio_is_default: false,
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

    let auto_upstream_limit = record.probe_config.auto_adjust_limit_by_ratio;
    let mut max_amount = None;
    let mut base_amount = None;
    let mut effective_ratio = None;
    let mut ratio_is_default = false;

    if auto_upstream_limit {
        if let Some(probe) = probe
            && let Some(balance) = probe.effective_balance()
        {
            let anchor_usage = if cycle_rolled_over {
                AmountNano::ZERO
            } else {
                probe.anchor_usage_for_cycle(&record.cycle.cycle_key)
            };
            if let Some((adjusted, used_ratio, is_default)) =
                compute_anchored_upstream_limit(balance, probe.effective_ratio(), anchor_usage)
            {
                max_amount = Some(adjusted);
                base_amount = Some(balance);
                effective_ratio = Some(used_ratio);
                ratio_is_default = is_default;
            }
        }
    } else {
        let user_amount = custom.max_amount.filter(|v| !v.is_zero());
        max_amount = user_amount;
        base_amount = user_amount;
    }

    EffectivePolicy {
        mode: PolicyMode::Custom,
        cycle: custom.cycle,
        max_amount,
        base_amount,
        auto_upstream_limit,
        effective_ratio,
        ratio_is_default,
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
    let pending_rollover = view.policy.and_then(|p| due_rollover(p, config, now_ms));
    let policy = effective_policy(view.policy, view.probe, config, pending_rollover.is_some());
    let usage = match &pending_rollover {
        Some(schedule) => view.live.totals(schedule.start_ms),
        None => current_usage(view),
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
            if limit.is_zero() {
                return true;
            }
            let threshold = AmountNano(limit.apply_percent(pct).0.max(1));
            usage.amount >= threshold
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
        model::{CustomQuotaPolicy, PendingUsageEvent, ProbeAnchor, ProbeSnapshot, ProbeStatus},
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

    fn probe(
        balance: Option<&str>,
        ratio: Option<&str>,
        anchor: Option<(&str, &str)>,
    ) -> ProbeRecord {
        let anchor_parsed = anchor.map(|(k, u)| ProbeAnchor {
            cycle_key: k,
            usage_amount: AmountNano::parse_decimal(u).unwrap(),
            unknown_cost_requests: 0,
        });
        ProbeRecord::from_snapshot(
            "a".into(),
            ProbeSnapshot {
                probed_at_ms: 1,
                status: ProbeStatus::Ok,
                detected_vendor: None,
                remaining_balance: balance.map(str::to_owned),
                total_granted: None,
                total_used: None,
                unlimited_quota: Some(false),
                detected_group: None,
                detected_ratio: ratio.map(str::to_owned),
                ratio_source: None,
                message: None,
            },
            anchor_parsed,
            None,
        )
    }

    fn probe_unlimited(ratio: Option<&str>) -> ProbeRecord {
        ProbeRecord::from_snapshot(
            "a".into(),
            ProbeSnapshot {
                probed_at_ms: 1,
                status: ProbeStatus::Ok,
                detected_vendor: None,
                remaining_balance: None,
                total_granted: None,
                total_used: Some("0.03476".into()),
                unlimited_quota: Some(true),
                detected_group: None,
                detected_ratio: ratio.map(str::to_owned),
                ratio_source: None,
                message: None,
            },
            None,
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
    fn anchored_upstream_balance_limit_does_not_shrink_on_spend() {
        let cfg = PluginConfig::default();
        let mut policy = custom(None, None);
        policy.probe_config.auto_adjust_limit_by_ratio = true;
        let cycle_key = policy.cycle.cycle_key.clone();

        // 首次探测：U=0, B=10, r=0.5 -> 上限 20
        let p0 = probe(Some("10"), Some("0.5"), Some((&cycle_key, "0")));
        let eff0 = effective_policy(Some(&policy), Some(&p0), &cfg, false);
        assert!(eff0.auto_upstream_limit);
        assert_eq!(eff0.max_amount.unwrap().to_decimal_string(), "20");
        assert_eq!(eff0.base_amount.unwrap().to_decimal_string(), "10");
        assert_eq!(eff0.effective_ratio.unwrap().to_decimal_string(), "0.5");
        assert!(!eff0.ratio_is_default);

        // 本地消费 8 后上游余额降到 6：U=8, B=6, r=0.5 -> 上限仍为 20
        let p1 = probe(Some("6"), Some("0.5"), Some((&cycle_key, "8")));
        let eff1 = effective_policy(Some(&policy), Some(&p1), &cfg, false);
        assert_eq!(eff1.max_amount.unwrap().to_decimal_string(), "20");

        // 周期翻转后旧周期锚点已用归零：0 + 6/0.5 = 12
        let eff_next = effective_policy(Some(&policy), Some(&p1), &cfg, true);
        assert_eq!(eff_next.max_amount.unwrap().to_decimal_string(), "12");
    }

    #[test]
    fn auto_limit_defaults_ratio_to_1x_handles_zero_and_unlimited() {
        let cfg = PluginConfig::default();
        let mut policy = custom(Some("999"), None);
        policy.probe_config.auto_adjust_limit_by_ratio = true;
        let cycle_key = policy.cycle.cycle_key.clone();

        // 未探测到倍率时默认 1x，且忽略手动金额上限
        let p_default = probe(Some("12"), None, Some((&cycle_key, "0")));
        let eff = effective_policy(Some(&policy), Some(&p_default), &cfg, false);
        assert_eq!(eff.max_amount.unwrap().to_decimal_string(), "12");
        assert_eq!(eff.effective_ratio.unwrap().to_decimal_string(), "1");
        assert!(eff.ratio_is_default);

        // 上游标记无限额 -> 不施加金额上限
        let p_unlimited = probe_unlimited(Some("0.5"));
        let eff_unlim = effective_policy(Some(&policy), Some(&p_unlimited), &cfg, false);
        assert!(eff_unlim.max_amount.is_none());

        // 上游剩余余额为 0 -> 立即触顶
        let p_zero = probe(Some("0"), Some("0.5"), Some((&cycle_key, "0")));
        let ledger = LedgerRecord::fresh("a", &policy.cycle, 1_000);
        let live = LiveDelta::default();
        let ev = evaluate(
            &AccountView {
                policy: Some(&policy),
                ledger: Some(&ledger),
                probe: Some(&p_zero),
                live: &live,
            },
            &cfg,
            2_000,
        );
        assert!(ev.exceeded);
        assert_eq!(ev.reasons, vec![LimitDimension::Amount]);
    }

    #[test]
    fn failed_probe_keeps_last_good_ratio_and_balance() {
        let first = probe(Some("10"), Some("0.5"), Some(("k1", "4")));
        let mut failed = first.snapshot.clone();
        failed.detected_ratio = None;
        failed.remaining_balance = None;
        failed.unlimited_quota = None;
        failed.status = ProbeStatus::Error;
        let second = ProbeRecord::from_snapshot("a".into(), failed, None, Some(&first));
        assert_eq!(second.effective_ratio().unwrap().to_decimal_string(), "0.5");
        assert_eq!(
            second.effective_balance().unwrap().to_decimal_string(),
            "10"
        );
        assert_eq!(second.anchor_usage_for_cycle("k1").to_decimal_string(), "4");
    }

    #[test]
    fn empirical_ratio_calibrates_from_deltas_and_overrides_static_ratio() {
        let snap = |probed_at_ms: i64, used: &str, rem: Option<&str>, static_r: Option<&str>| {
            ProbeSnapshot {
                probed_at_ms,
                status: ProbeStatus::Ok,
                detected_vendor: Some("newapi".into()),
                remaining_balance: rem.map(str::to_owned),
                total_granted: None,
                total_used: Some(used.into()),
                unlimited_quota: Some(rem.is_none()),
                detected_group: None,
                detected_ratio: static_r.map(str::to_owned),
                ratio_source: static_r.map(|_| "newapi:group_ratio[default]".into()),
                message: None,
            }
        };
        let anc = |u: &str, unk: u64| {
            Some(ProbeAnchor {
                cycle_key: "c1",
                usage_amount: AmountNano::parse_decimal(u).unwrap(),
                unknown_cost_requests: unk,
            })
        };

        // 基线探测：本地 0，上游已用 0.10，静态返回 1x
        let p0 = ProbeRecord::from_snapshot(
            "a".into(),
            snap(1_000, "0.1", Some("10"), Some("1")),
            anc("0", 0),
            None,
        );
        assert!(p0.empirical_ratio.is_none());
        assert_eq!(p0.effective_ratio().unwrap().to_decimal_string(), "1");

        // 本地消费 0.20（官方价），上游实际仅扣了 0.05（0.10 -> 0.15）=> 实测倍率 0.25x，覆盖静态 1x
        let p1 = ProbeRecord::from_snapshot(
            "a".into(),
            snap(2_000, "0.15", Some("9.95"), Some("1")),
            anc("0.2", 0),
            Some(&p0),
        );
        assert_eq!(p1.empirical_ratio.as_deref(), Some("0.25"));
        assert_eq!(p1.effective_ratio().unwrap().to_decimal_string(), "0.25");
        assert_eq!(
            p1.effective_ratio_source(),
            Some("empirical:delta_used/delta_local")
        );

        // 含无定价请求的窗口不污染实测倍率，保持 0.25x
        let p2 = ProbeRecord::from_snapshot(
            "a".into(),
            snap(3_000, "0.25", Some("9.85"), Some("1")),
            anc("0.25", 1),
            Some(&p1),
        );
        assert_eq!(p2.empirical_ratio.as_deref(), Some("0.25"));

        // 后续在干净窗口（上游改 0.5x：本地 +0.20，上游 +0.10）自动跟进到 0.5x
        let p3 = ProbeRecord::from_snapshot(
            "a".into(),
            snap(4_000, "0.35", Some("9.75"), Some("1")),
            anc("0.45", 1),
            Some(&p2),
        );
        assert_eq!(p3.empirical_ratio.as_deref(), Some("0.5"));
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
        assert_eq!(after.usage.requests, 0);

        // 若翻转落库失败，新周期起点之后的实时事件仍须被计入评估，不可静默清零
        let mut new_cycle_ev = event("r2", "0");
        new_cycle_ev.completed_at_ms = 5_500;
        live.accept(new_cycle_ev, &ledger, 1_000);
        let view_with_new = AccountView {
            policy: Some(&policy),
            ledger: Some(&ledger),
            probe: None,
            live: &live,
        };
        let after_new = evaluate(&view_with_new, &cfg, 6_000);
        assert!(after_new.pending_rollover.is_some());
        assert_eq!(after_new.usage.requests, 1);
        assert!(after_new.exceeded);
    }
}
