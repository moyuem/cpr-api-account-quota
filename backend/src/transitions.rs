//! 账号状态转换的唯一决策点（纯函数）。
//!
//! 调度、观察、对账、管理与 CLI 都通过这里决定「周期是否翻转」与「原生账号该做什么」，
//! 由 [`crate::engine`] 的执行器统一落地副作用，避免多处实现产生语义漂移。

use crate::{
    config::PluginConfig,
    cycle::schedule_initial_cycle,
    evaluate::due_rollover,
    model::{PolicyRecord, ResetReason},
};

/// 若周期到期则推进到新周期（不清理原生停用标记，交由 [`plan_enforcement`] 决定）
pub fn rollover_if_due(policy: &mut PolicyRecord, config: &PluginConfig, now_ms: i64) -> bool {
    match due_rollover(policy, config, now_ms) {
        Some(schedule) => {
            policy.start_new_cycle(schedule, ResetReason::ScheduledCycle, now_ms);
            true
        }
        None => false,
    }
}

/// 手动/联动重置：从 `now_ms` 起开始一个完整的新周期，并清除原生停用标记
pub fn reset_cycle(
    policy: &mut PolicyRecord,
    config: &PluginConfig,
    reason: ResetReason,
    now_ms: i64,
) {
    let schedule = schedule_initial_cycle(
        policy.active_cycle_mode(),
        now_ms,
        config.timezone_offset_minutes,
        None,
        None,
    );
    policy.start_new_cycle(schedule, reason, now_ms);
    policy.enforcement.auto_disabled_by_plugin = false;
    policy.enforcement.auto_disabled_at_ms = None;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforcementAction {
    None,
    /// 触顶：停用原生账号并记录「由插件停用」
    Disable,
    /// 插件停用的账号已不再触顶（周期翻转、调高限额、倍率变化或重置）：恢复原生启用
    ReEnable,
    /// 插件停用的账号被外部重新启用且已不再触顶：只清除标记
    ClearFlag,
    /// 插件停用的账号在仍触顶时被外部重新启用，且开启了联动重置：清零本周期
    NativeReenableReset,
    /// 插件停用的账号在仍触顶时被外部重新启用，未开启联动重置：
    /// 清除标记并在本周期内不再自动停用（调度过滤仍然拦截）
    NativeReenableAcknowledge,
}

/// 插件停用后的短暂宽限：宿主读取可能尚未反映刚提交的停用，期间不把「已启用」视为管理员操作
pub const NATIVE_REENABLE_GRACE_MS: i64 = 5_000;

#[derive(Debug, Clone, Copy)]
pub struct EnforcementInput {
    pub exceeded: bool,
    pub account_enabled: bool,
    /// 本周期用量是否已完成权威对账；不可信时只允许停用，禁止基于（可能偏低的）用量恢复或清标记
    pub usage_trusted: bool,
    pub now_ms: i64,
}

/// 根据当前是否触顶与原生启用状态决定唯一动作
#[must_use]
pub fn plan_enforcement(
    policy: &PolicyRecord,
    input: EnforcementInput,
    config: &PluginConfig,
) -> EnforcementAction {
    let EnforcementInput {
        exceeded,
        account_enabled,
        usage_trusted,
        now_ms,
    } = input;
    let enforcement = &policy.enforcement;
    if enforcement.auto_disabled_by_plugin {
        let in_grace = enforcement
            .auto_disabled_at_ms
            .is_some_and(|at| now_ms.saturating_sub(at) < NATIVE_REENABLE_GRACE_MS);
        if !usage_trusted || (account_enabled && in_grace) {
            return EnforcementAction::None;
        }
        return match (account_enabled, exceeded) {
            (false, false) => EnforcementAction::ReEnable,
            (false, true) => EnforcementAction::None,
            (true, false) => EnforcementAction::ClearFlag,
            (true, true) if config.auto_reset_on_native_reenable => {
                EnforcementAction::NativeReenableReset
            }
            (true, true) => EnforcementAction::NativeReenableAcknowledge,
        };
    }
    let overridden =
        enforcement.native_override_cycle_key.as_deref() == Some(policy.cycle.cycle_key.as_str());
    if exceeded && account_enabled && config.auto_disable_on_limit && !overridden {
        EnforcementAction::Disable
    } else {
        EnforcementAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cycle::{CycleMode, MS_PER_DAY};
    use crate::model::{CustomQuotaPolicy, PolicyMode};
    use EnforcementAction as A;

    fn policy(flag: bool, override_current: bool) -> PolicyRecord {
        let mut p = PolicyRecord::new("a".into(), 0);
        p.enforcement.auto_disabled_by_plugin = flag;
        if override_current {
            p.enforcement.native_override_cycle_key = Some(p.cycle.cycle_key.clone());
        }
        p
    }

    #[test]
    fn enforcement_decision_table() {
        let on = PluginConfig::default();
        let reset_on = PluginConfig {
            auto_reset_on_native_reenable: true,
            ..PluginConfig::default()
        };
        let disable_off = PluginConfig {
            auto_disable_on_limit: false,
            ..PluginConfig::default()
        };
        // (flag, override, exceeded, enabled, config) -> action（用量可信、已过宽限期）
        let cases = [
            (false, false, true, true, &on, A::Disable),
            (false, false, true, false, &on, A::None),
            (false, false, false, true, &on, A::None),
            (false, true, true, true, &on, A::None),
            (false, false, true, true, &disable_off, A::None),
            (true, false, true, false, &on, A::None),
            (true, false, false, false, &on, A::ReEnable),
            (true, false, false, false, &disable_off, A::ReEnable),
            (true, false, false, true, &on, A::ClearFlag),
            (true, false, true, true, &on, A::NativeReenableAcknowledge),
            (true, false, true, true, &reset_on, A::NativeReenableReset),
        ];
        for (flag, ovr, exceeded, enabled, cfg, expected) in cases {
            let input = EnforcementInput {
                exceeded,
                account_enabled: enabled,
                usage_trusted: true,
                now_ms: 60_000,
            };
            assert_eq!(
                plan_enforcement(&policy(flag, ovr), input, cfg),
                expected,
                "flag={flag} override={ovr} exceeded={exceeded} enabled={enabled}"
            );
        }
    }

    #[test]
    fn untrusted_usage_and_grace_period_block_recovery() {
        let cfg = PluginConfig::default();
        let mut flagged = policy(true, false);
        flagged.enforcement.auto_disabled_at_ms = Some(59_000);
        let input = |exceeded, enabled, trusted| EnforcementInput {
            exceeded,
            account_enabled: enabled,
            usage_trusted: trusted,
            now_ms: 60_000,
        };
        // 迁移后用量未对账：不恢复、不清标记
        assert_eq!(
            plan_enforcement(&flagged, input(false, false, false), &cfg),
            A::None
        );
        // 刚停用 1 秒内读到「已启用」：视为读取滞后
        assert_eq!(
            plan_enforcement(&flagged, input(true, true, true), &cfg),
            A::None
        );
        // 用量不可信时仍允许停用（用量只增不减）
        assert_eq!(
            plan_enforcement(&policy(false, false), input(true, true, false), &cfg),
            A::Disable
        );
    }

    #[test]
    fn rollover_and_reset_produce_unique_cycle_keys_and_clear_override() {
        let cfg = PluginConfig::default();
        let mut p = PolicyRecord::new("a".into(), 0);
        p.policy_mode = PolicyMode::Custom;
        p.custom_policy = Some(CustomQuotaPolicy {
            cycle: CycleMode::Daily,
            max_amount: None,
            max_total_tokens: None,
            max_requests: Some(1),
            stop_percent: None,
        });
        p.cycle.next_reset_at_ms = Some(MS_PER_DAY);
        p.enforcement.native_override_cycle_key = Some(p.cycle.cycle_key.clone());
        let first_key = p.cycle.cycle_key.clone();

        assert!(!rollover_if_due(&mut p, &cfg, MS_PER_DAY - 1));
        assert!(rollover_if_due(&mut p, &cfg, MS_PER_DAY + 5));
        assert_ne!(p.cycle.cycle_key, first_key);
        assert_eq!(p.cycle.started_at_ms, MS_PER_DAY);
        assert_eq!(p.cycle.next_reset_at_ms, Some(2 * MS_PER_DAY));
        assert!(p.enforcement.native_override_cycle_key.is_none());

        let rolled_key = p.cycle.cycle_key.clone();
        p.enforcement.auto_disabled_by_plugin = true;
        reset_cycle(&mut p, &cfg, ResetReason::ManualPlugin, MS_PER_DAY + 5);
        assert_ne!(p.cycle.cycle_key, rolled_key);
        assert!(!p.enforcement.auto_disabled_by_plugin);
        assert_eq!(p.cycle.reset_count, 2);
    }
}
