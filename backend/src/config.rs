use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::money::AmountNano;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnknownCostMode {
    #[default]
    #[serde(rename = "warn_only")]
    WarnOnly,
    #[serde(rename = "fallback_per_1m_tokens")]
    FallbackPer1mTokens,
}

/// 插件全局配置。默认值只在 [`Default`] 中定义一次，
/// 测试会断言它与 `plugin.json` 的 `configurationSchema` 默认值保持一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfig {
    pub auto_disable_on_limit: bool,
    pub auto_reset_on_native_reenable: bool,
    pub enforce_on_pinned_session: bool,
    pub warning_percent: u8,
    pub stop_percent: u8,
    pub timezone_offset_minutes: i32,
    pub unknown_cost_mode: UnknownCostMode,
    #[serde(rename = "fallbackAmountPer1MTokens")]
    pub fallback_amount_per_1m_tokens: AmountNano,
    pub upstream_probe_interval_minutes: u32,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            auto_disable_on_limit: true,
            // 原生「启用」信号含义不唯一（可能来自其他管理操作或自动化），清零额度不可撤销，默认关闭
            auto_reset_on_native_reenable: false,
            enforce_on_pinned_session: true,
            warning_percent: 80,
            stop_percent: 100,
            timezone_offset_minutes: 480,
            unknown_cost_mode: UnknownCostMode::WarnOnly,
            fallback_amount_per_1m_tokens: AmountNano::ZERO,
            upstream_probe_interval_minutes: 15,
        }
    }
}

/// 握手配置的原始反序列化结构：允许新旧 `fallback*Per1MTokens` 字段共存（避免从 v0.1.0 升级时
/// 宿主补齐默认字段触发 serde duplicate field），同时忽略已移除的 v0.1.0 `default*` 字段。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawPluginConfig {
    auto_disable_on_limit: bool,
    auto_reset_on_native_reenable: bool,
    enforce_on_pinned_session: bool,
    warning_percent: u8,
    stop_percent: u8,
    timezone_offset_minutes: i32,
    unknown_cost_mode: UnknownCostMode,
    #[serde(
        rename = "fallbackAmountPer1MTokens",
        deserialize_with = "opt_amount_or_empty"
    )]
    fallback_amount_per_1m_tokens: Option<AmountNano>,
    #[serde(
        rename = "fallbackUsdPer1MTokens",
        deserialize_with = "opt_amount_or_empty"
    )]
    legacy_fallback_usd_per_1m_tokens: Option<AmountNano>,
    upstream_probe_interval_minutes: u32,
}

impl Default for RawPluginConfig {
    fn default() -> Self {
        let defaults = PluginConfig::default();
        Self {
            auto_disable_on_limit: defaults.auto_disable_on_limit,
            auto_reset_on_native_reenable: defaults.auto_reset_on_native_reenable,
            enforce_on_pinned_session: defaults.enforce_on_pinned_session,
            warning_percent: defaults.warning_percent,
            stop_percent: defaults.stop_percent,
            timezone_offset_minutes: defaults.timezone_offset_minutes,
            unknown_cost_mode: defaults.unknown_cost_mode,
            fallback_amount_per_1m_tokens: None,
            legacy_fallback_usd_per_1m_tokens: None,
            upstream_probe_interval_minutes: defaults.upstream_probe_interval_minutes,
        }
    }
}

impl From<RawPluginConfig> for PluginConfig {
    fn from(raw: RawPluginConfig) -> Self {
        let fallback_amount_per_1m_tokens = match (
            raw.fallback_amount_per_1m_tokens,
            raw.legacy_fallback_usd_per_1m_tokens,
        ) {
            (Some(current), _) if !current.is_zero() => current,
            (_, Some(legacy)) if !legacy.is_zero() => legacy,
            _ => AmountNano::ZERO,
        };
        Self {
            auto_disable_on_limit: raw.auto_disable_on_limit,
            auto_reset_on_native_reenable: raw.auto_reset_on_native_reenable,
            enforce_on_pinned_session: raw.enforce_on_pinned_session,
            warning_percent: raw.warning_percent,
            stop_percent: raw.stop_percent,
            timezone_offset_minutes: raw.timezone_offset_minutes,
            unknown_cost_mode: raw.unknown_cost_mode,
            fallback_amount_per_1m_tokens,
            upstream_probe_interval_minutes: raw.upstream_probe_interval_minutes,
        }
    }
}

impl<'de> Deserialize<'de> for PluginConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        RawPluginConfig::deserialize(deserializer).map(Self::from)
    }
}

fn opt_amount_or_empty<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<AmountNano>, D::Error> {
    let Some(raw) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(Some(AmountNano::ZERO));
    }
    AmountNano::parse_decimal(&raw)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

impl PluginConfig {
    /// 从握手配置解析并校验数值边界
    pub fn from_handshake_value(value: &Value) -> Result<Self, String> {
        let config: Self = if value.is_null() {
            Self::default()
        } else {
            serde_json::from_value(value.clone())
                .map_err(|e| format!("invalid plugin configuration: {e}"))?
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(1..=99).contains(&self.warning_percent) {
            return Err("warningPercent must be between 1 and 99".to_owned());
        }
        if !(50..=100).contains(&self.stop_percent) {
            return Err("stopPercent must be between 50 and 100".to_owned());
        }
        if !(-720..=840).contains(&self.timezone_offset_minutes) {
            return Err("timezoneOffsetMinutes must be between -720 and 840".to_owned());
        }
        if !(5..=1440).contains(&self.upstream_probe_interval_minutes) {
            return Err("upstreamProbeIntervalMinutes must be between 5 and 1440".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_legacy_alias_and_empty_amount() {
        let cfg = PluginConfig::from_handshake_value(&json!({
            "fallbackUsdPer1MTokens": "1.5",
            "unknownCostMode": "fallback_per_1m_tokens"
        }))
        .unwrap();
        assert_eq!(cfg.fallback_amount_per_1m_tokens.to_decimal_string(), "1.5");
        let cfg = PluginConfig::from_handshake_value(&json!({ "fallbackAmountPer1MTokens": "" }))
            .unwrap();
        assert!(cfg.fallback_amount_per_1m_tokens.is_zero());
        assert!(PluginConfig::from_handshake_value(&json!({ "stopPercent": 10 })).is_err());
    }

    #[test]
    fn parses_v0_1_0_upgraded_config_with_both_fallback_keys() {
        let upgraded = json!({
            "autoDisableOnLimit": true,
            "autoResetOnNativeReenable": true,
            "enforceOnPinnedSession": true,
            "warningPercent": 80,
            "stopPercent": 100,
            "timezoneOffsetMinutes": 480,
            "defaultCycle": "weekly",
            "defaultMaxCostUsd": "10",
            "defaultMaxTotalTokens": 1000,
            "defaultMaxRequests": 50,
            "unknownCostMode": "fallback_per_1m_tokens",
            "fallbackUsdPer1MTokens": "1.5",
            "fallbackAmountPer1MTokens": "0",
            "upstreamProbeIntervalMinutes": 15
        });
        let cfg = PluginConfig::from_handshake_value(&upgraded).unwrap();
        assert!(cfg.auto_reset_on_native_reenable);
        assert_eq!(cfg.fallback_amount_per_1m_tokens.to_decimal_string(), "1.5");

        let overridden = json!({
            "fallbackUsdPer1MTokens": "1.5",
            "fallbackAmountPer1MTokens": "2.25"
        });
        let cfg = PluginConfig::from_handshake_value(&overridden).unwrap();
        assert_eq!(
            cfg.fallback_amount_per_1m_tokens.to_decimal_string(),
            "2.25"
        );
    }
}
