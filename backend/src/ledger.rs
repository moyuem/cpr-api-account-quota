//! 用量账本的纯逻辑：权威记录吸收、水位推进与进程内实时增量（不含任何宿主 I/O）

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use gateway_plugin_sdk::call::{
    observation::{RequestCompleted, RequestCostStatus, RequestOutcome},
    services::usage::{UsageCost, UsageOutcome, UsageRecordData},
};

use crate::{
    config::{PluginConfig, UnknownCostMode},
    model::{
        CycleState, LEDGER_SCHEMA_VERSION, LedgerRecord, MAX_TRACKED_RUNNING_IDS,
        MAX_WATERMARK_IDS, PendingUsageEvent, UsageTotals,
    },
    money::AmountNano,
};

/// 进程内实时增量的事件上限；超出后折叠到 overflow 汇总，直至对账水位越过
pub const MAX_LIVE_EVENTS: usize = 4096;
/// 进程内「最近已吸收请求 ID」的上限，用于丢弃晚到的 observer 事件
pub const MAX_RECENT_ABSORBED_IDS: usize = 1024;

impl LedgerRecord {
    /// 为指定周期创建空账本，水位从周期起点开始
    #[must_use]
    pub fn fresh(account_id: &str, cycle: &CycleState, now_ms: i64) -> Self {
        Self {
            schema: LEDGER_SCHEMA_VERSION,
            account_id: account_id.to_owned(),
            cycle_key: cycle.cycle_key.clone(),
            reconciled_until_ms: cycle.started_at_ms,
            reconciled_ids_at_watermark: Vec::new(),
            tracked_running_ids: Vec::new(),
            durable: UsageTotals::default(),
            updated_at_ms: now_ms,
        }
    }

    /// 下一次增量扫描的起点（请求开始时间，UTC 毫秒）
    #[must_use]
    pub fn scan_start(&self, cycle: &CycleState) -> i64 {
        self.reconciled_until_ms.max(cycle.started_at_ms)
    }

    fn is_tracked_running(&self, request_id: &str) -> bool {
        self.tracked_running_ids.iter().any(|id| id == request_id)
    }

    /// 吸收一条已终结的权威记录；已在水位 ID 集合中的记录不重复计入
    pub fn absorb(&mut self, event: &PendingUsageEvent, cycle_started_at_ms: i64) -> bool {
        self.tracked_running_ids
            .retain(|id| id != &event.request_id);
        if event.completed_at_ms < cycle_started_at_ms
            || self
                .reconciled_ids_at_watermark
                .iter()
                .any(|id| id == &event.request_id)
        {
            return false;
        }
        self.durable.add_event(event);
        true
    }
}

/// 一条扫描或跟进得到的权威记录（已提取用量）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedRecord {
    pub id: String,
    pub started_at_ms: i64,
    pub running: bool,
    /// 终态记录的用量；失败且无用量的请求为 `None`
    pub usage: Option<PendingUsageEvent>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    /// 计入账本的记录数
    pub absorbed: usize,
    /// 已被账本结清（计入或确认无需计入）的请求 ID，实时增量据此移除
    pub settled_ids: Vec<String>,
    pub changed: bool,
}

/// 把一轮完整扫描 `[scan_start, now)` 的结果应用到账本。
///
/// 水位不变式：开始时间不晚于水位的记录要么已计入、要么在跟踪列表中，因此下一轮从水位起扫描不会重复计入。
/// - 只处理开始时间 ≤ `ceiling` 的记录，更晚的留到下一轮（期间由实时增量覆盖）；
/// - 跟踪列表已满时不淘汰旧 ID，而是把水位压在第一个无法跟踪的运行中请求之前；
/// - 同一毫秒的记录超过 [`MAX_WATERMARK_IDS`] 时水位后退 1 毫秒，不截断 ID 集合；
/// - 没有任何新记录时，水位推进不足 `min_idle_advance_ms` 则不改账本，避免空闲账号频繁写库。
pub fn apply_scan(
    ledger: &mut LedgerRecord,
    cycle: &CycleState,
    resolved: Vec<ScannedRecord>,
    missing_running: &[String],
    facts: Vec<ScannedRecord>,
    ceiling: i64,
    min_idle_advance_ms: i64,
) -> ScanOutcome {
    let before = ledger.clone();
    let scan_start = ledger.scan_start(cycle);
    let old_watermark = ledger.reconciled_until_ms;

    let mut terminal: BTreeMap<String, ScannedRecord> = resolved
        .into_iter()
        .filter(|r| !r.running)
        .map(|r| (r.id.clone(), r))
        .collect();
    let mut running: Vec<ScannedRecord> = Vec::new();
    for fact in facts {
        if fact.started_at_ms < scan_start || fact.started_at_ms > ceiling {
            continue;
        }
        if fact.running {
            running.push(fact);
        } else {
            terminal.insert(fact.id.clone(), fact);
        }
    }
    running.retain(|r| !terminal.contains_key(&r.id));
    running.sort_by(|a, b| (a.started_at_ms, &a.id).cmp(&(b.started_at_ms, &b.id)));

    ledger
        .tracked_running_ids
        .retain(|id| !missing_running.contains(id) && !terminal.contains_key(id));
    let mut limit = ceiling;
    for record in running {
        if ledger.is_tracked_running(&record.id) {
            continue;
        }
        if ledger.tracked_running_ids.len() < MAX_TRACKED_RUNNING_IDS {
            ledger.tracked_running_ids.push(record.id);
        } else {
            limit = limit.min(record.started_at_ms.saturating_sub(1));
            break;
        }
    }

    let mut watermark = limit.max(old_watermark);
    let mut ids_at_watermark: Vec<String> = terminal
        .values()
        .filter(|r| r.started_at_ms == watermark)
        .map(|r| r.id.clone())
        .collect();
    if watermark > old_watermark && ids_at_watermark.len() > MAX_WATERMARK_IDS {
        watermark -= 1;
        ids_at_watermark.clear();
    }
    let tracked_changed = ledger.tracked_running_ids != before.tracked_running_ids;
    if terminal.is_empty()
        && !tracked_changed
        && watermark.saturating_sub(old_watermark) < min_idle_advance_ms
    {
        watermark = old_watermark;
        ids_at_watermark.clear();
    }

    let mut outcome = ScanOutcome::default();
    for (id, record) in terminal {
        // 水位之后的终态记录会在下一轮被重新扫描，本轮不计入
        if record.started_at_ms > watermark && record.started_at_ms >= scan_start {
            continue;
        }
        if let Some(event) = &record.usage
            && ledger.absorb(event, cycle.started_at_ms)
        {
            outcome.absorbed += 1;
        }
        outcome.settled_ids.push(id);
    }

    if watermark > old_watermark {
        ledger.reconciled_until_ms = watermark;
        ledger.reconciled_ids_at_watermark = ids_at_watermark;
    } else if watermark == old_watermark && !ids_at_watermark.is_empty() {
        let mut merged: BTreeSet<String> = ledger.reconciled_ids_at_watermark.drain(..).collect();
        merged.extend(ids_at_watermark);
        // 同一毫秒的迟到记录极少；超出上限的部分只能截断（可能导致极端情况下的重复计入）
        ledger.reconciled_ids_at_watermark = merged.into_iter().take(MAX_WATERMARK_IDS).collect();
    }
    outcome.changed = *ledger != before;
    outcome
}

/// 进程内实时增量：observer 事件只记在这里，不逐条写库
#[derive(Debug, Clone, Default)]
pub struct LiveDelta {
    events: Vec<PendingUsageEvent>,
    overflow: UsageTotals,
    overflow_max_completed_at_ms: i64,
    recent_absorbed: VecDeque<String>,
}

impl LiveDelta {
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.overflow.requests == 0
    }

    /// 接收 observer 事件；按请求 ID、水位与最近吸收集合去重
    pub fn accept(
        &mut self,
        event: PendingUsageEvent,
        ledger: &LedgerRecord,
        cycle_started_at_ms: i64,
    ) -> bool {
        if event.completed_at_ms < cycle_started_at_ms
            || self
                .recent_absorbed
                .iter()
                .any(|id| id == &event.request_id)
            || ledger
                .reconciled_ids_at_watermark
                .iter()
                .any(|id| id == &event.request_id)
            || self
                .events
                .iter()
                .any(|existing| existing.request_id == event.request_id)
        {
            return false;
        }
        if event.completed_at_ms < ledger.reconciled_until_ms
            && !ledger.is_tracked_running(&event.request_id)
        {
            return false;
        }
        if self.events.len() >= MAX_LIVE_EVENTS {
            let oldest = self.events.remove(0);
            self.overflow.add_event(&oldest);
            self.overflow_max_completed_at_ms = self
                .overflow_max_completed_at_ms
                .max(oldest.completed_at_ms);
        }
        self.events.push(event);
        true
    }

    /// 记录某个请求已被权威账本吸收（或确认无需计入），并移除对应的实时事件
    pub fn mark_absorbed(&mut self, request_id: &str) {
        self.events.retain(|e| e.request_id != request_id);
        if self.recent_absorbed.iter().any(|id| id == request_id) {
            return;
        }
        if self.recent_absorbed.len() >= MAX_RECENT_ABSORBED_IDS {
            self.recent_absorbed.pop_front();
        }
        self.recent_absorbed.push_back(request_id.to_owned());
    }

    /// 水位推进后丢弃已被权威扫描覆盖的实时事件
    pub fn prune(&mut self, ledger: &LedgerRecord) {
        let watermark = ledger.reconciled_until_ms;
        self.events.retain(|event| {
            event.completed_at_ms >= watermark || ledger.is_tracked_running(&event.request_id)
        });
        if self.overflow.requests > 0 && watermark > self.overflow_max_completed_at_ms {
            self.overflow = UsageTotals::default();
            self.overflow_max_completed_at_ms = 0;
        }
    }

    /// 新周期开始：丢弃周期起点之前完成的事件与汇总
    pub fn start_cycle(&mut self, cycle_started_at_ms: i64) {
        self.events
            .retain(|event| event.completed_at_ms >= cycle_started_at_ms);
        self.overflow = UsageTotals::default();
        self.overflow_max_completed_at_ms = 0;
        self.recent_absorbed.clear();
    }

    /// 手动重置：清空全部实时增量
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    #[must_use]
    pub fn totals(&self, cycle_started_at_ms: i64) -> UsageTotals {
        let mut totals = self.overflow;
        for event in &self.events {
            if event.completed_at_ms >= cycle_started_at_ms {
                totals.add_event(event);
            }
        }
        totals
    }
}

/// 解析请求费用金额（不限定币种标签，已知合法数值直接采用；未知时按策略决定是否按总 Token 折算）
#[must_use]
pub fn resolve_cost_amount(
    known_amount: Option<&str>,
    total_tokens: u64,
    config: &PluginConfig,
) -> (AmountNano, bool) {
    if let Some(raw) = known_amount
        && let Ok(parsed) = AmountNano::parse_decimal(raw)
    {
        return (parsed, false);
    }
    let fallback = match config.unknown_cost_mode {
        UnknownCostMode::WarnOnly => AmountNano::ZERO,
        UnknownCostMode::FallbackPer1mTokens => {
            AmountNano::from_tokens_at_rate(total_tokens, config.fallback_amount_per_1m_tokens)
        }
    };
    (fallback, true)
}

/// 从 observer 完成事件提取用量；未成功且无任何用量的请求不计入
#[must_use]
pub fn usage_from_observer(
    done: &RequestCompleted,
    config: &PluginConfig,
) -> Option<PendingUsageEvent> {
    let input_tokens = done.usage.input_tokens.unwrap_or(0);
    let output_tokens = done.usage.output_tokens.unwrap_or(0);
    let total_tokens = done
        .usage
        .total_tokens
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    let known_amount = match done.usage.cost.as_ref() {
        Some(cost) if cost.status == RequestCostStatus::Known => {
            cost.total.as_ref().map(|m| m.amount.as_str())
        }
        _ => None,
    };
    let (amount, unknown_cost) = resolve_cost_amount(known_amount, total_tokens, config);
    let has_usage = total_tokens > 0 || !amount.is_zero();
    if done.terminal.outcome != RequestOutcome::Succeeded && !has_usage {
        return None;
    }
    Some(PendingUsageEvent {
        request_id: done.request_id.clone(),
        completed_at_ms: i64::try_from(done.completed_at_ms).unwrap_or(i64::MAX),
        amount,
        total_tokens,
        input_tokens,
        output_tokens,
        unknown_cost,
    })
}

/// 从宿主权威用量记录提取用量
#[must_use]
pub fn usage_from_record(
    request_id: &str,
    data: &UsageRecordData,
    config: &PluginConfig,
) -> Option<PendingUsageEvent> {
    let input_tokens = data.tokens.input_tokens.map_or(0, |c| c.get());
    let output_tokens = data.tokens.output_tokens.map_or(0, |c| c.get());
    let total_tokens = data
        .tokens
        .total_tokens
        .map_or_else(|| input_tokens.saturating_add(output_tokens), |c| c.get());
    let known_amount = match &data.cost {
        UsageCost::Known { amount, .. } => Some(amount.as_str()),
        UsageCost::Unavailable => None,
    };
    let (amount, unknown_cost) = resolve_cost_amount(known_amount, total_tokens, config);
    let has_usage = total_tokens > 0 || !amount.is_zero();
    if data.outcome != UsageOutcome::Succeeded && !has_usage {
        return None;
    }
    Some(PendingUsageEvent {
        request_id: request_id.to_owned(),
        completed_at_ms: data.completed_at_ms.unwrap_or(data.started_at_ms),
        amount,
        total_tokens,
        input_tokens,
        output_tokens,
        unknown_cost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ResetReason;

    fn cycle(start: i64) -> CycleState {
        CycleState {
            cycle_key: format!("manual:{start}#0"),
            started_at_ms: start,
            next_reset_at_ms: None,
            last_reset_at_ms: start,
            last_reset_reason: ResetReason::Initial,
            reset_count: 0,
        }
    }

    fn ev(id: &str, completed: i64, amount: &str) -> PendingUsageEvent {
        PendingUsageEvent {
            request_id: id.into(),
            completed_at_ms: completed,
            amount: AmountNano::parse_decimal(amount).unwrap(),
            total_tokens: 100,
            input_tokens: 60,
            output_tokens: 40,
            unknown_cost: false,
        }
    }

    #[test]
    fn live_events_dedupe_and_handoff_to_authoritative_ledger() {
        let c = cycle(1_000);
        let mut ledger = LedgerRecord::fresh("a", &c, 1_000);
        let mut live = LiveDelta::default();

        assert!(live.accept(ev("r1", 1_100, "0.4"), &ledger, c.started_at_ms));
        assert!(!live.accept(ev("r1", 1_100, "0.4"), &ledger, c.started_at_ms));
        assert!(!live.accept(ev("old", 900, "1"), &ledger, c.started_at_ms));
        assert_eq!(live.totals(c.started_at_ms).requests, 1);

        // 对账吸收 r1：账本 +1、实时 -1，总量不变
        let outcome = apply_scan(
            &mut ledger,
            &c,
            Vec::new(),
            &[],
            vec![rec("r1", 1_050, false, Some(ev("r1", 1_100, "0.4")))],
            5_000,
            0,
        );
        assert_eq!(outcome.absorbed, 1);
        for id in &outcome.settled_ids {
            live.mark_absorbed(id);
        }
        assert_eq!(ledger.reconciled_until_ms, 5_000);
        live.prune(&ledger);
        let mut total = ledger.durable;
        total.add(&live.totals(c.started_at_ms));
        assert_eq!(total.requests, 1);
        assert_eq!(total.amount.to_decimal_string(), "0.4");

        // 晚到的 observer 事件被丢弃
        assert!(!live.accept(ev("r1", 1_100, "0.4"), &ledger, c.started_at_ms));
        // 重复扫描到水位之前的记录不会被再次吸收
        let again = apply_scan(
            &mut ledger,
            &c,
            Vec::new(),
            &[],
            vec![rec("r1", 1_050, false, Some(ev("r1", 1_100, "0.4")))],
            6_000,
            0,
        );
        assert_eq!(again.absorbed, 0);
        assert_eq!(ledger.durable.requests, 1);
    }

    #[test]
    fn live_overflow_is_folded_and_cleared_after_watermark() {
        let c = cycle(0);
        let mut ledger = LedgerRecord::fresh("a", &c, 0);
        let mut live = LiveDelta::default();
        for i in 0..(MAX_LIVE_EVENTS + 3) {
            let t = i64::try_from(i).unwrap() + 10;
            assert!(live.accept(ev(&format!("r{i}"), t, "0.001"), &ledger, 0));
        }
        assert_eq!(live.len(), MAX_LIVE_EVENTS);
        assert_eq!(
            live.totals(0).requests,
            u64::try_from(MAX_LIVE_EVENTS + 3).unwrap()
        );
        ledger.reconciled_until_ms = 1_000_000;
        live.prune(&ledger);
        assert!(live.is_empty());
    }

    fn rec(
        id: &str,
        started: i64,
        running: bool,
        usage: Option<PendingUsageEvent>,
    ) -> ScannedRecord {
        ScannedRecord {
            id: id.into(),
            started_at_ms: started,
            running,
            usage,
        }
    }

    #[test]
    fn records_are_never_absorbed_twice_across_rounds() {
        let c = cycle(0);
        let mut ledger = LedgerRecord::fresh("a", &c, 0);
        // 第 1 轮：r1 完成、r2 运行中、r3 晚于安全上限
        let round1 = vec![
            rec("r1", 100, false, Some(ev("r1", 150, "1"))),
            rec("r2", 120, true, None),
            rec("r3", 990, false, Some(ev("r3", 995, "1"))),
        ];
        let o = apply_scan(&mut ledger, &c, Vec::new(), &[], round1, 900, 0);
        assert_eq!(o.absorbed, 1);
        assert_eq!(ledger.tracked_running_ids, vec!["r2".to_owned()]);
        assert_eq!(ledger.reconciled_until_ms, 900);

        // 第 2 轮：r2 经跟进完成，r3 进入安全窗口
        let resolved = vec![rec("r2", 120, false, Some(ev("r2", 950, "2")))];
        let round2 = vec![rec("r3", 990, false, Some(ev("r3", 995, "1")))];
        let o = apply_scan(&mut ledger, &c, resolved, &[], round2.clone(), 2_000, 0);
        assert_eq!(o.absorbed, 2);
        assert!(ledger.tracked_running_ids.is_empty());

        // 第 3 轮：重复投递不再计入
        let o = apply_scan(&mut ledger, &c, Vec::new(), &[], round2, 3_000, 0);
        assert_eq!(o.absorbed, 0);
        assert_eq!(ledger.durable.requests, 3);
        assert_eq!(ledger.durable.amount.to_decimal_string(), "4");
    }

    #[test]
    fn full_tracking_list_holds_watermark_instead_of_evicting() {
        let c = cycle(0);
        let mut ledger = LedgerRecord::fresh("a", &c, 0);
        let mut facts: Vec<ScannedRecord> = (0..MAX_TRACKED_RUNNING_IDS)
            .map(|i| {
                rec(
                    &format!("run{i}"),
                    10 + i64::try_from(i).unwrap(),
                    true,
                    None,
                )
            })
            .collect();
        facts.push(rec("overflow", 500, true, None));
        facts.push(rec("done", 600, false, Some(ev("done", 610, "1"))));
        let o = apply_scan(&mut ledger, &c, Vec::new(), &[], facts.clone(), 1_000, 0);
        assert_eq!(ledger.tracked_running_ids.len(), MAX_TRACKED_RUNNING_IDS);
        assert_eq!(
            ledger.reconciled_until_ms, 499,
            "watermark stays before untracked request"
        );
        assert_eq!(
            o.absorbed, 0,
            "records after the held watermark wait for the next round"
        );

        // 运行中请求结束后，下一轮正常推进并计入
        let resolved: Vec<_> = (0..MAX_TRACKED_RUNNING_IDS)
            .map(|i| {
                rec(
                    &format!("run{i}"),
                    10 + i64::try_from(i).unwrap(),
                    false,
                    None,
                )
            })
            .collect();
        let next = vec![
            rec("overflow", 500, false, Some(ev("overflow", 700, "1"))),
            rec("done", 600, false, Some(ev("done", 610, "1"))),
        ];
        let o = apply_scan(&mut ledger, &c, resolved, &[], next, 1_000, 0);
        assert_eq!(o.absorbed, 2);
        assert_eq!(ledger.reconciled_until_ms, 1_000);
    }

    #[test]
    fn idle_accounts_advance_watermark_sparingly() {
        let c = cycle(0);
        let mut ledger = LedgerRecord::fresh("a", &c, 0);
        let o = apply_scan(&mut ledger, &c, Vec::new(), &[], Vec::new(), 1_000, 600_000);
        assert!(!o.changed);
        let o = apply_scan(
            &mut ledger,
            &c,
            Vec::new(),
            &[],
            Vec::new(),
            700_000,
            600_000,
        );
        assert!(o.changed);
        assert_eq!(ledger.reconciled_until_ms, 700_000);
    }
}
