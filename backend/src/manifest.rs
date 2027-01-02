use gateway_plugin_sdk::{Manifest, ManifestError};

pub const PLUGIN_ID: &str = "cpr-community.api-account-quota";
/// 策略、周期排期与原生停用标记（schema v3，可自 v1 / v2 迁移）
pub const POLICY_NAMESPACE: &str = "account_quotas";
/// 权威对账累计与水位（schema v1）
pub const LEDGER_NAMESPACE: &str = "quota_ledgers";
/// 上游余额与倍率探测快照（schema v3，可自 v1 / v2 迁移）
pub const PROBE_NAMESPACE: &str = "quota_probes";

pub const AUTHOR_MANIFEST_BYTES: &[u8] = include_bytes!("../../plugin.json");

pub fn manifest() -> Result<Manifest, ManifestError> {
    Manifest::from_author_slice(AUTHOR_MANIFEST_BYTES)
}
