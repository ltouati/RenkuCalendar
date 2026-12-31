// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! RFC 5545 iCalendar (`VCALENDAR`) parser and serializer supporting both
//! `VEVENT` (Calendar events, `RRULE`, `VALARM`) and `VTODO` (Tasks, priorities,
//! completion timestamps, subtasks, and Renku cross-links).

use crate::datetime::{CivilDate, CivilDateTime, CivilTime, now_unix_secs};
use crate::fs_util::sanitize_display_text;
use crate::model::{
    AttendeeStatus, CalendarEvent, EventAttendee, Subtask, TaskItem, TaskPriority,
    extract_meeting_url, merge_attendee_into, normalize_attendee_name,
};
use crate::rrule::RecurrenceRule;
use crate::secret::random_uuid_v4;
use crate::tz::normalize_tzid;

const MAX_ICS_COMPONENTS: usize = 4096;
const MAX_ICS_LINES: usize = 100_000;
const MAX_ICS_LINE_BYTES: usize = 64 * 1024;
const MAX_SUBTASKS_PER_TASK: usize = 256;

/// Parsed contents of an RFC 5545 `.ics` document.
#[derive(Debug, Clone, Default)]
pub struct ParsedIcs {
    pub calendar_name: Option<String>,
    pub events: Vec<CalendarEvent>,
    pub tasks: Vec<TaskItem>,
}

/// Unfolds RFC 5545 continuation lines (CRLF/LF followed by a single SPACE or HTAB).
pub fn unfold_ics_lines(raw: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(cont) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut()
                && last.len().saturating_add(cont.len()) <= MAX_ICS_LINE_BYTES
            {
                last.push_str(cont);
            }
        } else if !line.is_empty() {
            if lines.len() >= MAX_ICS_LINES {
                break;
            }
            let capped = if line.len() > MAX_ICS_LINE_BYTES {
                let mut end = MAX_ICS_LINE_BYTES;
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                &line[..end]
            } else {
                line
            };
            lines.push(capped.to_string());
        }
    }
    lines
}

/// Escapes RFC 5545 `TEXT` values (`\`, `;`, `,`, newlines).
pub fn escape_ics_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

/// Unescapes RFC 5545 `TEXT` values.
pub fn unescape_ics_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(';') => out.push(';'),
                Some(',') => out.push(','),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn push_folded_line(buf: &mut String, line: &str) {
    // Fold long lines cleanly at 74 bytes on UTF-8 char boundaries per RFC 5545 §3.1.
    let mut start = 0usize;
    let mut first = true;
    while start < line.len() {
        let limit = if first { 74 } else { 73 };
        let mut end = (start + limit).min(line.len());
        while end > start && !line.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = line[start..]
                .chars()
                .next()
                .map_or(line.len(), |c| start + c.len_utf8());
        }
        if !first {
            buf.push(' ');
        }
        buf.push_str(&line[start..end]);
        buf.push_str("\r\n");
        start = end;
        first = false;
    }
}

/// Parses an RFC 5545 `.ics` string into `VEVENT`s and `VTODO`s.
pub fn parse_ics(raw: &str, default_calendar_id: &str, default_list_id: &str) -> ParsedIcs {
    let mut parsed = ParsedIcs::default();
    let lines = unfold_ics_lines(raw);

    #[derive(PartialEq, Eq)]
    enum State {
        Root,
        VEvent,
        VTodo,
        VAlarmInEvent,
        VAlarmInTodo,
        OtherNested(usize),
    }

    let mut state = State::Root;
    let mut cur_event: Option<CalendarEvent> = None;
    let mut cur_event_dtend: Option<(CivilDateTime, bool)> = None;
    let mut cur_event_rec_id: Option<CivilDate> = None;
    let mut cur_task: Option<TaskItem> = None;
    let mut overrides: Vec<(String, CivilDate, CalendarEvent)> = Vec::new();

    for line in &lines {
        let Some((lhs, val)) = split_ics_property(line) else {
            continue;
        };
        let (name_raw, params_raw) = lhs.split_once(';').unwrap_or((lhs, ""));
        let name = name_raw.trim().to_ascii_uppercase();
        let params = params_raw.to_ascii_uppercase();

        if name == "BEGIN" {
            let kind = val.trim().to_ascii_uppercase();
            match (&state, kind.as_str()) {
                (State::Root, "VEVENT") => {
                    if parsed.events.len() < MAX_ICS_COMPONENTS {
                        let uid = random_uuid_v4().unwrap_or_else(|_| "event-uid".to_string());
                        cur_event_dtend = None;
                        cur_event = Some(CalendarEvent {
                            uid,
                            calendar_id: default_calendar_id.to_string(),
                            title: String::new(),
                            start_date: CivilDate {
                                year: 2026,
                                month: 1,
                                day: 1,
                            },
                            start_time: CivilTime { hour: 9, minute: 0 },
                            end_date: CivilDate {
                                year: 2026,
                                month: 1,
                                day: 1,
                            },
                            end_time: CivilTime { hour: 10, minute: 0 },
                            all_day: false,
                            location: String::new(),
                            notes: String::new(),
                            rrule: None,
                            alert_minutes: None,
                            linked_task_id: None,
                            etag: String::new(),
                            remote_href: String::new(),
                            modified_unix: now_unix_secs(),
                            tzid: None,
                            exdates: Vec::new(),
                            attendees: Vec::new(),
                            meeting_url: None,
                            organizer: None,
                        });
                        state = State::VEvent;
                    }
                }
                (State::Root, "VTODO") => {
                    if parsed.tasks.len() < MAX_ICS_COMPONENTS {
                        let uid = random_uuid_v4().unwrap_or_else(|_| "task-uid".to_string());
                        cur_task = Some(TaskItem {
                            uid,
                            list_id: default_list_id.to_string(),
                            title: String::new(),
                            notes: String::new(),
                            due_date: None,
                            due_time: None,
                            alert_minutes: None,
                            priority: TaskPriority::None,
                            flagged: false,
                            completed: false,
                            completed_at_unix: None,
                            subtasks: Vec::new(),
                            linked_event_id: None,
                            etag: String::new(),
                            remote_href: String::new(),
                            modified_unix: now_unix_secs(),
                        });
                        state = State::VTodo;
                    }
                }
                (State::VEvent, "VALARM") => state = State::VAlarmInEvent,
                (State::VTodo, "VALARM") => state = State::VAlarmInTodo,
                (State::VEvent | State::VTodo, _) => state = State::OtherNested(1),
                (State::OtherNested(d), _) => state = State::OtherNested(d + 1),
                _ => {}
            }
            continue;
        }

        if name == "END" {
            let kind = val.trim().to_ascii_uppercase();
            match (&state, kind.as_str()) {
                (State::VAlarmInEvent, "VALARM") => state = State::VEvent,
                (State::VAlarmInTodo, "VALARM") => state = State::VTodo,
                (State::OtherNested(1), _) => {
                    state = if cur_event.is_some() {
                        State::VEvent
                    } else if cur_task.is_some() {
                        State::VTodo
                    } else {
                        State::Root
                    };
                }
                (State::OtherNested(d), _) => state = State::OtherNested(d - 1),
                (State::VEvent, "VEVENT") => {
                    if let Some(mut ev) = cur_event.take() {
                        if let Some((edt, end_date_only)) = cur_event_dtend.take() {
                            if ev.all_day || end_date_only {
                                ev.all_day = true;
                                ev.end_date = if edt.date > ev.start_date {
                                    edt.date.add_days(-1)
                                } else {
                                    ev.start_date
                                };
                                ev.end_time = CivilTime {
                                    hour: 23,
                                    minute: 59,
                                };
                            } else {
                                ev.end_date = edt.date.max(ev.start_date);
                                ev.end_time = edt.time;
                            }
                        } else if ev.all_day {
                            ev.end_date = ev.start_date;
                            ev.end_time = CivilTime {
                                hour: 23,
                                minute: 59,
                            };
                        } else {
                            ev.end_date = ev.start_date;
                            ev.end_time = CivilTime::from_minutes(
                                ev.start_time.minutes_since_midnight().saturating_add(60),
                            );
                        }
                        if ev.title.trim().is_empty() {
                            ev.title = "Untitled Event".to_string();
                        }
                        if let Some(rec_date) = cur_event_rec_id.take() {
                            let base_uid = ev.uid.clone();
                            ev.rrule = None;
                            ev.uid = format!("{base_uid}#{}", rec_date.to_ics_date());
                            overrides.push((base_uid, rec_date, ev));
                        } else {
                            parsed.events.push(ev);
                        }
                    }
                    cur_event_rec_id = None;
                    state = State::Root;
                }
                (State::VTodo, "VTODO") => {
                    if let Some(mut t) = cur_task.take() {
                        if t.title.trim().is_empty() {
                            t.title = "Untitled Task".to_string();
                        }
                        parsed.tasks.push(t);
                    }
                    state = State::Root;
                }
                _ => {}
            }
            continue;
        }

        match state {
            State::Root => {
                if name == "X-WR-CALNAME" {
                    parsed.calendar_name = Some(sanitize_display_text(&unescape_ics_text(val), false));
                }
            }
            State::VAlarmInEvent => {
                if name == "TRIGGER"
                    && let Some(ev) = cur_event.as_mut()
                {
                    ev.alert_minutes = parse_trigger_minutes(val);
                }
            }
            State::VAlarmInTodo => {
                if name == "TRIGGER"
                    && let Some(t) = cur_task.as_mut()
                {
                    t.alert_minutes = parse_trigger_minutes(val);
                }
            }
            State::VEvent => {
                let Some(ev) = cur_event.as_mut() else {
                    continue;
                };
                match name.as_str() {
                    "UID" => {
                        let clean: String = sanitize_display_text(val.trim(), false)
                            .chars()
                            .take(256)
                            .collect();
                        if !clean.is_empty() {
                            ev.uid = clean;
                        }
                    }
                    "SUMMARY" => {
                        ev.title = sanitize_display_text(&unescape_ics_text(val), false)
                            .chars()
                            .take(512)
                            .collect();
                    }
                    "LOCATION" => {
                        ev.location = sanitize_display_text(&unescape_ics_text(val), false)
                            .chars()
                            .take(512)
                            .collect();
                    }
                    "DESCRIPTION" => {
                        ev.notes = sanitize_display_text(&unescape_ics_text(val), true)
                            .chars()
                            .take(16_384)
                            .collect();
                    }
                    "RECURRENCE-ID" => {
                        if let Some((dt, _)) = CivilDateTime::parse_flexible(val) {
                            cur_event_rec_id = Some(dt.date);
                        }
                    }
                    "DTSTART" => {
                        if let Some((dt, is_date_only)) = CivilDateTime::parse_flexible(val) {
                            ev.start_date = dt.date;
                            ev.start_time = dt.time;
                            ev.all_day = is_date_only || params.contains("VALUE=DATE");
                            if !ev.all_day {
                                if let Some(tz) = extract_ics_param(params_raw, "TZID")
                                    .and_then(|t| normalize_tzid(&t))
                                {
                                    ev.tzid = Some(tz);
                                } else if val.trim().ends_with('Z') && ev.tzid.is_none() {
                                    ev.tzid = Some("UTC".to_string());
                                }
                            }
                        }
                    }
                    "DTEND" => {
                        if let Some((dt, is_date_only)) = CivilDateTime::parse_flexible(val) {
                            cur_event_dtend = Some((dt, is_date_only || params.contains("VALUE=DATE")));
                        }
                    }
                    "RRULE" => ev.rrule = RecurrenceRule::parse(val),
                    "EXDATE" => {
                        for part in val.split(',') {
                            if let Some((dt, _)) = CivilDateTime::parse_flexible(part.trim())
                                && !ev.exdates.contains(&dt.date)
                                && ev.exdates.len() < 256
                            {
                                ev.exdates.push(dt.date);
                            }
                        }
                    }
                    "ATTENDEE" => {
                        if let Some(att) = parse_ics_attendee(params_raw, val) {
                            merge_attendee_into(&mut ev.attendees, att);
                        }
                    }
                    "ORGANIZER" => {
                        let org: String = strip_mailto(val).chars().take(256).collect();
                        if !org.is_empty() {
                            ev.organizer = Some(org);
                        }
                    }
                    "URL" | "X-GOOGLE-CONFERENCE" | "X-RENKU-MEETING-URL" => {
                        if ev.meeting_url.is_none() {
                            ev.meeting_url = extract_meeting_url(Some(val.trim()), "", "");
                        }
                    }
                    "X-RENKU-LINKED-TASK" => {
                        let s = sanitize_display_text(val.trim(), false);
                        ev.linked_task_id = (!s.is_empty()).then_some(s);
                    }
                    "X-RENKU-ETAG" => ev.etag = sanitize_display_text(val.trim(), false),
                    "X-RENKU-HREF" => ev.remote_href = sanitize_display_text(val.trim(), false),
                    _ => {}
                }
            }
            State::VTodo => {
                let Some(t) = cur_task.as_mut() else {
                    continue;
                };
                match name.as_str() {
                    "UID" => {
                        let clean = sanitize_display_text(val.trim(), false);
                        if !clean.is_empty() {
                            t.uid = clean;
                        }
                    }
                    "SUMMARY" => t.title = sanitize_display_text(&unescape_ics_text(val), false),
                    "DESCRIPTION" => {
                        t.notes = sanitize_display_text(&unescape_ics_text(val), true);
                    }
                    "DUE" => {
                        if let Some((dt, is_date_only)) = CivilDateTime::parse_flexible(val) {
                            t.due_date = Some(dt.date);
                            t.due_time = if is_date_only || params.contains("VALUE=DATE") {
                                None
                            } else {
                                Some(dt.time)
                            };
                        }
                    }
                    "PRIORITY" => {
                        if let Ok(p) = val.trim().parse::<u8>() {
                            t.priority = TaskPriority::from_ics_priority(p);
                        }
                    }
                    "STATUS" => {
                        t.completed = val.trim().eq_ignore_ascii_case("COMPLETED");
                    }
                    "COMPLETED" => {
                        if let Some((dt, _)) = CivilDateTime::parse_flexible(val) {
                            t.completed = true;
                            t.completed_at_unix = Some(dt.unix_secs().max(0) as u64);
                        }
                    }
                    "X-RENKU-FLAGGED" => {
                        t.flagged = matches!(val.trim(), "1" | "true" | "TRUE");
                    }
                    "X-RENKU-LINKED-EVENT" => {
                        let s = sanitize_display_text(val.trim(), false);
                        t.linked_event_id = (!s.is_empty()).then_some(s);
                    }
                    "X-RENKU-SUBTASK" => {
                        // Format: <0|1>|<id>|<escaped title>
                        let parts: Vec<&str> = val.splitn(3, '|').collect();
                        if parts.len() == 3 && t.subtasks.len() < MAX_SUBTASKS_PER_TASK {
                            t.subtasks.push(Subtask {
                                id: sanitize_display_text(parts[1], false),
                                title: sanitize_display_text(&unescape_ics_text(parts[2]), false),
                                completed: parts[0] == "1",
                            });
                        }
                    }
                    "X-RENKU-ETAG" => t.etag = sanitize_display_text(val.trim(), false),
                    "X-RENKU-HREF" => t.remote_href = sanitize_display_text(val.trim(), false),
                    _ => {}
                }
            }
            State::OtherNested(_) => {}
        }
    }

    // Preserve master recurring events when RECURRENCE-ID overrides share the same UID:
    // add each overridden date to the master's EXDATE list and append the override as a distinct event.
    for (base_uid, rec_date, ov) in overrides {
        if let Some(master) = parsed
            .events
            .iter_mut()
            .find(|e| e.uid == base_uid && e.rrule.is_some())
            && !master.exdates.contains(&rec_date)
            && master.exdates.len() < 256
        {
            master.exdates.push(rec_date);
        }
        parsed.events.push(ov);
    }

    parsed
}

/// Splits an RFC 5545 content line at the first `:` outside double quotes.
fn split_ics_property(line: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    for (idx, b) in line.bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b':' if !in_quotes => return Some((&line[..idx], &line[idx + 1..])),
            _ => {}
        }
    }
    None
}

fn clean_ics_header_val(raw: &str) -> String {
    sanitize_display_text(raw, false)
}

fn strip_mailto(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("mailto:")
        .or_else(|| trimmed.strip_prefix("MAILTO:"))
        .unwrap_or(trimmed);
    sanitize_display_text(stripped.trim(), false)
}

fn extract_ics_param(params_raw: &str, key_upper: &str) -> Option<String> {
    for part in params_raw.split(';') {
        if let Some((k, v)) = part.split_once('=')
            && k.trim().eq_ignore_ascii_case(key_upper)
        {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

fn parse_ics_attendee(params_raw: &str, val: &str) -> Option<EventAttendee> {
    let raw_val_email = strip_mailto(val);
    let email = if raw_val_email.contains('@') {
        raw_val_email
    } else {
        let param_email = extract_ics_param(params_raw, "EMAIL")?;
        let stripped = strip_mailto(&param_email);
        if stripped.contains('@') {
            stripped
        } else {
            return None;
        }
    };
    if email.is_empty() {
        return None;
    }
    let name = extract_ics_param(params_raw, "CN")
        .map(|s| normalize_attendee_name(&s, &email))
        .unwrap_or_default();
    let status = extract_ics_param(params_raw, "PARTSTAT")
        .map(|s| AttendeeStatus::parse(&s))
        .unwrap_or(AttendeeStatus::NeedsAction);
    let is_self = extract_ics_param(params_raw, "X-RENKU-SELF")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    Some(EventAttendee {
        email,
        name,
        status,
        is_self,
    })
}

fn format_ics_floating(dt: CivilDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}00",
        dt.date.year, dt.date.month, dt.date.day, dt.time.hour, dt.time.minute
    )
}

fn parse_trigger_minutes(raw: &str) -> Option<u32> {
    let s = raw.trim().to_ascii_uppercase();
    let body = s.strip_prefix("-PT").or_else(|| s.strip_prefix("PT"))?;
    if let Some(m) = body.strip_suffix('M') {
        return m.parse::<u32>().ok().map(|v| v.min(10_080));
    }
    if let Some(h) = body.strip_suffix('H') {
        return h
            .parse::<u32>()
            .ok()
            .map(|v| v.saturating_mul(60).min(10_080));
    }
    if let Some(sec) = body.strip_suffix('S') {
        return sec.parse::<u32>().ok().map(|v| (v / 60).min(10_080));
    }
    None
}

/// Serializes events and/or tasks into a valid RFC 5545 `VCALENDAR` document.
pub fn serialize_ics(
    calendar_name: &str,
    events: &[&CalendarEvent],
    tasks: &[&TaskItem],
) -> String {
    let mut out = String::new();
    push_folded_line(&mut out, "BEGIN:VCALENDAR");
    push_folded_line(&mut out, "VERSION:2.0");
    push_folded_line(&mut out, "PRODID:-//RenkuOS//RenkuCalendar 0.1//EN");
    push_folded_line(&mut out, "CALSCALE:GREGORIAN");
    if !calendar_name.trim().is_empty() {
        push_folded_line(
            &mut out,
            &format!("X-WR-CALNAME:{}", escape_ics_text(calendar_name)),
        );
    }

    let stamp = CivilDateTime::from_unix_secs(now_unix_secs() as i64).to_ics_utc();

    for ev in events {
        push_folded_line(&mut out, "BEGIN:VEVENT");
        push_folded_line(&mut out, &format!("UID:{}", clean_ics_header_val(&ev.uid)));
        push_folded_line(&mut out, &format!("DTSTAMP:{stamp}"));
        if ev.all_day {
            push_folded_line(
                &mut out,
                &format!("DTSTART;VALUE=DATE:{}", ev.start_date.to_ics_date()),
            );
            // Exclusive DTEND per RFC 5545
            let excl_end = ev.end_date.max(ev.start_date).add_days(1);
            push_folded_line(
                &mut out,
                &format!("DTEND;VALUE=DATE:{}", excl_end.to_ics_date()),
            );
        } else if let Some(tz) = ev.tzid.as_deref().and_then(normalize_tzid) {
            if tz == "UTC" {
                let dt_s = CivilDateTime::new(ev.start_date, ev.start_time).to_ics_utc();
                let dt_e =
                    CivilDateTime::new(ev.end_date.max(ev.start_date), ev.end_time).to_ics_utc();
                push_folded_line(&mut out, &format!("DTSTART:{dt_s}"));
                push_folded_line(&mut out, &format!("DTEND:{dt_e}"));
            } else {
                let dt_s = format_ics_floating(CivilDateTime::new(ev.start_date, ev.start_time));
                let dt_e = format_ics_floating(CivilDateTime::new(
                    ev.end_date.max(ev.start_date),
                    ev.end_time,
                ));
                push_folded_line(&mut out, &format!("DTSTART;TZID={tz}:{dt_s}"));
                push_folded_line(&mut out, &format!("DTEND;TZID={tz}:{dt_e}"));
            }
        } else {
            let dt_s = format_ics_floating(CivilDateTime::new(ev.start_date, ev.start_time));
            let dt_e = format_ics_floating(CivilDateTime::new(
                ev.end_date.max(ev.start_date),
                ev.end_time,
            ));
            push_folded_line(&mut out, &format!("DTSTART:{dt_s}"));
            push_folded_line(&mut out, &format!("DTEND:{dt_e}"));
        }
        push_folded_line(&mut out, &format!("SUMMARY:{}", escape_ics_text(&ev.title)));
        if !ev.location.is_empty() {
            push_folded_line(
                &mut out,
                &format!("LOCATION:{}", escape_ics_text(&ev.location)),
            );
        }
        if !ev.notes.is_empty() {
            push_folded_line(
                &mut out,
                &format!("DESCRIPTION:{}", escape_ics_text(&ev.notes)),
            );
        }
        if let Some(ref rrule) = ev.rrule {
            push_folded_line(&mut out, &format!("RRULE:{}", rrule.to_ics()));
        }
        if !ev.exdates.is_empty() {
            if ev.all_day {
                let dates: Vec<String> = ev.exdates.iter().map(|d| d.to_ics_date()).collect();
                push_folded_line(&mut out, &format!("EXDATE;VALUE=DATE:{}", dates.join(",")));
            } else if let Some(ref tz) = ev.tzid
                && let Some(norm_tz) = normalize_tzid(tz)
            {
                if norm_tz == "UTC" {
                    let vals: Vec<String> = ev
                        .exdates
                        .iter()
                        .map(|d| CivilDateTime::new(*d, ev.start_time).to_ics_utc())
                        .collect();
                    push_folded_line(&mut out, &format!("EXDATE:{}", vals.join(",")));
                } else {
                    let vals: Vec<String> = ev
                        .exdates
                        .iter()
                        .map(|d| format_ics_floating(CivilDateTime::new(*d, ev.start_time)))
                        .collect();
                    push_folded_line(
                        &mut out,
                        &format!("EXDATE;TZID={norm_tz}:{}", vals.join(",")),
                    );
                }
            } else {
                let vals: Vec<String> = ev
                    .exdates
                    .iter()
                    .map(|d| format_ics_floating(CivilDateTime::new(*d, ev.start_time)))
                    .collect();
                push_folded_line(&mut out, &format!("EXDATE:{}", vals.join(",")));
            }
        }
        if let Some(ref org) = ev.organizer
            && !org.trim().is_empty()
        {
            push_folded_line(
                &mut out,
                &format!("ORGANIZER:mailto:{}", clean_ics_header_val(org)),
            );
        }
        for att in ev.attendees.iter().take(128) {
            let mut params = format!("PARTSTAT={}", att.status.as_ics_partstat());
            if !att.name.trim().is_empty() {
                let cn = clean_ics_header_val(&att.name).replace(['"', ';', ':'], "");
                params.push_str(&format!(";CN=\"{cn}\""));
            }
            if att.is_self {
                params.push_str(";X-RENKU-SELF=1");
            }
            push_folded_line(
                &mut out,
                &format!("ATTENDEE;{params}:mailto:{}", clean_ics_header_val(&att.email)),
            );
        }
        if let Some(ref url) = ev.meeting_url
            && !url.trim().is_empty()
        {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-MEETING-URL:{}", clean_ics_header_val(url)),
            );
        }
        if let Some(ref tid) = ev.linked_task_id {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-LINKED-TASK:{}", clean_ics_header_val(tid)),
            );
        }
        if !ev.etag.is_empty() {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-ETAG:{}", clean_ics_header_val(&ev.etag)),
            );
        }
        if !ev.remote_href.is_empty() {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-HREF:{}", clean_ics_header_val(&ev.remote_href)),
            );
        }
        if let Some(mins) = ev.alert_minutes {
            push_folded_line(&mut out, "BEGIN:VALARM");
            push_folded_line(&mut out, "ACTION:DISPLAY");
            push_folded_line(&mut out, &format!("TRIGGER:-PT{mins}M"));
            push_folded_line(
                &mut out,
                &format!("DESCRIPTION:{}", escape_ics_text(&ev.title)),
            );
            push_folded_line(&mut out, "END:VALARM");
        }
        push_folded_line(&mut out, "END:VEVENT");
    }

    for t in tasks {
        push_folded_line(&mut out, "BEGIN:VTODO");
        push_folded_line(&mut out, &format!("UID:{}", clean_ics_header_val(&t.uid)));
        push_folded_line(&mut out, &format!("DTSTAMP:{stamp}"));
        push_folded_line(&mut out, &format!("SUMMARY:{}", escape_ics_text(&t.title)));
        if !t.notes.is_empty() {
            push_folded_line(
                &mut out,
                &format!("DESCRIPTION:{}", escape_ics_text(&t.notes)),
            );
        }
        if let Some(d) = t.due_date {
            if let Some(tm) = t.due_time {
                push_folded_line(
                    &mut out,
                    &format!("DUE:{}", CivilDateTime::new(d, tm).to_ics_utc()),
                );
            } else {
                push_folded_line(&mut out, &format!("DUE;VALUE=DATE:{}", d.to_ics_date()));
            }
        }
        let prio = t.priority.to_ics_priority();
        if prio > 0 {
            push_folded_line(&mut out, &format!("PRIORITY:{prio}"));
        }
        push_folded_line(
            &mut out,
            if t.completed {
                "STATUS:COMPLETED"
            } else {
                "STATUS:NEEDS-ACTION"
            },
        );
        if let Some(done_at) = t.completed_at_unix {
            let dt = CivilDateTime::from_unix_secs(done_at as i64).to_ics_utc();
            push_folded_line(&mut out, &format!("COMPLETED:{dt}"));
        }
        if t.flagged {
            push_folded_line(&mut out, "X-RENKU-FLAGGED:1");
        }
        if let Some(ref eid) = t.linked_event_id {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-LINKED-EVENT:{}", clean_ics_header_val(eid)),
            );
        }
        for st in t.subtasks.iter().take(MAX_SUBTASKS_PER_TASK) {
            let flag = if st.completed { "1" } else { "0" };
            let safe_id = clean_ics_header_val(&st.id).replace('|', "_");
            push_folded_line(
                &mut out,
                &format!(
                    "X-RENKU-SUBTASK:{flag}|{safe_id}|{}",
                    escape_ics_text(&st.title)
                ),
            );
        }
        if !t.etag.is_empty() {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-ETAG:{}", clean_ics_header_val(&t.etag)),
            );
        }
        if !t.remote_href.is_empty() {
            push_folded_line(
                &mut out,
                &format!("X-RENKU-HREF:{}", clean_ics_header_val(&t.remote_href)),
            );
        }
        if let Some(mins) = t.alert_minutes {
            push_folded_line(&mut out, "BEGIN:VALARM");
            push_folded_line(&mut out, "ACTION:DISPLAY");
            push_folded_line(&mut out, &format!("TRIGGER:-PT{mins}M"));
            push_folded_line(
                &mut out,
                &format!("DESCRIPTION:{}", escape_ics_text(&t.title)),
            );
            push_folded_line(&mut out, "END:VALARM");
        }
        push_folded_line(&mut out, "END:VTODO");
    }

    push_folded_line(&mut out, "END:VCALENDAR");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CalendarWorkspace;

    #[test]
    fn round_trips_vevent_and_vtodo_with_rrule_valarm_and_subtasks() {
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let ws = CalendarWorkspace::build_demo_workspace(today);
        let ev_refs: Vec<&CalendarEvent> = ws.events.iter().collect();
        let task_refs: Vec<&TaskItem> = ws.tasks.iter().collect();

        let ics = serialize_ics("RenkuOS", &ev_refs, &task_refs);
        assert!(ics.contains("BEGIN:VEVENT"));
        assert!(ics.contains("BEGIN:VTODO"));
        assert!(ics.contains("RRULE:FREQ=WEEKLY;BYDAY=TU"));
        assert!(ics.contains("TRIGGER:-PT15M"));

        let parsed = parse_ics(&ics, "cal-renkuos", "list-renkuos");
        assert_eq!(parsed.calendar_name.as_deref(), Some("RenkuOS"));
        assert_eq!(parsed.events.len(), ws.events.len());
        assert_eq!(parsed.tasks.len(), ws.tasks.len());

        let kickoff = parsed
            .events
            .iter()
            .find(|e| e.uid == "demo-ev-kickoff")
            .unwrap();
        assert_eq!(kickoff.title, "Calendar & Tasks UX Kickoff");
        assert_eq!(kickoff.alert_minutes, Some(15));
        assert_eq!(kickoff.linked_task_id.as_deref(), Some("demo-task-mocks"));
        assert!(kickoff.rrule.is_some());

        let mocks = parsed
            .tasks
            .iter()
            .find(|t| t.uid == "demo-task-mocks")
            .unwrap();
        assert_eq!(mocks.priority, TaskPriority::High);
        assert!(mocks.flagged);
        assert_eq!(mocks.alert_minutes, Some(15));
        assert_eq!(mocks.subtasks.len(), 3);
        assert_eq!(mocks.linked_event_id.as_deref(), Some("demo-ev-kickoff"));
    }

    #[test]
    fn handles_folded_lines_and_apple_google_ics_quirks() {
        let sample = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Work\\, Team\r\nBEGIN:VEVENT\r\nUID:gcal-123@google.com\r\nDTSTART;TZID=Europe/Paris:20261229T140000\r\nDTEND;TZID=Europe/Paris:20261229T153000\r\nSUMMARY:Quarterly Planning\r\n  & Architecture Review\r\nDESCRIPTION;ALTREP=\"https://example.com/a\":Line 1\\nLine 2\\; semi\\, comma\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:\r\nDTSTART;VALUE=DATE:20240501\r\nSUMMARY:Pre-2026 Holiday No DTEND\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:reversed-dtend\r\nDTEND;VALUE=DATE:20250603\r\nDTSTART;VALUE=DATE:20250601\r\nSUMMARY:DTEND Before DTSTART\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_ics(sample, "cal-g", "list-g");
        assert_eq!(parsed.calendar_name.as_deref(), Some("Work, Team"));
        assert_eq!(parsed.events.len(), 3);
        assert_eq!(
            parsed.events[0].title,
            "Quarterly Planning & Architecture Review"
        );
        assert_eq!(parsed.events[0].notes, "Line 1\nLine 2; semi, comma");
        // Pre-2026 all-day without DTEND must stay 1 day, and empty UID must not overwrite UUID
        assert!(!parsed.events[1].uid.is_empty());
        assert_eq!(parsed.events[1].start_date, CivilDate::new(2024, 5, 1).unwrap());
        assert_eq!(parsed.events[1].end_date, CivilDate::new(2024, 5, 1).unwrap());
        // DTEND before DTSTART properly adjusts exclusive end date
        assert_eq!(parsed.events[2].start_date, CivilDate::new(2025, 6, 1).unwrap());
        assert_eq!(parsed.events[2].end_date, CivilDate::new(2025, 6, 2).unwrap());
    }

    #[test]
    fn round_trips_tzid_exdates_attendees_organizer_and_meeting_url() {
        let day = CivilDate::new(2026, 12, 29).unwrap();
        let mut ev = CalendarEvent::new(
            "cal-work",
            "Sync Call",
            day,
            CivilTime::new(14, 0).unwrap(),
            day,
            CivilTime::new(15, 0).unwrap(),
        )
        .unwrap();
        ev.tzid = Some("Europe/Paris".to_string());
        ev.rrule = Some(RecurrenceRule::daily());
        ev.exdates = vec![day.add_days(1), day.add_days(3)];
        ev.organizer = Some("boss@example.com".to_string());
        ev.meeting_url = Some("https://meet.google.com/abc-defg-hij".to_string());
        ev.attendees = vec![
            EventAttendee {
                email: "me@example.com".to_string(),
                name: "Me".to_string(),
                status: AttendeeStatus::Accepted,
                is_self: true,
            },
            EventAttendee {
                email: "peer@example.com".to_string(),
                name: "Peer".to_string(),
                status: AttendeeStatus::Tentative,
                is_self: false,
            },
        ];

        let text = serialize_ics("Work", &[&ev], &[]);
        assert!(text.contains("DTSTART;TZID=Europe/Paris:"));
        assert!(
            text.contains("EXDATE;TZID=Europe/Paris:20261230T140000,20270101T140000"),
            "timed EXDATE must match DTSTART TZID + start time, got:\n{text}"
        );
        assert!(text.contains("ATTENDEE;PARTSTAT=ACCEPTED;CN=\"Me\";X-RENKU-SELF=1:mailto:me@example.com"));

        let reparsed = parse_ics(&text, "cal-work", "list-work");
        assert_eq!(reparsed.events.len(), 1);
        let got = &reparsed.events[0];
        assert_eq!(got.tzid.as_deref(), Some("Europe/Paris"));
        assert_eq!(got.exdates, vec![day.add_days(1), day.add_days(3)]);
        assert_eq!(got.organizer.as_deref(), Some("boss@example.com"));
        assert_eq!(
            got.meeting_url.as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert_eq!(got.attendees.len(), 2);
        assert_eq!(got.attendees[0].status, AttendeeStatus::Accepted);
        assert!(got.attendees[0].is_self);
        assert_eq!(got.attendees[1].status, AttendeeStatus::Tentative);
    }

    #[test]
    fn recurrence_id_override_preserves_master_series_and_adds_exdate() {
        let raw = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
BEGIN:VEVENT\r\nUID:series-1\r\nSUMMARY:Daily Standup\r\nDTSTART:20261229T090000\r\nDTEND:20261229T093000\r\nRRULE:FREQ=DAILY\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:series-1\r\nRECURRENCE-ID:20261230T090000\r\nSUMMARY:Moved Standup\r\nDTSTART:20261230T110000\r\nDTEND:20261230T113000\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";
        let parsed = parse_ics(raw, "cal-work", "list-work");
        assert_eq!(parsed.events.len(), 2);
        let master = parsed.events.iter().find(|e| e.uid == "series-1").unwrap();
        assert!(master.rrule.is_some());
        assert_eq!(master.exdates, vec![CivilDate::new(2026, 12, 30).unwrap()]);
        let ov = parsed
            .events
            .iter()
            .find(|e| e.uid == "series-1#20261230")
            .unwrap();
        assert_eq!(ov.title, "Moved Standup");
        assert!(ov.rrule.is_none());
    }

    #[test]
    fn merges_duplicate_email_attendees_preferring_full_name_and_explicit_status() {
        let raw = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:dup-att-1\r\nSUMMARY:Team Sync\r\nDTSTART:20261229T100000Z\r\nDTEND:20261229T110000Z\r\n\
ATTENDEE;PARTSTAT=ACCEPTED;X-RENKU-SELF=1:mailto:lionel@example.com\r\n\
ATTENDEE;PARTSTAT=NEEDS-ACTION;CN=\"Lionel Touati\":mailto:LIONEL@example.com\r\n\
ATTENDEE;PARTSTAT=NEEDS-ACTION;CN=\"'sylvie@example.com'\":mailto:sylvie@example.com\r\n\
ATTENDEE;PARTSTAT=TENTATIVE;CN=\"'Leveau Sylvie'\";EMAIL=\"sylvie@example.com\":urn:uuid:12345\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_ics(raw, "cal-work", "list-work");
        assert_eq!(parsed.events.len(), 1);
        let atts = &parsed.events[0].attendees;
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0].email, "lionel@example.com");
        assert_eq!(atts[0].name, "Lionel Touati");
        assert_eq!(atts[0].status, AttendeeStatus::Accepted);
        assert!(atts[0].is_self);
        assert_eq!(atts[1].email, "sylvie@example.com");
        assert_eq!(atts[1].name, "Leveau Sylvie");
        assert_eq!(atts[1].status, AttendeeStatus::Tentative);
    }
}
