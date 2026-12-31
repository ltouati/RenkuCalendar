// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure, unit-testable state transitions for the Event modal's interactive
//! calendar date picker and 24-hour time picker.

use renku_calendar_core::datetime::{CivilDate, CivilTime};

/// Minimum event duration enforced when adjusting end time in the time picker.
pub const MIN_PICKER_DURATION_MINUTES: u16 = 15;

pub fn apply_picked_start_time(
    cur_start: CivilTime,
    cur_end: CivilTime,
    new_start: CivilTime,
) -> (CivilTime, CivilTime) {
    let prev_dur = cur_end
        .minutes_since_midnight()
        .saturating_sub(cur_start.minutes_since_midnight())
        .max(MIN_PICKER_DURATION_MINUTES);
    let start_m = new_start.minutes_since_midnight();
    let end_m = start_m.saturating_add(prev_dur).min(23u16 * 60 + 59);
    (new_start, CivilTime::from_minutes(end_m))
}

pub fn apply_picked_end_time(cur_start: CivilTime, new_end: CivilTime) -> CivilTime {
    let min_end = cur_start
        .minutes_since_midnight()
        .saturating_add(MIN_PICKER_DURATION_MINUTES)
        .min(23u16 * 60 + 59);
    let clamped = new_end.minutes_since_midnight().max(min_end).min(23u16 * 60 + 59);
    CivilTime::from_minutes(clamped)
}

pub fn step_time_minutes(time: CivilTime, delta_minutes: i32) -> CivilTime {
    let cur = i32::from(time.minutes_since_midnight());
    let next = cur.saturating_add(delta_minutes).clamp(0, 23 * 60 + 59) as u16;
    CivilTime::from_minutes(next)
}

pub fn format_duration_compact(start: CivilTime, end: CivilTime) -> String {
    let mins = end
        .minutes_since_midnight()
        .saturating_sub(start.minutes_since_midnight());
    let h = mins / 60;
    let m = mins % 60;
    match (h, m) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m:02}m"),
    }
}

pub fn format_duration_compact_dates(
    start_date: CivilDate,
    start: CivilTime,
    end_date: CivilDate,
    end: CivilTime,
) -> String {
    if end_date <= start_date {
        return format_duration_compact(start, end);
    }
    let day_diff = (end_date.days_since_epoch() - start_date.days_since_epoch()).max(0);
    let total_mins = (day_diff * 24 * 60 + i64::from(end.minutes_since_midnight())
        - i64::from(start.minutes_since_midnight()))
    .max(0);
    let d = total_mins / (24 * 60);
    let rem = total_mins % (24 * 60);
    let h = rem / 60;
    let m = rem % 60;
    match (d, h, m) {
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m:02}m"),
        (d, 0, 0) => format!("{d}d"),
        (d, h, 0) => format!("{d}d {h}h"),
        (d, h, m) => format!("{d}d {h}h {m:02}m"),
    }
}

pub fn step_picker_month(year: i32, month: u8, delta_months: i32) -> (i32, u8) {
    let base = CivilDate::new(year, month, 1).unwrap_or(CivilDate {
        year: 2026,
        month: 1,
        day: 1,
    });
    let next = base.add_months(delta_months);
    (next.year, next.month)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picking_start_time_preserves_duration_and_clamps_end_of_day() {
        let cur_s = CivilTime { hour: 14, minute: 0 };
        let cur_e = CivilTime { hour: 15, minute: 30 }; // 90 min
        let (ns, ne) = apply_picked_start_time(cur_s, cur_e, CivilTime { hour: 9, minute: 15 });
        assert_eq!(ns, CivilTime { hour: 9, minute: 15 });
        assert_eq!(ne, CivilTime { hour: 10, minute: 45 });

        // Late-night start clamps end to 23:59 cleanly
        let (late_s, late_e) =
            apply_picked_start_time(cur_s, cur_e, CivilTime { hour: 23, minute: 30 });
        assert_eq!(late_s, CivilTime { hour: 23, minute: 30 });
        assert_eq!(late_e, CivilTime { hour: 23, minute: 59 });
    }

    #[test]
    fn picking_end_time_enforces_15_min_minimum_after_start() {
        let start = CivilTime { hour: 14, minute: 0 };
        assert_eq!(
            apply_picked_end_time(start, CivilTime { hour: 16, minute: 45 }),
            CivilTime { hour: 16, minute: 45 }
        );
        // Earlier than start clamps to start + 15 min
        assert_eq!(
            apply_picked_end_time(start, CivilTime { hour: 12, minute: 0 }),
            CivilTime { hour: 14, minute: 15 }
        );
        // Near midnight clamps to 23:59
        assert_eq!(
            apply_picked_end_time(CivilTime { hour: 23, minute: 50 }, CivilTime { hour: 23, minute: 55 }),
            CivilTime { hour: 23, minute: 59 }
        );
    }

    #[test]
    fn step_time_minutes_clamps_within_day() {
        assert_eq!(
            step_time_minutes(CivilTime { hour: 10, minute: 55 }, 5),
            CivilTime { hour: 11, minute: 0 }
        );
        assert_eq!(
            step_time_minutes(CivilTime { hour: 0, minute: 0 }, -5),
            CivilTime { hour: 0, minute: 0 }
        );
        assert_eq!(
            step_time_minutes(CivilTime { hour: 23, minute: 55 }, 10),
            CivilTime { hour: 23, minute: 59 }
        );
    }

    #[test]
    fn format_duration_and_month_stepping_handle_boundaries() {
        assert_eq!(
            format_duration_compact(
                CivilTime { hour: 10, minute: 0 },
                CivilTime { hour: 10, minute: 45 }
            ),
            "45m"
        );
        assert_eq!(
            format_duration_compact(
                CivilTime { hour: 10, minute: 0 },
                CivilTime { hour: 12, minute: 0 }
            ),
            "2h"
        );
        assert_eq!(
            format_duration_compact(
                CivilTime { hour: 10, minute: 15 },
                CivilTime { hour: 11, minute: 45 }
            ),
            "1h 30m"
        );
        assert_eq!(step_picker_month(2026, 12, 1), (2027, 1));
        assert_eq!(step_picker_month(2026, 1, -1), (2025, 12));
    }
}
