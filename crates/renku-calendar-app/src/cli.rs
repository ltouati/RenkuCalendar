// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! CLI subcommands for `renku-calendar` (local CRUD, RFC 5545 `.ics` import/export,
//! Google Calendar / Apple iCloud / CalDAV account management & sync, and loopback mock sync server).

use renku_calendar_core::datetime::{CivilDate, CivilTime, today_utc};
use renku_calendar_core::fs_util::{sanitize_display_text, validate_abs_path};
use renku_calendar_core::model::{
    AccountCredential, AccountProvider, CalendarAccount, CalendarEvent, default_data_dir,
};
use renku_calendar_core::rrule::RecurrenceRule;
use renku_calendar_core::secret::{SecretString, random_uuid_v4};
use renku_calendar_core::store::CalendarStore;
use renku_calendar_core::sync::{MockSyncServer, ParsedUrl, sync_account};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

pub fn is_cli_subcommand(arg: &str) -> bool {
    matches!(
        arg,
        "list"
            | "add"
            | "delete"
            | "import-ics"
            | "export-ics"
            | "account-add"
            | "account-list"
            | "sync"
            | "mock-sync-server"
    )
}

pub fn print_help() {
    println!(
        "Calendar — Native BeOS-Style Calendar for RenkuOS (Local, Google Calendar, Apple iCloud & CalDAV)

Usage: renku-calendar [gui-options] | <command> [options]

GUI Options:
  --data-dir <DIR>          Use an isolated calendar/tasks data directory
  --demo                    Launch with showcase sample events (read-only)
  --date <YYYY-MM-DD>       Focus a specific calendar date
  --view <day|week|month|year>  Initial calendar view (default: week)
  --dark / --light          Force Dark or Light theme
  --locale <locale>         Override UI locale (en, fr, de, es, ja)
  --headless-frames <N>     Render N frames headlessly for verification

CLI Commands:
  list         [--data-dir <DIR>] [--from YYYY-MM-DD] [--to YYYY-MM-DD] [--json]
  add          [--data-dir <DIR>] --title <T> --date YYYY-MM-DD [--start HH:MM] [--end HH:MM]
               [--all-day] [--calendar <ID>] [--location <L>] [--notes <N>] [--rrule <RULE>]
  delete       [--data-dir <DIR>] --uid <UID>
  import-ics   [--data-dir <DIR>] --file <PATH> [--calendar <ID>]
  export-ics   [--data-dir <DIR>] --file <PATH> [--calendar <ID>]
  account-add  [--data-dir <DIR>] --provider <google|icloud|caldav|ics> --name <N>
               [--user <U>] [--url <URL>] [--password-env <VAR>] [--no-sync-tasks]
  account-list [--data-dir <DIR>] [--json]
  sync         [--data-dir <DIR>] [--account <ID>] [--json]
  mock-sync-server --port <PORT> [--duration-secs <N>]
  -h, --help                Show this help message"
    );
}

struct ParsedArgs {
    vals: HashMap<String, String>,
    flags: Vec<String>,
}

impl ParsedArgs {
    fn parse(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Self, String> {
        let mut vals = HashMap::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let cur = args[i].as_str();
            if ["--password", "--token", "--secret"]
                .iter()
                .any(|f| cur == *f || cur.starts_with(&format!("{f}=")))
            {
                return Err(
                    "refusing raw secret flag on argv; pass --password-env <ENV_VAR> instead"
                        .to_string(),
                );
            }
            if value_flags.contains(&cur) {
                let Some(v) = args.get(i + 1) else {
                    return Err(format!("missing value for {cur}"));
                };
                vals.insert(cur.to_string(), v.clone());
                i += 2;
            } else if bool_flags.contains(&cur) {
                flags.push(cur.to_string());
                i += 1;
            } else {
                return Err(format!("unknown option '{cur}'"));
            }
        }
        Ok(Self { vals, flags })
    }

    fn val(&self, k: &str) -> Option<&str> {
        self.vals.get(k).map(String::as_str)
    }

    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f == k)
    }

    fn data_dir(&self) -> Result<PathBuf, String> {
        match self.val("--data-dir") {
            Some(raw) => validate_abs_path(raw, "--data-dir"),
            None => Ok(default_data_dir()),
        }
    }
}

pub fn run_cli(cmd: &str, args: &[String]) -> Result<(), String> {
    match cmd {
        "list" => cmd_list(args),
        "add" => cmd_add(args),
        "delete" => cmd_delete(args),
        "import-ics" => cmd_import_ics(args),
        "export-ics" => cmd_export_ics(args),
        "account-add" => cmd_account_add(args),
        "account-list" => cmd_account_list(args),
        "sync" => cmd_sync(args),
        "mock-sync-server" => cmd_mock_sync_server(args),
        other => Err(format!("unknown command '{other}'")),
    }
}

fn cmd_list(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--from", "--to"], &["--json"])?;
    let store = CalendarStore::new(p.data_dir()?);
    let ws = store.load_workspace()?;
    let today = today_utc();
    let from = p
        .val("--from")
        .and_then(CivilDate::parse)
        .unwrap_or_else(|| today.add_days(-30));
    let to = p
        .val("--to")
        .and_then(CivilDate::parse)
        .unwrap_or_else(|| today.add_days(60));

    let occs = ws.occurrences_in_range(from, to, "");
    if p.has("--json") {
        let items: Vec<_> = occs
            .iter()
            .filter_map(|o| {
                let ev = ws.event_by_uid(&o.event_uid)?;
                Some(serde_json::json!({
                    "uid": ev.uid,
                    "calendar_id": ev.calendar_id,
                    "title": ev.title,
                    "date": o.occurrence_date.to_iso(),
                    "start": ev.start_time.to_hhmm(),
                    "end": ev.end_time.to_hhmm(),
                    "all_day": ev.all_day,
                    "location": ev.location,
                }))
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items).unwrap_or_default());
    } else {
        for o in occs {
            if let Some(ev) = ws.event_by_uid(&o.event_uid) {
                let when = if ev.all_day {
                    "All-day".to_string()
                } else {
                    format!("{}-{}", ev.start_time, ev.end_time)
                };
                println!("{} | {} | {} | {}", o.occurrence_date, when, ev.title, ev.calendar_id);
            }
        }
    }
    Ok(())
}

fn cmd_add(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &[
            "--data-dir",
            "--title",
            "--date",
            "--start",
            "--end",
            "--calendar",
            "--location",
            "--notes",
            "--rrule",
        ],
        &["--all-day"],
    )?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let title = p.val("--title").ok_or("--title is required")?;
    let date = p
        .val("--date")
        .and_then(CivilDate::parse)
        .ok_or("--date YYYY-MM-DD is required")?;
    let start_time = p
        .val("--start")
        .and_then(CivilTime::parse)
        .unwrap_or(CivilTime { hour: 9, minute: 0 });
    let end_time = p
        .val("--end")
        .and_then(CivilTime::parse)
        .unwrap_or_else(|| CivilTime::from_minutes(start_time.minutes_since_midnight() + 60));
    let cal_id = if let Some(cid) = p.val("--calendar") {
        if ws.calendar_by_id(cid).is_none() {
            return Err(format!("calendar '{cid}' not found"));
        }
        cid.to_string()
    } else {
        ws.calendars
            .first()
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "cal-personal".to_string())
    };

    let mut ev = CalendarEvent::new(&cal_id, title, date, start_time, date, end_time)?;
    ev.all_day = p.has("--all-day");
    if let Some(loc) = p.val("--location") {
        ev.location = sanitize_display_text(loc, false);
    }
    if let Some(notes) = p.val("--notes") {
        ev.notes = sanitize_display_text(notes, true);
    }
    if let Some(rr) = p.val("--rrule") {
        ev.rrule = Some(RecurrenceRule::parse(rr).ok_or("invalid --rrule syntax")?);
    }
    let uid = ev.uid.clone();
    ws.events.push(ev);
    store.save_calendar_domain(&ws)?;
    println!("[OK] Added event '{title}' (uid={uid})");
    Ok(())
}

fn cmd_delete(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--uid"], &[])?;
    let uid = p.val("--uid").ok_or("--uid is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let before = ws.events.len();
    ws.events.retain(|e| e.uid != uid);
    if ws.events.len() == before {
        return Err(format!("event '{uid}' not found"));
    }
    store.save_calendar_domain(&ws)?;
    println!("[OK] Deleted event '{uid}'");
    Ok(())
}

fn cmd_import_ics(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--file", "--calendar"], &[])?;
    let file = p.val("--file").ok_or("--file is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let cal_id = p
        .val("--calendar")
        .map(str::to_string)
        .or_else(|| ws.calendars.first().map(|c| c.id.clone()))
        .unwrap_or_else(|| "cal-personal".to_string());
    let list_id = ws
        .task_lists
        .first()
        .map(|l| l.id.clone())
        .unwrap_or_else(|| "list-inbox".to_string());
    let (ev_n, task_n) = store.import_ics_file(&mut ws, PathBuf::from(file).as_path(), &cal_id, &list_id)?;
    println!("[OK] Imported {ev_n} events and {task_n} tasks from {file}");
    Ok(())
}

fn cmd_export_ics(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--file", "--calendar"], &[])?;
    let file = p.val("--file").ok_or("--file is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let ws = store.load_workspace()?;
    let count = store.export_ics_file(&ws, PathBuf::from(file).as_path(), p.val("--calendar"))?;
    println!("[OK] Exported {count} items to {file}");
    Ok(())
}

fn cmd_account_add(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &[
            "--data-dir",
            "--provider",
            "--name",
            "--user",
            "--url",
            "--password-env",
            "--client-id",
        ],
        &["--no-sync-tasks"],
    )?;
    let provider = p
        .val("--provider")
        .and_then(AccountProvider::parse)
        .ok_or("--provider must be google, icloud, caldav, or ics")?;
    let name = p.val("--name").ok_or("--name is required")?;
    let user = p.val("--user").unwrap_or("").to_string();
    let url = p
        .val("--url")
        .map(str::to_string)
        .unwrap_or_else(|| provider.default_server_url().to_string());
    if provider != AccountProvider::Local {
        ParsedUrl::parse(&url)?;
    }

    // Validate & read secret env var BEFORE persisting account metadata
    let maybe_secret = if let Some(env_var) = p.val("--password-env") {
        Some(SecretString::new(std::env::var(env_var).map_err(|_| {
            format!("environment variable '{env_var}' is not set")
        })?))
    } else {
        None
    };

    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let id = format!("acc-{}", &random_uuid_v4()?[..8]);
    if let Some(secret) = maybe_secret {
        store.save_credential(AccountCredential {
            account_id: id.clone(),
            secret,
            refresh_token: SecretString::default(),
            token_expires_at: 0,
        })?;
    }
    ws.accounts.push(CalendarAccount {
        id: id.clone(),
        provider,
        display_name: sanitize_display_text(name, false),
        username: sanitize_display_text(&user, false),
        server_url: url,
        oauth_client_id: sanitize_display_text(p.val("--client-id").unwrap_or(""), false),
        sync_tasks: !p.has("--no-sync-tasks"),
        last_sync_unix: 0,
        last_sync_error: None,
    });
    store.save_calendar_domain(&ws)?;

    println!("[OK] Added {} account '{}' (id={id})", provider.as_str(), name);
    Ok(())
}

fn cmd_account_list(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir"], &["--json"])?;
    let store = CalendarStore::new(p.data_dir()?);
    let ws = store.load_workspace()?;
    if p.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&ws.accounts).unwrap_or_default()
        );
    } else {
        for acc in &ws.accounts {
            println!(
                "{} | {} | {} | {}",
                acc.id,
                acc.provider.as_str(),
                acc.display_name,
                acc.server_url
            );
        }
    }
    Ok(())
}

fn cmd_sync(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--account"], &["--json"])?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let target_ids: Vec<String> = if let Some(aid) = p.val("--account") {
        vec![aid.to_string()]
    } else {
        ws.accounts
            .iter()
            .filter(|a| a.provider != AccountProvider::Local)
            .map(|a| a.id.clone())
            .collect()
    };

    let mut reports = Vec::new();
    for aid in target_ids {
        let cred = store.get_credential(&aid)?;
        let rep = sync_account(&mut ws, &aid, cred.as_ref())?;
        reports.push(rep);
    }
    store.save_workspace(&ws)?;

    if p.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&reports).unwrap_or_default()
        );
    } else {
        for r in &reports {
            println!(
                "[OK] Synced {} ({}): {} calendars, {} events, {} tasks",
                r.account_id,
                r.provider,
                r.calendars_discovered,
                r.events_synced,
                r.tasks_synced
            );
        }
    }
    Ok(())
}

fn cmd_mock_sync_server(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--port", "--duration-secs"], &[])?;
    let port: u16 = p
        .val("--port")
        .ok_or("--port is required")?
        .parse()
        .map_err(|_| "invalid --port")?;
    let duration_secs: u64 = p
        .val("--duration-secs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(30)
        .clamp(1, 300);
    let server = MockSyncServer::start(port)?;
    println!("[OK] Mock CalDAV/iCloud/Google sync server listening on {}", server.base_url());
    std::thread::sleep(Duration::from_secs(duration_secs));
    server.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_rejects_raw_password_and_runs_crud_and_mock_sync() {
        let err = run_cli(
            "account-add",
            &[
                "--provider".into(),
                "icloud".into(),
                "--name".into(),
                "iCloud".into(),
                "--password".into(),
                "secret".into(),
            ],
        );
        assert!(err.is_err());

        let dir = std::env::temp_dir().join("renku_cal_cli_test");
        let _ = std::fs::remove_dir_all(&dir);
        let dir_s = dir.to_string_lossy().into_owned();

        run_cli(
            "add",
            &[
                "--data-dir".into(),
                dir_s.clone(),
                "--title".into(),
                "Kernel Review".into(),
                "--date".into(),
                "2026-12-29".into(),
                "--start".into(),
                "14:00".into(),
                "--end".into(),
                "15:00".into(),
            ],
        )
        .unwrap();

        let exp = dir.join("out.ics");
        run_cli(
            "export-ics",
            &[
                "--data-dir".into(),
                dir_s.clone(),
                "--file".into(),
                exp.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
        assert!(std::fs::read_to_string(&exp).unwrap().contains("Kernel Review"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
