use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host::{AuthRuntimeAccount, LogLevel},
        observation::{Event, RequestCompleted, RequestCostStatus, RequestOutcome},
        policy::{AccountScheduleDecision, AccountScheduleRequest, AccountScheduleRole},
        services::usage::{UsageCost, UsageOutcome, UsageRecordData},
    },
    client::HostClient,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::RwLock;

use crate::{
    config::PluginConfig,
    cycle::CycleMode,
    host_api::{
        API_KEY_AUTH_KIND, emit_log, get_runtime_account, get_usage_record, list_api_accounts,
        scan_account_usage, set_account_enabled, state_get, state_put,
    },
    model::{
        AccountQuotaRecord, CustomQuotaPolicy, EffectivePolicy, LimitDimension, PendingUsageEvent,
        PolicyMode, ResetReason, resolve_cost_usd,
    },
    money::UsdNano,
};

const MAX_CAS_ATTEMPTS: usize = 6;
/// 避免在停用写库完成前出现瞬间竞争，确认外部重新启用前保留 2 秒宽限期
const NATIVE_REENABLE_GRACE_MS: i64 = 2_000;
/// 扫描推进水位时为尚未提交落盘的在途请求预留 3 秒缓冲
const WATERMARK_SAFETY_LAG_MS: i64 = 3_000;
/// 非 API 账号缓存刷新间隔，避免 OAuth 账号高频重复查询
const NON_API_CACHE_TTL_MS: i64 = 300_000;

#[derive(Debug, Clone)]
enum AccountCacheEntry {
    NonApi { checked_at_ms: i64 },
    Api { record: Option<AccountQuotaRecord> },
}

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
    pub warning_accounts: usize,
    pub exceeded_accounts: usize,
    pub auto_disabled_accounts: usize,
    pub exempt_accounts: usize,
    pub unknown_cost_requests: u64,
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
    pub policy_mode: PolicyMode,
    pub custom_policy: Option<CustomQuotaPolicy>,
    pub effective_policy: EffectivePolicy,
    pub cycle_key: String,
    pub cycle_started_at_ms: i64,
    pub next_reset_at_ms: Option<i64>,
    pub last_reset_at_ms: i64,
    pub last_reset_reason: ResetReason,
    pub reset_count: u64,
    pub used_cost_usd: String,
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
    pub reconciled_until_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountQuotaStatus {
    Unlimited,
    Exempt,
    Normal,
    Warning,
    Exceeded,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePolicyInput {
    pub account_id: String,
    pub policy_mode: PolicyMode,
    pub cycle: Option<CycleMode>,
    pub max_cost_usd: Option<String>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub checked_accounts: usize,
    pub absorbed_records: usize,
    pub auto_reset_accounts: usize,
    pub native_reenable_resets: usize,
    pub auto_disabled_accounts: usize,
}

#[derive(Clone)]
pub struct QuotaEngine {
    config: Arc<PluginConfig>,
    cache: Arc<RwLock<BTreeMap<String, AccountCacheEntry>>>,
}

impl QuotaEngine {
    #[must_use]
    pub fn new(config: PluginConfig) -> Self {
        Self {
            config: Arc::new(config),
            cache: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    #[must_use]
    pub fn config(&self) -> &PluginConfig {
        &self.config
    }

    /// 调度器入口：过滤已触顶 API 账号，同时毫秒级感知“原生账号选项重新启用”并自动重置额度
    pub async fn handle_schedule(
        &self,
        host: &HostClient,
        request: AccountScheduleRequest,
    ) -> Result<AccountScheduleDecision, PluginFault> {
        let now_ms = now_utc_ms();
        let mut excluded = Vec::new();

        for candidate in &request.candidates {
            let Some(mut record) = self
                .load_api_record_cached(host, &candidate.account_id, now_ms)
                .await?
            else {
                continue;
            };

            // 1. 定时周期跨界自动重置
            if record.rollover_if_needed(&self.config, now_ms) {
                let was_auto_disabled = record.auto_disabled_by_plugin;
                if was_auto_disabled {
                    record.auto_disabled_by_plugin = false;
                    record.auto_disabled_at_ms = None;
                }
                let updated = self
                    .cas_update_record(host, &candidate.account_id, now_ms, |rec| {
                        rec.rollover_if_needed(&self.config, now_ms);
                        rec.auto_disabled_by_plugin = false;
                        rec.auto_disabled_at_ms = None;
                        Ok(true)
                    })
                    .await;
                if updated.is_ok() {
                    emit_log(
                        host,
                        "api_quota.scheduled_cycle_reset",
                        LogLevel::Info,
                        BTreeMap::from([("account_id".into(), json!(candidate.account_id))]),
                    )
                    .await;
                }
                continue;
            }

            // 2. 感知原生「账号管理 -> 启用 / 重置状态」：被插件停用的账号重新出现在调度候选中
            if record.auto_disabled_by_plugin
                && self.config.auto_reset_on_native_reenable
                && record.auto_disabled_at_ms.is_none_or(|disabled_at| {
                    now_ms.saturating_sub(disabled_at) >= NATIVE_REENABLE_GRACE_MS
                })
                && let Ok(Some(runtime)) = get_runtime_account(host, &candidate.account_id).await
                && runtime.enabled
                && self
                    .reset_account_internal(
                        host,
                        &candidate.account_id,
                        ResetReason::NativeReenable,
                        false,
                        now_ms,
                    )
                    .await
                    .is_ok()
            {
                emit_log(
                    host,
                    "api_quota.reset_by_native_reenable",
                    LogLevel::Info,
                    BTreeMap::from([
                        ("account_id".into(), json!(candidate.account_id)),
                        ("trigger".into(), json!("scheduler")),
                    ]),
                )
                .await;
                continue;
            }

            // 3. 判顶排除
            let eval = record.evaluate(&self.config);
            if eval.exceeded {
                if candidate.role == AccountScheduleRole::Pinned
                    && !self.config.enforce_on_pinned_session
                {
                    continue;
                }
                excluded.push(candidate.account_id.clone());
            }
        }

        if excluded.is_empty() {
            Ok(AccountScheduleDecision::Delegate)
        } else {
            Ok(AccountScheduleDecision::DelegateFiltered {
                exclude_account_ids: excluded,
            })
        }
    }

    /// 观察者入口：实时累计 API 账号用量；触顶立即写态并触发双保险原生账号停用
    pub async fn handle_observe(&self, host: &HostClient, event: Event) -> Result<(), PluginFault> {
        let Event::RequestCompleted(done) = event else {
            return Ok(());
        };
        let Some(account_id) = done.account_id.as_deref() else {
            return Ok(());
        };
        if done.terminal.outcome == RequestOutcome::Rejected {
            return Ok(());
        }

        let now_ms = now_utc_ms();
        if !self.is_api_account(host, account_id, now_ms).await? {
            return Ok(());
        }

        let Some(pending_event) = extract_observer_usage(&done, &self.config) else {
            return Ok(());
        };

        let record = self
            .cas_update_record(host, account_id, now_ms, |rec| {
                rec.rollover_if_needed(&self.config, now_ms);
                let changed =
                    rec.record_observer_event(pending_event.clone(), &self.config, now_ms);
                Ok(changed)
            })
            .await?;

        self.enforce_auto_disable_if_needed(host, &record, now_ms)
            .await;
        Ok(())
    }

    /// 维护对账入口（每 30 秒由宿主调用）：补漏扫描权威用量账本、执行定时重置与原生启停同步
    pub async fn handle_reconcile(
        &self,
        host: &HostClient,
        only_account_id: Option<&str>,
    ) -> Result<SyncReport, PluginFault> {
        let now_ms = now_utc_ms();
        let accounts = if let Some(account_id) = only_account_id {
            match get_runtime_account(host, account_id).await? {
                Some(acc) if acc.authentication_kind == API_KEY_AUTH_KIND => vec![acc],
                Some(_) => {
                    return Err(PluginFault::new(
                        ErrorCode::InvalidInput,
                        "target account is not an api_key account",
                    ));
                }
                None => {
                    return Err(PluginFault::new(
                        ErrorCode::Rejected,
                        "target account does not exist",
                    ));
                }
            }
        } else {
            list_api_accounts(host, None).await?
        };

        let mut report = SyncReport {
            checked_accounts: accounts.len(),
            absorbed_records: 0,
            auto_reset_accounts: 0,
            native_reenable_resets: 0,
            auto_disabled_accounts: 0,
        };

        for account in &accounts {
            let account_id = &account.account_id;
            let state_row = state_get(host, account_id).await?;
            let mut record = match state_row {
                Some(ref raw) => {
                    let parsed = parse_state_record(raw)?;
                    self.update_cache_api(account_id, Some(parsed.clone()))
                        .await;
                    parsed
                }
                None => {
                    // 无存量记录时：仅在配置了全局默认限额或显式单账号同步时初始化落盘
                    let has_default = self.config.default_max_cost_usd.is_some()
                        || self.config.default_max_total_tokens.is_some()
                        || self.config.default_max_requests.is_some();
                    if !has_default && only_account_id.is_none() {
                        self.update_cache_api(account_id, None).await;
                        continue;
                    }
                    self.cas_update_record(host, account_id, now_ms, |_rec| Ok(true))
                        .await?
                }
            };

            // 1. 定时周期跨界自动重置 + 自动恢复原生启用状态
            if record.rollover_if_needed(&self.config, now_ms) {
                let need_reenable = record.auto_disabled_by_plugin && !account.enabled;
                if need_reenable && set_account_enabled(host, account_id, true).await.is_ok() {
                    record.auto_disabled_by_plugin = false;
                    record.auto_disabled_at_ms = None;
                } else if !need_reenable {
                    record.auto_disabled_by_plugin = false;
                    record.auto_disabled_at_ms = None;
                }
                let _ = self
                    .cas_update_record(host, account_id, now_ms, |rec| {
                        rec.rollover_if_needed(&self.config, now_ms);
                        rec.auto_disabled_by_plugin = record.auto_disabled_by_plugin;
                        rec.auto_disabled_at_ms = record.auto_disabled_at_ms;
                        Ok(true)
                    })
                    .await;
                report.auto_reset_accounts += 1;
                emit_log(
                    host,
                    "api_quota.scheduled_cycle_reset",
                    LogLevel::Info,
                    BTreeMap::from([("account_id".into(), json!(account_id))]),
                )
                .await;
                continue;
            }

            // 2. 检测原生账号菜单「启用 / 重置状态」联动
            if record.auto_disabled_by_plugin && account.enabled {
                let grace_elapsed = record
                    .auto_disabled_at_ms
                    .is_none_or(|ts| now_ms.saturating_sub(ts) >= NATIVE_REENABLE_GRACE_MS);
                if grace_elapsed {
                    if self.config.auto_reset_on_native_reenable {
                        self.reset_account_internal(
                            host,
                            account_id,
                            ResetReason::NativeReenable,
                            false,
                            now_ms,
                        )
                        .await?;
                        report.native_reenable_resets += 1;
                        emit_log(
                            host,
                            "api_quota.reset_by_native_reenable",
                            LogLevel::Info,
                            BTreeMap::from([
                                ("account_id".into(), json!(account_id)),
                                ("trigger".into(), json!("reconcile")),
                            ]),
                        )
                        .await;
                        continue;
                    } else {
                        let _ = self
                            .cas_update_record(host, account_id, now_ms, |rec| {
                                rec.auto_disabled_by_plugin = false;
                                rec.auto_disabled_at_ms = None;
                                Ok(true)
                            })
                            .await;
                    }
                }
            }

            // 3. 对账权威用量账本（跟进 running 列表 + 增量扫描新完成记录）
            let absorbed = self
                .reconcile_usage_for_account(host, account_id, now_ms)
                .await?;
            report.absorbed_records += absorbed;

            // 4. 补发原生停用（防止此前 observer 停用失败或通过后台对账新触顶）
            if let Some(latest) = self
                .load_api_record_cached(host, account_id, now_ms)
                .await?
                && latest.exceeded
                && self.config.auto_disable_on_limit
                && account.enabled
                && !latest.auto_disabled_by_plugin
                && self
                    .enforce_auto_disable_if_needed(host, &latest, now_ms)
                    .await
            {
                report.auto_disabled_accounts += 1;
            }
        }

        // 清理已删除账号的缓存条目
        if only_account_id.is_none() {
            let live_ids: BTreeSet<&str> = accounts.iter().map(|a| a.account_id.as_str()).collect();
            let mut cache = self.cache.write().await;
            cache.retain(|id, entry| {
                matches!(entry, AccountCacheEntry::NonApi { .. }) || live_ids.contains(id.as_str())
            });
        }

        Ok(report)
    }

    /// 构造管理页和 CLI 所需的完整 API 账号额度视图（同时处理原生重新启用与定时周期翻转）
    pub async fn get_overview(
        &self,
        host: &HostClient,
        provider_filter: Option<&str>,
    ) -> Result<OverviewResponse, PluginFault> {
        let now_ms = now_utc_ms();
        let accounts = list_api_accounts(host, provider_filter).await?;
        let mut views = Vec::with_capacity(accounts.len());
        let mut summary = OverviewSummary {
            total_api_accounts: accounts.len(),
            ..OverviewSummary::default()
        };

        for account in accounts {
            let mut record = match state_get(host, &account.account_id).await? {
                Some(raw) => {
                    let parsed = parse_state_record(&raw)?;
                    self.update_cache_api(&account.account_id, Some(parsed.clone()))
                        .await;
                    parsed
                }
                None => {
                    self.update_cache_api(&account.account_id, None).await;
                    AccountQuotaRecord::new_initial(
                        account.account_id.clone(),
                        &self.config,
                        now_ms,
                    )
                }
            };

            // 若在打开管理页时恰逢周期边界或原生重新启用，立即落库同步展示最新状态
            if record.rollover_if_needed(&self.config, now_ms) {
                let should_reenable = record.auto_disabled_by_plugin && !account.enabled;
                if should_reenable {
                    let _ = set_account_enabled(host, &account.account_id, true).await;
                }
                if let Ok(saved) = self
                    .cas_update_record(host, &account.account_id, now_ms, |rec| {
                        rec.rollover_if_needed(&self.config, now_ms);
                        rec.auto_disabled_by_plugin = false;
                        rec.auto_disabled_at_ms = None;
                        Ok(true)
                    })
                    .await
                {
                    record = saved;
                }
            } else if record.auto_disabled_by_plugin
                && account.enabled
                && self.config.auto_reset_on_native_reenable
                && record
                    .auto_disabled_at_ms
                    .is_none_or(|ts| now_ms.saturating_sub(ts) >= NATIVE_REENABLE_GRACE_MS)
                && let Ok(saved) = self
                    .reset_account_internal(
                        host,
                        &account.account_id,
                        ResetReason::NativeReenable,
                        false,
                        now_ms,
                    )
                    .await
            {
                record = saved;
            }

            let view = self.build_account_view(&account, &record, now_ms);
            if view.effective_policy.has_any_limit() {
                summary.enforced_accounts += 1;
            }
            match view.status {
                AccountQuotaStatus::Warning => summary.warning_accounts += 1,
                AccountQuotaStatus::Exceeded => summary.exceeded_accounts += 1,
                AccountQuotaStatus::Exempt => summary.exempt_accounts += 1,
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
            config: (*self.config).clone(),
            summary,
            accounts: views,
        })
    }

    /// 设置或修改指定 API 账号的额度策略，并立即重新评估是否触顶/恢复
    pub async fn update_policy(
        &self,
        host: &HostClient,
        input: UpdatePolicyInput,
    ) -> Result<AccountQuotaView, PluginFault> {
        let now_ms = now_utc_ms();
        let account = self.require_api_account(host, &input.account_id).await?;

        let custom_policy = match input.policy_mode {
            PolicyMode::Custom => {
                let max_cost_usd = match input.max_cost_usd.as_deref() {
                    Some(raw) if !raw.trim().is_empty() => {
                        let parsed = UsdNano::parse_decimal(raw).map_err(|e| {
                            PluginFault::new(
                                ErrorCode::InvalidInput,
                                format!("invalid maxCostUsd: {e}"),
                            )
                        })?;
                        (!parsed.is_zero()).then_some(parsed)
                    }
                    _ => None,
                };
                if let Some(sp) = input.stop_percent
                    && !(50..=100).contains(&sp)
                {
                    return Err(PluginFault::new(
                        ErrorCode::InvalidInput,
                        "stopPercent must be between 50 and 100",
                    ));
                }
                Some(CustomQuotaPolicy {
                    cycle: input.cycle.unwrap_or(self.config.default_cycle),
                    max_cost_usd,
                    max_total_tokens: input.max_total_tokens.filter(|&v| v > 0),
                    max_requests: input.max_requests.filter(|&v| v > 0),
                    stop_percent: input.stop_percent,
                })
            }
            PolicyMode::InheritDefault | PolicyMode::Exempt => None,
        };

        let mut record = self
            .cas_update_record(host, &account.account_id, now_ms, |rec| {
                let prev_cycle = rec.effective_policy(&self.config).cycle;
                rec.policy_mode = input.policy_mode;
                rec.custom_policy = custom_policy.clone();
                let new_cycle = rec.effective_policy(&self.config).cycle;
                if prev_cycle != new_cycle {
                    // 切换周期类型时对齐周期键（保留已用或按新日历边界切换）
                    let window = crate::cycle::current_cycle_window(
                        new_cycle,
                        now_ms,
                        self.config.timezone_offset_minutes,
                        rec.cycle_started_at_ms,
                    );
                    rec.cycle_key = window.cycle_key;
                }
                rec.recompute_exceeded(&self.config);
                rec.updated_at_ms = now_ms;
                Ok(true)
            })
            .await?;

        let mut effective_account = account;
        if record.exceeded && self.config.auto_disable_on_limit && effective_account.enabled {
            if self
                .enforce_auto_disable_if_needed(host, &record, now_ms)
                .await
            {
                effective_account.enabled = false;
                if let Some(latest) = self
                    .load_api_record_cached(host, &effective_account.account_id, now_ms)
                    .await?
                {
                    record = latest;
                }
            }
        } else if !record.exceeded && record.auto_disabled_by_plugin {
            // 调高限额或改为豁免后不再触顶，自动恢复此前由插件停用的账号
            if set_account_enabled(host, &effective_account.account_id, true)
                .await
                .is_ok()
            {
                effective_account.enabled = true;
                record = self
                    .cas_update_record(host, &effective_account.account_id, now_ms, |rec| {
                        rec.auto_disabled_by_plugin = false;
                        rec.auto_disabled_at_ms = None;
                        rec.updated_at_ms = now_ms;
                        Ok(true)
                    })
                    .await?;
            }
        }

        emit_log(
            host,
            "api_quota.policy_updated",
            LogLevel::Info,
            BTreeMap::from([
                ("account_id".into(), json!(effective_account.account_id)),
                ("policy_mode".into(), json!(record.policy_mode)),
                ("exceeded".into(), json!(record.exceeded)),
            ]),
        )
        .await;

        Ok(self.build_account_view(&effective_account, &record, now_ms))
    }

    /// 手动重置指定 API 账号额度（管理页或 CLI 调用）
    pub async fn reset_account(
        &self,
        host: &HostClient,
        account_id: &str,
        reason: ResetReason,
        reenable: bool,
    ) -> Result<AccountQuotaView, PluginFault> {
        let now_ms = now_utc_ms();
        let mut account = self.require_api_account(host, account_id).await?;
        let record = self
            .reset_account_internal(
                host,
                account_id,
                reason,
                reenable && !account.enabled,
                now_ms,
            )
            .await?;
        if reenable && !account.enabled {
            account.enabled = true;
        }
        emit_log(
            host,
            "api_quota.manual_reset",
            LogLevel::Info,
            BTreeMap::from([
                ("account_id".into(), json!(account_id)),
                ("reason".into(), json!(reason)),
                ("reenabled".into(), json!(reenable)),
            ]),
        )
        .await;
        Ok(self.build_account_view(&account, &record, now_ms))
    }

    /// 在管理页手动停用或启用指定 API 账号（不意外触发插件重置）
    pub async fn toggle_account_enabled(
        &self,
        host: &HostClient,
        account_id: &str,
        enabled: bool,
    ) -> Result<AccountQuotaView, PluginFault> {
        let now_ms = now_utc_ms();
        let mut account = self.require_api_account(host, account_id).await?;
        set_account_enabled(host, account_id, enabled).await?;
        account.enabled = enabled;
        let record = self
            .cas_update_record(host, account_id, now_ms, |rec| {
                // 管理员显式切换时清除插件自动停用标记，避免后续误判
                rec.auto_disabled_by_plugin = false;
                rec.auto_disabled_at_ms = None;
                rec.updated_at_ms = now_ms;
                Ok(true)
            })
            .await?;
        Ok(self.build_account_view(&account, &record, now_ms))
    }

    async fn reset_account_internal(
        &self,
        host: &HostClient,
        account_id: &str,
        reason: ResetReason,
        should_reenable_host: bool,
        now_ms: i64,
    ) -> Result<AccountQuotaRecord, PluginFault> {
        if should_reenable_host {
            set_account_enabled(host, account_id, true).await?;
        }
        self.cas_update_record(host, account_id, now_ms, |rec| {
            rec.reset_manual(&self.config, reason, now_ms);
            rec.auto_disabled_by_plugin = false;
            rec.auto_disabled_at_ms = None;
            Ok(true)
        })
        .await
    }

    async fn enforce_auto_disable_if_needed(
        &self,
        host: &HostClient,
        record: &AccountQuotaRecord,
        now_ms: i64,
    ) -> bool {
        if !record.exceeded || !self.config.auto_disable_on_limit || record.auto_disabled_by_plugin
        {
            return false;
        }
        match set_account_enabled(host, &record.account_id, false).await {
            Ok(()) => {
                let _ = self
                    .cas_update_record(host, &record.account_id, now_ms, |rec| {
                        if rec.exceeded {
                            rec.auto_disabled_by_plugin = true;
                            rec.auto_disabled_at_ms = Some(now_ms);
                            rec.updated_at_ms = now_ms;
                            Ok(true)
                        } else {
                            Ok(false)
                        }
                    })
                    .await;
                emit_log(
                    host,
                    "api_quota.account_auto_disabled",
                    LogLevel::Warn,
                    BTreeMap::from([
                        ("account_id".into(), json!(record.account_id)),
                        ("reasons".into(), json!(record.exceeded_reasons)),
                    ]),
                )
                .await;
                true
            }
            Err(_) => {
                emit_log(
                    host,
                    "api_quota.account_auto_disable_failed",
                    LogLevel::Error,
                    BTreeMap::from([("account_id".into(), json!(record.account_id))]),
                )
                .await;
                false
            }
        }
    }

    async fn reconcile_usage_for_account(
        &self,
        host: &HostClient,
        account_id: &str,
        now_ms: i64,
    ) -> Result<usize, PluginFault> {
        let Some(snapshot) = self
            .load_api_record_cached(host, account_id, now_ms)
            .await?
        else {
            return Ok(0);
        };

        // 1. 查询此前记录的运行中请求，把已终结的补入
        let mut resolved_running: Vec<(String, UsageRecordData)> = Vec::new();
        let mut missing_running: Vec<String> = Vec::new();
        for req_id in &snapshot.tracked_running_ids {
            match get_usage_record(host, req_id).await {
                Ok(Some(rec)) if rec.data.outcome != UsageOutcome::Running => {
                    resolved_running.push((rec.id, rec.data));
                }
                Ok(None) => missing_running.push(req_id.clone()),
                _ => {}
            }
        }

        // 2. 扫描 [reconciled_until_ms, now_ms) 的新增记录
        let scan_start = snapshot
            .reconciled_until_ms
            .max(snapshot.cycle_started_at_ms);
        let facts = scan_account_usage(host, account_id, scan_start, now_ms).await?;

        let safe_watermark_ceiling = now_ms.saturating_sub(WATERMARK_SAFETY_LAG_MS);
        let mut new_watermark = scan_start;
        let mut ids_at_new_watermark: Vec<String> = Vec::new();
        let mut newly_running: Vec<String> = Vec::new();
        let mut terminal_rows: Vec<(String, UsageRecordData)> = resolved_running;

        for fact in facts {
            if !fact.request_counted {
                continue;
            }
            let started_at = fact.data.started_at_ms;
            if fact.data.outcome == UsageOutcome::Running {
                if started_at <= safe_watermark_ceiling {
                    newly_running.push(fact.id);
                }
                continue;
            }
            if started_at <= safe_watermark_ceiling {
                if started_at > new_watermark {
                    new_watermark = started_at;
                    ids_at_new_watermark.clear();
                    ids_at_new_watermark.push(fact.id.clone());
                } else if started_at == new_watermark {
                    ids_at_new_watermark.push(fact.id.clone());
                }
            }
            terminal_rows.push((fact.id, fact.data));
        }

        if terminal_rows.is_empty()
            && missing_running.is_empty()
            && newly_running.is_empty()
            && new_watermark <= snapshot.reconciled_until_ms
        {
            return Ok(0);
        }

        let mut absorbed_count = 0_usize;
        self.cas_update_record(host, account_id, now_ms, |rec| {
            // 若并发发生了重置导致 cycle_started_at_ms 晚于本次扫描起点，放弃本次旧扫描
            if rec.cycle_started_at_ms > scan_start {
                return Ok(false);
            }
            let mut local_absorbed = 0_usize;
            for missing in &missing_running {
                rec.tracked_running_ids.retain(|id| id != missing);
            }
            for running_id in &newly_running {
                rec.add_tracked_running(running_id.clone());
            }
            for (req_id, data) in &terminal_rows {
                if let Some((
                    completed_at,
                    cost_usd,
                    total_tokens,
                    input_tokens,
                    output_tokens,
                    unknown_cost,
                )) = extract_record_data_usage(data, &self.config)
                    && rec.absorb_authoritative_record(
                        req_id,
                        completed_at,
                        cost_usd,
                        total_tokens,
                        input_tokens,
                        output_tokens,
                        unknown_cost,
                    )
                {
                    local_absorbed += 1;
                }
            }
            rec.advance_watermark(new_watermark, ids_at_new_watermark.clone());
            rec.recompute_exceeded(&self.config);
            rec.updated_at_ms = now_ms;
            absorbed_count = local_absorbed;
            Ok(true)
        })
        .await?;

        Ok(absorbed_count)
    }

    async fn require_api_account(
        &self,
        host: &HostClient,
        account_id: &str,
    ) -> Result<AuthRuntimeAccount, PluginFault> {
        let Some(account) = get_runtime_account(host, account_id).await? else {
            return Err(PluginFault::new(
                ErrorCode::Rejected,
                "account does not exist",
            ));
        };
        if account.authentication_kind != API_KEY_AUTH_KIND {
            return Err(PluginFault::new(
                ErrorCode::InvalidInput,
                "only api_key accounts are supported by this plugin",
            ));
        }
        Ok(account)
    }

    async fn is_api_account(
        &self,
        host: &HostClient,
        account_id: &str,
        now_ms: i64,
    ) -> Result<bool, PluginFault> {
        {
            let cache = self.cache.read().await;
            if let Some(entry) = cache.get(account_id) {
                match entry {
                    AccountCacheEntry::Api { .. } => return Ok(true),
                    AccountCacheEntry::NonApi { checked_at_ms }
                        if now_ms.saturating_sub(*checked_at_ms) < NON_API_CACHE_TTL_MS =>
                    {
                        return Ok(false);
                    }
                    AccountCacheEntry::NonApi { .. } => {}
                }
            }
        }

        let Some(account) = get_runtime_account(host, account_id).await? else {
            return Ok(false);
        };
        if account.authentication_kind != API_KEY_AUTH_KIND {
            self.cache.write().await.insert(
                account_id.to_owned(),
                AccountCacheEntry::NonApi {
                    checked_at_ms: now_ms,
                },
            );
            return Ok(false);
        }
        let existing = state_get(host, account_id).await?;
        let record = match existing {
            Some(raw) => Some(parse_state_record(&raw)?),
            None => None,
        };
        self.update_cache_api(account_id, record).await;
        Ok(true)
    }

    async fn load_api_record_cached(
        &self,
        host: &HostClient,
        account_id: &str,
        now_ms: i64,
    ) -> Result<Option<AccountQuotaRecord>, PluginFault> {
        {
            let cache = self.cache.read().await;
            if let Some(entry) = cache.get(account_id) {
                match entry {
                    AccountCacheEntry::NonApi { checked_at_ms }
                        if now_ms.saturating_sub(*checked_at_ms) < NON_API_CACHE_TTL_MS =>
                    {
                        return Ok(None);
                    }
                    AccountCacheEntry::Api { record } => return Ok(record.clone()),
                    AccountCacheEntry::NonApi { .. } => {}
                }
            }
        }

        let Some(account) = get_runtime_account(host, account_id).await? else {
            return Ok(None);
        };
        if account.authentication_kind != API_KEY_AUTH_KIND {
            self.cache.write().await.insert(
                account_id.to_owned(),
                AccountCacheEntry::NonApi {
                    checked_at_ms: now_ms,
                },
            );
            return Ok(None);
        }
        let existing = state_get(host, account_id).await?;
        let record = match existing {
            Some(raw) => Some(parse_state_record(&raw)?),
            None => None,
        };
        self.update_cache_api(account_id, record.clone()).await;
        Ok(record)
    }

    async fn update_cache_api(&self, account_id: &str, record: Option<AccountQuotaRecord>) {
        self.cache
            .write()
            .await
            .insert(account_id.to_owned(), AccountCacheEntry::Api { record });
    }

    /// 针对单个账号执行乐观锁 CAS 更新，冲突自动重读重试，保证高并发不丢计数
    async fn cas_update_record<F>(
        &self,
        host: &HostClient,
        account_id: &str,
        now_ms: i64,
        mut mutate: F,
    ) -> Result<AccountQuotaRecord, PluginFault>
    where
        F: FnMut(&mut AccountQuotaRecord) -> Result<bool, PluginFault>,
    {
        for _ in 0..MAX_CAS_ATTEMPTS {
            let current = state_get(host, account_id).await?;
            let (mut record, expected_version) = match current {
                Some(raw) => (parse_state_record(&raw)?, Some(raw.version)),
                None => (
                    AccountQuotaRecord::new_initial(account_id.to_owned(), &self.config, now_ms),
                    None,
                ),
            };
            let dirty = mutate(&mut record)?;
            if !dirty {
                self.update_cache_api(account_id, Some(record.clone()))
                    .await;
                return Ok(record);
            }
            let encoded = serde_json::to_value(&record).map_err(|_| {
                PluginFault::new(ErrorCode::Fault, "failed to encode account quota state")
            })?;
            match state_put(host, account_id, encoded, expected_version).await {
                Ok(_new_version) => {
                    self.update_cache_api(account_id, Some(record.clone()))
                        .await;
                    return Ok(record);
                }
                Err(fault) if fault.code == ErrorCode::Conflict => continue,
                Err(err) => return Err(err),
            }
        }
        Err(PluginFault::new(
            ErrorCode::Conflict,
            "state update conflicted repeatedly; please retry",
        ))
    }

    fn build_account_view(
        &self,
        account: &AuthRuntimeAccount,
        record: &AccountQuotaRecord,
        now_ms: i64,
    ) -> AccountQuotaView {
        let policy = record.effective_policy(&self.config);
        let window = record.current_window(&self.config, now_ms);
        let usage = record.effective_usage();
        let eval = record.evaluate(&self.config);
        let status = if policy.mode == PolicyMode::Exempt {
            AccountQuotaStatus::Exempt
        } else if !policy.has_any_limit() {
            AccountQuotaStatus::Unlimited
        } else if eval.exceeded {
            AccountQuotaStatus::Exceeded
        } else if eval.warning {
            AccountQuotaStatus::Warning
        } else {
            AccountQuotaStatus::Normal
        };

        AccountQuotaView {
            account_id: account.account_id.clone(),
            provider_id: account.provider_id.clone(),
            name: account.name.clone(),
            email: account.email.clone(),
            enabled: account.enabled,
            credential_state: account.credential_state.clone(),
            policy_mode: record.policy_mode,
            custom_policy: record.custom_policy.clone(),
            effective_policy: policy,
            cycle_key: record.cycle_key.clone(),
            cycle_started_at_ms: record.cycle_started_at_ms,
            next_reset_at_ms: window.next_reset_at_ms,
            last_reset_at_ms: record.last_reset_at_ms,
            last_reset_reason: record.last_reset_reason,
            reset_count: record.reset_count,
            used_cost_usd: usage.cost_usd.to_decimal_string(),
            used_total_tokens: usage.total_tokens,
            used_input_tokens: usage.input_tokens,
            used_output_tokens: usage.output_tokens,
            used_requests: usage.requests,
            unknown_cost_requests: usage.unknown_cost_requests,
            status,
            exceeded: eval.exceeded,
            exceeded_reasons: record.exceeded_reasons.clone(),
            auto_disabled_by_plugin: record.auto_disabled_by_plugin,
            auto_disabled_at_ms: record.auto_disabled_at_ms,
            reconciled_until_ms: record.reconciled_until_ms,
            updated_at_ms: record.updated_at_ms,
        }
    }
}

fn parse_state_record(
    raw: &gateway_plugin_sdk::call::host::StateRecord,
) -> Result<AccountQuotaRecord, PluginFault> {
    serde_json::from_value(raw.value.clone())
        .map_err(|_| PluginFault::new(ErrorCode::Fault, "corrupted account quota state record"))
}

fn extract_observer_usage(
    done: &RequestCompleted,
    config: &PluginConfig,
) -> Option<PendingUsageEvent> {
    let input_tokens = done.usage.input_tokens.unwrap_or(0);
    let output_tokens = done.usage.output_tokens.unwrap_or(0);
    let total_tokens = done
        .usage
        .total_tokens
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));

    let (known_amount, currency) = match done.usage.cost.as_ref() {
        Some(cost) if cost.status == RequestCostStatus::Known => {
            cost.total.as_ref().map_or((None, None), |m| {
                (Some(m.amount.as_str()), Some(m.currency.as_str()))
            })
        }
        _ => (None, None),
    };
    let (cost_usd, unknown_cost) = resolve_cost_usd(known_amount, currency, total_tokens, config);

    let has_usage = total_tokens > 0 || !cost_usd.is_zero();
    if done.terminal.outcome != RequestOutcome::Succeeded && !has_usage {
        return None;
    }

    let completed_at_ms = i64::try_from(done.completed_at_ms).unwrap_or(i64::MAX);
    Some(PendingUsageEvent {
        request_id: done.request_id.clone(),
        completed_at_ms,
        cost_usd,
        total_tokens,
        input_tokens,
        output_tokens,
        unknown_cost,
    })
}

fn extract_record_data_usage(
    data: &UsageRecordData,
    config: &PluginConfig,
) -> Option<(i64, UsdNano, u64, u64, u64, bool)> {
    let input_tokens = data.tokens.input_tokens.map_or(0, |c| c.get());
    let output_tokens = data.tokens.output_tokens.map_or(0, |c| c.get());
    let total_tokens = data
        .tokens
        .total_tokens
        .map_or_else(|| input_tokens.saturating_add(output_tokens), |c| c.get());

    let (known_amount, currency) = match &data.cost {
        UsageCost::Known {
            amount, currency, ..
        } => (Some(amount.as_str()), Some(currency.as_str())),
        UsageCost::Unavailable => (None, None),
    };
    let (cost_usd, unknown_cost) = resolve_cost_usd(known_amount, currency, total_tokens, config);

    let has_usage = total_tokens > 0 || !cost_usd.is_zero();
    if data.outcome != UsageOutcome::Succeeded && !has_usage {
        return None;
    }

    let completed_at_ms = data.completed_at_ms.unwrap_or(data.started_at_ms);
    Some((
        completed_at_ms,
        cost_usd,
        total_tokens,
        input_tokens,
        output_tokens,
        unknown_cost,
    ))
}

#[must_use]
pub fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
