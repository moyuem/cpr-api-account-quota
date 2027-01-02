//! 显式变更命令（管理页与 CLI 共用）：输入校验集中在 [`UpdatePolicyInput::validate`]

use gateway_plugin_sdk::{ErrorCode, PluginFault, call::host::LogLevel, client::HostClient};
use serde::Deserialize;
use serde_json::json;

use super::{QuotaEngine, fields, now_utc_ms};
use crate::{
    cycle::{CycleMode, schedule_initial_cycle},
    evaluate::evaluate,
    host_api::{emit_log, set_account_enabled},
    model::{
        CustomQuotaPolicy, PolicyMode, PolicyRecord, ProbeConfig, ResetReason, UpstreamVendor,
    },
    money::AmountNano,
};

use super::views::AccountQuotaView;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeConfigInput {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub vendor: UpstreamVendor,
    pub interval_minutes: Option<u32>,
    #[serde(default)]
    pub auto_adjust_limit_by_ratio: bool,
    pub group_hint: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePolicyInput {
    pub account_id: String,
    pub policy_mode: PolicyMode,
    pub cycle: Option<CycleMode>,
    /// 自定义首个周期剩余天数（如 4 天后自动重置，后续按所选周期滚动）
    pub first_cycle_days: Option<u32>,
    /// 可选：精确指定首个周期重置时间（UTC 毫秒，优先级高于 first_cycle_days）
    pub first_reset_at_ms: Option<i64>,
    pub max_amount: Option<String>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: Option<u8>,
    pub probe_config: Option<ProbeConfigInput>,
}

/// 校验通过的策略变更
#[derive(Debug, Clone)]
pub struct ValidatedPolicy {
    pub account_id: String,
    pub mode: PolicyMode,
    pub custom: Option<CustomQuotaPolicy>,
    pub first_cycle_days: Option<u32>,
    pub first_reset_at_ms: Option<i64>,
    pub probe: Option<ProbeConfig>,
}

fn invalid(message: impl Into<String>) -> PluginFault {
    PluginFault::new(ErrorCode::InvalidInput, message.into())
}

impl UpdatePolicyInput {
    pub fn validate(self, now_ms: i64) -> Result<ValidatedPolicy, PluginFault> {
        let account_id = self.account_id.trim().to_owned();
        if account_id.is_empty() || account_id.chars().count() > 128 {
            return Err(invalid("accountId must be 1-128 characters"));
        }
        if let Some(days) = self.first_cycle_days
            && !(1..=365).contains(&days)
        {
            return Err(invalid("firstCycleDays must be between 1 and 365"));
        }
        if let Some(reset_at) = self.first_reset_at_ms
            && reset_at <= now_ms
        {
            return Err(invalid("firstResetAtMs must be in the future"));
        }
        if let Some(stop) = self.stop_percent
            && !(50..=100).contains(&stop)
        {
            return Err(invalid("stopPercent must be between 50 and 100"));
        }

        let probe = match self.probe_config {
            Some(p) => {
                if let Some(minutes) = p.interval_minutes
                    && !(5..=1440).contains(&minutes)
                {
                    return Err(invalid("probe intervalMinutes must be between 5 and 1440"));
                }
                let group_hint = p
                    .group_hint
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                if group_hint.as_ref().is_some_and(|s| s.chars().count() > 64) {
                    return Err(invalid("groupHint must be at most 64 characters"));
                }
                Some(ProbeConfig {
                    enabled: p.enabled || p.auto_adjust_limit_by_ratio,
                    vendor: p.vendor,
                    interval_minutes: p.interval_minutes,
                    auto_adjust_limit_by_ratio: p.auto_adjust_limit_by_ratio,
                    use_upstream_grant_as_base: false,
                    group_hint,
                })
            }
            None => None,
        };

        let auto_upstream_limit = probe.as_ref().is_some_and(|p| p.auto_adjust_limit_by_ratio);
        let custom = match self.policy_mode {
            PolicyMode::Custom => {
                // 开启上游自动限额时禁用手填金额上限
                let max_amount = if auto_upstream_limit {
                    None
                } else {
                    match self.max_amount.as_deref().map(str::trim) {
                        Some(raw) if !raw.is_empty() => {
                            let parsed = AmountNano::parse_decimal(raw)
                                .map_err(|e| invalid(format!("invalid maxAmount: {e}")))?;
                            (!parsed.is_zero()).then_some(parsed)
                        }
                        _ => None,
                    }
                };
                Some(CustomQuotaPolicy {
                    cycle: self.cycle.unwrap_or(CycleMode::Manual),
                    max_amount,
                    max_total_tokens: self.max_total_tokens.filter(|&v| v > 0),
                    max_requests: self.max_requests.filter(|&v| v > 0),
                    stop_percent: self.stop_percent,
                })
            }
            PolicyMode::Unlimited => None,
        };

        Ok(ValidatedPolicy {
            account_id,
            mode: self.policy_mode,
            custom,
            first_cycle_days: self.first_cycle_days,
            first_reset_at_ms: self.first_reset_at_ms,
            probe,
        })
    }
}

impl QuotaEngine {
    /// 保存策略：只写用户输入；切换周期或指定首周期时重新计算下次重置时间（不清空本周期已用）
    pub async fn update_policy(
        &self,
        host: &HostClient,
        input: UpdatePolicyInput,
    ) -> Result<AccountQuotaView, PluginFault> {
        let now_ms = now_utc_ms();
        let change = input.validate(now_ms)?;
        let mut account = self.require_api_account(host, &change.account_id).await?;
        let slot = self.store().ensure_loaded(host, &change.account_id).await?;
        let tz = self.config().timezone_offset_minutes;

        let mut should_probe = false;
        let mut started_new_cycle = false;
        {
            let guard = slot.lock().await;
            self.persist_rollover(host, &slot, &guard, now_ms).await?;
            let has_upstream_balance = slot.read(|e| {
                e.probe().is_some_and(|p| {
                    p.effective_balance().is_some() || p.effective_unlimited() == Some(true)
                })
            });
            self.store()
                .mutate::<PolicyRecord>(
                    host,
                    &slot,
                    &guard,
                    || PolicyRecord::new(change.account_id.clone(), now_ms),
                    |p| {
                        let prev_mode = p.policy_mode;
                        let prev_cycle = p.active_cycle_mode();
                        if let Some(probe) = &change.probe {
                            let config_changed = probe.vendor != p.probe_config.vendor
                                || probe.group_hint != p.probe_config.group_hint;
                            should_probe = (probe.wants_probe() && !p.probe_config.wants_probe())
                                || (probe.auto_adjust_limit_by_ratio
                                    && (!has_upstream_balance
                                        || !p.probe_config.auto_adjust_limit_by_ratio
                                        || config_changed));
                            p.probe_config = probe.clone();
                        }
                        p.policy_mode = change.mode;
                        p.custom_policy.clone_from(&change.custom);
                        let new_cycle = p.active_cycle_mode();
                        started_new_cycle =
                            prev_mode != PolicyMode::Custom && change.mode == PolicyMode::Custom;
                        let reschedule = change.mode == PolicyMode::Custom
                            && (prev_cycle != new_cycle
                                || change.first_cycle_days.is_some()
                                || change.first_reset_at_ms.is_some()
                                || p.cycle.next_reset_at_ms.is_none());
                        if started_new_cycle {
                            // 从不限额切换为自定义限额：从保存时刻开始新周期，不把此前的展示用量计入限额
                            let schedule = schedule_initial_cycle(
                                new_cycle,
                                now_ms,
                                tz,
                                change.first_cycle_days,
                                change.first_reset_at_ms,
                            );
                            p.start_new_cycle(schedule, ResetReason::Initial, now_ms);
                        } else if new_cycle == CycleMode::Manual {
                            p.cycle.next_reset_at_ms = None;
                        } else if reschedule {
                            p.cycle.next_reset_at_ms = schedule_initial_cycle(
                                new_cycle,
                                now_ms,
                                tz,
                                change.first_cycle_days,
                                change.first_reset_at_ms,
                            )
                            .next_reset_at_ms;
                        }
                        p.updated_at_ms = now_ms;
                        Ok(true)
                    },
                )
                .await?;
            if started_new_cycle {
                let policy = slot.read(|e| e.policy().cloned());
                if let Some(policy) = policy {
                    self.start_fresh_ledger(host, &slot, &guard, &policy, now_ms)
                        .await;
                }
                slot.update(|e| e.live.clear());
            }
        }

        // 首次开启探测或倍率调限时立即探测一次；失败不影响策略保存
        if should_probe && account.enabled {
            let _ = self.probe_and_store(host, &account, &slot).await;
        }
        {
            let guard = slot.lock().await;
            let outcome = self
                .enforce(host, &slot, &guard, Some(account.enabled), now_utc_ms())
                .await?;
            if let Some(enabled) = outcome.enabled_after {
                account.enabled = enabled;
            }
        }

        let view = self.account_view(&account, &slot);
        emit_log(
            host,
            "api_quota.policy_updated",
            LogLevel::Info,
            fields([
                ("account_id", json!(account.account_id)),
                ("policy_mode", json!(view.policy_mode)),
                ("exceeded", json!(view.exceeded)),
            ]),
        )
        .await;
        Ok(view)
    }

    /// 立即探测上游余额与倍率，并按结果统一执行启停转换
    pub async fn probe_account(
        &self,
        host: &HostClient,
        account_id: &str,
    ) -> Result<AccountQuotaView, PluginFault> {
        let mut account = self.require_api_account(host, account_id).await?;
        let slot = self.store().ensure_loaded(host, account_id).await?;
        self.probe_and_store(host, &account, &slot).await?;
        let guard = slot.lock().await;
        let outcome = self
            .enforce(host, &slot, &guard, Some(account.enabled), now_utc_ms())
            .await?;
        drop(guard);
        if let Some(enabled) = outcome.enabled_after {
            account.enabled = enabled;
        }
        Ok(self.account_view(&account, &slot))
    }

    /// 手动重置本周期额度（管理页或 CLI）；`reenable` 时先恢复原生启用，失败则不重置
    pub async fn reset_account(
        &self,
        host: &HostClient,
        account_id: &str,
        reason: ResetReason,
        reenable: bool,
    ) -> Result<AccountQuotaView, PluginFault> {
        let now_ms = now_utc_ms();
        let mut account = self.require_api_account(host, account_id).await?;
        let slot = self.store().ensure_loaded(host, account_id).await?;
        let guard = slot.lock().await;
        let reenabled = reenable && !account.enabled;
        if reenabled {
            set_account_enabled(host, account_id, true).await?;
            account.enabled = true;
        }
        self.persist_reset(host, &slot, &guard, reason, now_ms)
            .await?;
        let auto_probe = slot.read(|e| {
            e.policy()
                .is_some_and(|p| p.probe_config.auto_adjust_limit_by_ratio)
        });
        drop(guard);
        if auto_probe && account.enabled {
            let _ = self.probe_and_store(host, &account, &slot).await;
        }
        emit_log(
            host,
            "api_quota.manual_reset",
            LogLevel::Info,
            fields([
                ("account_id", json!(account_id)),
                ("reason", json!(reason)),
                ("reenabled", json!(reenabled)),
            ]),
        )
        .await;
        Ok(self.account_view(&account, &slot))
    }

    /// 在管理页手动启停原生账号：清除「插件停用」标记；
    /// 手动启用仍触顶的账号时记录本周期放行，插件不再自动停用（调度过滤仍生效）
    pub async fn toggle_account_enabled(
        &self,
        host: &HostClient,
        account_id: &str,
        enabled: bool,
    ) -> Result<AccountQuotaView, PluginFault> {
        let now_ms = now_utc_ms();
        let mut account = self.require_api_account(host, account_id).await?;
        let slot = self.store().ensure_loaded(host, account_id).await?;
        let guard = slot.lock().await;
        set_account_enabled(host, account_id, enabled).await?;
        account.enabled = enabled;
        let state = slot.read(|e| {
            let policy = e.policy()?;
            Some((
                policy.cycle.cycle_key.clone(),
                evaluate(&e.view(), self.config(), now_ms).exceeded,
            ))
        });
        if let Some((cycle_key, exceeded)) = state {
            self.store()
                .mutate::<PolicyRecord>(
                    host,
                    &slot,
                    &guard,
                    || PolicyRecord::new(account_id.to_owned(), now_ms),
                    |p| {
                        p.enforcement.auto_disabled_by_plugin = false;
                        p.enforcement.auto_disabled_at_ms = None;
                        p.enforcement.native_override_cycle_key =
                            (enabled && exceeded).then(|| cycle_key.clone());
                        p.updated_at_ms = now_ms;
                        Ok(true)
                    },
                )
                .await?;
        }
        drop(guard);
        Ok(self.account_view(&account, &slot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> UpdatePolicyInput {
        UpdatePolicyInput {
            account_id: "acct".into(),
            policy_mode: PolicyMode::Custom,
            cycle: Some(CycleMode::Weekly),
            first_cycle_days: None,
            first_reset_at_ms: None,
            max_amount: Some("10".into()),
            max_total_tokens: Some(0),
            max_requests: None,
            stop_percent: None,
            probe_config: None,
        }
    }

    #[test]
    fn validation_rejects_out_of_range_inputs() {
        let now = 1_000;
        assert!(input().validate(now).is_ok());
        for bad in [
            UpdatePolicyInput {
                first_cycle_days: Some(0),
                ..input()
            },
            UpdatePolicyInput {
                first_reset_at_ms: Some(now),
                ..input()
            },
            UpdatePolicyInput {
                stop_percent: Some(40),
                ..input()
            },
            UpdatePolicyInput {
                max_amount: Some("-1".into()),
                ..input()
            },
            UpdatePolicyInput {
                account_id: " ".into(),
                ..input()
            },
            UpdatePolicyInput {
                probe_config: Some(ProbeConfigInput {
                    interval_minutes: Some(1),
                    ..ProbeConfigInput::default()
                }),
                ..input()
            },
            UpdatePolicyInput {
                first_cycle_days: Some(366),
                ..input()
            },
            UpdatePolicyInput {
                probe_config: Some(ProbeConfigInput {
                    group_hint: Some("g".repeat(65)),
                    ..ProbeConfigInput::default()
                }),
                ..input()
            },
        ] {
            assert!(bad.validate(now).is_err());
        }
        let ok = input().validate(now).unwrap();
        assert_eq!(ok.custom.unwrap().max_total_tokens, None);

        let zero_amt = UpdatePolicyInput {
            max_amount: Some("0".into()),
            ..input()
        }
        .validate(now)
        .unwrap();
        assert!(zero_amt.custom.unwrap().max_amount.is_none());

        let unlimited = UpdatePolicyInput {
            policy_mode: PolicyMode::Unlimited,
            ..input()
        }
        .validate(now)
        .unwrap();
        assert!(unlimited.custom.is_none());
    }

    #[test]
    fn auto_upstream_limit_clears_manual_amount() {
        let v = UpdatePolicyInput {
            probe_config: Some(ProbeConfigInput {
                auto_adjust_limit_by_ratio: true,
                ..ProbeConfigInput::default()
            }),
            ..input()
        }
        .validate(0)
        .unwrap();
        let probe = v.probe.unwrap();
        assert!(probe.enabled);
        assert!(!probe.use_upstream_grant_as_base);
        assert!(v.custom.unwrap().max_amount.is_none());
    }
}
