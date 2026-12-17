//! 插件业务入口与副作用执行器。
//!
//! | 入口 | 宿主回调 | 写库 |
//! | --- | --- | --- |
//! | 调度 [`schedule`] | 无（冷启动预热前有界加载） | 无 |
//! | 观察 [`observe`] | 首次加载；越过阈值时停用 | 仅周期翻转与停用标记 |
//! | 对账 [`reconcile`] | 扫描、启停、有限探测 | 账本、翻转、标记、探测 |
//! | 管理 / CLI [`commands`]、[`views`] | 按需 | 仅显式变更命令 |
//!
//! 所有状态转换决策来自 [`crate::transitions`]，副作用只在本模块的执行器中落地。

pub mod commands;
pub mod observe;
pub mod reconcile;
pub mod schedule;
pub mod views;

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use gateway_plugin_sdk::{
    PluginFault,
    call::host::{AuthRuntimeAccount, LogLevel},
    client::HostClient,
};
use serde_json::{Value, json};

use crate::{
    config::PluginConfig,
    evaluate::{due_rollover, evaluate},
    host_api::{emit_log, get_runtime_account, set_account_enabled},
    model::{LedgerRecord, PolicyRecord, ResetReason},
    store::{Slot, Store, WriteGuard},
    transitions::{
        EnforcementAction, EnforcementInput, plan_enforcement, reset_cycle, rollover_if_due,
    },
};

pub use commands::{ProbeConfigInput, UpdatePolicyInput};
pub use reconcile::{ReconcileOptions, SyncReport};
pub use views::{AccountQuotaStatus, AccountQuotaView, OverviewResponse, OverviewSummary};

pub struct QuotaEngine {
    config: Arc<PluginConfig>,
    store: Store,
    /// 全量对账单飞锁：维护任务等待，管理页 / CLI 触发的全量同步遇忙直接返回
    reconcile_lock: tokio::sync::Mutex<()>,
}

/// 执行器的结果，供对账报告与视图使用
#[derive(Debug, Clone, Copy, Default)]
pub struct EnforcementOutcome {
    pub action: Option<EnforcementAction>,
    pub applied: bool,
    /// 执行后已知的原生启用状态
    pub enabled_after: Option<bool>,
}

impl QuotaEngine {
    #[must_use]
    pub fn new(config: PluginConfig) -> Self {
        Self {
            config: Arc::new(config),
            store: Store::new(),
            reconcile_lock: tokio::sync::Mutex::new(()),
        }
    }

    #[must_use]
    pub fn config(&self) -> &PluginConfig {
        &self.config
    }

    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// 周期到期时落库翻转：写入新周期并为其开启空账本，丢弃旧周期的实时增量
    pub(crate) async fn persist_rollover(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        now_ms: i64,
    ) -> Result<bool, PluginFault> {
        let due = slot.read(|e| {
            e.policy()
                .is_some_and(|p| due_rollover(p, &self.config, now_ms).is_some())
        });
        if !due {
            return Ok(false);
        }
        let account_id = slot.account_id.clone();
        let mut rolled = false;
        let policy = self
            .store
            .mutate::<PolicyRecord>(
                host,
                slot,
                guard,
                || PolicyRecord::new(account_id.clone(), now_ms),
                |p| {
                    rolled = rollover_if_due(p, &self.config, now_ms);
                    Ok(rolled)
                },
            )
            .await?;
        if !rolled {
            return Ok(false);
        }
        self.start_fresh_ledger(host, slot, guard, &policy, now_ms)
            .await;
        slot.update(|e| e.live.start_cycle(policy.cycle.started_at_ms));
        emit_log(
            host,
            "api_quota.scheduled_cycle_reset",
            LogLevel::Info,
            fields([("account_id", json!(account_id))]),
        )
        .await;
        Ok(true)
    }

    /// 手动或联动重置：开启新周期、清零账本与实时增量、清除停用标记
    pub(crate) async fn persist_reset(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        reason: ResetReason,
        now_ms: i64,
    ) -> Result<PolicyRecord, PluginFault> {
        let account_id = slot.account_id.clone();
        let policy = self
            .store
            .mutate::<PolicyRecord>(
                host,
                slot,
                guard,
                || PolicyRecord::new(account_id.clone(), now_ms),
                |p| {
                    reset_cycle(p, &self.config, reason, now_ms);
                    Ok(true)
                },
            )
            .await?;
        self.start_fresh_ledger(host, slot, guard, &policy, now_ms)
            .await;
        slot.update(|e| e.live.clear());
        Ok(policy)
    }

    /// 为新周期写入空账本。失败可容忍：周期键不一致的旧账本会被视为过期，下次对账重建
    pub(crate) async fn start_fresh_ledger(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        policy: &PolicyRecord,
        now_ms: i64,
    ) {
        let fresh = || LedgerRecord::fresh(&policy.account_id, &policy.cycle, now_ms);
        // 不存在时也写入：账本落库即表示本周期用量可信（见 Entry::usage_trusted）
        let stored = slot.read(|e| e.ledger.is_some());
        let result = self
            .store
            .mutate::<LedgerRecord>(host, slot, guard, fresh, |ledger| {
                if stored && ledger.cycle_key == policy.cycle.cycle_key {
                    Ok(false)
                } else {
                    *ledger = fresh();
                    Ok(true)
                }
            })
            .await;
        if result.is_err() {
            emit_log(
                host,
                "api_quota.ledger_reset_deferred",
                LogLevel::Warn,
                fields([("account_id", json!(policy.account_id))]),
            )
            .await;
        }
    }

    /// 统一的状态转换执行器：先落库到期翻转，再按 [`plan_enforcement`] 执行唯一动作。
    /// 需要动作或原生状态未知时，以宿主实时账号状态复核，避免基于过期快照误判。
    pub(crate) async fn enforce(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        known_enabled: Option<bool>,
        now_ms: i64,
    ) -> Result<EnforcementOutcome, PluginFault> {
        self.persist_rollover(host, slot, guard, now_ms).await?;
        let Some((policy, exceeded, reasons, trusted)) = slot.read(|e| {
            let policy = e.policy()?.clone();
            let eval = evaluate(&e.view(), &self.config, now_ms);
            Some((policy, eval.exceeded, eval.reasons, e.usage_trusted()))
        }) else {
            return Ok(EnforcementOutcome {
                enabled_after: known_enabled,
                ..EnforcementOutcome::default()
            });
        };

        let plan = |enabled: bool| EnforcementInput {
            exceeded,
            account_enabled: enabled,
            usage_trusted: trusted,
            now_ms,
        };
        let tentative =
            plan_enforcement(&policy, plan(known_enabled.unwrap_or(true)), &self.config);
        if tentative == EnforcementAction::None && known_enabled.is_some() {
            return Ok(EnforcementOutcome {
                action: Some(EnforcementAction::None),
                applied: false,
                enabled_after: known_enabled,
            });
        }
        let account_id = slot.account_id.clone();
        let Some(runtime) = get_runtime_account(host, &account_id).await? else {
            return Ok(EnforcementOutcome::default());
        };
        let action = plan_enforcement(&policy, plan(runtime.enabled), &self.config);
        let mut outcome = EnforcementOutcome {
            action: Some(action),
            applied: false,
            enabled_after: Some(runtime.enabled),
        };
        let init = || PolicyRecord::new(account_id.clone(), now_ms);

        match action {
            EnforcementAction::None => {}
            EnforcementAction::Disable => {
                if set_account_enabled(host, &account_id, false).await.is_ok() {
                    let marked = self
                        .store
                        .mutate::<PolicyRecord>(host, slot, guard, init, |p| {
                            p.enforcement.auto_disabled_by_plugin = true;
                            p.enforcement.auto_disabled_at_ms = Some(now_ms);
                            p.updated_at_ms = now_ms;
                            Ok(true)
                        })
                        .await;
                    if let Err(fault) = marked {
                        // 标记未落库时撤销停用，避免留下「无归属」的停用账号；下一轮会重新尝试
                        let _ = set_account_enabled(host, &account_id, true).await;
                        return Err(fault);
                    }
                    outcome.applied = true;
                    outcome.enabled_after = Some(false);
                    emit_log(
                        host,
                        "api_quota.account_auto_disabled",
                        LogLevel::Warn,
                        fields([
                            ("account_id", json!(account_id)),
                            ("reasons", json!(reasons)),
                        ]),
                    )
                    .await;
                } else {
                    emit_log(
                        host,
                        "api_quota.account_auto_disable_failed",
                        LogLevel::Error,
                        fields([("account_id", json!(account_id))]),
                    )
                    .await;
                }
            }
            EnforcementAction::ReEnable => {
                // 先清除标记再启用：若启用失败则恢复标记；避免「已启用但仍带插件标记」被误判为管理员启用
                self.clear_disabled_flag(host, slot, guard, now_ms, None)
                    .await?;
                if set_account_enabled(host, &account_id, true).await.is_ok() {
                    outcome.applied = true;
                    outcome.enabled_after = Some(true);
                    emit_log(
                        host,
                        "api_quota.account_reenabled",
                        LogLevel::Info,
                        fields([("account_id", json!(account_id))]),
                    )
                    .await;
                } else {
                    let disabled_at = policy.enforcement.auto_disabled_at_ms;
                    self.store
                        .mutate::<PolicyRecord>(host, slot, guard, init, |p| {
                            p.enforcement.auto_disabled_by_plugin = true;
                            p.enforcement.auto_disabled_at_ms = disabled_at;
                            Ok(true)
                        })
                        .await?;
                    emit_log(
                        host,
                        "api_quota.account_reenable_failed",
                        LogLevel::Error,
                        fields([("account_id", json!(account_id))]),
                    )
                    .await;
                }
            }
            EnforcementAction::ClearFlag => {
                self.clear_disabled_flag(host, slot, guard, now_ms, None)
                    .await?;
                outcome.applied = true;
            }
            EnforcementAction::NativeReenableReset => {
                self.persist_reset(host, slot, guard, ResetReason::NativeReenable, now_ms)
                    .await?;
                outcome.applied = true;
                emit_log(
                    host,
                    "api_quota.reset_by_native_reenable",
                    LogLevel::Info,
                    fields([("account_id", json!(account_id))]),
                )
                .await;
            }
            EnforcementAction::NativeReenableAcknowledge => {
                let cycle_key = policy.cycle.cycle_key.clone();
                self.clear_disabled_flag(host, slot, guard, now_ms, Some(cycle_key))
                    .await?;
                outcome.applied = true;
                emit_log(
                    host,
                    "api_quota.native_override",
                    LogLevel::Info,
                    fields([("account_id", json!(account_id))]),
                )
                .await;
            }
        }
        Ok(outcome)
    }

    async fn clear_disabled_flag(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        now_ms: i64,
        override_cycle_key: Option<String>,
    ) -> Result<(), PluginFault> {
        let account_id = slot.account_id.clone();
        self.store
            .mutate::<PolicyRecord>(
                host,
                slot,
                guard,
                || PolicyRecord::new(account_id.clone(), now_ms),
                |p| {
                    p.enforcement.auto_disabled_by_plugin = false;
                    p.enforcement.auto_disabled_at_ms = None;
                    if override_cycle_key.is_some() {
                        p.enforcement
                            .native_override_cycle_key
                            .clone_from(&override_cycle_key);
                    }
                    p.updated_at_ms = now_ms;
                    Ok(true)
                },
            )
            .await?;
        Ok(())
    }
}

pub(crate) fn is_api_account(account: &AuthRuntimeAccount) -> bool {
    account.authentication_kind == crate::host_api::API_KEY_AUTH_KIND
}

pub(crate) fn fields<const N: usize>(items: [(&str, Value); N]) -> BTreeMap<String, Value> {
    items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

#[must_use]
pub fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
