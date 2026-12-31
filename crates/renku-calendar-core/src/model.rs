// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Shared domain models for RenkuCalendar and RenkuTasks: accounts (Local,
//! Google Calendar, Apple iCloud, CalDAV, ICS), calendars, events, task lists,
//! subtasks, smart filters, and bidirectional event <-> task linking.

use crate::datetime::{CivilDate, CivilTime, now_unix_secs};
use crate::fs_util::sanitize_display_text;
use crate::rrule::RecurrenceRule;
use crate::secret::{SecretString, random_uuid_v4};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const CALENDAR_APP_SIGNATURE: &str = "application/x-vnd.RenkuOS-Calendar";
pub const TASKS_APP_SIGNATURE: &str = "application/x-vnd.RenkuOS-Tasks";

/// Standard BeOS-harmonious palette for calendars & task lists.
pub const COLOR_BLUE: u32 = 0x2B73E6;
pub const COLOR_AMBER: u32 = 0xE6A117;
pub const COLOR_GREEN: u32 = 0x2EA056;
pub const COLOR_PURPLE: u32 = 0x8F5FD3;
pub const COLOR_TEAL: u32 = 0x1D9A9A;
pub const COLOR_CORAL: u32 = 0xDC4C46;

pub const PALETTE_COLORS: [u32; 6] = [
    COLOR_BLUE,
    COLOR_AMBER,
    COLOR_GREEN,
    COLOR_PURPLE,
    COLOR_TEAL,
    COLOR_CORAL,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AccountProvider {
    Local,
    GoogleCalendar,
    AppleIcloud,
    CalDav,
    IcsSubscription,
}

impl AccountProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::GoogleCalendar => "google",
            Self::AppleIcloud => "icloud",
            Self::CalDav => "caldav",
            Self::IcsSubscription => "ics",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local" => Some(Self::Local),
            "google" | "google_calendar" | "google-calendar" | "gcal" => Some(Self::GoogleCalendar),
            "icloud" | "apple" | "apple_icloud" | "apple-icloud" => Some(Self::AppleIcloud),
            "caldav" => Some(Self::CalDav),
            "ics" | "webcal" | "subscription" => Some(Self::IcsSubscription),
            _ => None,
        }
    }

    pub fn section_title_key(self) -> &'static str {
        match self {
            Self::Local => "ON THIS COMPUTER",
            Self::GoogleCalendar => "GOOGLE CALENDAR",
            Self::AppleIcloud => "ICLOUD",
            Self::CalDav => "CALDAV",
            Self::IcsSubscription => "SUBSCRIPTIONS",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Local => "On This Computer",
            Self::GoogleCalendar => "Google Calendar",
            Self::AppleIcloud => "Apple iCloud Calendar",
            Self::CalDav => "CalDAV Server",
            Self::IcsSubscription => "ICS Subscription",
        }
    }

    pub fn default_server_url(self) -> &'static str {
        match self {
            Self::Local => "",
            Self::GoogleCalendar => "https://www.googleapis.com/calendar/v3",
            Self::AppleIcloud => "https://caldav.icloud.com/",
            Self::CalDav => "https://",
            Self::IcsSubscription => "https://",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarAccount {
    pub id: String,
    pub provider: AccountProvider,
    pub display_name: String,
    pub username: String,
    pub server_url: String,
    #[serde(default)]
    pub oauth_client_id: String,
    #[serde(default = "default_true")]
    pub sync_tasks: bool,
    #[serde(default)]
    pub last_sync_unix: u64,
    #[serde(default)]
    pub last_sync_error: Option<String>,
}

fn default_true() -> bool {
    true
}

impl CalendarAccount {
    pub fn local_default() -> Self {
        Self {
            id: "local".to_string(),
            provider: AccountProvider::Local,
            display_name: "On This Computer".to_string(),
            username: String::new(),
            server_url: String::new(),
            oauth_client_id: String::new(),
            sync_tasks: true,
            last_sync_unix: 0,
            last_sync_error: None,
        }
    }
}

/// Sensitive credentials persisted separately in `0o600` `credentials.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountCredential {
    pub account_id: String,
    /// CalDAV / iCloud app-specific password, or Google OAuth access token.
    pub secret: SecretString,
    /// Optional OAuth 2.0 refresh token for Google Calendar.
    #[serde(default)]
    pub refresh_token: SecretString,
    /// Optional OAuth 2.0 token expiry (Unix seconds).
    #[serde(default)]
    pub token_expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarSource {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub color_rgb: u32,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default)]
    pub remote_href: String,
    #[serde(default)]
    pub sync_token: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub uid: String,
    pub calendar_id: String,
    pub title: String,
    pub start_date: CivilDate,
    pub start_time: CivilTime,
    pub end_date: CivilDate,
    pub end_time: CivilTime,
    pub all_day: bool,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub rrule: Option<RecurrenceRule>,
    #[serde(default)]
    pub alert_minutes: Option<u32>,
    #[serde(default)]
    pub linked_task_id: Option<String>,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub remote_href: String,
    #[serde(default)]
    pub modified_unix: u64,
}

impl CalendarEvent {
    pub fn new(
        calendar_id: impl Into<String>,
        title: impl Into<String>,
        start_date: CivilDate,
        start_time: CivilTime,
        end_date: CivilDate,
        end_time: CivilTime,
    ) -> Result<Self, String> {
        Ok(Self {
            uid: random_uuid_v4()?,
            calendar_id: calendar_id.into(),
            title: sanitize_display_text(&title.into(), false),
            start_date,
            start_time,
            end_date,
            end_time,
            all_day: false,
            location: String::new(),
            notes: String::new(),
            rrule: None,
            alert_minutes: Some(15),
            linked_task_id: None,
            etag: String::new(),
            remote_href: String::new(),
            modified_unix: now_unix_secs(),
        })
    }

    pub fn duration_minutes(&self) -> u16 {
        if self.all_day {
            return 24 * 60;
        }
        let s = self.start_time.minutes_since_midnight();
        let e = self.end_time.minutes_since_midnight();
        if self.end_date > self.start_date {
            24 * 60 - s
        } else {
            e.saturating_sub(s).max(15)
        }
    }
}

/// Errors returned when programmatically modifying an event (e.g. via drag-and-drop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventEditError {
    NotFound,
    ReadOnlyCalendar,
    InvalidRange,
}

/// Concrete occurrence of a `CalendarEvent` on a specific date (handles multi-day & RRULE).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOccurrence {
    pub event_uid: String,
    pub calendar_id: String,
    pub occurrence_date: CivilDate,
    pub span_days: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum TaskPriority {
    #[default]
    None,
    Low,
    Medium,
    High,
}

impl TaskPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "7" | "8" | "9" => Self::Low,
            "med" | "medium" | "5" | "6" => Self::Medium,
            "high" | "1" | "2" | "3" | "4" => Self::High,
            _ => Self::None,
        }
    }

    /// RFC 5545 `PRIORITY` numeric value (1 = highest, 5 = medium, 9 = low, 0 = none).
    pub fn to_ics_priority(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Low => 9,
            Self::Medium => 5,
            Self::High => 1,
        }
    }

    pub fn from_ics_priority(n: u8) -> Self {
        match n {
            1..=4 => Self::High,
            5 => Self::Medium,
            6..=9 => Self::Low,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subtask {
    pub id: String,
    pub title: String,
    pub completed: bool,
}

impl Subtask {
    pub fn new(title: impl Into<String>, completed: bool) -> Result<Self, String> {
        Ok(Self {
            id: random_uuid_v4()?,
            title: sanitize_display_text(&title.into(), false),
            completed,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskList {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub color_rgb: u32,
    #[serde(default)]
    pub remote_href: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskItem {
    pub uid: String,
    pub list_id: String,
    pub title: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub due_date: Option<CivilDate>,
    #[serde(default)]
    pub due_time: Option<CivilTime>,
    #[serde(default)]
    pub alert_minutes: Option<u32>,
    #[serde(default)]
    pub priority: TaskPriority,
    #[serde(default)]
    pub flagged: bool,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub completed_at_unix: Option<u64>,
    #[serde(default)]
    pub subtasks: Vec<Subtask>,
    #[serde(default)]
    pub linked_event_id: Option<String>,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub remote_href: String,
    #[serde(default)]
    pub modified_unix: u64,
}

impl TaskItem {
    pub fn new(list_id: impl Into<String>, title: impl Into<String>) -> Result<Self, String> {
        Ok(Self {
            uid: random_uuid_v4()?,
            list_id: list_id.into(),
            title: sanitize_display_text(&title.into(), false),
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
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SmartListFilter {
    Today,
    Scheduled,
    All,
    Flagged,
    Completed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SmartListCounts {
    pub today: usize,
    pub scheduled: usize,
    pub all: usize,
    pub flagged: usize,
    pub completed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskSortOrder {
    #[default]
    DueDate,
    Priority,
    Title,
}

/// Complete in-memory state shared between Calendar and Tasks.
#[derive(Debug, Clone, Default)]
pub struct CalendarWorkspace {
    pub accounts: Vec<CalendarAccount>,
    pub calendars: Vec<CalendarSource>,
    pub events: Vec<CalendarEvent>,
    pub task_lists: Vec<TaskList>,
    pub tasks: Vec<TaskItem>,
}

impl CalendarWorkspace {
    pub fn new_default() -> Self {
        Self {
            accounts: vec![CalendarAccount::local_default()],
            calendars: vec![
                CalendarSource {
                    id: "cal-personal".to_string(),
                    account_id: "local".to_string(),
                    name: "Personal".to_string(),
                    color_rgb: COLOR_BLUE,
                    visible: true,
                    remote_href: String::new(),
                    sync_token: String::new(),
                    read_only: false,
                },
                CalendarSource {
                    id: "cal-renkuos".to_string(),
                    account_id: "local".to_string(),
                    name: "RenkuOS".to_string(),
                    color_rgb: COLOR_AMBER,
                    visible: true,
                    remote_href: String::new(),
                    sync_token: String::new(),
                    read_only: false,
                },
            ],
            events: Vec::new(),
            task_lists: vec![
                TaskList {
                    id: "list-inbox".to_string(),
                    account_id: "local".to_string(),
                    name: "Inbox".to_string(),
                    color_rgb: COLOR_BLUE,
                    remote_href: String::new(),
                },
                TaskList {
                    id: "list-renkuos".to_string(),
                    account_id: "local".to_string(),
                    name: "RenkuOS".to_string(),
                    color_rgb: COLOR_AMBER,
                    remote_href: String::new(),
                },
                TaskList {
                    id: "list-personal".to_string(),
                    account_id: "local".to_string(),
                    name: "Personal".to_string(),
                    color_rgb: COLOR_GREEN,
                    remote_href: String::new(),
                },
            ],
            tasks: Vec::new(),
        }
    }

    pub fn calendar_by_id(&self, id: &str) -> Option<&CalendarSource> {
        self.calendars.iter().find(|c| c.id == id)
    }

    pub fn account_by_id(&self, id: &str) -> Option<&CalendarAccount> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn event_by_uid(&self, uid: &str) -> Option<&CalendarEvent> {
        self.events.iter().find(|e| e.uid == uid)
    }

    pub fn event_by_uid_mut(&mut self, uid: &str) -> Option<&mut CalendarEvent> {
        self.events.iter_mut().find(|e| e.uid == uid)
    }

    /// Returns `true` when `calendar_id` belongs to a read-only calendar (or ICS subscription).
    pub fn is_calendar_read_only(&self, calendar_id: &str) -> bool {
        let Some(cal) = self.calendar_by_id(calendar_id) else {
            return false;
        };
        if cal.read_only {
            return true;
        }
        self.account_by_id(&cal.account_id)
            .is_some_and(|a| a.provider == AccountProvider::IcsSubscription)
    }

    /// Returns `true` when the event belongs to a read-only calendar (such as an ICS subscription).
    pub fn is_event_read_only(&self, uid: &str) -> bool {
        let Some(ev) = self.event_by_uid(uid) else {
            return false;
        };
        self.is_calendar_read_only(&ev.calendar_id)
    }

    /// Moves an event from its current calendar to `new_calendar_id` across any writable provider
    /// (`Local`, `GoogleCalendar`, `AppleIcloud`, `CalDav`). Returns `Ok(true)` if changed.
    pub fn move_event_to_calendar(
        &mut self,
        uid: &str,
        new_calendar_id: &str,
    ) -> Result<bool, EventEditError> {
        let Some(ev) = self.event_by_uid(uid) else {
            return Err(EventEditError::NotFound);
        };
        if self.calendar_by_id(new_calendar_id).is_none() {
            return Err(EventEditError::NotFound);
        }
        if self.is_calendar_read_only(&ev.calendar_id) || self.is_calendar_read_only(new_calendar_id)
        {
            return Err(EventEditError::ReadOnlyCalendar);
        }
        if ev.calendar_id == new_calendar_id {
            return Ok(false);
        }
        let ev_mut = self.event_by_uid_mut(uid).ok_or(EventEditError::NotFound)?;
        ev_mut.calendar_id = new_calendar_id.to_string();
        ev_mut.modified_unix = now_unix_secs();
        Ok(true)
    }

    /// Reschedules an event from `from_occurrence_date` to `target_date` and an optional new
    /// `start_time` (for timed events), preserving duration, multi-day span, and updating a
    /// single-weekday weekly `RRULE` when dragged onto a different weekday.
    /// Returns `Ok(true)` if any field changed, `Ok(false)` if unchanged.
    pub fn reschedule_event(
        &mut self,
        uid: &str,
        from_occurrence_date: CivilDate,
        target_date: CivilDate,
        new_start_time: Option<CivilTime>,
    ) -> Result<bool, EventEditError> {
        if self.event_by_uid(uid).is_none() {
            return Err(EventEditError::NotFound);
        }
        if self.is_event_read_only(uid) {
            return Err(EventEditError::ReadOnlyCalendar);
        }
        let day_delta = target_date
            .days_since_epoch()
            .saturating_sub(from_occurrence_date.days_since_epoch());
        let ev = self
            .event_by_uid_mut(uid)
            .ok_or(EventEditError::NotFound)?;

        let new_start_date = ev.start_date.add_days(day_delta);
        let new_end_date = ev.end_date.add_days(day_delta);

        let (next_start_time, next_end_time) = if !ev.all_day {
            if let Some(st) = new_start_time {
                let dur = ev.duration_minutes().min(23 * 60 + 59);
                if ev.end_date == ev.start_date {
                    let max_start = (23u16 * 60 + 59).saturating_sub(dur);
                    let clamped_start = st.minutes_since_midnight().min(max_start);
                    (
                        CivilTime::from_minutes(clamped_start),
                        CivilTime::from_minutes(clamped_start.saturating_add(dur)),
                    )
                } else {
                    (st, ev.end_time)
                }
            } else {
                (ev.start_time, ev.end_time)
            }
        } else {
            (ev.start_time, ev.end_time)
        };

        let mut rrule_changed = false;
        let old_wd = from_occurrence_date.weekday_mon0();
        let new_wd = target_date.weekday_mon0();
        if day_delta != 0
            && old_wd != new_wd
            && let Some(ref mut rule) = ev.rrule
            && rule.freq == crate::rrule::Frequency::Weekly
            && rule.by_day.len() == 1
            && rule.by_day[0] == old_wd
        {
            rule.by_day[0] = new_wd;
            rrule_changed = true;
        }

        let changed = rrule_changed
            || new_start_date != ev.start_date
            || new_end_date != ev.end_date
            || next_start_time != ev.start_time
            || next_end_time != ev.end_time;

        if !changed {
            return Ok(false);
        }

        ev.start_date = new_start_date;
        ev.end_date = new_end_date;
        ev.start_time = next_start_time;
        ev.end_time = next_end_time;
        ev.modified_unix = now_unix_secs();
        Ok(true)
    }

    /// Resizes the end time of a timed event on its start day (clamped to at least 15 minutes
    /// after `start_time` and at most `23:59`). Returns `Ok(true)` if changed.
    pub fn resize_event_end(
        &mut self,
        uid: &str,
        new_end_time: CivilTime,
    ) -> Result<bool, EventEditError> {
        if self.event_by_uid(uid).is_none() {
            return Err(EventEditError::NotFound);
        }
        if self.is_event_read_only(uid) {
            return Err(EventEditError::ReadOnlyCalendar);
        }
        let ev = self
            .event_by_uid_mut(uid)
            .ok_or(EventEditError::NotFound)?;
        if ev.all_day {
            return Err(EventEditError::InvalidRange);
        }
        let start_min = ev.start_time.minutes_since_midnight();
        let min_end = start_min.saturating_add(15).min(23 * 60 + 59);
        let clamped_end = CivilTime::from_minutes(new_end_time.minutes_since_midnight().max(min_end));
        if clamped_end == ev.end_time && ev.end_date == ev.start_date {
            return Ok(false);
        }
        ev.end_date = ev.start_date;
        ev.end_time = clamped_end;
        ev.modified_unix = now_unix_secs();
        Ok(true)
    }

    pub fn task_list_by_id(&self, id: &str) -> Option<&TaskList> {
        self.task_lists.iter().find(|l| l.id == id)
    }

    pub fn task_by_uid(&self, uid: &str) -> Option<&TaskItem> {
        self.tasks.iter().find(|t| t.uid == uid)
    }

    pub fn task_by_uid_mut(&mut self, uid: &str) -> Option<&mut TaskItem> {
        self.tasks.iter_mut().find(|t| t.uid == uid)
    }

    /// Returns the UID of the first event belonging to a currently visible calendar.
    pub fn first_visible_event_uid(&self) -> Option<String> {
        self.events
            .iter()
            .find(|ev| {
                self.calendar_by_id(&ev.calendar_id)
                    .is_none_or(|c| c.visible)
            })
            .map(|ev| ev.uid.clone())
    }

    /// Searches all events across all dates on currently visible calendars
    /// (case-insensitive substring match against title, location, and notes),
    /// ordered chronologically by `(start_date, !all_day, start_time, title)`.
    pub fn search_events(&self, query: &str) -> Vec<&CalendarEvent> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut matches: Vec<&CalendarEvent> = self
            .events
            .iter()
            .filter(|ev| {
                let visible = self
                    .calendar_by_id(&ev.calendar_id)
                    .is_none_or(|c| c.visible);
                if !visible {
                    return false;
                }
                ev.title.to_ascii_lowercase().contains(&q)
                    || ev.location.to_ascii_lowercase().contains(&q)
                    || ev.notes.to_ascii_lowercase().contains(&q)
            })
            .collect();
        matches.sort_by(|a, b| {
            a.start_date
                .cmp(&b.start_date)
                .then_with(|| (!a.all_day).cmp(&(!b.all_day)))
                .then_with(|| a.start_time.cmp(&b.start_time))
                .then_with(|| a.title.cmp(&b.title))
        });
        matches
    }

    /// Expands all visible events (including recurring `RRULE` occurrences) into `[start, end]`.
    pub fn occurrences_in_range(
        &self,
        range_start: CivilDate,
        range_end: CivilDate,
        search_query: &str,
    ) -> Vec<EventOccurrence> {
        let q = search_query.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for ev in &self.events {
            let visible = self
                .calendar_by_id(&ev.calendar_id)
                .is_none_or(|c| c.visible);
            if !visible {
                continue;
            }
            if !q.is_empty() {
                let hay = format!("{} {} {}", ev.title, ev.location, ev.notes).to_ascii_lowercase();
                if !hay.contains(&q) {
                    continue;
                }
            }
            let span_days = (ev
                .end_date
                .days_since_epoch()
                .saturating_sub(ev.start_date.days_since_epoch())
                + 1)
            .clamp(1, 31) as u32;

            if let Some(ref rule) = ev.rrule {
                let lookback = range_start.add_days(-(i64::from(span_days) - 1));
                for occ_date in rule.expand_dates(ev.start_date, lookback, range_end) {
                    out.push(EventOccurrence {
                        event_uid: ev.uid.clone(),
                        calendar_id: ev.calendar_id.clone(),
                        occurrence_date: occ_date,
                        span_days,
                    });
                }
            } else {
                let ev_end = ev.end_date.max(ev.start_date);
                if ev.start_date <= range_end && ev_end >= range_start {
                    out.push(EventOccurrence {
                        event_uid: ev.uid.clone(),
                        calendar_id: ev.calendar_id.clone(),
                        occurrence_date: ev.start_date,
                        span_days,
                    });
                }
            }
        }
        out.sort_by(|a, b| {
            let ea = self.event_by_uid(&a.event_uid);
            let eb = self.event_by_uid(&b.event_uid);
            a.occurrence_date
                .cmp(&b.occurrence_date)
                .then_with(|| {
                    let ta = ea.map(|e| (!e.all_day, e.start_time));
                    let tb = eb.map(|e| (!e.all_day, e.start_time));
                    ta.cmp(&tb)
                })
                .then_with(|| a.event_uid.cmp(&b.event_uid))
        });
        out
    }

    pub fn smart_list_counts(&self, today: CivilDate) -> SmartListCounts {
        let mut c = SmartListCounts::default();
        for t in &self.tasks {
            if t.completed {
                c.completed += 1;
                continue;
            }
            c.all += 1;
            if t.flagged {
                c.flagged += 1;
            }
            if let Some(d) = t.due_date {
                c.scheduled += 1;
                if d <= today {
                    c.today += 1;
                }
            }
        }
        c
    }

    pub fn filtered_tasks(
        &self,
        smart: Option<SmartListFilter>,
        list_id: Option<&str>,
        today: CivilDate,
        search_query: &str,
        sort: TaskSortOrder,
        include_completed: bool,
    ) -> Vec<&TaskItem> {
        let q = search_query.trim().to_ascii_lowercase();
        let mut items: Vec<&TaskItem> = self
            .tasks
            .iter()
            .filter(|t| {
                if !q.is_empty() {
                    let hay = format!("{} {}", t.title, t.notes).to_ascii_lowercase();
                    if !hay.contains(&q) {
                        return false;
                    }
                }
                if let Some(lid) = list_id {
                    if t.list_id != lid {
                        return false;
                    }
                    return include_completed || !t.completed;
                }
                match smart.unwrap_or(SmartListFilter::Today) {
                    SmartListFilter::Today => {
                        if t.completed {
                            return include_completed
                                && t.due_date.is_some_and(|d| d <= today);
                        }
                        t.due_date.is_some_and(|d| d <= today)
                    }
                    SmartListFilter::Scheduled => !t.completed && t.due_date.is_some(),
                    SmartListFilter::All => include_completed || !t.completed,
                    SmartListFilter::Flagged => !t.completed && t.flagged,
                    SmartListFilter::Completed => t.completed,
                }
            })
            .collect();

        items.sort_by(|a, b| {
            a.completed.cmp(&b.completed).then_with(|| match sort {
                TaskSortOrder::DueDate => {
                    let da = a.due_date.map_or(i64::MAX, CivilDate::days_since_epoch);
                    let db = b.due_date.map_or(i64::MAX, CivilDate::days_since_epoch);
                    let ta = a
                        .due_time
                        .map_or(u16::MAX, CivilTime::minutes_since_midnight);
                    let tb = b
                        .due_time
                        .map_or(u16::MAX, CivilTime::minutes_since_midnight);
                    da.cmp(&db).then(ta.cmp(&tb)).then(b.priority.cmp(&a.priority))
                }
                TaskSortOrder::Priority => b
                    .priority
                    .cmp(&a.priority)
                    .then_with(|| a.due_date.cmp(&b.due_date))
                    .then_with(|| a.title.cmp(&b.title)),
                TaskSortOrder::Title => a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()),
            })
        });
        items
    }

    pub fn open_count_for_list(&self, list_id: &str) -> usize {
        self.tasks
            .iter()
            .filter(|t| !t.completed && t.list_id == list_id)
            .count()
    }

    /// Read-only showcase workspace matching the approved BeOS Calendar & Tasks mockups.
    /// Used exclusively when `--demo` is explicitly passed.
    pub fn build_demo_workspace(today: CivilDate) -> Self {
        let mon = today.week_start_monday();
        let tue = mon.add_days(1);
        let wed = mon.add_days(2);
        let thu = mon.add_days(3);

        let accounts = vec![
            CalendarAccount::local_default(),
            CalendarAccount {
                id: "acc-google".to_string(),
                provider: AccountProvider::GoogleCalendar,
                display_name: "Work (alex@gmail.com)".to_string(),
                username: "alex@gmail.com".to_string(),
                server_url: AccountProvider::GoogleCalendar
                    .default_server_url()
                    .to_string(),
                oauth_client_id: String::new(),
                sync_tasks: true,
                last_sync_unix: now_unix_secs(),
                last_sync_error: None,
            },
            CalendarAccount {
                id: "acc-icloud".to_string(),
                provider: AccountProvider::AppleIcloud,
                display_name: "iCloud".to_string(),
                username: "alex@icloud.com".to_string(),
                server_url: AccountProvider::AppleIcloud.default_server_url().to_string(),
                oauth_client_id: String::new(),
                sync_tasks: true,
                last_sync_unix: now_unix_secs(),
                last_sync_error: None,
            },
            CalendarAccount {
                id: "acc-caldav".to_string(),
                provider: AccountProvider::CalDav,
                display_name: "Nextcloud Team".to_string(),
                username: "alex@renkuos.org".to_string(),
                server_url: "https://cloud.renkuos.org/remote.php/dav/".to_string(),
                oauth_client_id: String::new(),
                sync_tasks: true,
                last_sync_unix: now_unix_secs(),
                last_sync_error: None,
            },
        ];

        let calendars = vec![
            CalendarSource {
                id: "cal-renkuos".to_string(),
                account_id: "local".to_string(),
                name: "RenkuOS".to_string(),
                color_rgb: COLOR_AMBER,
                visible: true,
                remote_href: String::new(),
                sync_token: String::new(),
                read_only: false,
            },
            CalendarSource {
                id: "cal-google-work".to_string(),
                account_id: "acc-google".to_string(),
                name: "Work (alex@gmail.com)".to_string(),
                color_rgb: COLOR_BLUE,
                visible: true,
                remote_href: "/calendars/primary".to_string(),
                sync_token: String::new(),
                read_only: false,
            },
            CalendarSource {
                id: "cal-icloud-family".to_string(),
                account_id: "acc-icloud".to_string(),
                name: "Family".to_string(),
                color_rgb: COLOR_GREEN,
                visible: true,
                remote_href: "/calendars/family".to_string(),
                sync_token: String::new(),
                read_only: false,
            },
            CalendarSource {
                id: "cal-icloud-birthdays".to_string(),
                account_id: "acc-icloud".to_string(),
                name: "Birthdays".to_string(),
                color_rgb: COLOR_PURPLE,
                visible: true,
                remote_href: "/calendars/birthdays".to_string(),
                sync_token: String::new(),
                read_only: true,
            },
            CalendarSource {
                id: "cal-nextcloud".to_string(),
                account_id: "acc-caldav".to_string(),
                name: "Nextcloud Team".to_string(),
                color_rgb: COLOR_TEAL,
                visible: true,
                remote_href: "/calendars/team".to_string(),
                sync_token: String::new(),
                read_only: false,
            },
        ];

        let events = vec![
            CalendarEvent {
                uid: "demo-ev-freeze".to_string(),
                calendar_id: "cal-renkuos".to_string(),
                title: "RenkuOS 0.2 Freeze".to_string(),
                start_date: tue,
                start_time: CivilTime { hour: 0, minute: 0 },
                end_date: wed,
                end_time: CivilTime { hour: 23, minute: 59 },
                all_day: true,
                location: String::new(),
                notes: "Release branch stabilization and QEMU E2E verification.".to_string(),
                rrule: None,
                alert_minutes: None,
                linked_task_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            CalendarEvent {
                uid: "demo-ev-gpui".to_string(),
                calendar_id: "cal-google-work".to_string(),
                title: "GPUI Design Review".to_string(),
                start_date: mon,
                start_time: CivilTime { hour: 9, minute: 30 },
                end_date: mon,
                end_time: CivilTime { hour: 11, minute: 0 },
                all_day: false,
                location: "Google Calendar".to_string(),
                notes: "Review BeOS theme tokens and HiDPI icon crispness.".to_string(),
                rrule: None,
                alert_minutes: Some(10),
                linked_task_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            CalendarEvent {
                uid: "demo-ev-triage".to_string(),
                calendar_id: "cal-renkuos".to_string(),
                title: "Kernel Triage".to_string(),
                start_date: tue,
                start_time: CivilTime { hour: 9, minute: 0 },
                end_date: tue,
                end_time: CivilTime { hour: 10, minute: 0 },
                all_day: false,
                location: "Renku HQ".to_string(),
                notes: "Review NVMM & VirtIO-GPU scanout regression suite.".to_string(),
                rrule: None,
                alert_minutes: Some(15),
                linked_task_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            CalendarEvent {
                uid: "demo-ev-lunch".to_string(),
                calendar_id: "cal-icloud-family".to_string(),
                title: "Lunch with Family".to_string(),
                start_date: tue,
                start_time: CivilTime { hour: 11, minute: 30 },
                end_date: tue,
                end_time: CivilTime { hour: 12, minute: 45 },
                all_day: false,
                location: "iCloud".to_string(),
                notes: "Table reserved near the window.".to_string(),
                rrule: None,
                alert_minutes: Some(30),
                linked_task_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            CalendarEvent {
                uid: "demo-ev-kickoff".to_string(),
                calendar_id: "cal-renkuos".to_string(),
                title: "Calendar & Tasks UX Kickoff".to_string(),
                start_date: tue,
                start_time: CivilTime { hour: 14, minute: 0 },
                end_date: tue,
                end_time: CivilTime { hour: 15, minute: 30 },
                all_day: false,
                location: "Renku Studio".to_string(),
                notes: "Align BeOS yellow window tab, Google / iCloud / CalDAV sync, and BFS event attributes.".to_string(),
                rrule: Some(RecurrenceRule::weekly_on(tue.weekday_mon0())),
                alert_minutes: Some(15),
                linked_task_id: Some("demo-task-mocks".to_string()),
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            CalendarEvent {
                uid: "demo-ev-release-sync".to_string(),
                calendar_id: "cal-nextcloud".to_string(),
                title: "Release Sync".to_string(),
                start_date: wed,
                start_time: CivilTime { hour: 10, minute: 0 },
                end_date: wed,
                end_time: CivilTime { hour: 11, minute: 15 },
                all_day: false,
                location: "CalDAV".to_string(),
                notes: "Verify .hpkg release artifacts and auto-update manifest.".to_string(),
                rrule: None,
                alert_minutes: Some(15),
                linked_task_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            CalendarEvent {
                uid: "demo-ev-demo".to_string(),
                calendar_id: "cal-renkuos".to_string(),
                title: "Year-End Demo".to_string(),
                start_date: thu,
                start_time: CivilTime { hour: 15, minute: 30 },
                end_date: thu,
                end_time: CivilTime { hour: 17, minute: 0 },
                all_day: false,
                location: "Main Hall".to_string(),
                notes: "Live walkthrough of RenkuCalendar, RenkuTasks, and RenkuPasswords.".to_string(),
                rrule: None,
                alert_minutes: Some(15),
                linked_task_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
        ];

        let task_lists = vec![
            TaskList {
                id: "list-inbox".to_string(),
                account_id: "local".to_string(),
                name: "Inbox".to_string(),
                color_rgb: COLOR_BLUE,
                remote_href: String::new(),
            },
            TaskList {
                id: "list-renkuos".to_string(),
                account_id: "local".to_string(),
                name: "RenkuOS".to_string(),
                color_rgb: COLOR_AMBER,
                remote_href: String::new(),
            },
            TaskList {
                id: "list-personal".to_string(),
                account_id: "local".to_string(),
                name: "Personal".to_string(),
                color_rgb: COLOR_GREEN,
                remote_href: String::new(),
            },
            TaskList {
                id: "list-groceries".to_string(),
                account_id: "local".to_string(),
                name: "Groceries".to_string(),
                color_rgb: COLOR_PURPLE,
                remote_href: String::new(),
            },
        ];

        let tasks = vec![
            TaskItem {
                uid: "demo-task-mocks".to_string(),
                list_id: "list-renkuos".to_string(),
                title: "Finalize Calendar & Tasks BeOS UI mocks".to_string(),
                notes: "Align yellow window tab, BeOS menu bar, and Apple-grade typography across both Calendar and Tasks.".to_string(),
                due_date: Some(today),
                due_time: Some(CivilTime { hour: 14, minute: 0 }),
                alert_minutes: Some(15),
                priority: TaskPriority::High,
                flagged: true,
                completed: false,
                completed_at_unix: None,
                subtasks: vec![
                    Subtask {
                        id: "st-1".to_string(),
                        title: "Design Calendar week view mockup".to_string(),
                        completed: true,
                    },
                    Subtask {
                        id: "st-2".to_string(),
                        title: "Design Tasks 3-pane mockup".to_string(),
                        completed: true,
                    },
                    Subtask {
                        id: "st-3".to_string(),
                        title: "Confirm CalDAV + VTODO shared backend".to_string(),
                        completed: false,
                    },
                ],
                linked_event_id: Some("demo-ev-kickoff".to_string()),
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            TaskItem {
                uid: "demo-task-notes".to_string(),
                list_id: "list-renkuos".to_string(),
                title: "Publish RenkuPasswords v0.1.2 release notes".to_string(),
                notes: "Summarize the 9/9 QEMU E2E suite and Haiku clipboard clear fix.".to_string(),
                due_date: Some(today),
                due_time: Some(CivilTime { hour: 16, minute: 0 }),
                alert_minutes: Some(10),
                priority: TaskPriority::Medium,
                flagged: false,
                completed: false,
                completed_at_unix: None,
                subtasks: Vec::new(),
                linked_event_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            TaskItem {
                uid: "demo-task-caldav".to_string(),
                list_id: "list-renkuos".to_string(),
                title: "Review CalDAV & VTODO sync architecture".to_string(),
                notes: "Verify iCloud CalDAV, Google Calendar OAuth PKCE, and Nextcloud compatibility.".to_string(),
                due_date: Some(today),
                due_time: None,
                alert_minutes: None,
                priority: TaskPriority::Medium,
                flagged: true,
                completed: false,
                completed_at_unix: None,
                subtasks: vec![
                    Subtask {
                        id: "st-4".to_string(),
                        title: "Test PROPFIND + REPORT discovery".to_string(),
                        completed: true,
                    },
                    Subtask {
                        id: "st-5".to_string(),
                        title: "Test VTODO completion round-trip".to_string(),
                        completed: false,
                    },
                ],
                linked_event_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            TaskItem {
                uid: "demo-task-coffee".to_string(),
                list_id: "list-personal".to_string(),
                title: "Pick up espresso beans & sourdough".to_string(),
                notes: "Roastery closes at 19:00.".to_string(),
                due_date: Some(today),
                due_time: Some(CivilTime { hour: 18, minute: 30 }),
                alert_minutes: Some(15),
                priority: TaskPriority::Low,
                flagged: false,
                completed: false,
                completed_at_unix: None,
                subtasks: Vec::new(),
                linked_event_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            TaskItem {
                uid: "demo-task-upcoming".to_string(),
                list_id: "list-inbox".to_string(),
                title: "Prepare January hardware compatibility report".to_string(),
                notes: "Include Wi-Fi, VirtIO-GPU, and NVMM benchmarks.".to_string(),
                due_date: Some(today.add_days(3)),
                due_time: Some(CivilTime { hour: 10, minute: 0 }),
                alert_minutes: Some(30),
                priority: TaskPriority::None,
                flagged: true,
                completed: false,
                completed_at_unix: None,
                subtasks: Vec::new(),
                linked_event_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
            TaskItem {
                uid: "demo-task-groceries".to_string(),
                list_id: "list-groceries".to_string(),
                title: "Oat milk, apples, dark chocolate".to_string(),
                notes: String::new(),
                due_date: Some(today.add_days(1)),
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
            },
            TaskItem {
                uid: "demo-task-done".to_string(),
                list_id: "list-renkuos".to_string(),
                title: "Verify 9/9 QEMU E2E tests for Passwords".to_string(),
                notes: "All host, clippy, and QEMU E2E checks passed.".to_string(),
                due_date: Some(today),
                due_time: Some(CivilTime { hour: 13, minute: 2 }),
                alert_minutes: Some(15),
                priority: TaskPriority::High,
                flagged: false,
                completed: true,
                completed_at_unix: Some(now_unix_secs()),
                subtasks: Vec::new(),
                linked_event_id: None,
                etag: String::new(),
                remote_href: String::new(),
                modified_unix: now_unix_secs(),
            },
        ];

        Self {
            accounts,
            calendars,
            events,
            task_lists,
            tasks,
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/boot/home"));
    #[cfg(target_os = "haiku")]
    {
        home.join("config/settings/RenkuCalendar")
    }
    #[cfg(not(target_os = "haiku"))]
    {
        home.join(".config/renku-calendar")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_workspace_computes_smart_counts_and_week_occurrences() {
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let ws = CalendarWorkspace::build_demo_workspace(today);
        let counts = ws.smart_list_counts(today);
        assert_eq!(counts.today, 4);
        assert_eq!(counts.completed, 1);
        assert_eq!(counts.flagged, 3);
        assert_eq!(counts.all, 6);

        let mon = today.week_start_monday();
        let sun = mon.add_days(6);
        let occ = ws.occurrences_in_range(mon, sun, "");
        assert_eq!(occ.len(), 7);
        assert!(occ.iter().any(|o| o.event_uid == "demo-ev-kickoff"));
    }

    #[test]
    fn reschedule_event_moves_timed_event_preserving_duration_and_updates_weekly_rrule() {
        let today = CivilDate::new(2026, 12, 29).unwrap(); // Tuesday
        let mut ws = CalendarWorkspace::build_demo_workspace(today);
        let thu = today.add_days(2); // Thursday 2026-12-31

        let changed = ws
            .reschedule_event(
                "demo-ev-kickoff",
                today,
                thu,
                Some(CivilTime { hour: 10, minute: 30 }),
            )
            .expect("writable weekly event should reschedule");
        assert!(changed);

        let ev = ws.event_by_uid("demo-ev-kickoff").unwrap();
        assert_eq!(ev.start_date, thu);
        assert_eq!(ev.end_date, thu);
        assert_eq!(ev.start_time, CivilTime { hour: 10, minute: 30 });
        // Original duration was 14:00 -> 15:30 (90 min) -> 10:30 -> 12:00
        assert_eq!(ev.end_time, CivilTime { hour: 12, minute: 0 });
        assert_eq!(
            ev.rrule.as_ref().map(|r| r.by_day.clone()),
            Some(vec![thu.weekday_mon0()])
        );
    }

    #[test]
    fn reschedule_event_preserves_multiday_allday_span_and_rejects_readonly() {
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let mut ws = CalendarWorkspace::build_demo_workspace(today);
        // demo-ev-freeze spans Tue..Wed (2 days). Shift by +2 days -> Thu..Fri.
        let thu = today.add_days(2);
        let fri = today.add_days(3);
        let changed = ws
            .reschedule_event("demo-ev-freeze", today, thu, None)
            .expect("all-day event should move");
        assert!(changed);
        let freeze = ws.event_by_uid("demo-ev-freeze").unwrap();
        assert_eq!(freeze.start_date, thu);
        assert_eq!(freeze.end_date, fri);
        assert!(freeze.all_day);

        // Add an event in the read-only Birthdays calendar and verify rejection.
        let mut ro_ev = CalendarEvent::new(
            "cal-icloud-birthdays",
            "Ada Lovelace Birthday",
            today,
            CivilTime { hour: 10, minute: 0 },
            today,
            CivilTime { hour: 11, minute: 0 },
        )
        .unwrap();
        ro_ev.uid = "ro-bday".to_string();
        ws.events.push(ro_ev);

        assert_eq!(
            ws.reschedule_event("ro-bday", today, thu, None),
            Err(EventEditError::ReadOnlyCalendar)
        );
        assert_eq!(
            ws.resize_event_end("ro-bday", CivilTime { hour: 12, minute: 0 }),
            Err(EventEditError::ReadOnlyCalendar)
        );
    }

    #[test]
    fn resize_event_end_updates_duration_and_enforces_15_min_floor() {
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let mut ws = CalendarWorkspace::build_demo_workspace(today);

        // demo-ev-triage is 09:00..10:00 -> extend to 11:15
        let changed = ws
            .resize_event_end("demo-ev-triage", CivilTime { hour: 11, minute: 15 })
            .expect("resize should succeed");
        assert!(changed);
        let ev = ws.event_by_uid("demo-ev-triage").unwrap();
        assert_eq!(ev.start_time, CivilTime { hour: 9, minute: 0 });
        assert_eq!(ev.end_time, CivilTime { hour: 11, minute: 15 });
        assert_eq!(ev.duration_minutes(), 135);

        // Try resizing earlier than start -> clamps to start + 15 min (09:15)
        let changed2 = ws
            .resize_event_end("demo-ev-triage", CivilTime { hour: 8, minute: 30 })
            .expect("resize below floor should clamp");
        assert!(changed2);
        let ev = ws.event_by_uid("demo-ev-triage").unwrap();
        assert_eq!(ev.end_time, CivilTime { hour: 9, minute: 15 });
        assert_eq!(ev.duration_minutes(), 15);

        // All-day event cannot be vertically resized
        assert_eq!(
            ws.resize_event_end("demo-ev-freeze", CivilTime { hour: 14, minute: 0 }),
            Err(EventEditError::InvalidRange)
        );
    }

    #[test]
    fn search_events_finds_across_all_dates_respects_visibility_and_sorts_chronologically() {
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let mut ws = CalendarWorkspace::build_demo_workspace(today);
        // Add an event in a different month (Feb 2027)
        let feb = CivilDate::new(2027, 2, 14).unwrap();
        let mut future = CalendarEvent::new(
            "cal-renkuos",
            "RenkuOS Valentine Release",
            feb,
            CivilTime { hour: 10, minute: 0 },
            feb,
            CivilTime { hour: 11, minute: 0 },
        )
        .unwrap();
        future.uid = "ev-feb".to_string();
        ws.events.push(future);

        // Search finds events across both Dec 2026 and Feb 2027 in chronological order
        let hits = ws.search_events("renkuos");
        assert!(hits.len() >= 2);
        assert_eq!(hits.last().unwrap().uid, "ev-feb");

        // Hiding cal-renkuos excludes those events from search & first_visible_event_uid
        ws.calendars
            .iter_mut()
            .find(|c| c.id == "cal-renkuos")
            .unwrap()
            .visible = false;
        assert!(ws.search_events("Valentine").is_empty());
        let first_vis = ws.first_visible_event_uid().unwrap();
        assert_ne!(ws.event_by_uid(&first_vis).unwrap().calendar_id, "cal-renkuos");
    }

    #[test]
    fn shared_event_model_moves_edits_and_protects_readonly_across_all_providers() {
        let today = CivilDate::new(2026, 12, 30).unwrap();
        let mut ws = CalendarWorkspace::new_default();
        ws.accounts.push(CalendarAccount {
            id: "acc-google".to_string(),
            provider: AccountProvider::GoogleCalendar,
            display_name: "Google".to_string(),
            username: "u@gmail.com".to_string(),
            server_url: AccountProvider::GoogleCalendar
                .default_server_url()
                .to_string(),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        ws.accounts.push(CalendarAccount {
            id: "acc-icloud".to_string(),
            provider: AccountProvider::AppleIcloud,
            display_name: "iCloud".to_string(),
            username: "u@icloud.com".to_string(),
            server_url: AccountProvider::AppleIcloud
                .default_server_url()
                .to_string(),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        ws.accounts.push(CalendarAccount {
            id: "acc-ics".to_string(),
            provider: AccountProvider::IcsSubscription,
            display_name: "Holidays".to_string(),
            username: String::new(),
            server_url: "https://example.org/holidays.ics".to_string(),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        ws.calendars.push(CalendarSource {
            id: "cal-google".to_string(),
            account_id: "acc-google".to_string(),
            name: "Google Primary".to_string(),
            color_rgb: COLOR_BLUE,
            visible: true,
            remote_href: "primary".to_string(),
            sync_token: String::new(),
            read_only: false,
        });
        ws.calendars.push(CalendarSource {
            id: "cal-icloud".to_string(),
            account_id: "acc-icloud".to_string(),
            name: "iCloud Home".to_string(),
            color_rgb: COLOR_GREEN,
            visible: true,
            remote_href: "/dav/calendars/personal/".to_string(),
            sync_token: String::new(),
            read_only: false,
        });
        ws.calendars.push(CalendarSource {
            id: "cal-holidays".to_string(),
            account_id: "acc-ics".to_string(),
            name: "Holidays".to_string(),
            color_rgb: COLOR_AMBER,
            visible: true,
            remote_href: "https://example.org/holidays.ics".to_string(),
            sync_token: String::new(),
            read_only: true,
        });

        let mut ev = CalendarEvent::new(
            "cal-personal",
            "Cross-Provider Event",
            today,
            CivilTime { hour: 10, minute: 0 },
            today,
            CivilTime { hour: 11, minute: 0 },
        )
        .unwrap();
        ev.uid = "shared-1".to_string();
        ws.events.push(ev);

        // Local -> Google -> iCloud -> Local all succeed on the same shared CalendarEvent
        assert_eq!(ws.move_event_to_calendar("shared-1", "cal-google"), Ok(true));
        assert_eq!(ws.event_by_uid("shared-1").unwrap().calendar_id, "cal-google");
        assert_eq!(ws.move_event_to_calendar("shared-1", "cal-google"), Ok(false));
        assert_eq!(ws.move_event_to_calendar("shared-1", "cal-icloud"), Ok(true));
        assert_eq!(ws.event_by_uid("shared-1").unwrap().calendar_id, "cal-icloud");

        // Moving into read-only ICS calendar is rejected
        assert_eq!(
            ws.move_event_to_calendar("shared-1", "cal-holidays"),
            Err(EventEditError::ReadOnlyCalendar)
        );
        // Unknown calendar or event returns NotFound
        assert_eq!(
            ws.move_event_to_calendar("shared-1", "cal-missing"),
            Err(EventEditError::NotFound)
        );
        assert_eq!(
            ws.move_event_to_calendar("missing-uid", "cal-personal"),
            Err(EventEditError::NotFound)
        );
    }
}
