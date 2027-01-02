use std::fmt;

use serde::{Deserialize, Serialize};

/// 1 单位金额 = 1_000_000_000 nano（9 位小数定点精度，杜绝浮点误差）
pub const NANO_PER_UNIT: u128 = 1_000_000_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AmountNano(pub u128);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseAmountError {
    Empty,
    InvalidFormat,
    Overflow,
}

impl fmt::Display for ParseAmountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("amount must not be empty"),
            Self::InvalidFormat => f.write_str("amount must be a non-negative decimal number"),
            Self::Overflow => f.write_str("amount overflows fixed-point range"),
        }
    }
}

impl std::error::Error for ParseAmountError {}

impl AmountNano {
    pub const ZERO: Self = Self(0);
    pub const ONE: Self = Self(NANO_PER_UNIT);
    /// 有效上游倍率下限（0.001x）
    pub const MIN_RATIO: Self = Self(1_000_000);
    /// 有效上游倍率上限（1000.0x）
    pub const MAX_RATIO: Self = Self(1_000_000_000_000);

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn is_valid_ratio(self) -> bool {
        self.0 >= Self::MIN_RATIO.0 && self.0 <= Self::MAX_RATIO.0
    }

    #[must_use]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    /// 解析非负十进制金额/倍率字符串；超过 9 位小数部分按四舍五入收敛
    pub fn parse_decimal(raw: &str) -> Result<Self, ParseAmountError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ParseAmountError::Empty);
        }
        if trimmed.starts_with('-') || trimmed.starts_with('+') {
            return Err(ParseAmountError::InvalidFormat);
        }
        let mut parts = trimmed.split('.');
        let whole_str = parts.next().ok_or(ParseAmountError::InvalidFormat)?;
        let frac_str = parts.next();
        if parts.next().is_some() {
            return Err(ParseAmountError::InvalidFormat);
        }
        if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ParseAmountError::InvalidFormat);
        }
        let whole: u128 = whole_str.parse().map_err(|_| ParseAmountError::Overflow)?;
        let whole_nano = whole
            .checked_mul(NANO_PER_UNIT)
            .ok_or(ParseAmountError::Overflow)?;

        let frac_nano = match frac_str {
            None => 0_u128,
            Some(frac) => {
                if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ParseAmountError::InvalidFormat);
                }
                let mut acc = 0_u128;
                let bytes = frac.as_bytes();
                for i in 0..9 {
                    acc *= 10;
                    if let Some(&b) = bytes.get(i) {
                        acc += u128::from(b - b'0');
                    }
                }
                if bytes.get(9).is_some_and(|&b| b >= b'5') {
                    acc = acc.checked_add(1).ok_or(ParseAmountError::Overflow)?;
                }
                acc
            }
        };

        let total = whole_nano
            .checked_add(frac_nano)
            .ok_or(ParseAmountError::Overflow)?;
        Ok(Self(total))
    }

    /// 从 JSON 浮点或数字安全构造（用于解析上游 API 响应里的数字字段）
    pub fn from_f64_non_negative(value: f64) -> Option<Self> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let formatted = format!("{value:.9}");
        Self::parse_decimal(&formatted).ok()
    }

    /// 从 JSON 字符串或非负数字解析金额/倍率（避免整数走字符串往返分配）
    #[must_use]
    pub fn from_json_value(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::String(s) => Self::parse_decimal(s).ok(),
            serde_json::Value::Number(n) => n
                .as_u64()
                .and_then(|u| u128::from(u).checked_mul(NANO_PER_UNIT).map(Self))
                .or_else(|| n.as_f64().and_then(Self::from_f64_non_negative)),
            _ => None,
        }
    }

    /// 按“每 1,000,000 Token 单价”折算兜底费用，向上取整到 1 nano
    #[must_use]
    pub fn from_tokens_at_rate(total_tokens: u64, amount_per_1m_tokens: Self) -> Self {
        if total_tokens == 0 || amount_per_1m_tokens.is_zero() {
            return Self::ZERO;
        }
        let numerator = u128::from(total_tokens).saturating_mul(amount_per_1m_tokens.0);
        let million = 1_000_000_u128;
        Self(numerator.saturating_add(million - 1) / million)
    }

    /// 将整数分/配额点数按给定每单位点数（如 New API 的 500_000 或 OpenAI 账单的 100）换算为金额
    #[must_use]
    pub fn from_quota_points(points: u128, points_per_unit: u128) -> Option<Self> {
        if points_per_unit == 0 {
            return None;
        }
        let scaled = points.checked_mul(NANO_PER_UNIT)?;
        // 四舍五入到最近 nano
        let rounded = scaled.checked_add(points_per_unit / 2)? / points_per_unit;
        Some(Self(rounded))
    }

    /// 根据上游倍率换算 CPR 侧等效金额上限：effective_limit = base_amount / upstream_ratio
    /// 例如基准金额 10，上游倍率 0.5（半价）-> 等效上限 20；上游倍率 2.0（双倍）-> 等效上限 5
    #[must_use]
    pub fn divide_by_ratio(self, ratio: Self) -> Option<Self> {
        if ratio.is_zero() {
            return None;
        }
        // 使用 u128 分段计算避免 (self.0 * NANO_PER_UNIT) 溢出：
        // self.0 / ratio.0 * NANO_PER_UNIT + (self.0 % ratio.0) * NANO_PER_UNIT / ratio.0
        let q = self.0 / ratio.0;
        let r = self.0 % ratio.0;
        let high = q.checked_mul(NANO_PER_UNIT)?;
        let low_num = r.checked_mul(NANO_PER_UNIT)?;
        let low = low_num.checked_add(ratio.0 / 2)? / ratio.0;
        high.checked_add(low).map(Self)
    }

    /// 计算百分比阈值对应的目标上限（例如 limit=10, stop_percent=95 -> 9.5）
    #[must_use]
    pub fn apply_percent(self, percent: u8) -> Self {
        if percent >= 100 {
            return self;
        }
        Self(self.0.saturating_mul(u128::from(percent)) / 100)
    }

    /// 格式化为不含尾随小数零的精确十进制字符串
    #[must_use]
    pub fn to_decimal_string(self) -> String {
        let whole = self.0 / NANO_PER_UNIT;
        let frac = self.0 % NANO_PER_UNIT;
        if frac == 0 {
            return whole.to_string();
        }
        let frac_padded = format!("{frac:09}");
        let trimmed = frac_padded.trim_end_matches('0');
        format!("{whole}.{trimmed}")
    }
}

impl fmt::Display for AmountNano {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_decimal_string())
    }
}

impl Serialize for AmountNano {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_decimal_string())
    }
}

impl<'de> Deserialize<'de> for AmountNano {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse_decimal(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_exact_decimals() {
        assert_eq!(AmountNano::parse_decimal("0").unwrap(), AmountNano::ZERO);
        assert_eq!(
            AmountNano::parse_decimal("10").unwrap().to_decimal_string(),
            "10"
        );
        assert_eq!(
            AmountNano::parse_decimal("12.3400")
                .unwrap()
                .to_decimal_string(),
            "12.34"
        );
        assert_eq!(
            AmountNano::parse_decimal("0.000123456")
                .unwrap()
                .to_decimal_string(),
            "0.000123456"
        );
        assert_eq!(
            AmountNano::parse_decimal("0.0000000016")
                .unwrap()
                .to_decimal_string(),
            "0.000000002"
        );
        assert!(AmountNano::parse_decimal("-1").is_err());
        assert!(AmountNano::parse_decimal("1.2.3").is_err());
        assert!(AmountNano::parse_decimal("").is_err());
    }

    #[test]
    fn ratio_division_and_quota_point_conversion() {
        let base = AmountNano::parse_decimal("10").unwrap();
        let half = AmountNano::parse_decimal("0.5").unwrap();
        let double = AmountNano::parse_decimal("2").unwrap();
        assert_eq!(
            base.divide_by_ratio(half).unwrap().to_decimal_string(),
            "20"
        );
        assert_eq!(
            base.divide_by_ratio(double).unwrap().to_decimal_string(),
            "5"
        );
        assert!(base.divide_by_ratio(AmountNano::ZERO).is_none());

        // New API: 1,000,000 points / 500,000 = 2
        let converted = AmountNano::from_quota_points(1_000_000, 500_000).unwrap();
        assert_eq!(converted.to_decimal_string(), "2");
    }

    #[test]
    fn fallback_rate_and_percent_math() {
        let rate = AmountNano::parse_decimal("2.5").unwrap();
        let cost = AmountNano::from_tokens_at_rate(200_000, rate);
        assert_eq!(cost.to_decimal_string(), "0.5");

        let limit = AmountNano::parse_decimal("10").unwrap();
        assert_eq!(limit.apply_percent(95).to_decimal_string(), "9.5");
        assert_eq!(limit.apply_percent(100).to_decimal_string(), "10");
    }

    #[test]
    fn json_value_and_ratio_bounds() {
        use serde_json::json;

        assert_eq!(
            AmountNano::from_json_value(&json!(12))
                .unwrap()
                .to_decimal_string(),
            "12"
        );
        assert_eq!(
            AmountNano::from_json_value(&json!(0.25))
                .unwrap()
                .to_decimal_string(),
            "0.25"
        );
        assert_eq!(
            AmountNano::from_json_value(&json!("3.50"))
                .unwrap()
                .to_decimal_string(),
            "3.5"
        );
        assert!(AmountNano::from_json_value(&json!(-1)).is_none());
        assert!(AmountNano::from_json_value(&json!(null)).is_none());
        assert!(AmountNano::from_f64_non_negative(f64::NAN).is_none());
        assert!(AmountNano::from_f64_non_negative(f64::INFINITY).is_none());
        assert!(AmountNano::from_f64_non_negative(-0.1).is_none());
        assert!(AmountNano::parse_decimal("99999999999999999999999999999999999").is_err());

        assert!(AmountNano::MIN_RATIO.is_valid_ratio());
        assert!(AmountNano::MAX_RATIO.is_valid_ratio());
        assert!(!AmountNano::ZERO.is_valid_ratio());
        assert!(!AmountNano(AmountNano::MAX_RATIO.0 + 1).is_valid_ratio());
    }
}
