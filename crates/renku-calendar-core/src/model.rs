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
            e.saturating_sub(s).max(30)
        }
    }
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

    pub fn task_list_by_id(&self, id: &str) -> Option<&TaskList> {
        self.task_lists.iter().find(|l| l.id == id)
    }

    pub fn task_by_uid(&self, uid: &str) -> Option<&TaskItem> {
        self.tasks.iter().find(|t| t.uid == uid)
    }

    pub fn task_by_uid_mut(&mut self, uid: &str) -> Option<&mut TaskItem> {
        self.tasks.iter_mut().find(|t| t.uid == uid)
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
}
