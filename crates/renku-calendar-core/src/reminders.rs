// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Shared reminder evaluation, persistent deduplication, native Haiku `notify`
//! delivery (`notification_server` + RenkuOS Notification Center), and background
//! reminder daemon for both **Calendar** (`VEVENT` `VALARM`) and **Tasks** (`VTODO` `VALARM`).

use crate::datetime::{CivilDate, CivilDateTime, CivilTime, now_unix_secs};
use crate::fs_util::{atomic_write_file, read_regular_text_bounded, sanitize_display_text};
use crate::keychain::{KeychainState, probe_keychain_quiet, verify_trusted_executable};
use crate::model::{
    AccountProvider, CALENDAR_APP_SIGNATURE, CalendarWorkspace, TASKS_APP_SIGNATURE, TaskPriority,
};
use crate::offline_queue::flush_offline_queue;
use crate::store::CalendarStore;
use crate::sync::sync_account_with_store;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const FIRED_STATE_FILE: &str = "reminders_fired.json";
const MAX_FIRED_STATE_BYTES: usize = 256 * 1024;
const MAX_FIRED_ENTRIES: usize = 4096;
const PRUNE_AFTER_SECS: u64 = 14 * 86_400;
/// Catch-up window so reminders that became due while asleep still fire once on wake.
pub const DEFAULT_LOOKBACK_MINUTES: u32 = 24 * 60;
const DEFAULT_ALL_DAY_REMINDER_HOUR: u8 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderKind {
    CalendarEvent,
    Task,
}

impl ReminderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CalendarEvent => "event",
            Self::Task => "task",
        }
    }

    pub fn notify_group(self) -> &'static str {
        match self {
            Self::CalendarEvent => "Calendar",
            Self::Task => "Tasks",
        }
    }

    pub fn app_signature(self) -> &'static str {
        match self {
            Self::CalendarEvent => CALENDAR_APP_SIGNATURE,
            Self::Task => TASKS_APP_SIGNATURE,
        }
    }
}

/// A single due Calendar or Task reminder ready for notification delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueReminder {
    pub dedup_key: String,
    pub kind: ReminderKind,
    pub uid: String,
    pub title: String,
    pub body: String,
    pub trigger_unix: i64,
    pub target_date: CivilDate,
    pub target_time: CivilTime,
    pub alert_minutes: u32,
}

/// Persistent set of already-delivered reminder keys (`<data_dir>/reminders_fired.json`, `0o600`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FiredRemindersState {
    pub version: u32,
    /// Map of `dedup_key` -> Unix timestamp when it was delivered.
    #[serde(default)]
    pub fired: BTreeMap<String, u64>,
}

impl FiredRemindersState {
    pub fn load_from_dir(data_dir: &Path) -> Self {
        let path = data_dir.join(FIRED_STATE_FILE);
        read_regular_text_bounded(&path, MAX_FIRED_STATE_BYTES)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or(Self {
                version: 1,
                fired: BTreeMap::new(),
            })
    }

    pub fn save_to_dir(&self, data_dir: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize reminders_fired.json failed: {e}"))?;
        atomic_write_file(&data_dir.join(FIRED_STATE_FILE), json.as_bytes(), 0o600, true)
    }

    pub fn is_fired(&self, dedup_key: &str) -> bool {
        self.fired.contains_key(dedup_key)
    }

    pub fn mark_fired(&mut self, dedup_key: String, now_ts: u64) {
        self.version = 1;
        self.fired.insert(dedup_key, now_ts);
    }

    pub fn prune(&mut self, now_ts: u64) {
        let cutoff = now_ts.saturating_sub(PRUNE_AFTER_SECS);
        self.fired.retain(|_, &mut ts| ts >= cutoff);
        while self.fired.len() > MAX_FIRED_ENTRIES {
            let oldest_key = self
                .fired
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest_key {
                self.fired.remove(&k);
            } else {
                break;
            }
        }
    }
}

fn format_lead_time(alert_minutes: u32) -> String {
    match alert_minutes {
        0 => "Starting now".to_string(),
        1 => "In 1 min".to_string(),
        60 => "In 1 hour".to_string(),
        m if m % 60 == 0 => format!("In {} hours", m / 60),
        m => format!("In {m} min"),
    }
}

/// Evaluates all visible Calendar events (including `RRULE` occurrences) and incomplete Tasks
/// against `now`, returning every reminder whose trigger time has arrived within `lookback_mins`
/// and that has not yet been recorded in `fired`.
pub fn collect_due_reminders(
    ws: &CalendarWorkspace,
    now: CivilDateTime,
    fired: &FiredRemindersState,
    lookback_mins: u32,
) -> Vec<DueReminder> {
    let now_secs = now.unix_secs();
    let lookback_secs = i64::from(lookback_mins.max(1)) * 60;
    let mut due = Vec::new();

    // 1. Calendar events (expand occurrences around today ± 2 days to cover up to 24h+ lead times)
    let from = now.date.add_days(-2);
    let to = now.date.add_days(2);
    for occ in ws.occurrences_in_range(from, to, "") {
        let Some(ev) = ws.event_by_uid(&occ.event_uid) else {
            continue;
        };
        if ws.event_self_rsvp(ev) == Some(crate::model::AttendeeStatus::Declined) {
            continue;
        }
        let Some(alert_mins) = ev.alert_minutes else {
            continue;
        };
        let (target_date, target_time) = if ev.all_day {
            (
                occ.occurrence_date,
                CivilTime {
                    hour: DEFAULT_ALL_DAY_REMINDER_HOUR,
                    minute: 0,
                },
            )
        } else {
            let (ld, lt) =
                crate::tz::to_display_local(occ.occurrence_date, ev.start_time, ev.tzid.as_deref());
            (ld, lt)
        };
        let target_unix = CivilDateTime::new(target_date, target_time).unix_secs();
        let trigger_unix = target_unix - i64::from(alert_mins) * 60;
        if trigger_unix > now_secs || (now_secs - trigger_unix) > lookback_secs {
            continue;
        }
        let dedup_key = format!("event:{}:{trigger_unix}", ev.uid);
        if fired.is_fired(&dedup_key) {
            continue;
        }
        let end_local_time =
            CivilDateTime::from_unix_secs(target_unix + i64::from(ev.duration_minutes()) * 60).time;
        let when = if ev.all_day {
            format!("All-day ({})", target_date.to_iso())
        } else {
            format!(
                "{} · {}–{}",
                format_lead_time(alert_mins),
                target_time.to_hhmm(),
                end_local_time.to_hhmm()
            )
        };
        let body = if ev.location.trim().is_empty() {
            when
        } else {
            format!("{when} · {}", sanitize_display_text(&ev.location, false))
        };
        due.push(DueReminder {
            dedup_key,
            kind: ReminderKind::CalendarEvent,
            uid: ev.uid.clone(),
            title: sanitize_display_text(&ev.title, false),
            body,
            trigger_unix,
            target_date,
            target_time,
            alert_minutes: alert_mins,
        });
    }

    // 2. Incomplete Tasks with due_date + alert_minutes
    for task in &ws.tasks {
        if task.completed {
            continue;
        }
        let Some(due_date) = task.due_date else {
            continue;
        };
        let Some(alert_mins) = task.alert_minutes else {
            continue;
        };
        let target_time = task.due_time.unwrap_or(CivilTime {
            hour: DEFAULT_ALL_DAY_REMINDER_HOUR,
            minute: 0,
        });
        let target_unix = CivilDateTime::new(due_date, target_time).unix_secs();
        let trigger_unix = target_unix - i64::from(alert_mins) * 60;
        if trigger_unix > now_secs || (now_secs - trigger_unix) > lookback_secs {
            continue;
        }
        let dedup_key = format!("task:{}:{trigger_unix}", task.uid);
        if fired.is_fired(&dedup_key) {
            continue;
        }
        let due_lbl = if task.due_time.is_some() {
            format!("Due {} at {}", due_date.to_iso(), target_time.to_hhmm())
        } else {
            format!("Due {}", due_date.to_iso())
        };
        let body = if task.priority != TaskPriority::None {
            format!("{due_lbl} · Priority: {}", task.priority.as_str())
        } else {
            due_lbl
        };
        due.push(DueReminder {
            dedup_key,
            kind: ReminderKind::Task,
            uid: task.uid.clone(),
            title: sanitize_display_text(&task.title, false),
            body,
            trigger_unix,
            target_date: due_date,
            target_time,
            alert_minutes: alert_mins,
        });
    }

    due.sort_by(|a, b| a.trigger_unix.cmp(&b.trigger_unix).then_with(|| a.uid.cmp(&b.uid)));
    due
}

/// Locates a trusted native notification CLI (`/boot/system/bin/notify` on Haiku,
/// or `RENKU_NOTIFY_BIN` override verified for ownership & non-group/world-writability).
pub fn resolve_notify_bin() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("RENKU_NOTIFY_BIN")
        && !custom.trim().is_empty()
    {
        let p = PathBuf::from(custom.trim());
        if verify_trusted_executable(&p) {
            return Some(p);
        }
        return None;
    }
    #[cfg(target_os = "haiku")]
    {
        let p = PathBuf::from("/boot/system/bin/notify");
        if verify_trusted_executable(&p) {
            return Some(p);
        }
    }
    None
}

/// Delivers a single due reminder to Haiku's `notification_server` + RenkuOS Notification Center.
pub fn deliver_reminder_notification(rem: &DueReminder) -> Result<(), String> {
    if matches!(
        std::env::var("RENKU_REMINDERS_SILENT").ok().as_deref(),
        Some("1" | "true" | "TRUE")
    ) {
        return Ok(());
    }
    let Some(bin) = resolve_notify_bin() else {
        return Ok(());
    };
    let msg_id = format!("renku-{}-{}", rem.kind.as_str(), rem.uid);
    let title = sanitize_display_text(&rem.title, false);
    let body = sanitize_display_text(&rem.body, false);
    let status = Command::new(bin)
        .arg("--type")
        .arg("important")
        .arg("--group")
        .arg(rem.kind.notify_group())
        .arg("--title")
        .arg(&title)
        .arg("--messageID")
        .arg(&msg_id)
        .arg("--onClickApp")
        .arg(rem.kind.app_signature())
        .arg(&body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed spawning notify binary: {e}"))?;
    if !status.success() {
        return Err(format!("notify command exited with status {status}"));
    }
    Ok(())
}

/// Checks `data_dir` at `now`, fires native notifications for newly due Calendar & Task
/// reminders (unless `dry_run`), persists deduplication state, and returns the fired reminders.
pub fn check_and_fire_reminders(
    data_dir: &Path,
    now: CivilDateTime,
    dry_run: bool,
) -> Result<Vec<DueReminder>, String> {
    let store = CalendarStore::new(data_dir.to_path_buf());
    let ws = store.load_workspace()?;
    let mut fired_state = FiredRemindersState::load_from_dir(data_dir);
    let due = collect_due_reminders(&ws, now, &fired_state, DEFAULT_LOOKBACK_MINUTES);
    if due.is_empty() || dry_run {
        return Ok(due);
    }
    let stamp = now.unix_secs().max(0) as u64;
    let mut delivered = Vec::with_capacity(due.len());
    for rem in due {
        if deliver_reminder_notification(&rem).is_ok() {
            fired_state.mark_fired(rem.dedup_key.clone(), stamp);
            delivered.push(rem);
        }
    }
    if !delivered.is_empty() {
        fired_state.prune(stamp.max(now_unix_secs()));
        fired_state.save_to_dir(data_dir)?;
    }
    Ok(delivered)
}

/// Runs one quiet background incremental sync + offline queue flush inside `renku-remindersd`.
/// Silently skips when RenkuPasswords is locked (never pops an interactive unlock dialog)
/// and reloads fresh disk state under a data-dir lock before merging & saving so concurrent
/// edits made in `Calendar` or `Tasks` during network I/O are never lost.
pub fn run_background_sync_tick(data_dir: &Path) -> Result<bool, String> {
    let store = CalendarStore::new(data_dir.to_path_buf());
    let mut ws = store.load_workspace()?;
    let remote_ids: Vec<String> = ws
        .accounts
        .iter()
        .filter(|a| a.provider != AccountProvider::Local)
        .map(|a| a.id.clone())
        .collect();
    if remote_ids.is_empty() {
        return Ok(false);
    }
    if matches!(probe_keychain_quiet(Some(data_dir)), KeychainState::Locked(_)) {
        return Ok(false);
    }
    let sync_started_unix = now_unix_secs();
    let before_events = ws.events.clone();
    let before_tasks = ws.tasks.clone();
    let before_cals = ws.calendars.clone();

    let (flush, flushed_outcomes) = flush_offline_queue(&mut ws, &store, false).unwrap_or_default();
    let mut succeeded_ids = Vec::new();
    let mut failed_errors: Vec<(String, String)> = Vec::new();
    for acc_id in &remote_ids {
        match sync_account_with_store(&mut ws, &store, acc_id) {
            Ok(_) => {
                succeeded_ids.push(acc_id.clone());
                if let Some(slot) = ws.accounts.iter_mut().find(|a| a.id == *acc_id) {
                    slot.last_sync_unix = now_unix_secs();
                    slot.last_sync_error = None;
                }
            }
            Err(err) => {
                let clean = sanitize_display_text(&err, false);
                failed_errors.push((acc_id.clone(), clean.clone()));
                if let Some(slot) = ws.accounts.iter_mut().find(|a| a.id == *acc_id) {
                    slot.last_sync_error = Some(clean);
                }
            }
        }
    }
    let changed = flush.succeeded > 0
        || ws.events != before_events
        || ws.tasks != before_tasks
        || ws.calendars != before_cals;
    if changed {
        let _lock = crate::fs_util::acquire_data_dir_lock(data_dir)?;
        let mut fresh = store.load_workspace()?;
        for (uid, outcome) in &flushed_outcomes {
            crate::sync::apply_remote_outcome(&mut fresh, uid, outcome);
        }
        let protected_uids: std::collections::HashSet<String> = fresh
            .events
            .iter()
            .filter(|e| e.modified_unix >= sync_started_unix)
            .map(|e| e.uid.clone())
            .collect();
        crate::sync::merge_synced_workspace_preserving(&mut fresh, ws, &succeeded_ids, &protected_uids);
        for (acc_id, err) in failed_errors {
            if let Some(slot) = fresh.accounts.iter_mut().find(|a| a.id == acc_id) {
                slot.last_sync_error = Some(err);
            }
        }
        store.save_workspace(&fresh)?;
    }
    Ok(changed)
}

/// Runs the lightweight background reminder + incremental sync daemon until `stop` is set.
pub fn run_reminder_daemon(
    data_dir: &Path,
    interval_secs: u64,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let poll_interval = Duration::from_secs(interval_secs.clamp(1, 3600));
    let mut last_sync_ts: u64 = 0;
    while !stop.load(Ordering::Acquire) {
        let now_ts = now_unix_secs();
        if now_ts.saturating_sub(last_sync_ts) >= 60 {
            let _ = run_background_sync_tick(data_dir);
            last_sync_ts = now_ts;
        }
        let _ = check_and_fire_reminders(data_dir, crate::tz::now_civil_local(), false);
        let steps = (poll_interval.as_millis() / 200).max(1);
        for _ in 0..steps {
            if stop.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CalendarEvent, TaskItem};
    use crate::rrule::{Frequency, RecurrenceRule};

    #[test]
    fn collects_calendar_recurring_and_task_reminders_deduplicates_and_rearms_on_move() {
        let day = CivilDate::new(2026, 12, 31).unwrap();
        let mut ws = CalendarWorkspace::new_default();

        // 1. Timed Calendar event at 14:00 with 15 min alert -> triggers at 13:45
        let mut ev = CalendarEvent::new(
            "cal-personal",
            "Design Review",
            day,
            CivilTime { hour: 14, minute: 0 },
            day,
            CivilTime { hour: 15, minute: 0 },
        )
        .unwrap();
        ev.alert_minutes = Some(15);
        ev.location = "Studio B".to_string();
        let ev_uid = ev.uid.clone();
        ws.events.push(ev);

        // 2. Recurring weekly event on previous week + today at 14:00 with 10 min alert -> 13:50
        let mut rec_ev = CalendarEvent::new(
            "cal-personal",
            "Weekly Standup",
            day.add_days(-7),
            CivilTime { hour: 14, minute: 0 },
            day.add_days(-7),
            CivilTime { hour: 14, minute: 30 },
        )
        .unwrap();
        rec_ev.alert_minutes = Some(10);
        rec_ev.rrule = Some(RecurrenceRule {
            freq: Frequency::Weekly,
            interval: 1,
            by_day: vec![day.weekday_mon0()],
            count: Some(4),
            until: None,
        });
        ws.events.push(rec_ev);

        // 3. Incomplete Task due at 14:00 with 15 min alert -> triggers at 13:45
        let mut task = TaskItem::new("list-inbox", "Ship Reminders").unwrap();
        task.due_date = Some(day);
        task.due_time = Some(CivilTime { hour: 14, minute: 0 });
        task.alert_minutes = Some(15);
        task.priority = TaskPriority::High;
        ws.tasks.push(task);

        // 4. Completed Task must NEVER fire!
        let mut done_task = TaskItem::new("list-inbox", "Already Done").unwrap();
        done_task.due_date = Some(day);
        done_task.due_time = Some(CivilTime { hour: 14, minute: 0 });
        done_task.alert_minutes = Some(15);
        done_task.completed = true;
        ws.tasks.push(done_task);

        // 5. Explicitly Declined Calendar event must NEVER fire a reminder!
        let mut declined_ev = CalendarEvent::new(
            "cal-personal",
            "Declined Optional Sync",
            day,
            CivilTime { hour: 14, minute: 0 },
            day,
            CivilTime { hour: 14, minute: 30 },
        )
        .unwrap();
        declined_ev.alert_minutes = Some(15);
        declined_ev.attendees.push(crate::model::EventAttendee {
            email: "me@local".to_string(),
            name: "Me".to_string(),
            status: crate::model::AttendeeStatus::Declined,
            is_self: true,
        });
        ws.events.push(declined_ev);

        let mut fired = FiredRemindersState::default();

        // At 13:40 -> nothing due yet
        let at_1340 = CivilDateTime::new(day, CivilTime { hour: 13, minute: 40 });
        assert!(collect_due_reminders(&ws, at_1340, &fired, 60).is_empty());

        // At 13:45 -> Design Review + Ship Reminders fire (Weekly Standup not until 13:50)
        let at_1345 = CivilDateTime::new(day, CivilTime { hour: 13, minute: 45 });
        let due1 = collect_due_reminders(&ws, at_1345, &fired, 60);
        assert_eq!(due1.len(), 2);
        assert!(due1.iter().any(|r| r.kind == ReminderKind::CalendarEvent && r.title == "Design Review" && r.body.contains("Studio B")));
        assert!(due1.iter().any(|r| r.kind == ReminderKind::Task && r.title == "Ship Reminders" && r.body.contains("high")));

        for r in &due1 {
            fired.mark_fired(r.dedup_key.clone(), at_1345.unix_secs() as u64);
        }

        // Re-checking at 13:46 produces 0 duplicates
        let at_1346 = CivilDateTime::new(day, CivilTime { hour: 13, minute: 46 });
        assert!(collect_due_reminders(&ws, at_1346, &fired, 60).is_empty());

        // At 13:50 -> recurring Weekly Standup occurrence fires!
        let at_1350 = CivilDateTime::new(day, CivilTime { hour: 13, minute: 50 });
        let due2 = collect_due_reminders(&ws, at_1350, &fired, 60);
        assert_eq!(due2.len(), 1);
        assert_eq!(due2[0].title, "Weekly Standup");

        // Moving Design Review to 16:00 re-arms its reminder for 15:45!
        let ev_mut = ws.event_by_uid_mut(&ev_uid).unwrap();
        ev_mut.start_time = CivilTime { hour: 16, minute: 0 };
        ev_mut.end_time = CivilTime { hour: 17, minute: 0 };
        let at_1545 = CivilDateTime::new(day, CivilTime { hour: 15, minute: 45 });
        let due3 = collect_due_reminders(&ws, at_1545, &fired, 30);
        assert_eq!(due3.len(), 1);
        assert_eq!(due3[0].title, "Design Review");
    }

    #[test]
    fn persists_and_prunes_fired_reminders_state_atomically() {
        let dir = std::env::temp_dir().join(format!("renku_cal_rem_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut st = FiredRemindersState::default();
        st.mark_fired("event:old:1".to_string(), 100);
        st.mark_fired("task:fresh:2".to_string(), 10_000_000);
        st.prune(10_000_500);
        st.save_to_dir(&dir).unwrap();

        let loaded = FiredRemindersState::load_from_dir(&dir);
        assert!(!loaded.is_fired("event:old:1"));
        assert!(loaded.is_fired("task:fresh:2"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
