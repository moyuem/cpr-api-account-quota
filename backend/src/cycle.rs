use serde::{Deserialize, Serialize};

const MS_PER_MINUTE: i64 = 60_000;
const MS_PER_DAY: i64 = 86_400_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CycleMode {
    #[default]
    Manual,
    Daily,
    Weekly,
    Monthly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleWindow {
    pub cycle_key: String,
    pub start_ms: i64,
    pub next_reset_at_ms: Option<i64>,
}

/// 根据周期模式、当前 UTC 毫秒时间戳与本地时区偏移（分钟），计算当前周期键与起止边界
#[must_use]
pub fn current_cycle_window(
    mode: CycleMode,
    now_ms: i64,
    timezone_offset_minutes: i32,
    manual_anchor_ms: i64,
) -> CycleWindow {
    let offset_ms = i64::from(timezone_offset_minutes) * MS_PER_MINUTE;
    match mode {
        CycleMode::Manual => CycleWindow {
            cycle_key: format!("manual:{manual_anchor_ms}"),
            start_ms: manual_anchor_ms,
            next_reset_at_ms: None,
        },
        CycleMode::Daily => {
            let local_ms = now_ms.saturating_add(offset_ms);
            let local_days = local_ms.div_euclid(MS_PER_DAY);
            let (year, month, day) = civil_from_days(local_days);
            let start_ms = local_days * MS_PER_DAY - offset_ms;
            let next_reset_at_ms = (local_days + 1) * MS_PER_DAY - offset_ms;
            CycleWindow {
                cycle_key: format!("daily:{year:04}-{month:02}-{day:02}"),
                start_ms,
                next_reset_at_ms: Some(next_reset_at_ms),
            }
        }
        CycleMode::Weekly => {
            let local_ms = now_ms.saturating_add(offset_ms);
            let local_days = local_ms.div_euclid(MS_PER_DAY);
            // 1970-01-01 是星期四 (offset 3 from Monday)
            let days_since_monday = (local_days + 3).rem_euclid(7);
            let monday_days = local_days - days_since_monday;
            let (year, month, day) = civil_from_days(monday_days);
            let start_ms = monday_days * MS_PER_DAY - offset_ms;
            let next_reset_at_ms = (monday_days + 7) * MS_PER_DAY - offset_ms;
            CycleWindow {
                cycle_key: format!("weekly:{year:04}-{month:02}-{day:02}"),
                start_ms,
                next_reset_at_ms: Some(next_reset_at_ms),
            }
        }
        CycleMode::Monthly => {
            let local_ms = now_ms.saturating_add(offset_ms);
            let local_days = local_ms.div_euclid(MS_PER_DAY);
            let (year, month, _) = civil_from_days(local_days);
            let month_start_days = days_from_civil(year, month, 1);
            let (next_year, next_month) = if month == 12 {
                (year + 1, 1)
            } else {
                (year, month + 1)
            };
            let next_month_start_days = days_from_civil(next_year, next_month, 1);
            let start_ms = month_start_days * MS_PER_DAY - offset_ms;
            let next_reset_at_ms = next_month_start_days * MS_PER_DAY - offset_ms;
            CycleWindow {
                cycle_key: format!("monthly:{year:04}-{month:02}"),
                start_ms,
                next_reset_at_ms: Some(next_reset_at_ms),
            }
        }
    }
}

/// Howard Hinnant 算法：自 1970-01-01 的天数转公历 (year, month 1..=12, day 1..=31)
#[must_use]
pub fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Howard Hinnant 算法：公历 (year, month 1..=12, day 1..=31) 转自 1970-01-01 的天数
#[must_use]
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip_leap_years() {
        for &(y, m, d) in &[
            (1970, 1, 1),
            (2024, 2, 29),
            (2026, 12, 17),
            (2026, 12, 31),
            (2027, 1, 1),
        ] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }

    #[test]
    fn daily_weekly_monthly_windows_with_utc8() {
        // 2026-12-16T16:30:00Z == 2026-12-17 00:30:00 UTC+8 (Thursday)
        let now_ms = days_from_civil(2026, 12, 16) * MS_PER_DAY + 16 * 3_600_000 + 30 * 60_000;
        let daily = current_cycle_window(CycleMode::Daily, now_ms, 480, 0);
        assert_eq!(daily.cycle_key, "daily:2026-12-17");
        assert_eq!(
            daily.start_ms,
            days_from_civil(2026, 12, 16) * MS_PER_DAY + 16 * 3_600_000
        );
        assert_eq!(daily.next_reset_at_ms, Some(daily.start_ms + MS_PER_DAY));

        let weekly = current_cycle_window(CycleMode::Weekly, now_ms, 480, 0);
        // 2026-12-17 is Thursday -> Monday is 2026-12-14
        assert_eq!(weekly.cycle_key, "weekly:2026-12-14");
        assert_eq!(
            weekly.next_reset_at_ms,
            Some(weekly.start_ms + 7 * MS_PER_DAY)
        );

        let monthly = current_cycle_window(CycleMode::Monthly, now_ms, 480, 0);
        assert_eq!(monthly.cycle_key, "monthly:2026-12");
        let jan_1_utc8_ms = days_from_civil(2027, 1, 1) * MS_PER_DAY - 480 * MS_PER_MINUTE;
        assert_eq!(monthly.next_reset_at_ms, Some(jan_1_utc8_ms));
    }
}
