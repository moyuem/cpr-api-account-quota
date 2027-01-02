use serde::{Deserialize, Serialize};

pub const MS_PER_MINUTE: i64 = 60_000;
pub const MS_PER_DAY: i64 = 86_400_000;
pub const MS_PER_WEEK: i64 = 7 * MS_PER_DAY;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CycleMode {
    #[default]
    Manual,
    Daily,
    /// 每周（固定 7 天滚动周期，从保存策略/自定义首周期起算）
    Weekly,
    /// 每月（自然月，次月 1 日 00:00 重置；首周期可自定义天数）
    Monthly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleSchedule {
    pub cycle_key: String,
    pub start_ms: i64,
    pub next_reset_at_ms: Option<i64>,
}

/// 从策略保存或手动重置时刻 `anchor_ms` 计算初始周期与首次重置时间。
/// - `first_reset_at_ms` 优先（需大于 `anchor_ms`）
/// - 其次 `first_cycle_days`（如设置 4 天表示首个周期 4 天后自动重置）
/// - 否则使用该模式的标准周期长度（Daily=1天，Weekly=7天，Monthly=下个自然月 1 日 00:00）
#[must_use]
pub fn schedule_initial_cycle(
    mode: CycleMode,
    anchor_ms: i64,
    timezone_offset_minutes: i32,
    first_cycle_days: Option<u32>,
    first_reset_at_ms: Option<i64>,
) -> CycleSchedule {
    let custom_end = first_reset_at_ms.filter(|&ts| ts > anchor_ms).or_else(|| {
        first_cycle_days
            .filter(|&days| days > 0)
            .map(|days| anchor_ms.saturating_add(i64::from(days).saturating_mul(MS_PER_DAY)))
    });

    match mode {
        CycleMode::Manual => CycleSchedule {
            cycle_key: format!("manual:{anchor_ms}"),
            start_ms: anchor_ms,
            next_reset_at_ms: None,
        },
        CycleMode::Daily => {
            let next = custom_end.unwrap_or_else(|| anchor_ms.saturating_add(MS_PER_DAY));
            CycleSchedule {
                cycle_key: format!("daily:{anchor_ms}"),
                start_ms: anchor_ms,
                next_reset_at_ms: Some(next),
            }
        }
        CycleMode::Weekly => {
            let next = custom_end.unwrap_or_else(|| anchor_ms.saturating_add(MS_PER_WEEK));
            CycleSchedule {
                cycle_key: format!("weekly:{anchor_ms}"),
                start_ms: anchor_ms,
                next_reset_at_ms: Some(next),
            }
        }
        CycleMode::Monthly => {
            let next = custom_end
                .unwrap_or_else(|| next_natural_month_start_ms(anchor_ms, timezone_offset_minutes));
            CycleSchedule {
                cycle_key: format!("monthly:{anchor_ms}"),
                start_ms: anchor_ms,
                next_reset_at_ms: Some(next),
            }
        }
    }
}

/// 当 `now_ms >= current_next_reset_at_ms` 时推进到包含 `now_ms` 的新周期。
/// - `Daily` 每次前进 1 天（24 小时）
/// - `Weekly` 每次前进 7 天（例如首周期 4 天结束后，后续严格每 7 天重置）
/// - `Monthly` 后续按自然月（每月 1 日本地 00:00）滚动
#[must_use]
pub fn advance_cycle_if_due(
    mode: CycleMode,
    current_next_reset_at_ms: Option<i64>,
    now_ms: i64,
    timezone_offset_minutes: i32,
) -> Option<CycleSchedule> {
    if mode == CycleMode::Manual {
        return None;
    }
    let due_at = current_next_reset_at_ms?;
    if now_ms < due_at {
        return None;
    }

    let (start_ms, next_reset_at_ms, prefix) = match mode {
        CycleMode::Manual => return None,
        CycleMode::Daily => {
            let elapsed = now_ms.saturating_sub(due_at);
            let steps = elapsed / MS_PER_DAY;
            let start = due_at.saturating_add(steps.saturating_mul(MS_PER_DAY));
            let next = start.saturating_add(MS_PER_DAY);
            (start, next, "daily")
        }
        CycleMode::Weekly => {
            let elapsed = now_ms.saturating_sub(due_at);
            let steps = elapsed / MS_PER_WEEK;
            let start = due_at.saturating_add(steps.saturating_mul(MS_PER_WEEK));
            let next = start.saturating_add(MS_PER_WEEK);
            (start, next, "weekly")
        }
        CycleMode::Monthly => {
            let mut start = due_at;
            let mut next = next_natural_month_start_ms(start, timezone_offset_minutes);
            while now_ms >= next {
                start = next;
                next = next_natural_month_start_ms(start, timezone_offset_minutes);
            }
            (start, next, "monthly")
        }
    };

    Some(CycleSchedule {
        cycle_key: format!("{prefix}:{start_ms}"),
        start_ms,
        next_reset_at_ms: Some(next_reset_at_ms),
    })
}

/// 计算 `anchor_ms` 所在自然月的下个月 1 日本地 00:00 对应的 UTC 毫秒时间戳
#[must_use]
pub fn next_natural_month_start_ms(anchor_ms: i64, timezone_offset_minutes: i32) -> i64 {
    let offset_ms = i64::from(timezone_offset_minutes) * MS_PER_MINUTE;
    let local_ms = anchor_ms.saturating_add(offset_ms);
    let local_days = local_ms.div_euclid(MS_PER_DAY);
    let (year, month, _) = civil_from_days(local_days);
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next_month_start_days = days_from_civil(next_year, next_month, 1);
    next_month_start_days * MS_PER_DAY - offset_ms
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
    fn weekly_custom_first_cycle_then_rolls_by_7_days() {
        let save_ms = days_from_civil(2026, 12, 17) * MS_PER_DAY + 4 * 3_600_000;
        // 首个周期只剩 4 天
        let first = schedule_initial_cycle(CycleMode::Weekly, save_ms, 480, Some(4), None);
        assert_eq!(first.start_ms, save_ms);
        assert_eq!(first.next_reset_at_ms, Some(save_ms + 4 * MS_PER_DAY));

        // 第 3 天尚未到期
        assert!(
            advance_cycle_if_due(
                CycleMode::Weekly,
                first.next_reset_at_ms,
                save_ms + 3 * MS_PER_DAY,
                480
            )
            .is_none()
        );

        // 第 4 天到期 -> 触发重置，后续自动按 7 天滚动
        let second = advance_cycle_if_due(
            CycleMode::Weekly,
            first.next_reset_at_ms,
            save_ms + 4 * MS_PER_DAY + 1000,
            480,
        )
        .expect("should roll over at day 4");
        assert_eq!(second.start_ms, save_ms + 4 * MS_PER_DAY);
        assert_eq!(second.next_reset_at_ms, Some(save_ms + 11 * MS_PER_DAY));
    }

    #[test]
    fn monthly_natural_calendar_rollover_with_utc8() {
        // 2026-12-17 12:00 UTC+8
        let save_ms = days_from_civil(2026, 12, 17) * MS_PER_DAY + 4 * 3_600_000;
        let first = schedule_initial_cycle(CycleMode::Monthly, save_ms, 480, None, None);
        let jan1_utc8 = days_from_civil(2027, 1, 1) * MS_PER_DAY - 480 * MS_PER_MINUTE;
        let feb1_utc8 = days_from_civil(2027, 2, 1) * MS_PER_DAY - 480 * MS_PER_MINUTE;
        assert_eq!(first.next_reset_at_ms, Some(jan1_utc8));

        let next = advance_cycle_if_due(CycleMode::Monthly, first.next_reset_at_ms, jan1_utc8, 480)
            .expect("should roll on Jan 1 00:00 UTC+8");
        assert_eq!(next.start_ms, jan1_utc8);
        assert_eq!(next.next_reset_at_ms, Some(feb1_utc8));

        // 跳过多个自然月（跨闰年 2 月）仍应推进到包含 now_ms 的当月
        let mar15_2024_utc = days_from_civil(2024, 3, 15) * MS_PER_DAY;
        let dec1_2023_utc = days_from_civil(2023, 12, 1) * MS_PER_DAY;
        let jumped =
            advance_cycle_if_due(CycleMode::Monthly, Some(dec1_2023_utc), mar15_2024_utc, 0)
                .expect("should advance across multiple months");
        assert_eq!(jumped.start_ms, days_from_civil(2024, 3, 1) * MS_PER_DAY);
        assert_eq!(
            jumped.next_reset_at_ms,
            Some(days_from_civil(2024, 4, 1) * MS_PER_DAY)
        );
    }

    #[test]
    fn first_reset_at_takes_precedence_and_multi_period_daily_rolls() {
        let anchor = 10_000_i64;
        let explicit = anchor + 3_600_000;
        let sched = schedule_initial_cycle(CycleMode::Daily, anchor, 0, Some(5), Some(explicit));
        assert_eq!(sched.next_reset_at_ms, Some(explicit));

        // 3 天半后到达，应直接跳过 3 个完整日周期
        let rolled = advance_cycle_if_due(
            CycleMode::Daily,
            sched.next_reset_at_ms,
            explicit + 3 * MS_PER_DAY + 500,
            0,
        )
        .expect("should skip elapsed daily periods");
        assert_eq!(rolled.start_ms, explicit + 3 * MS_PER_DAY);
        assert_eq!(rolled.next_reset_at_ms, Some(explicit + 4 * MS_PER_DAY));
    }
}
