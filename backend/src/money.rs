use std::fmt;

use serde::{Deserialize, Serialize};

/// 1 USD = 1_000_000_000 nano-USD (9 位小数定点精度，杜绝浮点误差)
pub const NANO_PER_USD: u128 = 1_000_000_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UsdNano(pub u128);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseUsdError {
    Empty,
    InvalidFormat,
    Overflow,
}

impl fmt::Display for ParseUsdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("USD amount must not be empty"),
            Self::InvalidFormat => f.write_str("USD amount must be a non-negative decimal number"),
            Self::Overflow => f.write_str("USD amount overflows fixed-point range"),
        }
    }
}

impl std::error::Error for ParseUsdError {}

impl UsdNano {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    /// 解析非负十进制美元字符串；超过 9 位小数部分按四舍五入收敛到 nano-USD
    pub fn parse_decimal(raw: &str) -> Result<Self, ParseUsdError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ParseUsdError::Empty);
        }
        if trimmed.starts_with('-') || trimmed.starts_with('+') {
            return Err(ParseUsdError::InvalidFormat);
        }
        let mut parts = trimmed.split('.');
        let whole_str = parts.next().ok_or(ParseUsdError::InvalidFormat)?;
        let frac_str = parts.next();
        if parts.next().is_some() {
            return Err(ParseUsdError::InvalidFormat);
        }
        if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ParseUsdError::InvalidFormat);
        }
        let whole: u128 = whole_str.parse().map_err(|_| ParseUsdError::Overflow)?;
        let whole_nano = whole
            .checked_mul(NANO_PER_USD)
            .ok_or(ParseUsdError::Overflow)?;

        let frac_nano = match frac_str {
            None => 0_u128,
            Some(frac) => {
                if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ParseUsdError::InvalidFormat);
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
                    acc = acc.checked_add(1).ok_or(ParseUsdError::Overflow)?;
                }
                acc
            }
        };

        let total = whole_nano
            .checked_add(frac_nano)
            .ok_or(ParseUsdError::Overflow)?;
        Ok(Self(total))
    }

    /// 按“每 1,000,000 Token 单价”折算兜底费用，向上取整到 1 nano-USD（若单价与 token 均大于 0）
    #[must_use]
    pub fn from_tokens_at_rate(total_tokens: u64, usd_per_1m_tokens: Self) -> Self {
        if total_tokens == 0 || usd_per_1m_tokens.is_zero() {
            return Self::ZERO;
        }
        let numerator = u128::from(total_tokens).saturating_mul(usd_per_1m_tokens.0);
        let million = 1_000_000_u128;
        Self(numerator.saturating_add(million - 1) / million)
    }

    /// 计算百分比阈值对应的目标上限（例如 limit=$10, stop_percent=95 -> $9.5）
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
        let whole = self.0 / NANO_PER_USD;
        let frac = self.0 % NANO_PER_USD;
        if frac == 0 {
            return whole.to_string();
        }
        let frac_padded = format!("{frac:09}");
        let trimmed = frac_padded.trim_end_matches('0');
        format!("{whole}.{trimmed}")
    }
}

impl fmt::Display for UsdNano {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_decimal_string())
    }
}

impl Serialize for UsdNano {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_decimal_string())
    }
}

impl<'de> Deserialize<'de> for UsdNano {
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
        assert_eq!(UsdNano::parse_decimal("0").unwrap(), UsdNano::ZERO);
        assert_eq!(
            UsdNano::parse_decimal("10").unwrap().to_decimal_string(),
            "10"
        );
        assert_eq!(
            UsdNano::parse_decimal("12.3400")
                .unwrap()
                .to_decimal_string(),
            "12.34"
        );
        assert_eq!(
            UsdNano::parse_decimal("0.000123456")
                .unwrap()
                .to_decimal_string(),
            "0.000123456"
        );
        // 超过 9 位小数四舍五入
        assert_eq!(
            UsdNano::parse_decimal("0.0000000016")
                .unwrap()
                .to_decimal_string(),
            "0.000000002"
        );
        assert!(UsdNano::parse_decimal("-1").is_err());
        assert!(UsdNano::parse_decimal("1.2.3").is_err());
        assert!(UsdNano::parse_decimal("").is_err());
    }

    #[test]
    fn fallback_rate_and_percent_math() {
        let rate = UsdNano::parse_decimal("2.5").unwrap();
        let cost = UsdNano::from_tokens_at_rate(200_000, rate);
        assert_eq!(cost.to_decimal_string(), "0.5");

        let limit = UsdNano::parse_decimal("10").unwrap();
        assert_eq!(limit.apply_percent(95).to_decimal_string(), "9.5");
        assert_eq!(limit.apply_percent(100).to_decimal_string(), "10");
    }
}
