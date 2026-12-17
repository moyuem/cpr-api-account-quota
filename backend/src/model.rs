//! 持久化记录与基础领域类型（schema v3）
//!
//! 状态按变更频率拆分为三个命名空间，键均为账号 ID：
//! - `account_quotas`（[`PolicyRecord`]）：用户策略、周期排期与原生停用标记，低频写入
//! - `quota_ledgers`（[`LedgerRecord`]）：权威对账累计与水位，仅对账时写入
//! - `quota_probes`（[`ProbeRecord`]）：上游余额与倍率探测快照，按探测间隔写入
//!
//! observer 的实时增量只保存在进程内存中（见 [`crate::ledger::LiveDelta`]），
//! 进程重启后由对账从水位起重新扫描宿主权威用量补齐。

use serde::{Deserialize, Serialize};

use crate::{
    cycle::{CycleMode, CycleSchedule},
    money::AmountNano,
};

pub const POLICY_SCHEMA_VERSION: u32 = 3;
pub const LEDGER_SCHEMA_VERSION: u32 = 1;
pub const PROBE_SCHEMA_VERSION: u32 = 2;
pub const MAX_WATERMARK_IDS: usize = 128;
pub const MAX_TRACKED_RUNNING_IDS: usize = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    /// 不限额（仅统计用量用于展示，不阻断调度）
    #[default]
    Unlimited,
    /// 自定义限额
    Custom,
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
    Amount,
    TotalTokens,
    Requests,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamVendor {
    #[default]
    Auto,
    Newapi,
    Sub2api,
    Cpr,
    Openai,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ok,
    Partial,
    Unsupported,
    AccountDisabled,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeConfig {
    pub enabled: bool,
    pub vendor: UpstreamVendor,
    pub interval_minutes: Option<u32>,
    pub auto_adjust_limit_by_ratio: bool,
    /// 未设置金额上限时，是否允许用上游探测到的总额度/余额作为倍率折算基准（显式开关，默认关闭）
    pub use_upstream_grant_as_base: bool,
    pub group_hint: Option<String>,
}

impl ProbeConfig {
    #[must_use]
    pub const fn wants_probe(&self) -> bool {
        self.enabled || self.auto_adjust_limit_by_ratio
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeSnapshot {
    pub probed_at_ms: i64,
    pub status: ProbeStatus,
    pub detected_vendor: Option<String>,
    pub remaining_balance: Option<String>,
    pub total_granted: Option<String>,
    pub total_used: Option<String>,
    pub unlimited_quota: Option<bool>,
    pub detected_group: Option<String>,
    pub detected_ratio: Option<String>,
    pub ratio_source: Option<String>,
    pub message: Option<String>,
}

impl ProbeSnapshot {
    /// 按状态 schema 的长度与格式约束收敛上游返回的字符串，避免写库因超长被拒
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            detected_vendor: clip_text(self.detected_vendor, 32),
            remaining_balance: clip_amount(self.remaining_balance),
            total_granted: clip_amount(self.total_granted),
            total_used: clip_amount(self.total_used),
            detected_group: clip_text(self.detected_group, 64),
            detected_ratio: clip_amount(self.detected_ratio),
            ratio_source: clip_text(self.ratio_source, 128),
            message: clip_text(self.message, 256),
            ..self
        }
    }
}

fn clip_text(value: Option<String>, max_chars: usize) -> Option<String> {
    value.map(|s| s.chars().take(max_chars).collect())
}

/// 金额字段须为不超过 40 字符的非负十进制数，否则丢弃
fn clip_amount(value: Option<String>) -> Option<String> {
    value.filter(|s| {
        s.len() <= 40
            && AmountNano::parse_decimal(s).is_ok()
            && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    })
}

/// 用户配置的自定义限额；只保存用户输入，派生的生效金额上限在评估时实时计算
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomQuotaPolicy {
    pub cycle: CycleMode,
    /// 用户设定的金额上限；开启倍率自动调整时作为折算基准
    pub max_amount: Option<AmountNano>,
    pub max_total_tokens: Option<u64>,
    pub max_requests: Option<u64>,
    pub stop_percent: Option<u8>,
}

/// 当前计量周期；`cycle_key` 在每次重置或翻转时变化，账本据此判断是否属于本周期
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleState {
    pub cycle_key: String,
    pub started_at_ms: i64,
    pub next_reset_at_ms: Option<i64>,
    pub last_reset_at_ms: i64,
    pub last_reset_reason: ResetReason,
    pub reset_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnforcementState {
    /// 原生账号当前处于「由本插件触顶停用」状态
    pub auto_disabled_by_plugin: bool,
    pub auto_disabled_at_ms: Option<i64>,
    /// 管理员在该周期内手动启用了触顶账号：本周期不再自动停用原生账号（调度过滤仍然生效）
    pub native_override_cycle_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyRecord {
    pub schema: u32,
    pub account_id: String,
    pub policy_mode: PolicyMode,
    pub custom_policy: Option<CustomQuotaPolicy>,
    pub probe_config: ProbeConfig,
    pub cycle: CycleState,
    pub enforcement: EnforcementState,
    pub updated_at_ms: i64,
}

impl PolicyRecord {
    #[must_use]
    pub fn new(account_id: String, now_ms: i64) -> Self {
        Self {
            schema: POLICY_SCHEMA_VERSION,
            account_id,
            policy_mode: PolicyMode::Unlimited,
            custom_policy: None,
            probe_config: ProbeConfig::default(),
            cycle: CycleState {
                cycle_key: format!("manual:{now_ms}#0"),
                started_at_ms: now_ms,
                next_reset_at_ms: None,
                last_reset_at_ms: now_ms,
                last_reset_reason: ResetReason::Initial,
                reset_count: 0,
            },
            enforcement: EnforcementState::default(),
            updated_at_ms: now_ms,
        }
    }

    /// 当前生效的周期模式（不限额或缺少自定义策略时视为手动）
    #[must_use]
    pub fn active_cycle_mode(&self) -> CycleMode {
        match (self.policy_mode, &self.custom_policy) {
            (PolicyMode::Custom, Some(custom)) => custom.cycle,
            _ => CycleMode::Manual,
        }
    }

    /// 开始一个全新的计量周期（翻转或重置）：生成唯一周期键并清除本周期的管理员放行标记
    pub fn start_new_cycle(&mut self, schedule: CycleSchedule, reason: ResetReason, now_ms: i64) {
        let reset_count = self.cycle.reset_count.saturating_add(1);
        self.cycle = CycleState {
            cycle_key: format!("{}#{reset_count}", schedule.cycle_key),
            started_at_ms: schedule.start_ms,
            next_reset_at_ms: schedule.next_reset_at_ms,
            last_reset_at_ms: now_ms,
            last_reset_reason: reason,
            reset_count,
        };
        self.enforcement.native_override_cycle_key = None;
        self.updated_at_ms = now_ms;
    }
}

/// 计量累计值
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub amount: AmountNano,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
    pub unknown_cost_requests: u64,
}

impl UsageTotals {
    pub fn add_event(&mut self, event: &PendingUsageEvent) {
        self.amount = self.amount.saturating_add(event.amount);
        self.total_tokens = self.total_tokens.saturating_add(event.total_tokens);
        self.input_tokens = self.input_tokens.saturating_add(event.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(event.output_tokens);
        self.requests = self.requests.saturating_add(1);
        if event.unknown_cost {
            self.unknown_cost_requests = self.unknown_cost_requests.saturating_add(1);
        }
    }

    pub fn add(&mut self, other: &Self) {
        self.amount = self.amount.saturating_add(other.amount);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.requests = self.requests.saturating_add(other.requests);
        self.unknown_cost_requests = self
            .unknown_cost_requests
            .saturating_add(other.unknown_cost_requests);
    }
}

/// 单个请求的用量事实（observer 实时事件或权威记录统一表示）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUsageEvent {
    pub request_id: String,
    pub completed_at_ms: i64,
    pub amount: AmountNano,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub unknown_cost: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerRecord {
    pub schema: u32,
    pub account_id: String,
    /// 账本所属周期；与策略记录的 `cycle.cycle_key` 不一致时视为过期账本
    pub cycle_key: String,
    pub reconciled_until_ms: i64,
    pub reconciled_ids_at_watermark: Vec<String>,
    pub tracked_running_ids: Vec<String>,
    pub durable: UsageTotals,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRecord {
    pub schema: u32,
    pub account_id: String,
    pub snapshot: ProbeSnapshot,
    /// 最近一次成功探测到的倍率；单次探测失败时继续沿用，避免生效上限因瞬时故障跳变
    pub last_good_ratio: Option<String>,
    pub last_good_ratio_source: Option<String>,
    pub last_good_ratio_at_ms: Option<i64>,
    /// 最近一次成功探测到的上游剩余余额（无限额时为 None）；瞬时失败时继续沿用
    #[serde(default)]
    pub last_good_balance: Option<String>,
    /// 最近一次成功探测到的无限额标记
    #[serde(default)]
    pub last_good_unlimited_quota: Option<bool>,
    #[serde(default)]
    pub last_good_balance_at_ms: Option<i64>,
    /// 记录 `last_good_balance` 探测时刻所属周期键与当时已用金额（探测点锚定法）
    #[serde(default)]
    pub anchor_cycle_key: Option<String>,
    #[serde(default)]
    pub anchor_usage_amount: Option<String>,
}

impl ProbeRecord {
    #[must_use]
    pub fn from_snapshot(
        account_id: String,
        snapshot: ProbeSnapshot,
        anchor: Option<(&str, AmountNano)>,
        previous: Option<&Self>,
    ) -> Self {
        let sanitized = snapshot.sanitized();
        let (last_good_ratio, last_good_ratio_source, last_good_ratio_at_ms) =
            match &sanitized.detected_ratio {
                Some(ratio) => (
                    Some(ratio.clone()),
                    sanitized.ratio_source.clone(),
                    Some(sanitized.probed_at_ms),
                ),
                None => previous.map_or((None, None, None), |p| {
                    (
                        p.last_good_ratio.clone(),
                        p.last_good_ratio_source.clone(),
                        p.last_good_ratio_at_ms,
                    )
                }),
            };

        let (
            last_good_balance,
            last_good_unlimited_quota,
            last_good_balance_at_ms,
            anchor_cycle_key,
            anchor_usage_amount,
        ) = if sanitized.unlimited_quota == Some(true) {
            (None, Some(true), Some(sanitized.probed_at_ms), None, None)
        } else if let Some(bal) = &sanitized.remaining_balance {
            (
                Some(bal.clone()),
                Some(false),
                Some(sanitized.probed_at_ms),
                anchor.and_then(|(k, _)| clip_text(Some(k.to_owned()), 64)),
                anchor.map(|(_, u)| u.to_decimal_string()),
            )
        } else {
            previous.map_or((None, None, None, None, None), |p| {
                (
                    p.last_good_balance.clone(),
                    p.last_good_unlimited_quota,
                    p.last_good_balance_at_ms,
                    p.anchor_cycle_key.clone(),
                    p.anchor_usage_amount.clone(),
                )
            })
        };

        Self {
            schema: PROBE_SCHEMA_VERSION,
            account_id,
            snapshot: sanitized,
            last_good_ratio: last_good_ratio.and_then(|v| clip_amount(Some(v))),
            last_good_ratio_source: clip_text(last_good_ratio_source, 128),
            last_good_ratio_at_ms,
            last_good_balance: last_good_balance.and_then(|v| clip_amount(Some(v))),
            last_good_unlimited_quota,
            last_good_balance_at_ms,
            anchor_cycle_key: clip_text(anchor_cycle_key, 64),
            anchor_usage_amount: anchor_usage_amount.and_then(|v| clip_amount(Some(v))),
        }
    }

    /// 用于折算的倍率：本次探测值优先，否则沿用最近一次成功值
    #[must_use]
    pub fn effective_ratio(&self) -> Option<AmountNano> {
        self.snapshot
            .detected_ratio
            .as_deref()
            .or(self.last_good_ratio.as_deref())
            .and_then(|raw| AmountNano::parse_decimal(raw).ok())
    }

    /// 最近一次有效的上游无限额标记
    #[must_use]
    pub fn effective_unlimited(&self) -> Option<bool> {
        self.snapshot
            .unlimited_quota
            .or(self.last_good_unlimited_quota)
    }

    /// 最近一次有效的上游剩余余额（若上游为无限额则返回 None）
    #[must_use]
    pub fn effective_balance(&self) -> Option<AmountNano> {
        if self.effective_unlimited() == Some(true) {
            return None;
        }
        self.snapshot
            .remaining_balance
            .as_deref()
            .or(self.last_good_balance.as_deref())
            .and_then(|raw| AmountNano::parse_decimal(raw).ok())
    }

    /// 取出与当前周期匹配的锚点已用金额；周期翻转或重置后归零
    #[must_use]
    pub fn anchor_usage_for_cycle(&self, cycle_key: &str) -> AmountNano {
        if self.anchor_cycle_key.as_deref() != Some(cycle_key) {
            return AmountNano::ZERO;
        }
        self.anchor_usage_amount
            .as_deref()
            .and_then(|raw| AmountNano::parse_decimal(raw).ok())
            .unwrap_or(AmountNano::ZERO)
    }
}
