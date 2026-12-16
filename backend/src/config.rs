use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{cycle::CycleMode, money::UsdNano};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnknownCostMode {
    #[default]
    #[serde(rename = "warn_only")]
    WarnOnly,
    #[serde(rename = "fallback_per_1m_tokens")]
    FallbackPer1mTokens,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfig {
    pub auto_disable_on_limit: bool,
    pub auto_reset_on_native_reenable: bool,
    pub enforce_on_pinned_session: bool,
    pub warning_percent: u8,
    pub stop_percent: u8,
    pub timezone_offset_minutes: i32,
    pub default_cycle: CycleMode,
    pub default_max_cost_usd: Option<UsdNano>,
    pub default_max_total_tokens: Option<u64>,
    pub default_max_requests: Option<u64>,
    pub unknown_cost_mode: UnknownCostMode,
    #[serde(rename = "fallbackUsdPer1MTokens")]
    pub fallback_usd_per_1m_tokens: UsdNano,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            auto_disable_on_limit: true,
            auto_reset_on_native_reenable: true,
            enforce_on_pinned_session: true,
            warning_percent: 80,
            stop_percent: 100,
            timezone_offset_minutes: 480,
            default_cycle: CycleMode::Manual,
            default_max_cost_usd: None,
            default_max_total_tokens: None,
            default_max_requests: None,
            unknown_cost_mode: UnknownCostMode::WarnOnly,
            fallback_usd_per_1m_tokens: UsdNano::ZERO,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawPluginConfig {
    auto_disable_on_limit: bool,
    auto_reset_on_native_reenable: bool,
    enforce_on_pinned_session: bool,
    warning_percent: u8,
    stop_percent: u8,
    timezone_offset_minutes: i32,
    default_cycle: CycleMode,
    default_max_cost_usd: String,
    default_max_total_tokens: u64,
    default_max_requests: u64,
    unknown_cost_mode: UnknownCostMode,
    #[serde(rename = "fallbackUsdPer1MTokens")]
    fallback_usd_per_1m_tokens: String,
}

impl Default for RawPluginConfig {
    fn default() -> Self {
        Self {
            auto_disable_on_limit: true,
            auto_reset_on_native_reenable: true,
            enforce_on_pinned_session: true,
            warning_percent: 80,
            stop_percent: 100,
            timezone_offset_minutes: 480,
            default_cycle: CycleMode::Manual,
            default_max_cost_usd: String::new(),
            default_max_total_tokens: 0,
            default_max_requests: 0,
            unknown_cost_mode: UnknownCostMode::WarnOnly,
            fallback_usd_per_1m_tokens: "0".to_owned(),
        }
    }
}

impl PluginConfig {
    /// 从握手配置解析，拒绝非法数值并回退合理边界
    pub fn from_handshake_value(value: &Value) -> Result<Self, String> {
        let raw: RawPluginConfig = if value.is_null() {
            RawPluginConfig::default()
        } else {
            serde_json::from_value(value.clone())
                .map_err(|_| "invalid plugin configuration object".to_owned())?
        };
        if !(1..=99).contains(&raw.warning_percent) {
            return Err("warningPercent must be between 1 and 99".to_owned());
        }
        if !(50..=100).contains(&raw.stop_percent) {
            return Err("stopPercent must be between 50 and 100".to_owned());
        }
        if !(-720..=840).contains(&raw.timezone_offset_minutes) {
            return Err("timezoneOffsetMinutes must be between -720 and 840".to_owned());
        }
        let default_max_cost_usd = parse_optional_positive_usd(&raw.default_max_cost_usd)?;
        let fallback_usd_per_1m_tokens = if raw.fallback_usd_per_1m_tokens.trim().is_empty() {
            UsdNano::ZERO
        } else {
            UsdNano::parse_decimal(&raw.fallback_usd_per_1m_tokens)
                .map_err(|e| format!("fallbackUsdPer1MTokens: {e}"))?
        };
        Ok(Self {
            auto_disable_on_limit: raw.auto_disable_on_limit,
            auto_reset_on_native_reenable: raw.auto_reset_on_native_reenable,
            enforce_on_pinned_session: raw.enforce_on_pinned_session,
            warning_percent: raw.warning_percent,
            stop_percent: raw.stop_percent,
            timezone_offset_minutes: raw.timezone_offset_minutes,
            default_cycle: raw.default_cycle,
            default_max_cost_usd,
            default_max_total_tokens: (raw.default_max_total_tokens > 0)
                .then_some(raw.default_max_total_tokens),
            default_max_requests: (raw.default_max_requests > 0)
                .then_some(raw.default_max_requests),
            unknown_cost_mode: raw.unknown_cost_mode,
            fallback_usd_per_1m_tokens,
        })
    }
}

pub fn parse_optional_positive_usd(raw: &str) -> Result<Option<UsdNano>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = UsdNano::parse_decimal(trimmed).map_err(|e| format!("invalid USD value: {e}"))?;
    Ok((!parsed.is_zero()).then_some(parsed))
}
