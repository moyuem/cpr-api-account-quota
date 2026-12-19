//! `plugin.state.migrate`：
//! - `account_quotas`：从 v1 / v2 迁移到 v3（保留策略、周期排期与原生停用标记）
//! - `quota_probes`：从 v1 / v2 迁移到 v3（补齐实测倍率校准字段，v1 顺带清理 100000000 哨兵值）

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::host::{StateMigrationChange, StateMigrationRequest, StateMigrationResult},
    client::{TypedCall, TypedReply},
};
use serde_json::Value;

use crate::{
    legacy::{v1_to_v2, v2_to_v3},
    manifest::{POLICY_NAMESPACE, PROBE_NAMESPACE},
    model::{POLICY_SCHEMA_VERSION, PROBE_SCHEMA_VERSION, PolicyRecord, ProbeRecord},
    money::AmountNano,
    upstream_probe::UNLIMITED_BILLING_SENTINEL,
};

pub async fn handle_state_migrate(
    call: TypedCall<StateMigrationRequest>,
    timezone_offset_minutes: i32,
) -> Result<TypedReply<StateMigrationResult>, PluginFault> {
    let req = call.request;
    let is_policy = req.namespace == POLICY_NAMESPACE
        && req.to_schema_version == POLICY_SCHEMA_VERSION
        && matches!(req.from_schema_version, 1 | 2);
    let is_probe = req.namespace == PROBE_NAMESPACE
        && req.to_schema_version == PROBE_SCHEMA_VERSION
        && matches!(req.from_schema_version, 1 | 2);
    if !is_policy && !is_probe {
        return Err(PluginFault::new(
            ErrorCode::InvalidInput,
            "unsupported state migration namespace or schema version",
        ));
    }
    let mut changes = Vec::with_capacity(req.records.len());
    for record in req.records {
        let migrated = if is_policy {
            migrate_record(
                &record.value,
                req.from_schema_version,
                timezone_offset_minutes,
            )
        } else {
            migrate_probe_record(&record.value, req.from_schema_version)
        }
        .map_err(|msg| {
            PluginFault::new(
                ErrorCode::InvalidInput,
                format!("failed to migrate record {}: {msg}", record.key),
            )
        })?;
        changes.push(StateMigrationChange::Replace {
            key: record.key,
            value: migrated,
        });
    }
    Ok(TypedReply::new(StateMigrationResult { changes }))
}

pub fn migrate_record(
    value: &Value,
    from_schema_version: u32,
    timezone_offset_minutes: i32,
) -> Result<Value, &'static str> {
    let v2 = match from_schema_version {
        1 => v1_to_v2(value, timezone_offset_minutes)?,
        2 => value.clone(),
        _ => return Err("unsupported source schema version"),
    };
    let record: PolicyRecord = v2_to_v3(&v2)?;
    serde_json::to_value(&record).map_err(|_| "failed to encode v3 record")
}

pub fn migrate_probe_record(
    value: &Value,
    from_schema_version: u32,
) -> Result<Value, &'static str> {
    match from_schema_version {
        1 => {
            let old: ProbeRecord =
                serde_json::from_value(value.clone()).map_err(|_| "invalid v1 probe record")?;
            let mut snapshot = old.snapshot.clone();
            let granted_sentinel = snapshot
                .total_granted
                .as_deref()
                .and_then(|s| AmountNano::parse_decimal(s).ok())
                .is_some_and(|v| v >= UNLIMITED_BILLING_SENTINEL);
            let remaining_sentinel = snapshot
                .remaining_balance
                .as_deref()
                .and_then(|s| AmountNano::parse_decimal(s).ok())
                .is_some_and(|v| v >= UNLIMITED_BILLING_SENTINEL);
            if snapshot.unlimited_quota == Some(true) || granted_sentinel || remaining_sentinel {
                snapshot.unlimited_quota = Some(true);
                snapshot.remaining_balance = None;
                snapshot.total_granted = None;
            }
            let migrated =
                ProbeRecord::from_snapshot(old.account_id.clone(), snapshot, None, Some(&old));
            serde_json::to_value(&migrated).map_err(|_| "failed to encode v3 probe record")
        }
        2 => {
            let mut record: ProbeRecord =
                serde_json::from_value(value.clone()).map_err(|_| "invalid v2 probe record")?;
            record.schema = PROBE_SCHEMA_VERSION;
            serde_json::to_value(&record).map_err(|_| "failed to encode v3 probe record")
        }
        _ => Err("unsupported probe source schema version"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v2_custom() -> Value {
        json!({
            "schema": 2,
            "accountId": "acct_1",
            "policyMode": "custom",
            "customPolicy": {
                "cycle": "weekly",
                "maxAmount": "20",
                "baseAmount": "10",
                "maxTotalTokens": 100000,
                "maxRequests": null,
                "stopPercent": 95
            },
            "cycleStartedAtMs": 1_700_000_000_000_i64,
            "nextResetAtMs": 1_700_604_800_000_i64,
            "cycleKey": "weekly:1700000000000",
            "lastResetAtMs": 1_700_000_000_000_i64,
            "lastResetReason": "manual_plugin",
            "resetCount": 1,
            "reconciledUntilMs": 1_700_000_000_000_i64,
            "reconciledIdsAtWatermark": [],
            "trackedRunningIds": [],
            "recentAbsorbedIds": [],
            "durableAmount": "3.2",
            "durableTotalTokens": 5000,
            "durableInputTokens": 3000,
            "durableOutputTokens": 2000,
            "durableRequests": 2,
            "durableUnknownCostRequests": 0,
            "pendingEvents": [],
            "overflowAmount": "0",
            "overflowTotalTokens": 0,
            "overflowInputTokens": 0,
            "overflowOutputTokens": 0,
            "overflowRequests": 0,
            "overflowUnknownCostRequests": 0,
            "overflowMaxCompletedAtMs": 0,
            "exceeded": true,
            "exceededReasons": ["amount"],
            "autoDisabledByPlugin": true,
            "autoDisabledAtMs": 1_700_000_100_000_i64,
            "probeConfig": {
                "enabled": true,
                "vendor": "newapi",
                "intervalMinutes": 30,
                "autoAdjustLimitByRatio": true,
                "groupHint": "vip"
            },
            "probeSnapshot": null,
            "updatedAtMs": 1_700_000_100_000_i64
        })
    }

    #[test]
    fn migrates_v2_policy_and_drops_derived_values() {
        let migrated = migrate_record(&v2_custom(), 2, 480).unwrap();
        let rec: PolicyRecord = serde_json::from_value(migrated).unwrap();
        assert_eq!(rec.schema, 3);
        let cp = rec.custom_policy.unwrap();
        // 用户基准 10 被保留，倍率折算出的 20 不再持久化
        assert_eq!(cp.max_amount.unwrap().to_decimal_string(), "10");
        assert_eq!(cp.stop_percent, Some(95));
        assert_eq!(rec.cycle.cycle_key, "weekly:1700000000000#1");
        assert_eq!(rec.cycle.next_reset_at_ms, Some(1_700_604_800_000));
        assert!(rec.enforcement.auto_disabled_by_plugin);
        assert!(rec.probe_config.auto_adjust_limit_by_ratio);
        assert!(!rec.probe_config.use_upstream_grant_as_base);
        assert_eq!(rec.probe_config.group_hint.as_deref(), Some("vip"));
    }

    #[test]
    fn migrates_v1_custom_and_inherit_records() {
        let v1_custom = json!({
            "schema": 1,
            "accountId": "acct_1",
            "policyMode": "custom",
            "customPolicy": {
                "cycle": "weekly",
                "maxCostUsd": "12.5",
                "maxTotalTokens": 100000,
                "maxRequests": null,
                "stopPercent": 95
            },
            "cycleStartedAtMs": 1_700_000_000_000_i64,
            "cycleKey": "weekly:2023-11-13",
            "lastResetAtMs": 1_700_000_000_000_i64,
            "lastResetReason": "manual_plugin",
            "resetCount": 1,
            "durableCostUsd": "3.2",
            "exceeded": true,
            "exceededReasons": ["cost_usd"],
            "autoDisabledByPlugin": false,
            "autoDisabledAtMs": null,
            "updatedAtMs": 1_700_000_005_000_i64
        });
        let rec: PolicyRecord =
            serde_json::from_value(migrate_record(&v1_custom, 1, 480).unwrap()).unwrap();
        assert_eq!(rec.policy_mode, crate::model::PolicyMode::Custom);
        assert_eq!(
            rec.custom_policy
                .unwrap()
                .max_amount
                .unwrap()
                .to_decimal_string(),
            "12.5"
        );
        assert!(rec.cycle.next_reset_at_ms.is_some());

        let v1_inherit = json!({
            "schema": 1,
            "accountId": "acct_2",
            "policyMode": "inherit_default",
            "customPolicy": null,
            "cycleStartedAtMs": 1_700_000_000_000_i64,
            "updatedAtMs": 1_700_000_000_000_i64
        });
        let rec: PolicyRecord =
            serde_json::from_value(migrate_record(&v1_inherit, 1, 480).unwrap()).unwrap();
        assert_eq!(rec.policy_mode, crate::model::PolicyMode::Unlimited);
        assert!(rec.cycle.next_reset_at_ms.is_none());
    }

    #[test]
    fn tolerates_out_of_range_legacy_values() {
        let mut v2 = v2_custom();
        v2["customPolicy"]["maxAmount"] = json!(12.5);
        v2["customPolicy"]["baseAmount"] = Value::Null;
        v2["customPolicy"]["stopPercent"] = json!(10);
        v2["probeConfig"]["intervalMinutes"] = json!(1);
        v2["probeConfig"]["groupHint"] = json!("g".repeat(100));
        v2["lastResetReason"] = json!("something_new");
        let rec: PolicyRecord =
            serde_json::from_value(migrate_record(&v2, 2, 480).unwrap()).unwrap();
        let cp = rec.custom_policy.unwrap();
        assert_eq!(cp.max_amount.unwrap().to_decimal_string(), "12.5");
        assert_eq!(cp.stop_percent, None);
        assert_eq!(rec.probe_config.interval_minutes, None);
        assert_eq!(rec.probe_config.group_hint.unwrap().chars().count(), 64);
        assert_eq!(
            rec.cycle.last_reset_reason,
            crate::model::ResetReason::Initial
        );
    }

    #[test]
    fn migrates_probe_v1_to_v2_and_cleans_sentinel() {
        let v1_normal = json!({
            "schema": 1,
            "accountId": "acct_1",
            "snapshot": {
                "probedAtMs": 1_700_000_000_000_i64,
                "status": "ok",
                "detectedVendor": "newapi",
                "remainingBalance": "12.5",
                "totalGranted": "20",
                "totalUsed": "7.5",
                "unlimitedQuota": false,
                "detectedGroup": "vip",
                "detectedRatio": "0.5",
                "ratioSource": "newapi:group_ratio[vip]",
                "message": null
            },
            "lastGoodRatio": "0.5",
            "lastGoodRatioSource": "newapi:group_ratio[vip]",
            "lastGoodRatioAtMs": 1_700_000_000_000_i64
        });
        let migrated: ProbeRecord =
            serde_json::from_value(migrate_probe_record(&v1_normal, 1).unwrap()).unwrap();
        assert_eq!(migrated.schema, 3);
        assert_eq!(migrated.last_good_balance.as_deref(), Some("12.5"));
        assert_eq!(migrated.last_good_unlimited_quota, Some(false));
        assert!(migrated.anchor_cycle_key.is_none());

        let v1_sentinel = json!({
            "schema": 1,
            "accountId": "acct_2",
            "snapshot": {
                "probedAtMs": 1_700_000_000_000_i64,
                "status": "ok",
                "detectedVendor": "openai_compat",
                "remainingBalance": "99999999.96524",
                "totalGranted": "100000000",
                "totalUsed": "0.03476",
                "unlimitedQuota": null,
                "detectedGroup": null,
                "detectedRatio": null,
                "ratioSource": null,
                "message": null
            },
            "lastGoodRatio": null,
            "lastGoodRatioSource": null,
            "lastGoodRatioAtMs": null
        });
        let cleaned: ProbeRecord =
            serde_json::from_value(migrate_probe_record(&v1_sentinel, 1).unwrap()).unwrap();
        assert_eq!(cleaned.schema, 3);
        assert_eq!(cleaned.snapshot.unlimited_quota, Some(true));
        assert!(cleaned.snapshot.remaining_balance.is_none());
        assert!(cleaned.snapshot.total_granted.is_none());
        assert_eq!(cleaned.snapshot.total_used.as_deref(), Some("0.03476"));
        assert_eq!(cleaned.last_good_unlimited_quota, Some(true));
        assert!(cleaned.last_good_balance.is_none());

        // v2 -> v3 保留既有锚点字段
        let mut v2_with_anchor = serde_json::to_value(&migrated).unwrap();
        v2_with_anchor["schema"] = json!(2);
        v2_with_anchor["anchorCycleKey"] = json!("weekly:1#0");
        v2_with_anchor["anchorUsageAmount"] = json!("4.5");
        let v3: ProbeRecord =
            serde_json::from_value(migrate_probe_record(&v2_with_anchor, 2).unwrap()).unwrap();
        assert_eq!(v3.schema, 3);
        assert_eq!(v3.anchor_cycle_key.as_deref(), Some("weekly:1#0"));
        assert_eq!(v3.anchor_usage_amount.as_deref(), Some("4.5"));
        assert!(v3.empirical_ratio.is_none());
    }
}
