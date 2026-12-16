use gateway_plugin_sdk::{Manifest, ManifestError};

pub const PLUGIN_ID: &str = "cpr-community.api-account-quota";
pub const STATE_NAMESPACE: &str = "account_quotas";

pub const AUTHOR_MANIFEST_BYTES: &[u8] = include_bytes!("../../plugin.json");

pub fn manifest() -> Result<Manifest, ManifestError> {
    Manifest::from_author_slice(AUTHOR_MANIFEST_BYTES)
}
