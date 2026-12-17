//! `plugin.state.migrate`：`account_quotas` 从 v1 / v2 迁移到 v3。
//!
//! v3 拆分了状态：本命名空间只保留策略、周期排期与原生停用标记。宿主迁移协议只允许
//! 原键 keep/replace/delete，不能向新命名空间写入，因此旧账本累计与探测快照不迁移：
//! 账本在下一轮对账时从周期起点重新扫描宿主权威用量重建，探测快照在下次探测时生成。

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::host::{StateMigrationChange, StateMigrationRequest, StateMigrationResult},
    client::{TypedCall, TypedReply},
};
use serde_json::Value;

use crate::{
    legacy::{v1_to_v2, v2_to_v3},
    manifest::POLICY_NAMESPACE,
    model::{POLICY_SCHEMA_VERSION, PolicyRecord},
};

pub async fn handle_state_migrate(
    call: TypedCall<StateMigrationRequest>,
    timezone_offset_minutes: i32,
) -> Result<TypedReply<StateMigrationResult>, PluginFault> {
    let req = call.request;
    if req.namespace != POLICY_NAMESPACE
        || req.to_schema_version != POLICY_SCHEMA_VERSION
        || !matches!(req.from_schema_version, 1 | 2)
    {
        return Err(PluginFault::new(
            ErrorCode::InvalidInput,
            "unsupported state migration namespace or schema version",
        ));
    }
    let mut changes = Vec::with_capacity(req.records.len());
    for record in req.records {
        let migrated = migrate_record(
            &record.value,
            req.from_schema_version,
            timezone_offset_minutes,
        )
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
}
