// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Bounded RFC 5545 `RRULE` parser, serializer, and occurrence expander.

use crate::datetime::CivilDate;
use serde::{Deserialize, Serialize};

/// Hard safety cap on expanded occurrences to prevent CPU/memory DoS from hostile `.ics` files.
pub const MAX_EXPANSION_OCCURRENCES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl Frequency {
    pub fn as_ics(self) -> &'static str {
        match self {
            Self::Daily => "DAILY",
            Self::Weekly => "WEEKLY",
            Self::Monthly => "MONTHLY",
            Self::Yearly => "YEARLY",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "DAILY" => Some(Self::Daily),
            "WEEKLY" => Some(Self::Weekly),
            "MONTHLY" => Some(Self::Monthly),
            "YEARLY" => Some(Self::Yearly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurrenceRule {
    pub freq: Frequency,
    pub interval: u16,
    pub count: Option<u32>,
    pub until: Option<CivilDate>,
    /// Weekday indices (Mon=0..Sun=6) for `BYDAY`.
    pub by_day: Vec<u8>,
}

impl RecurrenceRule {
    pub fn weekly_on(mon0: u8) -> Self {
        Self {
            freq: Frequency::Weekly,
            interval: 1,
            count: None,
            until: None,
            by_day: vec![mon0 % 7],
        }
    }

    pub fn daily() -> Self {
        Self {
            freq: Frequency::Daily,
            interval: 1,
            count: None,
            until: None,
            by_day: Vec::new(),
        }
    }

    pub fn monthly() -> Self {
        Self {
            freq: Frequency::Monthly,
            interval: 1,
            count: None,
            until: None,
            by_day: Vec::new(),
        }
    }

    pub fn yearly() -> Self {
        Self {
            freq: Frequency::Yearly,
            interval: 1,
            count: None,
            until: None,
            by_day: Vec::new(),
        }
    }

    /// Parses an RFC 5545 `RRULE` value such as `FREQ=WEEKLY;INTERVAL=1;BYDAY=TU`.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().strip_prefix("RRULE:").unwrap_or(raw.trim());
        let mut freq = None;
        let mut interval = 1u16;
        let mut count = None;
        let mut until = None;
        let mut by_day = Vec::new();

        for part in trimmed.split(';') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            match k.trim().to_ascii_uppercase().as_str() {
                "FREQ" => freq = Frequency::parse(v),
                "INTERVAL" => {
                    if let Ok(n) = v.trim().parse::<u16>() {
                        interval = n.clamp(1, 366);
                    }
                }
                "COUNT" => {
                    if let Ok(c) = v.trim().parse::<u32>() {
                        count = Some(c.clamp(1, 100_000));
                    }
                }
                "UNTIL" => {
                    let date_part = v.trim().split('T').next().unwrap_or(v.trim());
                    until = CivilDate::parse(date_part);
                }
                "BYDAY" => {
                    for tok in v.split(',') {
                        let code = tok.trim().to_ascii_uppercase();
                        if !code.is_ascii() {
                            continue;
                        }
                        let day_suffix = if code.len() >= 2 {
                            &code[code.len() - 2..]
                        } else {
                            &code
                        };
                        let idx = match day_suffix {
                            "MO" => Some(0),
                            "TU" => Some(1),
                            "WE" => Some(2),
                            "TH" => Some(3),
                            "FR" => Some(4),
                            "SA" => Some(5),
                            "SU" => Some(6),
                            _ => None,
                        };
                        if let Some(d) = idx
                            && !by_day.contains(&d)
                        {
                            by_day.push(d);
                        }
                    }
                }
                _ => {}
            }
        }

        Some(Self {
            freq: freq?,
            interval,
            count,
            until,
            by_day,
        })
    }

    pub fn to_ics(&self) -> String {
        let mut parts = vec![format!("FREQ={}", self.freq.as_ics())];
        if self.interval > 1 {
            parts.push(format!("INTERVAL={}", self.interval));
        }
        if let Some(c) = self.count {
            parts.push(format!("COUNT={c}"));
        }
        if let Some(u) = self.until {
            parts.push(format!("UNTIL={}T235959Z", u.to_ics_date()));
        }
        if !self.by_day.is_empty() {
            let days: Vec<&str> = self
                .by_day
                .iter()
                .map(|&d| CivilDate::weekday_ics_code(d))
                .collect();
            parts.push(format!("BYDAY={}", days.join(",")));
        }
        parts.join(";")
    }

    /// Expands occurrence dates starting at `start` that fall within `[range_start, range_end]`.
    pub fn expand_dates(
        &self,
        start: CivilDate,
        range_start: CivilDate,
        range_end: CivilDate,
    ) -> Vec<CivilDate> {
        if range_end < start || range_end < range_start {
            return Vec::new();
        }
        let max_date = self.until.map_or(range_end, |u| u.min(range_end));
        let max_count = self.count.map(|c| c as usize);
        let step = i64::from(self.interval.max(1));

        let mut results = Vec::new();
        let mut produced = 0usize;

        match self.freq {
            Frequency::Daily => {
                let mut cur = if max_count.is_none() && range_start > start {
                    let delta = range_start.days_since_epoch() - start.days_since_epoch();
                    let jumps = delta / step;
                    start.add_days(jumps * step)
                } else {
                    start
                };
                let mut guard = 0usize;
                while cur <= max_date && guard < 10_000 {
                    guard += 1;
                    if let Some(mc) = max_count
                        && produced >= mc
                    {
                        break;
                    }
                    produced += 1;
                    if cur >= range_start {
                        results.push(cur);
                        if results.len() >= MAX_EXPANSION_OCCURRENCES {
                            break;
                        }
                    }
                    let next = cur.add_days(step);
                    if next <= cur {
                        break;
                    }
                    cur = next;
                }
            }
            Frequency::Weekly => {
                let mut days = if self.by_day.is_empty() {
                    vec![start.weekday_mon0()]
                } else {
                    let mut d = self.by_day.clone();
                    d.sort_unstable();
                    d
                };
                days.dedup();
                let start_mon = start.week_start_monday();
                let mut week_mon = if max_count.is_none() && range_start > start_mon {
                    let delta_days = range_start.days_since_epoch() - start_mon.days_since_epoch();
                    let week_stride = 7 * step;
                    let jumps = delta_days / week_stride;
                    start_mon.add_days(jumps * week_stride)
                } else {
                    start_mon
                };
                let mut guard = 0usize;
                while week_mon <= max_date && guard < 4096 {
                    guard += 1;
                    for &wd in &days {
                        let cand = week_mon.add_days(i64::from(wd));
                        if cand < start {
                            continue;
                        }
                        if cand > max_date {
                            return results;
                        }
                        if let Some(mc) = max_count
                            && produced >= mc
                        {
                            return results;
                        }
                        produced += 1;
                        if cand >= range_start {
                            results.push(cand);
                            if results.len() >= MAX_EXPANSION_OCCURRENCES {
                                return results;
                            }
                        }
                    }
                    let next = week_mon.add_days(7 * step);
                    if next <= week_mon {
                        break;
                    }
                    week_mon = next;
                }
            }
            Frequency::Monthly => {
                let stride = i32::from(self.interval.max(1));
                let mut i = if max_count.is_none() && range_start > start {
                    let months_diff = (range_start.year - start.year) * 12
                        + (i32::from(range_start.month) - i32::from(start.month));
                    (months_diff / stride).saturating_sub(1).max(0)
                } else {
                    0
                };
                let mut prev: Option<CivilDate> = None;
                let mut guard = 0usize;
                while guard < 2048 {
                    guard += 1;
                    if let Some(mc) = max_count
                        && produced >= mc
                    {
                        break;
                    }
                    let cand = start.add_months(i.saturating_mul(stride));
                    if prev == Some(cand) || cand > max_date {
                        break;
                    }
                    prev = Some(cand);
                    produced += 1;
                    if cand >= range_start {
                        results.push(cand);
                        if results.len() >= MAX_EXPANSION_OCCURRENCES {
                            break;
                        }
                    }
                    i += 1;
                }
            }
            Frequency::Yearly => {
                let stride = 12 * i32::from(self.interval.max(1));
                let mut i = if max_count.is_none() && range_start > start {
                    let yrs = range_start.year - start.year;
                    (yrs / i32::from(self.interval.max(1))).saturating_sub(1).max(0)
                } else {
                    0
                };
                let mut prev: Option<CivilDate> = None;
                let mut guard = 0usize;
                while guard < 512 {
                    guard += 1;
                    if let Some(mc) = max_count
                        && produced >= mc
                    {
                        break;
                    }
                    let cand = start.add_months(i.saturating_mul(stride));
                    if prev == Some(cand) || cand > max_date {
                        break;
                    }
                    prev = Some(cand);
                    produced += 1;
                    if cand >= range_start {
                        results.push(cand);
                        if results.len() >= MAX_EXPANSION_OCCURRENCES {
                            break;
                        }
                    }
                    i += 1;
                }
            }
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serializes_and_expands_weekly_rrule() {
        let r = RecurrenceRule::parse("FREQ=WEEKLY;INTERVAL=1;BYDAY=TU,TH;COUNT=4").unwrap();
        assert_eq!(r.to_ics(), "FREQ=WEEKLY;COUNT=4;BYDAY=TU,TH");

        let start = CivilDate::new(2026, 12, 29).unwrap(); // Tuesday
        let end = CivilDate::new(2027, 1, 31).unwrap();
        let occ = r.expand_dates(start, start, end);
        assert_eq!(
            occ,
            vec![
                CivilDate::new(2026, 12, 29).unwrap(),
                CivilDate::new(2026, 12, 31).unwrap(),
                CivilDate::new(2027, 1, 5).unwrap(),
                CivilDate::new(2027, 1, 7).unwrap(),
            ]
        );
    }

    #[test]
    fn caps_hostile_count_fast_forwards_old_rules_and_rejects_utf8_byday() {
        let r = RecurrenceRule::parse("FREQ=DAILY;COUNT=99999999").unwrap();
        assert_eq!(r.count, Some(100_000));

        // Non-ASCII BYDAY must not panic
        let r_utf8 = RecurrenceRule::parse("FREQ=WEEKLY;BYDAY=€,TU").unwrap();
        assert_eq!(r_utf8.by_day, vec![1]);

        // Unbounded daily event started 3 years ago still expands into 2026-12!
        let old_daily = RecurrenceRule::daily();
        let occ_2026 = old_daily.expand_dates(
            CivilDate::new(2023, 1, 1).unwrap(),
            CivilDate::new(2026, 12, 28).unwrap(),
            CivilDate::new(2026, 12, 31).unwrap(),
        );
        assert_eq!(occ_2026.len(), 4);

        let r2 = RecurrenceRule::parse("FREQ=DAILY;UNTIL=20261231T235959Z").unwrap();
        let occ = r2.expand_dates(
            CivilDate::new(2026, 12, 28).unwrap(),
            CivilDate::new(2026, 12, 28).unwrap(),
            CivilDate::new(2027, 1, 10).unwrap(),
        );
        assert_eq!(occ.len(), 4);
    }
}
