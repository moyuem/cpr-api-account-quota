//! 旧版私有状态（v1 / v2）的只读结构与转换，仅供 `STATE_MIGRATE` 使用

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    cycle::{CycleMode, schedule_initial_cycle},
    model::{
        CustomQuotaPolicy, CycleState, EnforcementState, POLICY_SCHEMA_VERSION, PolicyMode,
        PolicyRecord, ProbeConfig, ResetReason, UpstreamVendor,
    },
    money::AmountNano,
};

/// 旧记录字段按宽松方式读取（字符串或数字均可），再收敛到 v3 schema 的取值范围
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2CustomPolicy {
    #[serde(default)]
    cycle: Option<String>,
    #[serde(default)]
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

fn lenient_amount(value: Option<&Value>) -> Option<AmountNano> {
    match value? {
        Value::String(s) => AmountNano::parse_decimal(s).ok(),
        Value::Number(n) => n
            .as_u64()
            .and_then(|u| AmountNano::parse_decimal(&u.to_string()).ok())
            .or_else(|| n.as_f64().and_then(AmountNano::from_f64_non_negative)),
        _ => None,
    }
    .filter(|v| !v.is_zero())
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

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct V2ProbeConfig {
    enabled: bool,
    vendor: Option<String>,
    interval_minutes: Option<Value>,
    auto_adjust_limit_by_ratio: bool,
    group_hint: Option<String>,
}

/// v2 记录中迁移需要的字段（账本与探测快照不迁移，由 v3 对账从周期起点重建）
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2Record {
    account_id: String,
    #[serde(default)]
    policy_mode: Option<String>,
    #[serde(default)]
    custom_policy: Option<V2CustomPolicy>,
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
    probe_config: V2ProbeConfig,
    #[serde(default)]
    updated_at_ms: Option<i64>,
}

/// v2 → v3 策略记录
pub fn v2_to_v3(value: &Value) -> Result<PolicyRecord, &'static str> {
    let old: V2Record =
        serde_json::from_value(value.clone()).map_err(|_| "record is not a valid v2 record")?;
    if old.account_id.trim().is_empty() || old.account_id.len() > 128 {
        return Err("record accountId is empty or too long");
    }
    let is_custom = old.policy_mode.as_deref() == Some("custom");
    let custom_policy = old
        .custom_policy
        .filter(|_| is_custom)
        .map(|cp| CustomQuotaPolicy {
            cycle: parse_cycle(cp.cycle.as_deref().unwrap_or("manual")),
            // v2 中 base_amount 为用户输入，max_amount 可能已被倍率折算覆盖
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
        .unwrap_or_else(|| format!("legacy:{}", old.cycle_started_at_ms));
    let suffix = format!("#{}", old.reset_count);
    if !cycle_key.ends_with(&suffix) {
        cycle_key.push_str(&suffix);
    }
    if cycle_key.len() > 64 {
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
            next_reset_at_ms: old
                .next_reset_at_ms
                .filter(|_| policy_mode == PolicyMode::Custom),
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

/// v1（v0.1.0）→ v2 结构（只转换 v3 迁移会用到的字段）
pub fn v1_to_v2(value: &Value, timezone_offset_minutes: i32) -> Result<Value, &'static str> {
    let obj = value.as_object().ok_or("record value must be an object")?;
    let account_id = obj
        .get("accountId")
        .and_then(Value::as_str)
        .ok_or("missing accountId")?;
    let cycle_started_at_ms = obj
        .get("cycleStartedAtMs")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let old_mode = obj
        .get("policyMode")
        .and_then(Value::as_str)
        .unwrap_or("inherit_default");
    let (policy_mode, custom_policy, cycle_mode) =
        match (old_mode, obj.get("customPolicy").and_then(Value::as_object)) {
            ("custom", Some(cp)) => {
                let cycle_str = cp.get("cycle").and_then(Value::as_str).unwrap_or("manual");
                let max_amount = cp
                    .get("maxCostUsd")
                    .or_else(|| cp.get("maxAmount"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let mut new_cp = Map::new();
                new_cp.insert("cycle".into(), json!(cycle_str));
                new_cp.insert("maxAmount".into(), max_amount.clone());
                new_cp.insert("baseAmount".into(), max_amount);
                for key in ["maxTotalTokens", "maxRequests", "stopPercent"] {
                    new_cp.insert(key.into(), cp.get(key).cloned().unwrap_or(Value::Null));
                }
                ("custom", Value::Object(new_cp), parse_cycle(cycle_str))
            }
            _ => ("unlimited", Value::Null, CycleMode::Manual),
        };
    let next_reset_at_ms = schedule_initial_cycle(
        cycle_mode,
        cycle_started_at_ms,
        timezone_offset_minutes,
        None,
        None,
    )
    .next_reset_at_ms;
    let int = |key: &str, default: i64| obj.get(key).and_then(Value::as_i64).unwrap_or(default);
    Ok(json!({
        "schema": 2,
        "accountId": account_id,
        "policyMode": policy_mode,
        "customPolicy": custom_policy,
        "cycleStartedAtMs": cycle_started_at_ms,
        "nextResetAtMs": next_reset_at_ms,
        "cycleKey": obj.get("cycleKey").and_then(Value::as_str).unwrap_or("manual:0"),
        "lastResetAtMs": int("lastResetAtMs", cycle_started_at_ms),
        "lastResetReason": obj.get("lastResetReason").and_then(Value::as_str).unwrap_or("initial"),
        "resetCount": obj.get("resetCount").and_then(Value::as_u64).unwrap_or(0),
        "autoDisabledByPlugin": obj.get("autoDisabledByPlugin").and_then(Value::as_bool).unwrap_or(false),
        "autoDisabledAtMs": obj.get("autoDisabledAtMs").cloned().unwrap_or(Value::Null),
        "updatedAtMs": int("updatedAtMs", cycle_started_at_ms),
    }))
}

fn parse_cycle(raw: &str) -> CycleMode {
    match raw {
        "daily" => CycleMode::Daily,
        "weekly" => CycleMode::Weekly,
        "monthly" => CycleMode::Monthly,
        _ => CycleMode::Manual,
    }
}
