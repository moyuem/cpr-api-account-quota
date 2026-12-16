use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    config::{PluginConfig, UnknownCostMode},
    cycle::{CycleMode, CycleWindow, current_cycle_window},
    money::UsdNano,
};

pub const RECORD_SCHEMA_VERSION: u32 = 1;
pub const MAX_PENDING_EVENTS: usize = 128;
pub const MAX_RECENT_ABSORBED_IDS: usize = 128;
pub const MAX_WATERMARK_IDS: usize = 128;
pub const MAX_TRACKED_RUNNING_IDS: usize = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    #[default]
    InheritDefault,
    Custom,
    Exempt,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetReason {
    #[default]
    Initial,
    ManualPlugin,
    NativeReenable,
    ScheduledCycle,
    Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitDimension {
    CostUsd,
    TotalTokens,
    Requests,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomQuotaPolicy {
    pub cycle: CycleMode,
    pub max_cost_usd: Option<UsdNano>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectivePolicy {
    pub mode: PolicyMode,
    pub cycle: CycleMode,
    pub max_cost_usd: Option<UsdNano>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: u8,
    pub warning_percent: u8,
}

impl EffectivePolicy {
    #[must_use]
    pub const fn has_any_limit(&self) -> bool {
        self.max_cost_usd.is_some()
            || self.max_total_tokens.is_some()
            || self.max_requests.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingUsageEvent {
    pub request_id: String,
    pub completed_at_ms: i64,
    pub cost_usd: UsdNano,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub unknown_cost: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageSnapshot {
    pub cost_usd: UsdNano,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
    pub unknown_cost_requests: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaRecord {
    pub schema: u32,
    pub account_id: String,
    pub policy_mode: PolicyMode,
    pub custom_policy: Option<CustomQuotaPolicy>,
    pub cycle_started_at_ms: i64,
    pub cycle_key: String,
    pub last_reset_at_ms: i64,
    pub last_reset_reason: ResetReason,
    pub reset_count: u64,
    pub reconciled_until_ms: i64,
    pub reconciled_ids_at_watermark: Vec<String>,
    pub tracked_running_ids: Vec<String>,
    pub recent_absorbed_ids: Vec<String>,
    pub durable_cost_usd: UsdNano,
    pub durable_total_tokens: u64,
    pub durable_input_tokens: u64,
    pub durable_output_tokens: u64,
    pub durable_requests: u64,
    pub durable_unknown_cost_requests: u64,
    pub pending_events: Vec<PendingUsageEvent>,
    pub overflow_cost_usd: UsdNano,
    pub overflow_total_tokens: u64,
    pub overflow_input_tokens: u64,
    pub overflow_output_tokens: u64,
    pub overflow_requests: u64,
    pub overflow_unknown_cost_requests: u64,
    pub overflow_max_completed_at_ms: i64,
    pub exceeded: bool,
    pub exceeded_reasons: Vec<LimitDimension>,
    pub auto_disabled_by_plugin: bool,
    pub auto_disabled_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitEvaluation {
    pub exceeded: bool,
    pub warning: bool,
    pub cost_exceeded: bool,
    pub tokens_exceeded: bool,
    pub requests_exceeded: bool,
}

impl AccountQuotaRecord {
    #[must_use]
    pub fn new_initial(account_id: String, config: &PluginConfig, now_ms: i64) -> Self {
        let window = current_cycle_window(
            config.default_cycle,
            now_ms,
            config.timezone_offset_minutes,
            now_ms,
        );
        Self {
            schema: RECORD_SCHEMA_VERSION,
            account_id,
            policy_mode: PolicyMode::InheritDefault,
            custom_policy: None,
            cycle_started_at_ms: window.start_ms,
            cycle_key: window.cycle_key,
            last_reset_at_ms: now_ms,
            last_reset_reason: ResetReason::Initial,
            reset_count: 0,
            reconciled_until_ms: window.start_ms,
            reconciled_ids_at_watermark: Vec::new(),
            tracked_running_ids: Vec::new(),
            recent_absorbed_ids: Vec::new(),
            durable_cost_usd: UsdNano::ZERO,
            durable_total_tokens: 0,
            durable_input_tokens: 0,
            durable_output_tokens: 0,
            durable_requests: 0,
            durable_unknown_cost_requests: 0,
            pending_events: Vec::new(),
            overflow_cost_usd: UsdNano::ZERO,
            overflow_total_tokens: 0,
            overflow_input_tokens: 0,
            overflow_output_tokens: 0,
            overflow_requests: 0,
            overflow_unknown_cost_requests: 0,
            overflow_max_completed_at_ms: 0,
            exceeded: false,
            exceeded_reasons: Vec::new(),
            auto_disabled_by_plugin: false,
            auto_disabled_at_ms: None,
            updated_at_ms: now_ms,
        }
    }

    #[must_use]
    pub fn effective_policy(&self, config: &PluginConfig) -> EffectivePolicy {
        match self.policy_mode {
            PolicyMode::Exempt => EffectivePolicy {
                mode: PolicyMode::Exempt,
                cycle: CycleMode::Manual,
                max_cost_usd: None,
                max_total_tokens: None,
                max_requests: None,
                stop_percent: config.stop_percent,
                warning_percent: config.warning_percent,
            },
            PolicyMode::Custom => {
                if let Some(custom) = &self.custom_policy {
                    EffectivePolicy {
                        mode: PolicyMode::Custom,
                        cycle: custom.cycle,
                        max_cost_usd: custom.max_cost_usd.filter(|v| !v.is_zero()),
                        max_total_tokens: custom.max_total_tokens.filter(|&v| v > 0),
                        max_requests: custom.max_requests.filter(|&v| v > 0),
                        stop_percent: custom
                            .stop_percent
                            .unwrap_or(config.stop_percent)
                            .clamp(50, 100),
                        warning_percent: config.warning_percent,
                    }
                } else {
                    EffectivePolicy {
                        mode: PolicyMode::InheritDefault,
                        cycle: config.default_cycle,
                        max_cost_usd: config.default_max_cost_usd,
                        max_total_tokens: config.default_max_total_tokens,
                        max_requests: config.default_max_requests,
                        stop_percent: config.stop_percent,
                        warning_percent: config.warning_percent,
                    }
                }
            }
            PolicyMode::InheritDefault => EffectivePolicy {
                mode: PolicyMode::InheritDefault,
                cycle: config.default_cycle,
                max_cost_usd: config.default_max_cost_usd,
                max_total_tokens: config.default_max_total_tokens,
                max_requests: config.default_max_requests,
                stop_percent: config.stop_percent,
                warning_percent: config.warning_percent,
            },
        }
    }

    #[must_use]
    pub fn current_window(&self, config: &PluginConfig, now_ms: i64) -> CycleWindow {
        let policy = self.effective_policy(config);
        current_cycle_window(
            policy.cycle,
            now_ms,
            config.timezone_offset_minutes,
            self.cycle_started_at_ms,
        )
    }

    /// 若当前处于自动定时周期且跨过了周期边界，自动清零本周期账本并返回 true
    pub fn rollover_if_needed(&mut self, config: &PluginConfig, now_ms: i64) -> bool {
        let policy = self.effective_policy(config);
        if policy.cycle == CycleMode::Manual {
            return false;
        }
        let window = current_cycle_window(
            policy.cycle,
            now_ms,
            config.timezone_offset_minutes,
            self.cycle_started_at_ms,
        );
        if self.cycle_key == window.cycle_key {
            return false;
        }
        self.reset_cycle_with_window(window, ResetReason::ScheduledCycle, now_ms);
        true
    }

    /// 手动重置本周期额度（同时把起点推进到 now_ms，确保重置前延迟落盘的旧费用不倒灌）
    pub fn reset_manual(&mut self, config: &PluginConfig, reason: ResetReason, now_ms: i64) {
        let policy = self.effective_policy(config);
        let cycle_key = match policy.cycle {
            CycleMode::Manual => format!("manual:{now_ms}"),
            other => {
                current_cycle_window(other, now_ms, config.timezone_offset_minutes, now_ms)
                    .cycle_key
            }
        };
        let window = CycleWindow {
            cycle_key,
            start_ms: now_ms,
            next_reset_at_ms: None,
        };
        self.reset_cycle_with_window(window, reason, now_ms);
    }

    fn reset_cycle_with_window(&mut self, window: CycleWindow, reason: ResetReason, now_ms: i64) {
        self.cycle_started_at_ms = window.start_ms;
        self.cycle_key = window.cycle_key;
        self.last_reset_at_ms = now_ms;
        self.last_reset_reason = reason;
        self.reset_count = self.reset_count.saturating_add(1);
        self.reconciled_until_ms = window.start_ms;
        self.reconciled_ids_at_watermark.clear();
        self.tracked_running_ids.clear();
        self.recent_absorbed_ids.clear();
        self.durable_cost_usd = UsdNano::ZERO;
        self.durable_total_tokens = 0;
        self.durable_input_tokens = 0;
        self.durable_output_tokens = 0;
        self.durable_requests = 0;
        self.durable_unknown_cost_requests = 0;
        self.pending_events.clear();
        self.clear_overflow();
        self.exceeded = false;
        self.exceeded_reasons.clear();
        self.updated_at_ms = now_ms;
    }

    pub fn clear_overflow(&mut self) {
        self.overflow_cost_usd = UsdNano::ZERO;
        self.overflow_total_tokens = 0;
        self.overflow_input_tokens = 0;
        self.overflow_output_tokens = 0;
        self.overflow_requests = 0;
        self.overflow_unknown_cost_requests = 0;
        self.overflow_max_completed_at_ms = 0;
    }

    #[must_use]
    pub fn effective_usage(&self) -> UsageSnapshot {
        let mut snap = UsageSnapshot {
            cost_usd: self.durable_cost_usd.saturating_add(self.overflow_cost_usd),
            total_tokens: self
                .durable_total_tokens
                .saturating_add(self.overflow_total_tokens),
            input_tokens: self
                .durable_input_tokens
                .saturating_add(self.overflow_input_tokens),
            output_tokens: self
                .durable_output_tokens
                .saturating_add(self.overflow_output_tokens),
            requests: self.durable_requests.saturating_add(self.overflow_requests),
            unknown_cost_requests: self
                .durable_unknown_cost_requests
                .saturating_add(self.overflow_unknown_cost_requests),
        };
        for event in &self.pending_events {
            snap.cost_usd = snap.cost_usd.saturating_add(event.cost_usd);
            snap.total_tokens = snap.total_tokens.saturating_add(event.total_tokens);
            snap.input_tokens = snap.input_tokens.saturating_add(event.input_tokens);
            snap.output_tokens = snap.output_tokens.saturating_add(event.output_tokens);
            snap.requests = snap.requests.saturating_add(1);
            if event.unknown_cost {
                snap.unknown_cost_requests = snap.unknown_cost_requests.saturating_add(1);
            }
        }
        snap
    }

    /// 吸收来自 observer 的实时完成事件（按 request_id 与水位去重，超容量时折叠到 overflow）
    pub fn record_observer_event(
        &mut self,
        event: PendingUsageEvent,
        config: &PluginConfig,
        now_ms: i64,
    ) -> bool {
        if event.completed_at_ms < self.cycle_started_at_ms {
            return false;
        }
        if self
            .recent_absorbed_ids
            .iter()
            .any(|id| id == &event.request_id)
            || self
                .reconciled_ids_at_watermark
                .iter()
                .any(|id| id == &event.request_id)
            || self
                .pending_events
                .iter()
                .any(|existing| existing.request_id == event.request_id)
        {
            return false;
        }
        // 若完成时间严格早于已对账水位且不在跟踪的运行中请求集合里，说明已由扫描计入 durable
        if event.completed_at_ms < self.reconciled_until_ms
            && !self
                .tracked_running_ids
                .iter()
                .any(|id| id == &event.request_id)
        {
            return false;
        }

        if self.pending_events.len() >= MAX_PENDING_EVENTS {
            let oldest = self.pending_events.remove(0);
            self.overflow_cost_usd = self.overflow_cost_usd.saturating_add(oldest.cost_usd);
            self.overflow_total_tokens = self
                .overflow_total_tokens
                .saturating_add(oldest.total_tokens);
            self.overflow_input_tokens = self
                .overflow_input_tokens
                .saturating_add(oldest.input_tokens);
            self.overflow_output_tokens = self
                .overflow_output_tokens
                .saturating_add(oldest.output_tokens);
            self.overflow_requests = self.overflow_requests.saturating_add(1);
            if oldest.unknown_cost {
                self.overflow_unknown_cost_requests =
                    self.overflow_unknown_cost_requests.saturating_add(1);
            }
            self.overflow_max_completed_at_ms = self
                .overflow_max_completed_at_ms
                .max(oldest.completed_at_ms);
        }

        self.pending_events.push(event);
        self.updated_at_ms = now_ms;
        self.recompute_exceeded(config);
        true
    }

    /// 吸收来自宿主权威扫描/查询的一条已终结记录进入 durable，并移除对应 pending/running 项
    pub fn absorb_authoritative_record(&mut self, event: &PendingUsageEvent) -> bool {
        let request_id = event.request_id.as_str();
        if event.completed_at_ms < self.cycle_started_at_ms {
            return false;
        }
        if self.recent_absorbed_ids.iter().any(|id| id == request_id)
            || self
                .reconciled_ids_at_watermark
                .iter()
                .any(|id| id == request_id)
        {
            self.pending_events.retain(|e| e.request_id != request_id);
            self.tracked_running_ids.retain(|id| id != request_id);
            return false;
        }

        self.durable_cost_usd = self.durable_cost_usd.saturating_add(event.cost_usd);
        self.durable_total_tokens = self.durable_total_tokens.saturating_add(event.total_tokens);
        self.durable_input_tokens = self.durable_input_tokens.saturating_add(event.input_tokens);
        self.durable_output_tokens = self
            .durable_output_tokens
            .saturating_add(event.output_tokens);
        self.durable_requests = self.durable_requests.saturating_add(1);
        if event.unknown_cost {
            self.durable_unknown_cost_requests =
                self.durable_unknown_cost_requests.saturating_add(1);
        }

        self.pending_events.retain(|e| e.request_id != request_id);
        self.tracked_running_ids.retain(|id| id != request_id);
        self.push_recent_absorbed(request_id.to_owned());
        true
    }

    pub fn push_recent_absorbed(&mut self, request_id: String) {
        if self.recent_absorbed_ids.iter().any(|id| id == &request_id) {
            return;
        }
        if self.recent_absorbed_ids.len() >= MAX_RECENT_ABSORBED_IDS {
            self.recent_absorbed_ids.remove(0);
        }
        self.recent_absorbed_ids.push(request_id);
    }

    pub fn add_tracked_running(&mut self, request_id: String) {
        if self.tracked_running_ids.iter().any(|id| id == &request_id) {
            return;
        }
        if self.tracked_running_ids.len() >= MAX_TRACKED_RUNNING_IDS {
            self.tracked_running_ids.remove(0);
        }
        self.tracked_running_ids.push(request_id);
    }

    pub fn advance_watermark(&mut self, new_watermark_ms: i64, ids_at_watermark: Vec<String>) {
        if new_watermark_ms > self.reconciled_until_ms {
            self.reconciled_until_ms = new_watermark_ms;
            self.reconciled_ids_at_watermark = ids_at_watermark
                .into_iter()
                .take(MAX_WATERMARK_IDS)
                .collect();
        } else if new_watermark_ms == self.reconciled_until_ms {
            let mut merged: BTreeSet<String> =
                self.reconciled_ids_at_watermark.iter().cloned().collect();
            for id in ids_at_watermark {
                merged.insert(id);
            }
            self.reconciled_ids_at_watermark = merged.into_iter().take(MAX_WATERMARK_IDS).collect();
        }
        // 当水位已经推进超过 overflow 覆盖的最大完成时间，清除临时 overflow（已全部并入 durable）
        if self.overflow_requests > 0
            && self.reconciled_until_ms > self.overflow_max_completed_at_ms
        {
            self.clear_overflow();
        }
        // 清理显然早于水位且已不在运行表里的陈旧 pending 事件
        let watermark = self.reconciled_until_ms;
        let running = &self.tracked_running_ids;
        self.pending_events.retain(|event| {
            event.completed_at_ms >= watermark || running.iter().any(|id| id == &event.request_id)
        });
    }

    pub fn recompute_exceeded(&mut self, config: &PluginConfig) -> LimitEvaluation {
        let eval = self.evaluate(config);
        self.exceeded = eval.exceeded;
        self.exceeded_reasons.clear();
        if eval.cost_exceeded {
            self.exceeded_reasons.push(LimitDimension::CostUsd);
        }
        if eval.tokens_exceeded {
            self.exceeded_reasons.push(LimitDimension::TotalTokens);
        }
        if eval.requests_exceeded {
            self.exceeded_reasons.push(LimitDimension::Requests);
        }
        eval
    }

    #[must_use]
    pub fn evaluate(&self, config: &PluginConfig) -> LimitEvaluation {
        let policy = self.effective_policy(config);
        if !policy.has_any_limit() {
            return LimitEvaluation {
                exceeded: false,
                warning: false,
                cost_exceeded: false,
                tokens_exceeded: false,
                requests_exceeded: false,
            };
        }
        let usage = self.effective_usage();
        let stop_pct = policy.stop_percent;
        let warn_pct = policy.warning_percent;

        let cost_exceeded = policy.max_cost_usd.is_some_and(|limit| {
            let threshold = limit.apply_percent(stop_pct);
            !threshold.is_zero() && usage.cost_usd >= threshold
        });
        let cost_warning = policy.max_cost_usd.is_some_and(|limit| {
            let threshold = limit.apply_percent(warn_pct);
            !threshold.is_zero() && usage.cost_usd >= threshold
        });

        let tokens_exceeded = policy.max_total_tokens.is_some_and(|limit| {
            let threshold = scale_u64_percent(limit, stop_pct);
            threshold > 0 && usage.total_tokens >= threshold
        });
        let tokens_warning = policy.max_total_tokens.is_some_and(|limit| {
            let threshold = scale_u64_percent(limit, warn_pct);
            threshold > 0 && usage.total_tokens >= threshold
        });

        let requests_exceeded = policy.max_requests.is_some_and(|limit| {
            let threshold = scale_u64_percent(limit, stop_pct);
            threshold > 0 && usage.requests >= threshold
        });
        let requests_warning = policy.max_requests.is_some_and(|limit| {
            let threshold = scale_u64_percent(limit, warn_pct);
            threshold > 0 && usage.requests >= threshold
        });

        let exceeded = cost_exceeded || tokens_exceeded || requests_exceeded;
        let warning = !exceeded && (cost_warning || tokens_warning || requests_warning);

        LimitEvaluation {
            exceeded,
            warning,
            cost_exceeded,
            tokens_exceeded,
            requests_exceeded,
        }
    }
}

/// 解析请求费用（已知 USD 时直接采用；未知时按策略决定是否按总 Token 折算）
#[must_use]
pub fn resolve_cost_usd(
    known_usd: Option<&str>,
    currency: Option<&str>,
    total_tokens: u64,
    config: &PluginConfig,
) -> (UsdNano, bool) {
    let is_usd = currency.is_none_or(|c| c.eq_ignore_ascii_case("USD"));
    if is_usd
        && let Some(raw) = known_usd
        && let Ok(parsed) = UsdNano::parse_decimal(raw)
    {
        return (parsed, false);
    }
    let fallback = match config.unknown_cost_mode {
        UnknownCostMode::WarnOnly => UsdNano::ZERO,
        UnknownCostMode::FallbackPer1mTokens => {
            UsdNano::from_tokens_at_rate(total_tokens, config.fallback_usd_per_1m_tokens)
        }
    };
    (fallback, true)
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

    #[test]
    fn dedup_and_multi_dimension_limit_evaluation() {
        let cfg = PluginConfig {
            default_max_cost_usd: Some(UsdNano::parse_decimal("1.0").unwrap()),
            default_max_requests: Some(3),
            warning_percent: 80,
            stop_percent: 100,
            ..PluginConfig::default()
        };

        let mut rec = AccountQuotaRecord::new_initial("acct_1".into(), &cfg, 1_000);
        let ev1 = PendingUsageEvent {
            request_id: "req_1".into(),
            completed_at_ms: 1_100,
            cost_usd: UsdNano::parse_decimal("0.4").unwrap(),
            total_tokens: 1_000,
            input_tokens: 600,
            output_tokens: 400,
            unknown_cost: false,
        };
        assert!(rec.record_observer_event(ev1.clone(), &cfg, 1_100));
        // 相同 request_id 幂等去重
        assert!(!rec.record_observer_event(ev1, &cfg, 1_105));

        let eval = rec.evaluate(&cfg);
        assert!(!eval.exceeded);
        assert!(!eval.warning);

        // 达到 80% 预警
        assert!(rec.record_observer_event(
            PendingUsageEvent {
                request_id: "req_2".into(),
                completed_at_ms: 1_200,
                cost_usd: UsdNano::parse_decimal("0.45").unwrap(),
                total_tokens: 2_000,
                input_tokens: 1_000,
                output_tokens: 1_000,
                unknown_cost: false,
            },
            &cfg,
            1_200,
        ));
        let eval = rec.evaluate(&cfg);
        assert!(eval.warning);
        assert!(!eval.exceeded);

        // 达到 100% 触顶（同时触发金额与请求数上限）
        assert!(rec.record_observer_event(
            PendingUsageEvent {
                request_id: "req_3".into(),
                completed_at_ms: 1_300,
                cost_usd: UsdNano::parse_decimal("0.20").unwrap(),
                total_tokens: 500,
                input_tokens: 200,
                output_tokens: 300,
                unknown_cost: false,
            },
            &cfg,
            1_300,
        ));
        let eval = rec.evaluate(&cfg);
        assert!(eval.exceeded);
        assert!(eval.cost_exceeded);
        assert!(eval.requests_exceeded);

        // 权威对账吸收 req_1 后总计保持不变（零双计）
        let before = rec.effective_usage();
        assert!(rec.absorb_authoritative_record(&PendingUsageEvent {
            request_id: "req_1".into(),
            completed_at_ms: 1_100,
            cost_usd: UsdNano::parse_decimal("0.4").unwrap(),
            total_tokens: 1_000,
            input_tokens: 600,
            output_tokens: 400,
            unknown_cost: false,
        }));
        let after = rec.effective_usage();
        assert_eq!(before, after);

        // 手动重置后归零且解除 exceeded
        rec.reset_manual(&cfg, ResetReason::ManualPlugin, 2_000);
        assert!(!rec.exceeded);
        assert_eq!(rec.effective_usage().requests, 0);
        assert_eq!(rec.effective_usage().cost_usd, UsdNano::ZERO);
    }
}
