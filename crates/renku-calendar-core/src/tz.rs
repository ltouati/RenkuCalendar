// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust IANA timezone (`TZID`) resolver & UTC/local converter (`#![forbid(unsafe_code)]`).
//!
//! Reads standard RFC 8536 TZif files (including trailing POSIX TZ footers) from
//! `/boot/system/data/zoneinfo` (RenkuOS/Haiku) or `/usr/share/zoneinfo` (Linux) with
//! canonicalized root confinement, `O_NONBLOCK` bounded reads, and an in-memory cache.
//! Falls back to built-in DST rules for common global IANA zones when no system tzdb is installed.

use crate::datetime::{CivilDate, CivilDateTime, CivilTime, now_civil_utc};
use crate::fs_util::read_regular_text_bounded;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const MAX_TZIF_BYTES: usize = 64 * 1024;
const MAX_TZID_LEN: usize = 64;
const MAX_TZ_CACHE_ENTRIES: usize = 128;

/// Curated list of common IANA timezones for the Edit Event timezone picker.
pub const COMMON_TIMEZONES: &[&str] = &[
    "Local",
    "UTC",
    "Europe/Paris",
    "Europe/London",
    "Europe/Berlin",
    "Europe/Madrid",
    "America/New_York",
    "America/Chicago",
    "America/Denver",
    "America/Los_Angeles",
    "Asia/Tokyo",
    "Asia/Singapore",
    "Australia/Sydney",
];

static SYSTEM_TZ_FALLBACK: OnceLock<String> = OnceLock::new();
static TZIF_CACHE: OnceLock<RwLock<HashMap<String, Option<Vec<u8>>>>> = OnceLock::new();

/// Validates and normalizes an IANA or Windows/Exchange `TZID` string (rejects path traversal and control chars).
pub fn normalize_tzid(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.len() > MAX_TZID_LEN {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("Z")
        || trimmed.eq_ignore_ascii_case("GMT")
        || trimmed.eq_ignore_ascii_case("Etc/UTC")
        || trimmed.eq_ignore_ascii_case("Etc/GMT")
    {
        return Some("UTC".to_string());
    }
    // Map common Windows / Exchange TZIDs seen in real-world .ics invites BEFORE strict IANA char checks.
    let mapped = match trimmed {
        "Romance Standard Time"
        | "W. Europe Standard Time"
        | "Central Europe Standard Time"
        | "Central European Standard Time" => "Europe/Paris",
        "GMT Standard Time" | "Greenwich Standard Time" => "Europe/London",
        "Eastern Standard Time" => "America/New_York",
        "Central Standard Time" => "America/Chicago",
        "Mountain Standard Time" => "America/Denver",
        "Pacific Standard Time" => "America/Los_Angeles",
        "Tokyo Standard Time" => "Asia/Tokyo",
        "Singapore Standard Time" => "Asia/Singapore",
        "AUS Eastern Standard Time" => "Australia/Sydney",
        _ => trimmed,
    };
    if mapped.starts_with('/') || mapped.contains("..") || mapped.contains('\\') {
        return None;
    }
    if !mapped
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
    {
        return None;
    }
    Some(mapped.to_string())
}

fn detect_system_tzid_from_fs() -> String {
    for tz_file in ["/etc/timezone", "/boot/home/config/settings/Time_zone"] {
        if let Ok(content) = read_regular_text_bounded(Path::new(tz_file), 256)
            && let Some(norm) = normalize_tzid(&content)
        {
            return norm;
        }
    }
    for link in ["/etc/localtime", "/boot/home/config/settings/localtime"] {
        if let Ok(target) = std::fs::read_link(link) {
            let s = target.to_string_lossy();
            if let Some(idx) = s.find("zoneinfo/")
                && let Some(norm) = normalize_tzid(&s[idx + "zoneinfo/".len()..])
            {
                return norm;
            }
        }
    }
    "UTC".to_string()
}

/// Detects the current system IANA timezone (via `TZ`, `/etc/timezone`, or `/etc/localtime` symlink),
/// returning `"UTC"` if undetectable. Filesystem probing is cached in-process to avoid per-frame I/O.
pub fn system_tzid() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let stripped = tz.trim().trim_start_matches(':');
        if let Some(norm) = normalize_tzid(stripped) {
            return norm;
        }
    }
    SYSTEM_TZ_FALLBACK
        .get_or_init(detect_system_tzid_from_fs)
        .clone()
}

/// Returns the current wall-clock `CivilDateTime` in the system local timezone.
pub fn now_civil_local() -> CivilDateTime {
    let utc = now_civil_utc();
    utc_to_tz(utc, &system_tzid())
}

/// Returns today's `CivilDate` in the system local timezone.
pub fn today_local() -> CivilDate {
    now_civil_local().date
}

fn cached_tzif_bytes(norm_tzid: &str) -> Option<Vec<u8>> {
    let cache = TZIF_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read()
        && let Some(entry) = guard.get(norm_tzid)
    {
        return entry.clone();
    }
    let loaded = locate_tzif_file(norm_tzid).and_then(|p| read_bounded_tzif(&p).ok());
    if let Ok(mut guard) = cache.write() {
        if guard.len() >= MAX_TZ_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(norm_tzid.to_string(), loaded.clone());
    }
    loaded
}

/// Computes the UTC offset in seconds for `tzid` at a given UTC Unix timestamp.
pub fn utc_offset_secs(tzid: &str, unix_secs: i64) -> Option<i32> {
    let norm = normalize_tzid(tzid)?;
    if norm == "UTC" {
        return Some(0);
    }
    if let Some(bytes) = cached_tzif_bytes(&norm)
        && let Some(off) = parse_tzif_offset(&bytes, unix_secs)
    {
        return Some(off);
    }
    builtin_offset_secs(&norm, unix_secs)
}

/// Converts a UTC `CivilDateTime` into the wall-clock `CivilDateTime` of `target_tzid`.
pub fn utc_to_tz(utc: CivilDateTime, target_tzid: &str) -> CivilDateTime {
    let secs = utc.unix_secs();
    let off = i64::from(utc_offset_secs(target_tzid, secs).unwrap_or(0));
    CivilDateTime::from_unix_secs(secs.saturating_add(off))
}

/// Converts a wall-clock `CivilDateTime` in `source_tzid` into UTC `CivilDateTime`.
pub fn tz_to_utc(local: CivilDateTime, source_tzid: &str) -> CivilDateTime {
    let wall_secs = local.unix_secs();
    // Two-pass refinement handles DST transitions accurately.
    let off1 = i64::from(utc_offset_secs(source_tzid, wall_secs).unwrap_or(0));
    let guess = wall_secs.saturating_sub(off1);
    let off2 = i64::from(utc_offset_secs(source_tzid, guess).unwrap_or(off1 as i32));
    CivilDateTime::from_unix_secs(wall_secs.saturating_sub(off2))
}

/// Converts a wall-clock `CivilDateTime` from `source_tzid` into `target_tzid`.
pub fn convert_tz(dt: CivilDateTime, source_tzid: &str, target_tzid: &str) -> CivilDateTime {
    if normalize_tzid(source_tzid) == normalize_tzid(target_tzid) {
        return dt;
    }
    utc_to_tz(tz_to_utc(dt, source_tzid), target_tzid)
}

/// Converts an event's `(date, time)` stored in optional `event_tzid` to the current
/// system local timezone for display/reminders (no-op if `event_tzid` is `None` or matches local).
pub fn to_display_local(
    date: CivilDate,
    time: CivilTime,
    event_tzid: Option<&str>,
) -> (CivilDate, CivilTime) {
    let Some(src) = event_tzid else {
        return (date, time);
    };
    let dst = system_tzid();
    let out = convert_tz(CivilDateTime::new(date, time), src, &dst);
    (out.date, out.time)
}

fn locate_tzif_file(norm_tzid: &str) -> Option<PathBuf> {
    for root in [
        "/boot/system/data/zoneinfo",
        "/usr/share/zoneinfo",
        "/usr/lib/zoneinfo",
    ] {
        let Ok(canon_root) = std::fs::canonicalize(root) else {
            continue;
        };
        let candidate = canon_root.join(norm_tzid);
        let Ok(canon_cand) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if canon_cand.starts_with(&canon_root) && canon_cand.is_file() {
            return Some(canon_cand);
        }
    }
    None
}

fn read_bounded_tzif(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    let mut f = opts.open(path)?;
    let fd_meta = f.metadata()?;
    if !fd_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tzif is not a regular file",
        ));
    }
    let mut buf = Vec::new();
    let cap = (MAX_TZIF_BYTES as u64).saturating_add(1);
    Read::by_ref(&mut f).take(cap).read_to_end(&mut buf)?;
    if buf.len() > MAX_TZIF_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tzif too large",
        ));
    }
    Ok(buf)
}

fn read_be_u32(b: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    Some(u32::from_be_bytes(b.get(off..end)?.try_into().ok()?))
}

fn read_be_i32(b: &[u8], off: usize) -> Option<i32> {
    let end = off.checked_add(4)?;
    Some(i32::from_be_bytes(b.get(off..end)?.try_into().ok()?))
}

fn read_be_i64(b: &[u8], off: usize) -> Option<i64> {
    let end = off.checked_add(8)?;
    Some(i64::from_be_bytes(b.get(off..end)?.try_into().ok()?))
}

fn valid_utc_offset(off: i32) -> Option<i32> {
    (-86_400..=86_400).contains(&off).then_some(off)
}

/// Parses an RFC 8536 TZif v1/v2/v3 file (including trailing POSIX TZ footer for post-transition
/// timestamps in slim tzdata) and returns the UTC offset in seconds at `unix_secs`.
pub fn parse_tzif_offset(data: &[u8], unix_secs: i64) -> Option<i32> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let (hdr_off, is_64) = if version == b'2' || version == b'3' {
        let v1_isut = read_be_u32(data, 20)? as usize;
        let v1_isstd = read_be_u32(data, 24)? as usize;
        let v1_leap = read_be_u32(data, 28)? as usize;
        let v1_time = read_be_u32(data, 32)? as usize;
        let v1_type = read_be_u32(data, 36)? as usize;
        let v1_char = read_be_u32(data, 40)? as usize;
        let v1_body = v1_time
            .checked_mul(5)?
            .checked_add(v1_type.checked_mul(6)?)?
            .checked_add(v1_char)?
            .checked_add(v1_leap.checked_mul(8)?)?
            .checked_add(v1_isstd)?
            .checked_add(v1_isut)?;
        let off = 44usize.checked_add(v1_body)?;
        if data.get(off..off.checked_add(4)?) == Some(b"TZif") {
            (off, true)
        } else {
            (0, false)
        }
    } else {
        (0, false)
    };

    let isut_cnt = read_be_u32(data, hdr_off.checked_add(20)?)? as usize;
    let isstd_cnt = read_be_u32(data, hdr_off.checked_add(24)?)? as usize;
    let leap_cnt = read_be_u32(data, hdr_off.checked_add(28)?)? as usize;
    let time_cnt = read_be_u32(data, hdr_off.checked_add(32)?)? as usize;
    let type_cnt = read_be_u32(data, hdr_off.checked_add(36)?)? as usize;
    let char_cnt = read_be_u32(data, hdr_off.checked_add(40)?)? as usize;
    if type_cnt == 0 || time_cnt > 4096 || type_cnt > 256 {
        return None;
    }
    let t_size = if is_64 { 8 } else { 4 };
    let times_off = hdr_off.checked_add(44)?;
    let idx_off = times_off.checked_add(time_cnt.checked_mul(t_size)?)?;
    let types_off = idx_off.checked_add(time_cnt)?;

    // Check if unix_secs is after the last explicit transition (slim TZif v2/v3 uses POSIX TZ footer).
    let mut chosen_type: usize = 0;
    let mut past_last_transition = time_cnt == 0;
    if time_cnt > 0 {
        let mut last_idx: Option<usize> = None;
        for i in 0..time_cnt {
            let t = if is_64 {
                read_be_i64(data, times_off.checked_add(i.checked_mul(8)?)?)?
            } else {
                i64::from(read_be_i32(data, times_off.checked_add(i.checked_mul(4)?)?)?)
            };
            if t <= unix_secs {
                last_idx = Some(i);
            } else {
                break;
            }
        }
        if let Some(i) = last_idx {
            chosen_type = usize::from(*data.get(idx_off.checked_add(i)?)?);
            if i + 1 == time_cnt {
                past_last_transition = true;
            }
        }
    }

    if is_64 && past_last_transition {
        let leap_entry = 12usize;
        if let Some(footer_off) = types_off
            .checked_add(type_cnt.checked_mul(6)?)
            .and_then(|o| o.checked_add(char_cnt))
            .and_then(|o| o.checked_add(leap_cnt.checked_mul(leap_entry)?))
            .and_then(|o| o.checked_add(isstd_cnt))
            .and_then(|o| o.checked_add(isut_cnt))
            && let Some(footer_bytes) = data.get(footer_off..)
            && let Ok(footer_str) = std::str::from_utf8(footer_bytes)
        {
            let trimmed = footer_str.trim();
            if !trimmed.is_empty()
                && let Some(off) = eval_posix_tz_footer(trimmed, unix_secs)
            {
                return valid_utc_offset(off);
            }
        }
    }

    if chosen_type >= type_cnt {
        return None;
    }
    let off = read_be_i32(data, types_off.checked_add(chosen_type.checked_mul(6)?)?)?;
    valid_utc_offset(off)
}

/// Evaluates an RFC 8536 POSIX TZ footer string (e.g. `CET-1CEST,M3.5.0,M10.5.0/3`, `EST5EDT,M3.2.0,M11.1.0`,
/// `AEST-10AEDT,M10.1.0,M4.1.0/3`, or `JST-9`) at `unix_secs`.
fn eval_posix_tz_footer(posix: &str, unix_secs: i64) -> Option<i32> {
    let mut parts = posix.split(',');
    let spec = parts.next()?.trim();
    let start_rule = parts.next().map(str::trim);
    let end_rule = parts.next().map(str::trim);

    let (rest, std_off) = parse_posix_name_and_offset(spec)?;
    // POSIX offsets have inverted sign: `CET-1` means UTC+1 (+3600s); `EST5` means UTC-5 (-18000s).
    if rest.is_empty() {
        return Some(std_off);
    }
    let dst_off = match parse_posix_name_and_optional_offset(rest) {
        Some(Some(off)) => off,
        Some(None) => std_off.checked_add(3600)?,
        None => return Some(std_off),
    };
    let (Some(sr), Some(er)) = (start_rule, end_rule) else {
        return Some(std_off);
    };
    let year = CivilDateTime::from_unix_secs(unix_secs).date.year;
    let start_utc = eval_posix_rule_utc(year, sr, std_off)?;
    let end_utc = eval_posix_rule_utc(year, er, dst_off)?;
    let is_dst = if start_utc < end_utc {
        // Northern hemisphere (e.g. Mar -> Oct/Nov)
        unix_secs >= start_utc && unix_secs < end_utc
    } else {
        // Southern hemisphere (e.g. Oct -> Apr)
        unix_secs >= start_utc || unix_secs < end_utc
    };
    Some(if is_dst { dst_off } else { std_off })
}

fn skip_posix_tz_name(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0] == b'<' {
        let end = s.find('>')?;
        return Some(&s[end + 1..]);
    }
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    Some(&s[i..])
}

fn parse_posix_hms_signed(s: &str, invert_sign: bool) -> Option<(i32, &str)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut i = 0;
    let mut neg = false;
    if bytes[0] == b'-' {
        neg = true;
        i = 1;
    } else if bytes[0] == b'+' {
        i = 1;
    }
    let start_digits = i;
    let parse_u = |b: &[u8], pos: &mut usize| -> Option<i32> {
        let s0 = *pos;
        while *pos < b.len() && b[*pos].is_ascii_digit() {
            *pos += 1;
        }
        if *pos == s0 {
            return None;
        }
        std::str::from_utf8(&b[s0..*pos]).ok()?.parse::<i32>().ok()
    };
    let hh = parse_u(bytes, &mut i)?;
    if i == start_digits || hh > 167 {
        return None;
    }
    let mm = if i < bytes.len() && bytes[i] == b':' {
        i += 1;
        parse_u(bytes, &mut i)?
    } else {
        0
    };
    let ss = if i < bytes.len() && bytes[i] == b':' {
        i += 1;
        parse_u(bytes, &mut i)?
    } else {
        0
    };
    let mag = hh
        .checked_mul(3600)?
        .checked_add(mm.checked_mul(60)?)?
        .checked_add(ss)?;
    let signed = if neg ^ invert_sign { -mag } else { mag };
    Some((signed, &s[i..]))
}

fn parse_posix_name_and_offset(s: &str) -> Option<(&str, i32)> {
    let after_name = skip_posix_tz_name(s)?;
    let (off, rest) = parse_posix_hms_signed(after_name, true)?;
    Some((rest, off))
}

fn parse_posix_name_and_optional_offset(s: &str) -> Option<Option<i32>> {
    let after_name = skip_posix_tz_name(s)?;
    if after_name.is_empty() {
        return Some(None);
    }
    let (off, _) = parse_posix_hms_signed(after_name, true)?;
    Some(Some(off))
}

/// Evaluates `Mm.w.d[/time]` rule to UTC Unix seconds using `active_offset_before_transition`.
fn eval_posix_rule_utc(year: i32, rule: &str, active_offset: i32) -> Option<i64> {
    let (date_part, time_part) = match rule.split_once('/') {
        Some((d, t)) => (d, Some(t)),
        None => (rule, None),
    };
    let stripped = date_part.strip_prefix('M')?;
    let mut segs = stripped.split('.');
    let month: u8 = segs.next()?.parse().ok()?;
    let week: u8 = segs.next()?.parse().ok()?;
    let dow_sun0: u8 = segs.next()?.parse().ok()?; // 0 = Sunday .. 6 = Saturday
    if !(1..=12).contains(&month) || !(1..=5).contains(&week) || dow_sun0 > 6 {
        return None;
    }
    let target_mon0 = if dow_sun0 == 0 { 6 } else { dow_sun0 - 1 };
    let date = if week == 5 {
        last_weekday(year, month, target_mon0)?
    } else {
        nth_weekday(year, month, target_mon0, week)?
    };
    let time_secs = if let Some(tp) = time_part {
        i64::from(parse_posix_hms_signed(tp, false)?.0)
    } else {
        2 * 3600
    };
    let midnight_utc = CivilDateTime::new(date, CivilTime { hour: 0, minute: 0 }).unix_secs();
    Some(midnight_utc.saturating_add(time_secs).saturating_sub(i64::from(active_offset)))
}

/// Built-in DST rule fallback for major global IANA zones (used if system tzdb is unavailable).
fn builtin_offset_secs(norm_tzid: &str, unix_secs: i64) -> Option<i32> {
    let dt = CivilDateTime::from_unix_secs(unix_secs);
    let y = dt.date.year;
    match norm_tzid {
        "UTC" => Some(0),
        "Europe/London" => Some(if is_eu_dst(y, unix_secs) { 3600 } else { 0 }),
        "Europe/Paris" | "Europe/Berlin" | "Europe/Madrid" | "Europe/Rome" | "Europe/Brussels"
        | "Europe/Amsterdam" | "Europe/Zurich" => {
            Some(if is_eu_dst(y, unix_secs) { 7200 } else { 3600 })
        }
        "America/New_York" | "America/Toronto" => Some(if is_us_dst(y, unix_secs, -5 * 3600) {
            -4 * 3600
        } else {
            -5 * 3600
        }),
        "America/Chicago" => Some(if is_us_dst(y, unix_secs, -6 * 3600) {
            -5 * 3600
        } else {
            -6 * 3600
        }),
        "America/Denver" => Some(if is_us_dst(y, unix_secs, -7 * 3600) {
            -6 * 3600
        } else {
            -7 * 3600
        }),
        "America/Los_Angeles" => Some(if is_us_dst(y, unix_secs, -8 * 3600) {
            -7 * 3600
        } else {
            -8 * 3600
        }),
        "Asia/Tokyo" => Some(9 * 3600),
        "Asia/Singapore" | "Asia/Shanghai" => Some(8 * 3600),
        "Asia/Kolkata" => Some(5 * 3600 + 1800),
        "Australia/Sydney" => Some(if is_au_dst(y, unix_secs) {
            11 * 3600
        } else {
            10 * 3600
        }),
        _ => None,
    }
}

/// EU DST: last Sunday of March 01:00 UTC -> last Sunday of October 01:00 UTC.
fn is_eu_dst(year: i32, unix_secs: i64) -> bool {
    let start = last_weekday(year, 3, 6)
        .map(|d| CivilDateTime::new(d, CivilTime { hour: 1, minute: 0 }).unix_secs())
        .unwrap_or(0);
    let end = last_weekday(year, 10, 6)
        .map(|d| CivilDateTime::new(d, CivilTime { hour: 1, minute: 0 }).unix_secs())
        .unwrap_or(0);
    unix_secs >= start && unix_secs < end
}

/// US DST: second Sunday of March 02:00 local -> first Sunday of November 02:00 local.
fn is_us_dst(year: i32, unix_secs: i64, std_offset: i64) -> bool {
    let start = nth_weekday(year, 3, 6, 2)
        .map(|d| CivilDateTime::new(d, CivilTime { hour: 2, minute: 0 }).unix_secs() - std_offset)
        .unwrap_or(0);
    let end = nth_weekday(year, 11, 6, 1)
        .map(|d| {
            CivilDateTime::new(d, CivilTime { hour: 2, minute: 0 }).unix_secs()
                - (std_offset + 3600)
        })
        .unwrap_or(0);
    unix_secs >= start && unix_secs < end
}

/// Australia/Sydney DST: 1st Sunday of Oct 02:00 AEST (+10) -> 1st Sunday of Apr 03:00 AEDT (+11).
fn is_au_dst(year: i32, unix_secs: i64) -> bool {
    let end = nth_weekday(year, 4, 6, 1)
        .map(|d| CivilDateTime::new(d, CivilTime { hour: 3, minute: 0 }).unix_secs() - 11 * 3600)
        .unwrap_or(0);
    let start = nth_weekday(year, 10, 6, 1)
        .map(|d| CivilDateTime::new(d, CivilTime { hour: 2, minute: 0 }).unix_secs() - 10 * 3600)
        .unwrap_or(0);
    unix_secs < end || unix_secs >= start
}

fn last_weekday(year: i32, month: u8, weekday_mon0: u8) -> Option<CivilDate> {
    let days = crate::datetime::days_in_month(year, month);
    for day in (1..=days).rev() {
        let d = CivilDate::new(year, month, day)?;
        if d.weekday_mon0() == weekday_mon0 {
            return Some(d);
        }
    }
    None
}

fn nth_weekday(year: i32, month: u8, weekday_mon0: u8, n: u8) -> Option<CivilDate> {
    let days = crate::datetime::days_in_month(year, month);
    let mut seen = 0u8;
    for day in 1..=days {
        let d = CivilDate::new(year, month, day)?;
        if d.weekday_mon0() == weekday_mon0 {
            seen += 1;
            if seen == n {
                return Some(d);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_tzid_windows_aliases_and_rejects_path_traversal() {
        assert_eq!(normalize_tzid("Europe/Paris").as_deref(), Some("Europe/Paris"));
        assert_eq!(normalize_tzid("Etc/UTC").as_deref(), Some("UTC"));
        assert_eq!(normalize_tzid("Z").as_deref(), Some("UTC"));
        assert_eq!(
            normalize_tzid("Romance Standard Time").as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(
            normalize_tzid("W. Europe Standard Time").as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(
            normalize_tzid("Eastern Standard Time").as_deref(),
            Some("America/New_York")
        );
        assert!(normalize_tzid("../../etc/passwd").is_none());
        assert!(normalize_tzid("/etc/passwd").is_none());
        assert!(normalize_tzid("Europe/Paris\nINJECT").is_none());
    }

    #[test]
    fn converts_between_utc_paris_and_new_york_including_midnight_crossing_and_sydney_dst() {
        // Winter (Dec 31 2026): Paris = UTC+1, New York = UTC-5
        let utc_winter = CivilDateTime::new(
            CivilDate::new(2026, 12, 31).unwrap(),
            CivilTime::new(15, 0).unwrap(),
        );
        let paris_w = utc_to_tz(utc_winter, "Europe/Paris");
        assert_eq!(paris_w.time, CivilTime::new(16, 0).unwrap());
        let ny_w = convert_tz(paris_w, "Europe/Paris", "America/New_York");
        assert_eq!(ny_w.time, CivilTime::new(10, 0).unwrap());

        // Midnight crossing: 23:00 America/New_York Dec 30 -> 05:00 Europe/Paris Dec 31
        let late_ny = CivilDateTime::new(
            CivilDate::new(2026, 12, 30).unwrap(),
            CivilTime::new(23, 0).unwrap(),
        );
        let next_day_paris = convert_tz(late_ny, "America/New_York", "Europe/Paris");
        assert_eq!(next_day_paris.date, CivilDate::new(2026, 12, 31).unwrap());
        assert_eq!(next_day_paris.time, CivilTime::new(5, 0).unwrap());

        // Summer (Jul 15 2026): Paris = UTC+2, New York = UTC-4, Sydney = UTC+10 (winter)
        let utc_summer = CivilDateTime::new(
            CivilDate::new(2026, 7, 15).unwrap(),
            CivilTime::new(15, 0).unwrap(),
        );
        let paris_s = utc_to_tz(utc_summer, "Europe/Paris");
        assert_eq!(paris_s.time, CivilTime::new(17, 0).unwrap());
        let ny_s = convert_tz(paris_s, "Europe/Paris", "America/New_York");
        assert_eq!(ny_s.time, CivilTime::new(11, 0).unwrap());
        assert_eq!(builtin_offset_secs("Australia/Sydney", utc_summer.unix_secs()), Some(10 * 3600));
        assert_eq!(builtin_offset_secs("Australia/Sydney", utc_winter.unix_secs()), Some(11 * 3600));

        // Round-trip tz_to_utc -> utc_to_tz
        let rt = tz_to_utc(paris_s, "Europe/Paris");
        assert_eq!(rt, utc_summer);
    }

    #[test]
    fn evaluates_tzif_v2_with_posix_tz_footer_beyond_last_transition() {
        // Minimal slim TZif v2 with 0 transitions and POSIX footer `CET-1CEST,M3.5.0,M10.5.0/3`
        let mut data = Vec::new();
        // v1 header (44 bytes): 0 transitions, 1 type, 4 char bytes
        data.extend_from_slice(b"TZif2");
        data.extend_from_slice(&[0u8; 15]);
        data.extend_from_slice(&0u32.to_be_bytes()); // isut
        data.extend_from_slice(&0u32.to_be_bytes()); // isstd
        data.extend_from_slice(&0u32.to_be_bytes()); // leap
        data.extend_from_slice(&0u32.to_be_bytes()); // time
        data.extend_from_slice(&1u32.to_be_bytes()); // type
        data.extend_from_slice(&4u32.to_be_bytes()); // char
        // v1 body: 1 ttinfo (6 bytes: +3600, 0, 0) + 4 chars ("CET\0")
        data.extend_from_slice(&3600i32.to_be_bytes());
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(b"CET\0");
        // v2 header (44 bytes): 0 transitions, 1 type, 4 char bytes
        data.extend_from_slice(b"TZif2");
        data.extend_from_slice(&[0u8; 15]);
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&4u32.to_be_bytes());
        // v2 body
        data.extend_from_slice(&3600i32.to_be_bytes());
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(b"CET\0");
        // POSIX TZ footer
        data.extend_from_slice(b"\nCET-1CEST,M3.5.0,M10.5.0/3\n");

        let jan = CivilDateTime::new(CivilDate::new(2045, 1, 15).unwrap(), CivilTime::new(12, 0).unwrap()).unix_secs();
        let jul = CivilDateTime::new(CivilDate::new(2045, 7, 15).unwrap(), CivilTime::new(12, 0).unwrap()).unix_secs();
        assert_eq!(parse_tzif_offset(&data, jan), Some(3600));
        assert_eq!(parse_tzif_offset(&data, jul), Some(7200));
    }
}
