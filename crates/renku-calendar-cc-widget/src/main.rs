// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! RenkuShell Control Center & Today **"Up Next"** widget for RenkuCalendar & RenkuTasks.
//!
//! Installed at `/boot/system/add-ons/RenkuShell/ControlCenter/renku-calendar-widget`.
//! Displays the next upcoming Calendar event or due Task (up to 3 items in metadata),
//! localized via `.catkeys`. Clicking joins an imminent meeting link (within 15 min) or
//! opens `/boot/system/apps/Calendar`.

#![forbid(unsafe_code)]

use renku_calendar_core::datetime::{CivilDate, CivilDateTime, CivilTime};
use renku_calendar_core::fs_util::{sanitize_display_text, validate_abs_path};
use renku_calendar_core::i18n::Catalog;
use renku_calendar_core::keychain::verify_trusted_executable;
use renku_calendar_core::model::{CalendarWorkspace, default_data_dir};
use renku_calendar_core::store::CalendarStore;
use renku_calendar_core::tz::now_civil_local;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpNextItem {
    is_task: bool,
    is_all_day: bool,
    title: String,
    start_unix: i64,
    end_unix: i64,
    time_label: String,
    meeting_url: Option<String>,
}

impl UpNextItem {
    fn is_imminent_timed_event(&self, now_secs: i64) -> bool {
        !self.is_task
            && !self.is_all_day
            && self.end_unix >= now_secs
            && (self.start_unix - now_secs) <= 15 * 60
    }
}

fn format_future_date(d: CivilDate, now_date: CivilDate, catalog: &Catalog) -> String {
    let diff = d.days_since_epoch() - now_date.days_since_epoch();
    if diff == 0 {
        catalog.tr("Today").to_string()
    } else if (1..=6).contains(&diff) {
        catalog
            .tr(CivilDate::weekday_short_key(d.weekday_mon0()))
            .to_string()
    } else {
        format!(
            "{} {}",
            catalog.tr(CivilDate::month_short_key(d.month)),
            d.day
        )
    }
}

fn collect_up_next(ws: &CalendarWorkspace, now: CivilDateTime, catalog: &Catalog) -> Vec<UpNextItem> {
    let now_secs = now.unix_secs();
    let start_query = now.date.add_days(-1);
    let end_date = now.date.add_days(7);
    let mut items = Vec::new();
    let today_label = catalog.tr("Today");

    for occ in ws.occurrences_in_range(start_query, end_date, "") {
        let Some(ev) = ws.event_by_uid(&occ.event_uid) else {
            continue;
        };
        // Never surface explicitly declined events in "Up Next" or offer Join Meeting for them.
        if ws.event_self_rsvp(ev) == Some(renku_calendar_core::model::AttendeeStatus::Declined) {
            continue;
        }
        let (ld, lt) = if ev.all_day {
            (occ.occurrence_date, CivilTime { hour: 0, minute: 0 })
        } else {
            // `occurrences_in_range` already shifted `occ.occurrence_date` into local display date.
            let (_, disp_start, _, _) = ev.display_local_bounds();
            (occ.occurrence_date, disp_start)
        };
        let start_unix = CivilDateTime::new(ld, lt).unix_secs();
        let end_unix = if ev.all_day {
            CivilDateTime::new(ld, CivilTime { hour: 23, minute: 59 }).unix_secs()
        } else {
            start_unix + i64::from(ev.duration_minutes()) * 60
        };
        if end_unix < now_secs || ld > end_date {
            continue;
        }
        let time_label = if ev.all_day {
            if ld == now.date {
                today_label.to_string()
            } else {
                format_future_date(ld, now.date, catalog)
            }
        } else if ld == now.date {
            lt.to_hhmm()
        } else {
            format!("{} {}", format_future_date(ld, now.date, catalog), lt.to_hhmm())
        };
        items.push(UpNextItem {
            is_task: false,
            is_all_day: ev.all_day,
            title: sanitize_display_text(&ev.title, false),
            start_unix,
            end_unix,
            time_label,
            meeting_url: ev.resolved_meeting_url(),
        });
    }

    for task in ws.dated_tasks_in_range(now.date, end_date) {
        if task.completed {
            continue;
        }
        let Some(d) = task.due_date else {
            continue;
        };
        let is_untimed = task.due_time.is_none();
        let tm = task.due_time.unwrap_or(CivilTime { hour: 23, minute: 59 });
        let start_unix = CivilDateTime::new(d, tm).unix_secs();
        let end_unix = if is_untimed {
            CivilDateTime::new(d, CivilTime { hour: 23, minute: 59 }).unix_secs()
        } else {
            start_unix + 30 * 60
        };
        if !is_untimed && end_unix < now_secs {
            continue;
        }
        let time_label = if let Some(t) = task.due_time {
            if d == now.date {
                t.to_hhmm()
            } else {
                format!("{} {}", format_future_date(d, now.date, catalog), t.to_hhmm())
            }
        } else if d == now.date {
            today_label.to_string()
        } else {
            format_future_date(d, now.date, catalog)
        };
        items.push(UpNextItem {
            is_task: true,
            is_all_day: is_untimed,
            title: sanitize_display_text(&task.title, false),
            start_unix,
            end_unix,
            time_label,
            meeting_url: None,
        });
    }

    // Prioritize imminent/in-progress timed events (especially video meetings within 15 min)
    // ahead of all-day events and untimed tasks so a morning all-day item never hides an
    // upcoming meeting or disables click-to-join.
    items.sort_by(|a, b| {
        let rank = |it: &UpNextItem| -> u8 {
            if it.is_imminent_timed_event(now_secs) && it.meeting_url.is_some() {
                0
            } else if it.is_imminent_timed_event(now_secs) {
                1
            } else if !it.is_all_day {
                2
            } else {
                3
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.start_unix.cmp(&b.start_unix))
            .then_with(|| a.title.cmp(&b.title))
    });
    items.truncate(3);
    items
}

fn render_widget_json(items: &[UpNextItem], now: CivilDateTime, catalog: &Catalog) -> String {
    let title = catalog.tr("Up Next");
    let now_secs = now.unix_secs();
    let (subtitle, active, accent) = if let Some(first) = items.first() {
        let soon = first.is_imminent_timed_event(now_secs);
        let sub = if first.meeting_url.is_some() && soon {
            format!(
                "{} · {} ({})",
                catalog.tr("Join Meeting"),
                first.title,
                first.time_label
            )
        } else {
            format!("{} · {}", first.time_label, first.title)
        };
        let col = if soon { "#2ea056" } else { "#2b73e6" };
        (sub, true, col)
    } else {
        (catalog.tr("No upcoming events").to_string(), false, "#6c7684")
    };

    let upcoming: Vec<serde_json::Value> = items
        .iter()
        .map(|it| {
            serde_json::json!({
                "kind": if it.is_task { "task" } else { "event" },
                "title": it.title,
                "time": it.time_label,
                "meeting_url": it.meeting_url,
            })
        })
        .collect();

    serde_json::json!({
        "id": "renku-calendar",
        "kind": "action",
        "surface": "both",
        "title": title,
        "subtitle": subtitle,
        "icon": "calendar",
        "active": active,
        "accent": accent,
        "order": 24,
        "upcoming": upcoming
    })
    .to_string()
}

fn launch_calendar_or_meeting(items: &[UpNextItem], now: CivilDateTime) {
    if std::env::var_os("RENKU_CALENDAR_NO_LAUNCH").is_some() {
        return;
    }
    let now_secs = now.unix_secs();
    if let Some(first) = items.first()
        && first.is_imminent_timed_event(now_secs)
        && let Some(ref url) = first.meeting_url
    {
        let open_bin = Path::new("/boot/system/bin/open");
        if verify_trusted_executable(open_bin) {
            let _ = Command::new(open_bin)
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return;
        }
    }
    let app = Path::new("/boot/system/apps/Calendar");
    if verify_trusted_executable(app) {
        let _ = Command::new(app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

struct ParsedArgs {
    data_dir: PathBuf,
    is_trigger: bool,
}

fn parse_cli_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut data_dir: Option<PathBuf> = None;
    let mut is_trigger = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --data-dir".to_string())?;
                let p = validate_abs_path(raw, "--data-dir")?;
                if let Ok(meta) = std::fs::symlink_metadata(&p)
                    && meta.file_type().is_symlink()
                {
                    return Err("refusing symlink --data-dir".to_string());
                }
                data_dir = Some(p);
                i += 2;
            }
            "--action" => {
                if let Some(act) = args.get(i + 1) {
                    if act == "toggle" || act == "trigger" || act == "open" {
                        is_trigger = true;
                    }
                    i += 2;
                } else {
                    return Err("missing value for --action".to_string());
                }
            }
            "--render" | "--status" => {
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    Ok(ParsedArgs {
        data_dir: data_dir.unwrap_or_else(default_data_dir),
        is_trigger,
    })
}

fn handle_invocation(
    data_dir: &Path,
    is_trigger: bool,
    now: CivilDateTime,
    locale_override: Option<&str>,
) -> Result<String, String> {
    let store = CalendarStore::new(data_dir.to_path_buf());
    let ws = store
        .load_workspace()
        .unwrap_or_else(|_| CalendarWorkspace::new_default());
    let catalog = Catalog::load_for_locale(locale_override);
    let items = collect_up_next(&ws, now, &catalog);
    if is_trigger {
        launch_calendar_or_meeting(&items, now);
    }
    Ok(render_widget_json(&items, now, &catalog))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_cli_args(&args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("renku-calendar-widget error: {e}");
            std::process::exit(2);
        }
    };
    match handle_invocation(&parsed.data_dir, parsed.is_trigger, now_civil_local(), None) {
        Ok(json) => println!("{json}"),
        Err(e) => {
            eprintln!("renku-calendar-widget error: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use renku_calendar_core::datetime::CivilDate;
    use renku_calendar_core::model::{CalendarEvent, TaskItem};

    #[test]
    fn widget_prioritizes_imminent_meeting_over_allday_and_untimed_tasks() {
        let dir = std::env::temp_dir().join("renku_cal_cc_widget_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(dir.clone());
        let mut ws = CalendarWorkspace::new_default();
        let today = CivilDate::new(2026, 12, 31).unwrap();

        // Add an all-day event and an untimed task due today BEFORE the 14:10 meeting
        let mut allday = CalendarEvent::new(
            "cal-personal",
            "Company Holiday",
            today,
            CivilTime::new(0, 0).unwrap(),
            today,
            CivilTime::new(23, 59).unwrap(),
        )
        .unwrap();
        allday.all_day = true;
        ws.events.push(allday);

        let mut untimed = TaskItem::new("list-inbox", "Buy milk").unwrap();
        untimed.due_date = Some(today);
        ws.tasks.push(untimed);

        let mut ev1 = CalendarEvent::new(
            "cal-personal",
            "Standup Call",
            today,
            CivilTime::new(14, 10).unwrap(),
            today,
            CivilTime::new(14, 40).unwrap(),
        )
        .unwrap();
        ev1.meeting_url = Some("https://meet.google.com/abc-defg-hij".to_string());
        ws.events.push(ev1);

        // Declined earlier meeting must be excluded from Up Next
        let mut declined = CalendarEvent::new(
            "cal-personal",
            "Declined Earlier Call",
            today,
            CivilTime::new(14, 5).unwrap(),
            today,
            CivilTime::new(14, 25).unwrap(),
        )
        .unwrap();
        declined.meeting_url = Some("https://meet.google.com/zzz-yyyy-xxx".to_string());
        declined.attendees.push(renku_calendar_core::model::EventAttendee {
            email: "me@local".to_string(),
            name: "Me".to_string(),
            status: renku_calendar_core::model::AttendeeStatus::Declined,
            is_self: true,
        });
        ws.events.push(declined);

        store.save_workspace(&ws).unwrap();

        let now = CivilDateTime::new(today, CivilTime::new(14, 0).unwrap());
        let out = handle_invocation(&dir, false, now, Some("en")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["id"], "renku-calendar");
        assert_eq!(v["surface"], "both");
        assert_eq!(v["active"], true);
        let sub = v["subtitle"].as_str().unwrap();
        assert!(
            sub.starts_with("Join Meeting · Standup Call"),
            "imminent meeting must be first with Join cue at front, got: {sub}"
        );
        assert_eq!(v["upcoming"].as_array().unwrap().len(), 3);

        // Fail-closed CLI arg validation rejects relative/traversal --data-dir
        assert!(parse_cli_args(&["--data-dir".into(), "../evil".into()]).is_err());
        assert!(parse_cli_args(&["--data-dir".into(), "relative/dir".into()]).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
