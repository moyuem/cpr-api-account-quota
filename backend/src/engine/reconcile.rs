//! 对账入口（维护任务每轮完成后约 30 秒调用一次，也可由管理页 / CLI 触发）。
//!
//! 1. 加载全部 API 账号缓存（首轮完成后标记预热，调度器从此不再发起回调）
//! 2. 落库到期的周期翻转
//! 3. 补漏扫描宿主权威用量：水位在近 1 小时内的账号共用一次全量扫描，落后账号单独扫描
//! 4. 统一执行原生启停转换
//! 5. 有限次数、有时限地探测到期的上游余额与倍率
//!
//! 每个账号的失败相互隔离：记日志并计入报告，不中断整轮。

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host::{AuthRuntimeAccount, LogLevel},
        services::usage::{UsageOutcome, UsageRecordData, UsageRecordFact},
    },
    client::HostClient,
};
use serde::Serialize;
use serde_json::json;

use super::{QuotaEngine, fields, is_api_account, now_utc_ms};
use crate::{
    cycle::MS_PER_MINUTE,
    evaluate::{current_usage, due_rollover},
    host_api::{emit_log, get_runtime_account, get_usage_record, list_accounts, scan_usage},
    ledger::{ScannedRecord, apply_scan, usage_from_record},
    model::{LedgerRecord, ProbeAnchor, ProbeRecord},
    store::Slot,
    transitions::EnforcementAction,
    upstream_probe::{error_snapshot, probe_upstream_account},
};

/// 水位在该窗口内的账号共用一次全量扫描；更落后的账号（如新建账本、迁移后重建）单独扫描
const SHARED_SCAN_WINDOW_MS: i64 = 3_600_000;
/// 推进水位时为尚未落盘的在途请求预留的缓冲
const WATERMARK_SAFETY_LAG_MS: i64 = 3_000;
/// 空闲账号（本轮没有新记录）至少推进这么多才写账本，避免每轮写库，同时让水位保持在共享扫描窗口内
const MIN_IDLE_WATERMARK_ADVANCE_MS: i64 = 600_000;
/// 每轮最多探测的账号数，避免慢上游拖住整轮对账
const MAX_PROBES_PER_ROUND: usize = 3;
/// 单个账号一次探测（含多个上游请求）的总时限
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(40);
/// 剩余预算低于「探测时限 + 余量」时停止本轮探测
const PROBE_BUDGET_MARGIN: Duration = Duration::from_secs(10);
/// 剩余预算低于该值时不再发起落后账号的单独扫描，保证启停转换阶段有时间执行
const LAGGING_SCAN_BUDGET_FLOOR: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub struct ReconcileOptions {
    /// 是否执行到期的上游探测
    pub include_probes: bool,
    /// 全量对账正在进行时是否等待；`false` 时立即返回冲突
    pub wait_for_lock: bool,
}

impl ReconcileOptions {
    pub const MAINTENANCE: Self = Self {
        include_probes: true,
        wait_for_lock: true,
    };
    pub const ON_DEMAND: Self = Self {
        include_probes: false,
        wait_for_lock: false,
    };
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub checked_accounts: usize,
    pub absorbed_records: usize,
    pub auto_reset_accounts: usize,
    pub native_reenable_resets: usize,
    pub native_overrides: usize,
    pub auto_disabled_accounts: usize,
    pub reenabled_accounts: usize,
    pub probed_accounts: usize,
    pub skipped_probes: usize,
    pub failed_accounts: usize,
}

struct RoundState {
    report: SyncReport,
    failed: BTreeSet<String>,
}

type Tracked<'a> = Vec<(&'a AuthRuntimeAccount, Arc<Slot>)>;

impl QuotaEngine {
    /// 全量对账
    pub async fn handle_reconcile(
        &self,
        host: &HostClient,
        options: ReconcileOptions,
    ) -> Result<SyncReport, PluginFault> {
        let _round = if options.wait_for_lock {
            self.reconcile_lock.lock().await
        } else {
            self.reconcile_lock
                .try_lock()
                .map_err(|_| PluginFault::new(ErrorCode::Conflict, "对账正在进行中，请稍后再试"))?
        };
        let now_ms = now_utc_ms();
        let accounts = list_accounts(host, None).await?;
        let live_ids: HashSet<&str> = accounts.iter().map(|a| a.account_id.as_str()).collect();
        self.store().retain(&live_ids);

        let mut round = RoundState {
            report: SyncReport::default(),
            failed: BTreeSet::new(),
        };
        let mut tracked: Tracked<'_> = Vec::new();
        for account in accounts.iter().filter(|a| is_api_account(a)) {
            match self.store().ensure_loaded(host, &account.account_id).await {
                Ok(slot) => {
                    if slot.read(|e| e.policy().is_some()) {
                        tracked.push((account, slot));
                    }
                }
                Err(fault) => {
                    self.record_failure(host, &mut round, &account.account_id, "load", &fault)
                        .await;
                }
            }
        }
        // 全部账号加载成功才视为预热完成；否则调度器继续对未加载账号做有界加载，而不是直接放行
        if round.failed.is_empty() {
            self.store().mark_warmed();
        }
        round.report.checked_accounts = tracked.len();

        self.rollover_all(host, &tracked, now_ms, &mut round).await;
        self.reconcile_usage(host, &tracked, now_ms, &mut round)
            .await;
        self.enforce_all(host, &tracked, now_ms, &mut round).await;
        if options.include_probes {
            self.probe_due(host, &tracked, &mut round).await;
        }

        round.report.failed_accounts = round.failed.len();
        Ok(round.report)
    }

    /// 单账号同步（管理页 / CLI）：不占用全量对账锁，只串行化该账号
    pub async fn reconcile_account(
        &self,
        host: &HostClient,
        account_id: &str,
    ) -> Result<SyncReport, PluginFault> {
        let account = self.require_api_account(host, account_id).await?;
        let slot = self.store().ensure_loaded(host, account_id).await?;
        let mut round = RoundState {
            report: SyncReport::default(),
            failed: BTreeSet::new(),
        };
        if slot.read(|e| e.policy().is_none()) {
            return Ok(round.report);
        }
        let now_ms = now_utc_ms();
        let tracked: Tracked<'_> = vec![(&account, slot)];
        round.report.checked_accounts = 1;
        self.rollover_all(host, &tracked, now_ms, &mut round).await;
        self.reconcile_usage(host, &tracked, now_ms, &mut round)
            .await;
        self.enforce_all(host, &tracked, now_ms, &mut round).await;
        if let Some(fault_account) = round.failed.iter().next() {
            return Err(PluginFault::new(
                ErrorCode::Fault,
                format!("account {fault_account} reconcile failed"),
            ));
        }
        Ok(round.report)
    }

    async fn rollover_all(
        &self,
        host: &HostClient,
        tracked: &Tracked<'_>,
        now_ms: i64,
        round: &mut RoundState,
    ) {
        for (account, slot) in tracked {
            let guard = slot.lock().await;
            match self.persist_rollover(host, slot, &guard, now_ms).await {
                Ok(true) => round.report.auto_reset_accounts += 1,
                Ok(false) => {}
                Err(fault) => {
                    drop(guard);
                    self.record_failure(host, round, &account.account_id, "rollover", &fault)
                        .await;
                }
            }
        }
    }

    async fn reconcile_usage(
        &self,
        host: &HostClient,
        tracked: &Tracked<'_>,
        now_ms: i64,
        round: &mut RoundState,
    ) {
        let starts: Vec<(usize, i64)> = tracked
            .iter()
            .enumerate()
            .filter_map(|(index, (_, slot))| {
                slot.read(|e| {
                    let policy = e.policy()?;
                    Some(e.current_ledger(now_ms)?.scan_start(&policy.cycle))
                })
                .map(|start| (index, start))
            })
            .collect();
        let shared_floor = now_ms.saturating_sub(SHARED_SCAN_WINDOW_MS);
        let (shared, lagging): (Vec<_>, Vec<_>) = starts
            .into_iter()
            .partition(|(_, start)| *start >= shared_floor);

        // 近期账号共用一次全量扫描，流式按账号分组
        if let Some(min_start) = shared.iter().map(|(_, s)| *s).min() {
            let wanted: HashSet<&str> = shared
                .iter()
                .map(|(i, _)| tracked[*i].0.account_id.as_str())
                .collect();
            let mut grouped: HashMap<String, Vec<UsageRecordFact>> = HashMap::new();
            let scanned = scan_usage(host, None, min_start, now_ms, |fact| {
                if !fact.request_counted {
                    return;
                }
                if let Some(account) = fact.data.account_ref.as_deref()
                    && wanted.contains(account)
                {
                    grouped.entry(account.to_owned()).or_default().push(fact);
                }
            })
            .await;
            match scanned {
                Ok(()) => {
                    for (index, _) in &shared {
                        let (account, slot) = &tracked[*index];
                        let facts = grouped.remove(&account.account_id).unwrap_or_default();
                        self.apply_usage(host, account, slot, facts, now_ms, round)
                            .await;
                    }
                }
                Err(fault) => {
                    for (index, _) in &shared {
                        let account_id = tracked[*index].0.account_id.clone();
                        self.record_failure(host, round, &account_id, "scan", &fault)
                            .await;
                    }
                }
            }
        }

        // 落后账号单独扫描，避免把整个实例的长历史拉进一次扫描；剩余预算不足时留到下一轮
        for (index, start) in lagging {
            let (account, slot) = &tracked[index];
            if host
                .remaining_budget()
                .is_some_and(|left| left < LAGGING_SCAN_BUDGET_FLOOR)
            {
                let fault = PluginFault::new(ErrorCode::Timeout, "reconcile budget exhausted");
                self.record_failure(host, round, &account.account_id, "scan_deferred", &fault)
                    .await;
                continue;
            }
            let mut facts = Vec::new();
            let scanned = scan_usage(host, Some(&account.account_id), start, now_ms, |fact| {
                if fact.request_counted {
                    facts.push(fact);
                }
            })
            .await;
            match scanned {
                Ok(()) => {
                    self.apply_usage(host, account, slot, facts, now_ms, round)
                        .await;
                }
                Err(fault) => {
                    self.record_failure(host, round, &account.account_id, "scan", &fault)
                        .await;
                }
            }
        }
    }

    async fn apply_usage(
        &self,
        host: &HostClient,
        account: &AuthRuntimeAccount,
        slot: &Slot,
        facts: Vec<UsageRecordFact>,
        scan_now_ms: i64,
        round: &mut RoundState,
    ) {
        match self.apply_usage_inner(host, slot, facts, scan_now_ms).await {
            Ok(absorbed) => round.report.absorbed_records += absorbed,
            Err(fault) => {
                self.record_failure(host, round, &account.account_id, "absorb", &fault)
                    .await;
            }
        }
    }

    async fn apply_usage_inner(
        &self,
        host: &HostClient,
        slot: &Slot,
        facts: Vec<UsageRecordFact>,
        scan_now_ms: i64,
    ) -> Result<usize, PluginFault> {
        let guard = slot.lock().await;
        let Some((policy, base, stored_current)) = slot.read(|e| {
            let policy = e.policy()?.clone();
            let base = e.current_ledger(scan_now_ms)?;
            Some((policy, base, e.usage_trusted()))
        }) else {
            return Ok(0);
        };

        // 跟进此前处于 Running 的请求
        let mut resolved = Vec::new();
        let mut missing_running = Vec::new();
        for request_id in &base.tracked_running_ids {
            match get_usage_record(host, request_id).await {
                Ok(Some(record)) if record.data.outcome != UsageOutcome::Running => {
                    resolved.push(self.scanned(&record.id, &record.data));
                }
                Ok(None) => missing_running.push(request_id.clone()),
                _ => {}
            }
        }
        let facts = facts
            .iter()
            .map(|fact| self.scanned(&fact.id, &fact.data))
            .collect();

        let mut next = base.clone();
        let outcome = apply_scan(
            &mut next,
            &policy.cycle,
            resolved,
            &missing_running,
            facts,
            scan_now_ms.saturating_sub(WATERMARK_SAFETY_LAG_MS),
            MIN_IDLE_WATERMARK_ADVANCE_MS,
        );
        // 账本尚未落库（新周期、迁移后首轮）时也写入，标记本周期用量已完成首次权威对账
        if outcome.changed || !stored_current {
            next.updated_at_ms = scan_now_ms;
            let fresh = || LedgerRecord::fresh(&policy.account_id, &policy.cycle, scan_now_ms);
            self.store()
                .mutate::<LedgerRecord>(host, slot, &guard, fresh, |stored| {
                    let current = if stored.cycle_key == policy.cycle.cycle_key {
                        stored.clone()
                    } else {
                        fresh()
                    };
                    if current != base {
                        return Err(PluginFault::new(
                            ErrorCode::Conflict,
                            "ledger changed during reconcile; retry next round",
                        ));
                    }
                    stored.clone_from(&next);
                    Ok(true)
                })
                .await?;
        }
        slot.update(|e| {
            for request_id in &outcome.settled_ids {
                e.live.mark_absorbed(request_id);
            }
            e.live.prune(&next);
        });
        Ok(outcome.absorbed)
    }

    fn scanned(&self, request_id: &str, data: &UsageRecordData) -> ScannedRecord {
        let running = data.outcome == UsageOutcome::Running;
        ScannedRecord {
            id: request_id.to_owned(),
            started_at_ms: data.started_at_ms,
            running,
            usage: if running {
                None
            } else {
                usage_from_record(request_id, data, self.config())
            },
        }
    }

    async fn enforce_all(
        &self,
        host: &HostClient,
        tracked: &Tracked<'_>,
        now_ms: i64,
        round: &mut RoundState,
    ) {
        for (account, slot) in tracked {
            // 本轮加载/翻转/对账失败的账号用量不可信，跳过启停转换，避免误恢复触顶账号
            if round.failed.contains(&account.account_id) {
                continue;
            }
            self.enforce_one(host, account, slot, Some(account.enabled), now_ms, round)
                .await;
        }
    }

    async fn enforce_one(
        &self,
        host: &HostClient,
        account: &AuthRuntimeAccount,
        slot: &Slot,
        known_enabled: Option<bool>,
        now_ms: i64,
        round: &mut RoundState,
    ) {
        let guard = slot.lock().await;
        let result = self
            .enforce(host, slot, &guard, known_enabled, now_ms)
            .await;
        drop(guard);
        match result {
            Ok(outcome) if outcome.applied => match outcome.action {
                Some(EnforcementAction::Disable) => round.report.auto_disabled_accounts += 1,
                Some(EnforcementAction::ReEnable) => round.report.reenabled_accounts += 1,
                Some(EnforcementAction::NativeReenableReset) => {
                    round.report.native_reenable_resets += 1;
                }
                Some(EnforcementAction::NativeReenableAcknowledge) => {
                    round.report.native_overrides += 1;
                }
                _ => {}
            },
            Ok(_) => {}
            Err(fault) => {
                self.record_failure(host, round, &account.account_id, "enforce", &fault)
                    .await;
            }
        }
    }

    async fn probe_due(&self, host: &HostClient, tracked: &Tracked<'_>, round: &mut RoundState) {
        let now_ms = now_utc_ms();
        let mut due: Vec<(&AuthRuntimeAccount, &Arc<Slot>, i64)> = tracked
            .iter()
            .filter_map(|(account, slot)| {
                slot.read(|e| {
                    let policy = e.policy()?;
                    if !policy.probe_config.wants_probe() {
                        return None;
                    }
                    let last = e.probe().map_or(i64::MIN, |p| p.snapshot.probed_at_ms);
                    let interval = i64::from(
                        policy
                            .probe_config
                            .interval_minutes
                            .unwrap_or(self.config().upstream_probe_interval_minutes)
                            .clamp(5, 1440),
                    ) * MS_PER_MINUTE;
                    (now_ms.saturating_sub(last) >= interval).then_some(last)
                })
                .map(|last| (*account, slot, last))
            })
            .collect();
        due.sort_by_key(|(_, _, last)| *last);

        for (index, (account, slot, _)) in due.iter().enumerate() {
            let budget_low = host
                .remaining_budget()
                .is_some_and(|left| left < PROBE_TIMEOUT + PROBE_BUDGET_MARGIN);
            if index >= MAX_PROBES_PER_ROUND || budget_low {
                round.report.skipped_probes += due.len() - index;
                break;
            }
            match self.probe_and_store(host, account, slot).await {
                Ok(_) => {
                    round.report.probed_accounts += 1;
                    // 若该账号开启了倍率自动调限且本轮用量可信，立即复核启停状态（避免等到下一轮 30 秒）
                    let auto_ratio = slot.read(|e| {
                        e.policy()
                            .is_some_and(|p| p.probe_config.auto_adjust_limit_by_ratio)
                    });
                    if auto_ratio && !round.failed.contains(&account.account_id) {
                        self.enforce_one(host, account, slot, None, now_utc_ms(), round)
                            .await;
                    }
                }
                Err(fault) => {
                    self.record_failure(host, round, &account.account_id, "probe", &fault)
                        .await;
                }
            }
        }
    }

    /// 探测上游（不持有写锁，带总时限），再持锁写入探测记录
    pub(crate) async fn probe_and_store(
        &self,
        host: &HostClient,
        account: &AuthRuntimeAccount,
        slot: &Slot,
    ) -> Result<ProbeRecord, PluginFault> {
        let probe_config = slot.read(|e| {
            e.policy()
                .map(|p| p.probe_config.clone())
                .unwrap_or_default()
        });
        let started_ms = now_utc_ms();
        let snapshot = match tokio::time::timeout(
            PROBE_TIMEOUT,
            probe_upstream_account(
                host,
                &account.account_id,
                account.enabled,
                &probe_config,
                started_ms,
            ),
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(_) => error_snapshot(started_ms, "上游探测超时，已在本轮跳过"),
        };

        let guard = slot.lock().await;
        let stored_at_ms = now_utc_ms();
        let (previous, anchor) = slot.read(|e| {
            let prev = e.probe().cloned();
            let anchor = e.policy().and_then(|p| {
                if due_rollover(p, self.config(), stored_at_ms).is_some() {
                    None
                } else {
                    let usage = current_usage(&e.view());
                    Some((
                        p.cycle.cycle_key.clone(),
                        usage.amount,
                        usage.unknown_cost_requests,
                    ))
                }
            });
            (prev, anchor)
        });
        let anchor_ref = anchor.as_ref().map(|(k, u, unk)| ProbeAnchor {
            cycle_key: k.as_str(),
            usage_amount: *u,
            unknown_cost_requests: *unk,
        });
        let record = ProbeRecord::from_snapshot(
            account.account_id.clone(),
            snapshot,
            anchor_ref,
            previous.as_ref(),
        );
        let stored = self
            .store()
            .mutate::<ProbeRecord>(
                host,
                slot,
                &guard,
                || record.clone(),
                |r| {
                    r.clone_from(&record);
                    Ok(true)
                },
            )
            .await?;
        drop(guard);
        emit_log(
            host,
            "api_quota.upstream_probed",
            LogLevel::Info,
            fields([
                ("account_id", json!(account.account_id)),
                ("status", json!(stored.snapshot.status)),
                ("vendor", json!(stored.snapshot.detected_vendor)),
                ("detected_ratio", json!(stored.snapshot.detected_ratio)),
            ]),
        )
        .await;
        Ok(stored)
    }

    pub(crate) async fn require_api_account(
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
        if !is_api_account(&account) {
            return Err(PluginFault::new(
                ErrorCode::InvalidInput,
                "only api_key accounts are supported by this plugin",
            ));
        }
        Ok(account)
    }

    async fn record_failure(
        &self,
        host: &HostClient,
        round: &mut RoundState,
        account_id: &str,
        stage: &str,
        fault: &PluginFault,
    ) {
        round.failed.insert(account_id.to_owned());
        emit_log(
            host,
            "api_quota.reconcile_account_failed",
            LogLevel::Warn,
            fields([
                ("account_id", json!(account_id)),
                ("stage", json!(stage)),
                ("code", json!(fault.code)),
            ]),
        )
        .await;
    }
}
