// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust Gregorian civil calendar & time primitives (Howard Hinnant algorithm),
//! weekday/week/month grid helpers, and RFC 5545 / RFC 3339 date-time parsing.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Gregorian calendar date (`year`, `month` 1..=12, `day` 1..=31).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CivilDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

/// Wall-clock time (`hour` 0..=23, `minute` 0..=59).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CivilTime {
    pub hour: u8,
    pub minute: u8,
}

/// Combined local civil date and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CivilDateTime {
    pub date: CivilDate,
    pub time: CivilTime,
}

impl CivilDate {
    pub fn new(year: i32, month: u8, day: u8) -> Option<Self> {
        if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        let max_d = days_in_month(year, month);
        if day < 1 || day > max_d {
            return None;
        }
        Some(Self { year, month, day })
    }

    /// Days since Unix epoch (1970-01-01 = 0), using Howard Hinnant's algorithm.
    pub fn days_since_epoch(self) -> i64 {
        let y = i64::from(self.year) - if self.month <= 2 { 1 } else { 0 };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let m = i64::from(self.month);
        let d = i64::from(self.day);
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Converts days since Unix epoch (1970-01-01 = 0) back to `CivilDate`.
    pub fn from_days_since_epoch(z: i64) -> Self {
        let z = z + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = mp + if mp < 10 { 3 } else { -9 };
        let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
        Self {
            year,
            month: m as u8,
            day: d as u8,
        }
    }

    pub fn add_days(self, delta: i64) -> Self {
        Self::from_days_since_epoch(self.days_since_epoch().saturating_add(delta))
    }

    pub fn add_months(self, delta_months: i32) -> Self {
        let total = (self.year * 12 + i32::from(self.month) - 1).saturating_add(delta_months);
        let year = total.div_euclid(12).clamp(1, 9999);
        let month = (total.rem_euclid(12) + 1) as u8;
        let day = self.day.min(days_in_month(year, month));
        Self { year, month, day }
    }

    /// Weekday index: Monday = 0, Tuesday = 1, ..., Sunday = 6.
    pub fn weekday_mon0(self) -> u8 {
        // 1970-01-01 was Thursday (index 3 when Mon=0)
        (self.days_since_epoch() + 3).rem_euclid(7) as u8
    }

    /// Monday of the ISO week containing `self`.
    pub fn week_start_monday(self) -> Self {
        self.add_days(-i64::from(self.weekday_mon0()))
    }

    /// Returns a 42-cell (6 weeks × 7 days, Mon–Sun) month calendar grid.
    pub fn month_grid_42(year: i32, month: u8) -> [Self; 42] {
        let first = Self::new(year, month, 1).unwrap_or(Self {
            year: 2026,
            month: 1,
            day: 1,
        });
        let start = first.week_start_monday();
        let mut grid = [start; 42];
        for (i, cell) in grid.iter_mut().enumerate() {
            *cell = start.add_days(i as i64);
        }
        grid
    }

    /// Formats as ISO `YYYY-MM-DD`.
    pub fn to_iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Formats as RFC 5545 `YYYYMMDD`.
    pub fn to_ics_date(self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }

    /// Parses `YYYY-MM-DD` or `YYYYMMDD`.
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
            let y: i32 = s[0..4].parse().ok()?;
            let m: u8 = s[5..7].parse().ok()?;
            let d: u8 = s[8..10].parse().ok()?;
            return Self::new(y, m, d);
        }
        if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
            let y: i32 = s[0..4].parse().ok()?;
            let m: u8 = s[4..6].parse().ok()?;
            let d: u8 = s[6..8].parse().ok()?;
            return Self::new(y, m, d);
        }
        None
    }

    pub fn month_name_key(month: u8) -> &'static str {
        match month {
            1 => "January",
            2 => "February",
            3 => "March",
            4 => "April",
            5 => "May",
            6 => "June",
            7 => "July",
            8 => "August",
            9 => "September",
            10 => "October",
            11 => "November",
            12 => "December",
            _ => "January",
        }
    }

    pub fn month_short_key(month: u8) -> &'static str {
        match month {
            1 => "Jan",
            2 => "Feb",
            3 => "Mar",
            4 => "Apr",
            5 => "May",
            6 => "Jun",
            7 => "Jul",
            8 => "Aug",
            9 => "Sep",
            10 => "Oct",
            11 => "Nov",
            12 => "Dec",
            _ => "Jan",
        }
    }

    pub fn weekday_name_key(mon0: u8) -> &'static str {
        match mon0 % 7 {
            0 => "Monday",
            1 => "Tuesday",
            2 => "Wednesday",
            3 => "Thursday",
            4 => "Friday",
            5 => "Saturday",
            _ => "Sunday",
        }
    }

    pub fn weekday_short_key(mon0: u8) -> &'static str {
        match mon0 % 7 {
            0 => "Mon",
            1 => "Tue",
            2 => "Wed",
            3 => "Thu",
            4 => "Fri",
            5 => "Sat",
            _ => "Sun",
        }
    }

    pub fn weekday_ics_code(mon0: u8) -> &'static str {
        match mon0 % 7 {
            0 => "MO",
            1 => "TU",
            2 => "WE",
            3 => "TH",
            4 => "FR",
            5 => "SA",
            _ => "SU",
        }
    }
}

impl fmt::Display for CivilDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl CivilTime {
    pub fn new(hour: u8, minute: u8) -> Option<Self> {
        if hour < 24 && minute < 60 {
            Some(Self { hour, minute })
        } else {
            None
        }
    }

    pub fn minutes_since_midnight(self) -> u16 {
        u16::from(self.hour) * 60 + u16::from(self.minute)
    }

    pub fn from_minutes(total: u16) -> Self {
        let clamped = total.min(23 * 60 + 59);
        Self {
            hour: (clamped / 60) as u8,
            minute: (clamped % 60) as u8,
        }
    }

    pub fn to_hhmm(self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    /// Parses `HH:MM`, `H:MM`, `HHMM`, or `HHMMSS` safely without panicking on non-ASCII UTF-8.
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if !s.is_ascii() {
            return None;
        }
        if let Some((h_str, rest)) = s.split_once(':') {
            if !(1..=2).contains(&h_str.len()) || rest.len() < 2 {
                return None;
            }
            let m_str = &rest[..2];
            if rest.len() > 2 && rest.as_bytes()[2] != b':' {
                return None;
            }
            let h: u8 = h_str.parse().ok()?;
            let m: u8 = m_str.parse().ok()?;
            return Self::new(h, m);
        }
        if (s.len() == 4 || s.len() == 6) && s.bytes().all(|b| b.is_ascii_digit()) {
            let h: u8 = s[0..2].parse().ok()?;
            let m: u8 = s[2..4].parse().ok()?;
            return Self::new(h, m);
        }
        None
    }
}

impl fmt::Display for CivilTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

impl CivilDateTime {
    pub fn new(date: CivilDate, time: CivilTime) -> Self {
        Self { date, time }
    }

    pub fn to_ics_utc(self) -> String {
        format!(
            "{:04}{:02}{:02}T{:02}{:02}00Z",
            self.date.year, self.date.month, self.date.day, self.time.hour, self.time.minute
        )
    }

    pub fn to_rfc3339_utc(self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:00Z",
            self.date.year, self.date.month, self.date.day, self.time.hour, self.time.minute
        )
    }

    /// Parses RFC 5545 (`YYYYMMDDTHHMMSS[Z]` or `YYYYMMDD`) or RFC 3339 (`YYYY-MM-DDTHH:MM[:SS][Z|±HH:MM]`).
    /// Converts explicit `±HH:MM` / `±HHMM` timezone offsets into UTC so serialized `Z` timestamps stay accurate.
    /// Returns `(CivilDateTime, is_all_day)`.
    pub fn parse_flexible(raw: &str) -> Option<(Self, bool)> {
        let s = raw.trim();
        if !s.is_ascii() {
            return None;
        }
        if let Some((d_part, t_part)) = s.split_once('T').or_else(|| s.split_once('t')) {
            let date = CivilDate::parse(d_part)?;
            let t_clean = t_part.trim_end_matches(['Z', 'z']);
            let (t_core, offset_secs) = if let Some(idx) = t_clean.find(['+', '-']) {
                let sign: i64 = if t_clean.as_bytes()[idx] == b'+' { 1 } else { -1 };
                let off_str = &t_clean[idx + 1..];
                let (oh, om) = if let Some((h, m)) = off_str.split_once(':') {
                    (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
                } else if off_str.len() == 4 {
                    (off_str[0..2].parse::<i64>().ok()?, off_str[2..4].parse::<i64>().ok()?)
                } else {
                    return None;
                };
                if oh > 23 || om > 59 {
                    return None;
                }
                (&t_clean[..idx], sign * (oh * 3600 + om * 60))
            } else {
                (t_clean, 0i64)
            };
            let time = CivilTime::parse(t_core)?;
            let local_dt = Self { date, time };
            let utc_dt = if offset_secs != 0 {
                Self::from_unix_secs(local_dt.unix_secs().saturating_sub(offset_secs))
            } else {
                local_dt
            };
            return Some((utc_dt, false));
        }
        let date = CivilDate::parse(s)?;
        Some((
            Self {
                date,
                time: CivilTime { hour: 0, minute: 0 },
            },
            true,
        ))
    }

    pub fn unix_secs(self) -> i64 {
        self.date.days_since_epoch() * 86_400 + i64::from(self.time.minutes_since_midnight()) * 60
    }

    pub fn from_unix_secs(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        let hour = (rem / 3600) as u8;
        let minute = ((rem % 3600) / 60) as u8;
        Self {
            date: CivilDate::from_days_since_epoch(days),
            time: CivilTime { hour, minute },
        }
    }
}

pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_civil_utc() -> CivilDateTime {
    CivilDateTime::from_unix_secs(now_unix_secs() as i64)
}

pub fn today_utc() -> CivilDate {
    now_civil_utc().date
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_epoch_weekday_and_leap_year_math() {
        let epoch = CivilDate::new(1970, 1, 1).unwrap();
        assert_eq!(epoch.days_since_epoch(), 0);
        assert_eq!(epoch.weekday_mon0(), 3); // Thursday

        let tue = CivilDate::new(2026, 12, 29).unwrap();
        assert_eq!(tue.weekday_mon0(), 1); // Tuesday
        assert_eq!(tue.week_start_monday(), CivilDate::new(2026, 12, 28).unwrap());
        assert_eq!(CivilDate::from_days_since_epoch(tue.days_since_epoch()), tue);

        assert!(is_leap_year(2024));
        assert!(!is_leap_year(2026));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert!(CivilDate::new(2026, 2, 29).is_none());

        let grid = CivilDate::month_grid_42(2026, 12);
        assert_eq!(grid[0], CivilDate::new(2026, 11, 30).unwrap()); // Monday before Dec 1 (Tue)
        assert_eq!(grid[1], CivilDate::new(2026, 12, 1).unwrap());
        assert_eq!(grid[29], CivilDate::new(2026, 12, 29).unwrap());
    }

    #[test]
    fn parses_rfc5545_and_rfc3339_datetimes() {
        let (dt, all_day) = CivilDateTime::parse_flexible("20261229T140000Z").unwrap();
        assert!(!all_day);
        assert_eq!(dt.date, CivilDate::new(2026, 12, 29).unwrap());
        assert_eq!(dt.time, CivilTime::new(14, 0).unwrap());

        let (dt2, all_day2) = CivilDateTime::parse_flexible("2026-12-29T15:30:00+01:00").unwrap();
        assert!(!all_day2);
        assert_eq!(dt2.time, CivilTime::new(14, 30).unwrap());

        let (dt_neg, _) = CivilDateTime::parse_flexible("2026-12-29T23:00:00-02:00").unwrap();
        assert_eq!(dt_neg.date, CivilDate::new(2026, 12, 30).unwrap());
        assert_eq!(dt_neg.time, CivilTime::new(1, 0).unwrap());

        // Single-digit hour & non-ASCII safety (must never panic!)
        assert_eq!(CivilTime::parse("9:30"), CivilTime::new(9, 30));
        assert!(CivilTime::parse("12:0é").is_none());
        assert!(CivilDateTime::parse_flexible("2026-12-29T12:0€").is_none());

        let (dt3, all_day3) = CivilDateTime::parse_flexible("20261229").unwrap();
        assert!(all_day3);
        assert_eq!(dt3.date, CivilDate::new(2026, 12, 29).unwrap());
    }
}
