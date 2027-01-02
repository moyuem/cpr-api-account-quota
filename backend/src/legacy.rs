//! 旧版私有状态（v1 / v2）的只读结构与转换，仅供 `STATE_MIGRATE` 使用

use serde::Deserialize;
use serde_json::Value;

use crate::{
    cycle::{CycleMode, schedule_initial_cycle},
    model::{
        CustomQuotaPolicy, CycleState, EnforcementState, POLICY_SCHEMA_VERSION, PolicyMode,
        PolicyRecord, ProbeConfig, ResetReason, UpstreamVendor,
    },
    money::AmountNano,
};

/// 旧记录字段按宽松方式读取（兼容 v1 `maxCostUsd` 与 v2 `baseAmount`/`maxAmount`），再收敛到 v3 schema
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyCustomPolicy {
    #[serde(default)]
    cycle: Option<String>,
    #[serde(default, alias = "maxCostUsd")]
    max_amount: Option<Value>,
    #[serde(default)]
    base_amount: Option<Value>,
    #[serde(default)]
    max_total_tokens: Option<Value>,
    #[serde(default)]
    max_requests: Option<Value>,
    #[serde(default)]
    stop_percent: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacyProbeConfig {
    enabled: bool,
    vendor: Option<String>,
    interval_minutes: Option<Value>,
    auto_adjust_limit_by_ratio: bool,
    group_hint: Option<String>,
}

/// v1 / v2 记录中迁移需要的字段（账本与探测快照不迁移，由 v3 对账从周期起点重建）
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyPolicyRecord {
    account_id: String,
    #[serde(default)]
    policy_mode: Option<String>,
    #[serde(default)]
    custom_policy: Option<LegacyCustomPolicy>,
    #[serde(default)]
    cycle_started_at_ms: i64,
    #[serde(default)]
    next_reset_at_ms: Option<i64>,
    #[serde(default)]
    cycle_key: Option<String>,
    #[serde(default)]
    last_reset_at_ms: Option<i64>,
    #[serde(default)]
    last_reset_reason: Option<String>,
    #[serde(default)]
    reset_count: u64,
    #[serde(default)]
    auto_disabled_by_plugin: bool,
    #[serde(default)]
    auto_disabled_at_ms: Option<i64>,
    #[serde(default)]
    probe_config: LegacyProbeConfig,
    #[serde(default)]
    updated_at_ms: Option<i64>,
}

/// 将 v1（v0.1.0）或 v2 策略记录直接转换为 v3 [`PolicyRecord`]
pub fn migrate_policy_to_v3(
    value: &Value,
    from_schema_version: u32,
    timezone_offset_minutes: i32,
) -> Result<PolicyRecord, &'static str> {
    if !matches!(from_schema_version, 1 | 2) {
        return Err("unsupported source schema version");
    }
    let old: LegacyPolicyRecord =
        serde_json::from_value(value.clone()).map_err(|_| "record is not a valid legacy record")?;
    if old.account_id.trim().is_empty() || old.account_id.chars().count() > 128 {
        return Err("record accountId is empty or too long");
    }

    let is_custom = old.policy_mode.as_deref() == Some("custom");
    let custom_policy = old
        .custom_policy
        .filter(|_| is_custom)
        .map(|cp| CustomQuotaPolicy {
            cycle: parse_cycle(cp.cycle.as_deref().unwrap_or("manual")),
            // v2 中 base_amount 为用户输入，max_amount 可能已被倍率折算覆盖；v1 无 base_amount，alias 读取 maxCostUsd
            max_amount: lenient_amount(cp.base_amount.as_ref())
                .or_else(|| lenient_amount(cp.max_amount.as_ref())),
            max_total_tokens: lenient_u64(cp.max_total_tokens.as_ref()),
            max_requests: lenient_u64(cp.max_requests.as_ref()),
            stop_percent: lenient_u64(cp.stop_percent.as_ref())
                .filter(|v| (50..=100).contains(v))
                .and_then(|v| u8::try_from(v).ok()),
        });
    let policy_mode = if custom_policy.is_some() {
        PolicyMode::Custom
    } else {
        PolicyMode::Unlimited
    };

    let next_reset_at_ms = match (&custom_policy, from_schema_version) {
        (Some(cp), 1) => {
            schedule_initial_cycle(
                cp.cycle,
                old.cycle_started_at_ms,
                timezone_offset_minutes,
                None,
                None,
            )
            .next_reset_at_ms
        }
        (Some(_), _) => old.next_reset_at_ms,
        (None, _) => None,
    };

    let probe = old.probe_config;
    let vendor = match probe.vendor.as_deref() {
        Some("newapi") => UpstreamVendor::Newapi,
        Some("sub2api") => UpstreamVendor::Sub2api,
        Some("cpr") => UpstreamVendor::Cpr,
        Some("openai") => UpstreamVendor::Openai,
        _ => UpstreamVendor::Auto,
    };
    let interval_minutes = lenient_u64(probe.interval_minutes.as_ref())
        .filter(|v| (5..=1440).contains(v))
        .and_then(|v| u32::try_from(v).ok());
    let group_hint = probe
        .group_hint
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty());

    let mut cycle_key = old
        .cycle_key
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("legacy:{}", old.cycle_started_at_ms));
    let suffix = format!("#{}", old.reset_count);
    if !cycle_key.ends_with(&suffix) {
        cycle_key.push_str(&suffix);
    }
    if cycle_key.chars().count() > 64 {
        cycle_key = format!("legacy:{}{suffix}", old.cycle_started_at_ms);
    }

    Ok(PolicyRecord {
        schema: POLICY_SCHEMA_VERSION,
        account_id: old.account_id,
        policy_mode,
        custom_policy,
        probe_config: ProbeConfig {
            enabled: probe.enabled || probe.auto_adjust_limit_by_ratio,
            vendor,
            interval_minutes,
            auto_adjust_limit_by_ratio: probe.auto_adjust_limit_by_ratio,
            use_upstream_grant_as_base: false,
            group_hint,
        },
        cycle: CycleState {
            cycle_key,
            started_at_ms: old.cycle_started_at_ms,
            next_reset_at_ms,
            last_reset_at_ms: old.last_reset_at_ms.unwrap_or(old.cycle_started_at_ms),
            last_reset_reason: parse_reset_reason(old.last_reset_reason.as_deref()),
            reset_count: old.reset_count,
        },
        enforcement: EnforcementState {
            auto_disabled_by_plugin: old.auto_disabled_by_plugin,
            auto_disabled_at_ms: old.auto_disabled_at_ms,
            native_override_cycle_key: None,
        },
        updated_at_ms: old.updated_at_ms.unwrap_or(old.cycle_started_at_ms),
    })
}

fn lenient_amount(value: Option<&Value>) -> Option<AmountNano> {
    AmountNano::from_json_value(value?).filter(|v| !v.is_zero())
}

fn lenient_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|&v| v > 0)
}

fn parse_reset_reason(raw: Option<&str>) -> ResetReason {
    match raw {
        Some("manual_plugin") => ResetReason::ManualPlugin,
        Some("native_reenable") => ResetReason::NativeReenable,
        Some("scheduled_cycle") => ResetReason::ScheduledCycle,
        Some("cli") => ResetReason::Cli,
        _ => ResetReason::Initial,
    }
}

fn parse_cycle(raw: &str) -> CycleMode {
    match raw {
        "daily" => CycleMode::Daily,
        "weekly" => CycleMode::Weekly,
        "monthly" => CycleMode::Monthly,
        _ => CycleMode::Manual,
    }
}
