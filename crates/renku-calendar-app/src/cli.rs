// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! CLI subcommands for `renku-calendar` (local CRUD, RFC 5545 `.ics` import/export,
//! Google Calendar / Apple iCloud / CalDAV account management & sync, and loopback mock sync server).

use renku_calendar_core::datetime::{
    CivilDate, CivilDateTime, CivilTime, now_civil_utc, now_unix_secs, today_utc,
};
use renku_calendar_core::fs_util::{sanitize_display_text, validate_abs_path};
use renku_calendar_core::google_calendar::{
    self, DEFAULT_APP_NAME, GoogleOAuthConfig, default_tokens_path, run_async, tokens_path_in_dir,
};
use renku_calendar_core::icloud_calendar::{
    IcloudCalendarClient, IcloudCredentials, default_icloud_config_path, icloud_config_path_in_dir,
    save_icloud_credentials,
};
use renku_calendar_core::keychain::migrate_all_secrets_to_passwords;
use renku_calendar_core::model::{
    AccountCredential, AccountProvider, CalendarAccount, CalendarEvent, default_data_dir,
};
use renku_calendar_core::rrule::RecurrenceRule;
use renku_calendar_core::secret::{SecretString, random_uuid_v4};
use renku_calendar_core::store::CalendarStore;
use renku_calendar_core::sync::{
    MockSyncServer, ParsedUrl, apply_remote_outcome, sync_account_with_store, sync_event_delete,
    sync_event_move, sync_event_upsert,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

pub fn is_cli_subcommand(arg: &str) -> bool {
    matches!(
        arg,
        "list"
            | "add"
            | "edit"
            | "move"
            | "delete"
            | "import-ics"
            | "export-ics"
            | "account-add"
            | "account-list"
            | "google-auth"
            | "icloud-auth"
            | "migrate-secrets"
            | "sync"
            | "check-reminders"
            | "reminder-daemon"
            | "install-autostart"
            | "mock-sync-server"
            | "mock-passwords-server"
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
               [--all-day] [--calendar <ID>] [--location <L>] [--notes <N>] [--rrule <RULE>] [--alert <MINS|none>]
  edit         [--data-dir <DIR>] --uid <UID> [--title <T>] [--date YYYY-MM-DD]
               [--start HH:MM] [--end HH:MM] [--location <L>] [--notes <N>] [--calendar <ID>] [--alert <MINS|none>]
  move         [--data-dir <DIR>] --uid <UID> [--date YYYY-MM-DD] [--start HH:MM] [--end HH:MM]
               [--calendar <ID>]
  delete       [--data-dir <DIR>] --uid <UID>
  import-ics   [--data-dir <DIR>] --file <PATH> [--calendar <ID>]
  export-ics   [--data-dir <DIR>] --file <PATH> [--calendar <ID>]
  account-add  [--data-dir <DIR>] --provider <google|icloud|caldav|ics> --name <N>
               [--user <U>] [--url <URL>] [--password-env <VAR>] [--client-id <ID>] [--no-sync-tasks]
  account-list [--data-dir <DIR>] [--json]
  google-auth  [--data-dir <DIR>] [--client-id <ID>] [--client-secret-env <VAR>]
               [--name <N>] [--readonly]
  icloud-auth  [--data-dir <DIR>] --email <APPLE_ID> --password-env <VAR>
               [--url <URL>] [--name <N>] [--no-sync-tasks]
  migrate-secrets [--data-dir <DIR>]
  sync         [--data-dir <DIR>] [--account <ID>] [--json]
  check-reminders [--data-dir <DIR>] [--now YYYY-MM-DDTHH:MM] [--dry-run] [--json]
  reminder-daemon [--data-dir <DIR>] [--interval-secs <N>] [--duration-secs <N>]
  install-autostart
  mock-sync-server --port <PORT> [--duration-secs <N>]
  mock-passwords-server --socket <PATH> --unlock-signal <FILE> [--duration-secs <N>]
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
        "edit" => cmd_edit(args),
        "move" => cmd_move(args),
        "delete" => cmd_delete(args),
        "import-ics" => cmd_import_ics(args),
        "export-ics" => cmd_export_ics(args),
        "account-add" => cmd_account_add(args),
        "account-list" => cmd_account_list(args),
        "google-auth" => cmd_google_auth(args),
        "icloud-auth" => cmd_icloud_auth(args),
        "migrate-secrets" => cmd_migrate_secrets(args),
        "sync" => cmd_sync(args),
        "check-reminders" => cmd_check_reminders(args),
        "reminder-daemon" => cmd_reminder_daemon(args),
        "install-autostart" => cmd_install_autostart(args),
        "mock-sync-server" => cmd_mock_sync_server(args),
        "mock-passwords-server" => cmd_mock_passwords_server(args),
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
            "--alert",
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

    if ws.is_calendar_read_only(&cal_id) {
        return Err(format!("calendar '{cal_id}' is read-only"));
    }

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
    if let Some(al) = p.val("--alert") {
        ev.alert_minutes = parse_alert_flag(al)?;
    }
    let outcome = sync_event_upsert(&ws, &store, &ev)?;
    if let Some(ref out) = outcome {
        if !out.remote_href.is_empty() {
            ev.remote_href = out.remote_href.clone();
        }
        if !out.etag.is_empty() {
            ev.etag = out.etag.clone();
        }
    }
    let uid = ev.uid.clone();
    ws.events.push(ev);
    store.save_calendar_domain(&ws)?;
    println!("[OK] Added event '{title}' (uid={uid})");
    Ok(())
}

fn cmd_edit(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &[
            "--data-dir",
            "--uid",
            "--title",
            "--date",
            "--start",
            "--end",
            "--location",
            "--notes",
            "--calendar",
            "--alert",
        ],
        &[],
    )?;
    let uid = p.val("--uid").ok_or("--uid is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let prev = ws
        .event_by_uid(uid)
        .cloned()
        .ok_or_else(|| format!("event '{uid}' not found"))?;
    if ws.is_event_read_only(uid) {
        return Err("cannot edit event on a read-only calendar".to_string());
    }
    if let Some(target_cal) = p.val("--calendar") {
        ws.move_event_to_calendar(uid, target_cal)
            .map_err(|e| format!("cannot move event to '{target_cal}': {e:?}"))?;
    }
    if let Some(date_s) = p.val("--date") {
        let new_date = CivilDate::parse(date_s).ok_or("invalid --date (use YYYY-MM-DD)")?;
        let new_start = p.val("--start").and_then(CivilTime::parse);
        ws.reschedule_event(uid, prev.start_date, new_date, new_start)
            .map_err(|e| format!("reschedule failed: {e:?}"))?;
    } else if let Some(start_s) = p.val("--start") {
        let new_start = CivilTime::parse(start_s).ok_or("invalid --start (use HH:MM)")?;
        ws.reschedule_event(uid, prev.start_date, prev.start_date, Some(new_start))
            .map_err(|e| format!("reschedule failed: {e:?}"))?;
    }
    if let Some(end_s) = p.val("--end") {
        let new_end = CivilTime::parse(end_s).ok_or("invalid --end (use HH:MM)")?;
        ws.resize_event_end(uid, new_end)
            .map_err(|e| format!("resize failed: {e:?}"))?;
    }
    if let Some(ev) = ws.event_by_uid_mut(uid) {
        if let Some(t) = p.val("--title") {
            let clean = sanitize_display_text(t.trim(), false);
            if clean.is_empty() {
                return Err("--title must not be empty".to_string());
            }
            ev.title = clean;
        }
        if let Some(loc) = p.val("--location") {
            ev.location = sanitize_display_text(loc, false);
        }
        if let Some(notes) = p.val("--notes") {
            ev.notes = sanitize_display_text(notes, true);
        }
        if let Some(al) = p.val("--alert") {
            ev.alert_minutes = parse_alert_flag(al)?;
        }
        ev.modified_unix = now_unix_secs();
    }
    let updated = ws
        .event_by_uid(uid)
        .cloned()
        .ok_or_else(|| format!("event '{uid}' not found"))?;
    if let Some(out) = sync_event_move(&ws, &store, &prev, &updated)? {
        apply_remote_outcome(&mut ws, uid, &out);
    }
    store.save_calendar_domain(&ws)?;
    println!("[OK] Updated event '{uid}'");
    Ok(())
}

fn cmd_move(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &["--data-dir", "--uid", "--date", "--start", "--end", "--calendar"],
        &[],
    )?;
    let uid = p.val("--uid").ok_or("--uid is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let prev = ws
        .event_by_uid(uid)
        .cloned()
        .ok_or_else(|| format!("event '{uid}' not found"))?;
    if ws.is_event_read_only(uid) {
        return Err("cannot move event on a read-only calendar".to_string());
    }
    if let Some(target_cal) = p.val("--calendar") {
        ws.move_event_to_calendar(uid, target_cal)
            .map_err(|e| format!("cannot move event to '{target_cal}': {e:?}"))?;
    }
    if let Some(date_s) = p.val("--date") {
        let new_date = CivilDate::parse(date_s).ok_or("invalid --date (use YYYY-MM-DD)")?;
        let new_start = p.val("--start").and_then(CivilTime::parse);
        ws.reschedule_event(uid, prev.start_date, new_date, new_start)
            .map_err(|e| format!("reschedule failed: {e:?}"))?;
    } else if let Some(start_s) = p.val("--start") {
        let new_start = CivilTime::parse(start_s).ok_or("invalid --start (use HH:MM)")?;
        ws.reschedule_event(uid, prev.start_date, prev.start_date, Some(new_start))
            .map_err(|e| format!("reschedule failed: {e:?}"))?;
    }
    if let Some(end_s) = p.val("--end") {
        let new_end = CivilTime::parse(end_s).ok_or("invalid --end (use HH:MM)")?;
        ws.resize_event_end(uid, new_end)
            .map_err(|e| format!("resize failed: {e:?}"))?;
    }
    let updated = ws
        .event_by_uid(uid)
        .cloned()
        .ok_or_else(|| format!("event '{uid}' not found"))?;
    if let Some(out) = sync_event_move(&ws, &store, &prev, &updated)? {
        apply_remote_outcome(&mut ws, uid, &out);
    }
    store.save_calendar_domain(&ws)?;
    println!("[OK] Moved event '{uid}'");
    Ok(())
}

fn cmd_delete(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--uid"], &[])?;
    let uid = p.val("--uid").ok_or("--uid is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let ev = ws
        .event_by_uid(uid)
        .cloned()
        .ok_or_else(|| format!("event '{uid}' not found"))?;
    if ws.is_event_read_only(uid) {
        return Err("cannot delete event on a read-only calendar".to_string());
    }
    sync_event_delete(&ws, &store, &ev)?;
    ws.events.retain(|e| e.uid != uid);
    store.save_calendar_domain(&ws)?;
    println!("[OK] Deleted event '{uid}'");
    Ok(())
}

fn cmd_google_auth(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &["--data-dir", "--client-id", "--client-secret-env", "--name"],
        &["--readonly"],
    )?;
    let data_dir = p.data_dir()?;
    let store = CalendarStore::new(data_dir.clone());
    let mut cfg = GoogleOAuthConfig::load_from_env_or_dir(&data_dir).unwrap_or_else(|| {
        GoogleOAuthConfig::new(p.val("--client-id").unwrap_or(""), "")
    });
    if let Some(cid) = p.val("--client-id") {
        cfg.client_id = cid.trim().to_string();
    }
    if let Some(sec_env) = p.val("--client-secret-env") {
        let secret = std::env::var(sec_env)
            .map_err(|_| format!("environment variable '{sec_env}' is not set"))?;
        cfg.client_secret = SecretString::new(secret);
    }
    if p.has("--readonly") {
        cfg = cfg.with_scope(google_calendar::SCOPE_CALENDAR_READONLY);
    }
    if cfg.client_id.trim().is_empty() {
        return Err(
            "Google OAuth client_id required (pass --client-id, set GOOGLE_CLIENT_ID, or create google_oauth.json)"
                .to_string(),
        );
    }

    let tok_path = if p.val("--data-dir").is_some() {
        tokens_path_in_dir(&data_dir)
    } else {
        default_tokens_path(DEFAULT_APP_NAME)
    };
    let tok_path_bg = tok_path.clone();
    let cfg_bg = cfg.clone();
    let tokens = run_async(async move {
        let http = google_calendar::build_http_client()?;
        google_calendar::authenticate_loopback(&http, &cfg_bg, &tok_path_bg).await
    })?;

    let mut ws = store.load_workspace()?;
    let acc_id = if let Some(existing) = ws
        .accounts
        .iter()
        .find(|a| a.provider == AccountProvider::GoogleCalendar)
    {
        existing.id.clone()
    } else {
        let id = format!("acc-{}", &random_uuid_v4()?[..8]);
        ws.accounts.push(CalendarAccount {
            id: id.clone(),
            provider: AccountProvider::GoogleCalendar,
            display_name: sanitize_display_text(p.val("--name").unwrap_or("Google Calendar"), false),
            username: String::new(),
            server_url: AccountProvider::GoogleCalendar
                .default_server_url()
                .to_string(),
            oauth_client_id: cfg.client_id.clone(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        id
    };
    store.save_credential(AccountCredential {
        account_id: acc_id.clone(),
        secret: tokens.access_token,
        refresh_token: tokens.refresh_token,
        token_expires_at: tokens.expires_at_unix,
    })?;
    store.save_calendar_domain(&ws)?;
    println!(
        "[OK] Authenticated Google Calendar account '{acc_id}' (tokens saved to {})",
        tok_path.display()
    );
    Ok(())
}

fn cmd_icloud_auth(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &["--data-dir", "--email", "--password-env", "--url", "--name"],
        &["--no-sync-tasks"],
    )?;
    let email = p.val("--email").ok_or("--email <APPLE_ID> is required")?;
    let pw_env = p
        .val("--password-env")
        .ok_or("--password-env <ENV_VAR> is required (Apple App-Specific Password)")?;
    let app_password = std::env::var(pw_env)
        .map_err(|_| format!("environment variable '{pw_env}' is not set"))?;
    let server_url = p
        .val("--url")
        .unwrap_or_else(|| AccountProvider::AppleIcloud.default_server_url())
        .to_string();
    let data_dir = p.data_dir()?;
    let cfg_path = if p.val("--data-dir").is_some() {
        icloud_config_path_in_dir(&data_dir)
    } else {
        default_icloud_config_path(DEFAULT_APP_NAME)
    };
    let creds = IcloudCredentials::new(email, app_password.clone()).with_server_url(&server_url);
    let cfg_path_bg = cfg_path.clone();
    let (discovered_count, final_creds) = run_async(async move {
        let mut client = IcloudCalendarClient::new(creds, Some(cfg_path_bg))?;
        let cals = client.list_calendars().await?;
        Ok((cals.len(), client.credentials().clone()))
    })?;
    save_icloud_credentials(&cfg_path, &final_creds)?;

    let store = CalendarStore::new(data_dir);
    let mut ws = store.load_workspace()?;
    let acc_id = if let Some(existing) = ws
        .accounts
        .iter_mut()
        .find(|a| a.provider == AccountProvider::AppleIcloud && a.username == email)
    {
        existing.server_url = server_url;
        existing.sync_tasks = !p.has("--no-sync-tasks");
        existing.id.clone()
    } else {
        let id = format!("acc-{}", &random_uuid_v4()?[..8]);
        ws.accounts.push(CalendarAccount {
            id: id.clone(),
            provider: AccountProvider::AppleIcloud,
            display_name: sanitize_display_text(p.val("--name").unwrap_or("Apple iCloud"), false),
            username: sanitize_display_text(email, false),
            server_url,
            oauth_client_id: String::new(),
            sync_tasks: !p.has("--no-sync-tasks"),
            last_sync_unix: 0,
            last_sync_error: None,
        });
        id
    };
    store.save_credential(AccountCredential {
        account_id: acc_id.clone(),
        secret: SecretString::new(app_password),
        refresh_token: SecretString::default(),
        token_expires_at: 0,
    })?;
    store.save_calendar_domain(&ws)?;
    println!(
        "[OK] Authenticated Apple iCloud account '{acc_id}' ({discovered_count} calendars discovered, saved to {})",
        cfg_path.display()
    );
    Ok(())
}

fn cmd_migrate_secrets(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir"], &[])?;
    let data_dir = p.data_dir()?;
    let rep = migrate_all_secrets_to_passwords(&data_dir)?;
    println!(
        "[OK] Migrated secrets to RenkuPasswords vault (accounts={}, icloud={}, google_oauth={}, google_tokens={}, plaintext_files_removed={})",
        rep.accounts_migrated,
        rep.icloud_migrated,
        rep.google_oauth_migrated,
        rep.google_tokens_migrated,
        rep.plaintext_files_removed
    );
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
        let rep = sync_account_with_store(&mut ws, &store, &aid)?;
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

fn parse_alert_flag(raw: &str) -> Result<Option<u32>, String> {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() || t == "none" || t == "off" {
        return Ok(None);
    }
    let mins: u32 = t
        .parse()
        .map_err(|_| format!("invalid --alert '{raw}' (use minutes 0..10080 or 'none')"))?;
    Ok(Some(mins.min(10_080)))
}

fn cmd_check_reminders(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--now"], &["--dry-run", "--json"])?;
    let data_dir = p.data_dir()?;
    let now = if let Some(raw_now) = p.val("--now") {
        let (dt, _) = CivilDateTime::parse_flexible(raw_now)
            .ok_or("invalid --now (expected YYYY-MM-DDTHH:MM)")?;
        dt
    } else {
        now_civil_utc()
    };
    let dry_run = p.has("--dry-run");
    let due = renku_calendar_core::reminders::check_and_fire_reminders(&data_dir, now, dry_run)?;
    if p.has("--json") {
        println!("{}", serde_json::to_string_pretty(&due).unwrap_or_default());
    } else if due.is_empty() {
        println!("No due reminders.");
    } else {
        for r in &due {
            println!(
                "[{}] {} — {} ({})",
                r.kind.notify_group(),
                r.title,
                r.body,
                r.uid
            );
        }
    }
    Ok(())
}

fn cmd_reminder_daemon(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(
        args,
        &["--data-dir", "--interval-secs", "--duration-secs"],
        &[],
    )?;
    let data_dir = p.data_dir()?;
    let interval_secs: u64 = p
        .val("--interval-secs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(30)
        .clamp(1, 3600);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(dur_s) = p.val("--duration-secs") {
        let secs: u64 = dur_s
            .parse()
            .map_err(|_| "invalid --duration-secs")?;
        let stop_bg = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs.clamp(1, 3600)));
            stop_bg.store(true, std::sync::atomic::Ordering::Release);
        });
    }
    println!(
        "[OK] Running Calendar & Tasks reminder daemon (interval={}s, data={})",
        interval_secs,
        data_dir.display()
    );
    renku_calendar_core::reminders::run_reminder_daemon(&data_dir, interval_secs, stop)
}

fn cmd_install_autostart(_args: &[String]) -> Result<(), String> {
    #[cfg(target_os = "haiku")]
    let launch_dir = renku_calendar_core::keychain::haiku_user_home_dir()
        .join("config")
        .join("settings")
        .join("boot")
        .join("launch");
    #[cfg(not(target_os = "haiku"))]
    let launch_dir = std::env::temp_dir().join("renku-calendar-boot-launch");
    std::fs::create_dir_all(&launch_dir)
        .map_err(|e| format!("failed creating launch dir {}: {e}", launch_dir.display()))?;
    let script_path = launch_dir.join("renku-remindersd");
    let script = "#!/bin/sh\nexec /boot/system/bin/renku-calendar reminder-daemon --interval-secs 30 >/dev/null 2>&1 &\n";
    renku_calendar_core::fs_util::atomic_write_file(&script_path, script.as_bytes(), 0o700, true)?;
    println!("[OK] Installed boot autostart script: {}", script_path.display());
    Ok(())
}

fn cmd_mock_passwords_server(args: &[String]) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    const MAX_MOCK_IPC_BYTES: u64 = 64 * 1024;

    let p = ParsedArgs::parse(
        args,
        &["--socket", "--unlock-signal", "--duration-secs"],
        &[],
    )?;
    let sock_path = PathBuf::from(p.val("--socket").ok_or("--socket is required")?);
    let signal_path = PathBuf::from(
        p.val("--unlock-signal")
            .ok_or("--unlock-signal is required")?,
    );
    let duration_secs: u64 = p
        .val("--duration-secs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(30)
        .clamp(1, 300);

    if let Some(parent) = sock_path.parent() {
        renku_calendar_core::fs_util::ensure_private_dir(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&sock_path) {
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(&sock_path);
        } else {
            return Err(format!(
                "refusing to overwrite non-socket path {}",
                sock_path.display()
            ));
        }
    }
    let expected_token = format!("mock-token-{}", std::process::id());
    let tok_path = renku_calendar_core::keychain::socket_token_path(&sock_path);
    renku_calendar_core::fs_util::atomic_write_file(
        &tok_path,
        expected_token.as_bytes(),
        0o600,
        true,
    )?;
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed binding mock passwords socket: {e}"))?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed setting nonblocking socket: {e}"))?;

    println!(
        "[OK] Mock RenkuPasswords secret store listening on {}",
        sock_path.display()
    );

    let deadline = Instant::now() + Duration::from_secs(duration_secs);
    let mut entries: HashMap<String, serde_json::Value> = HashMap::new();
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut br = BufReader::new(match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => continue,
                });
                let mut raw = Vec::new();
                let n = br
                    .by_ref()
                    .take(MAX_MOCK_IPC_BYTES + 1)
                    .read_until(b'\n', &mut raw)
                    .unwrap_or(0);
                if n == 0 || (raw.len() as u64) > MAX_MOCK_IPC_BYTES {
                    continue;
                }
                let req: serde_json::Value =
                    serde_json::from_slice(&raw).unwrap_or_else(|_| serde_json::json!({}));
                let tok_ok = req["auth_token"].as_str() == Some(expected_token.as_str());
                let op = req["op"].as_str().unwrap_or("");
                let unlocked = signal_path.is_file();
                let resp = if !tok_ok {
                    serde_json::json!({ "ok": false, "error": "unauthorized IPC client" })
                } else {
                    match op {
                        "status" => serde_json::json!({
                            "ok": true, "unlocked": unlocked, "vault": "Personal", "pin_configured": true
                        }),
                        _ if !unlocked => serde_json::json!({
                            "ok": false, "unlocked": false, "error": "Passwords vault is locked."
                        }),
                        "set" => {
                            let k = format!(
                                "{}/{}",
                                req["app"].as_str().unwrap_or(""),
                                req["key"].as_str().unwrap_or("")
                            );
                            entries.insert(k, req);
                            serde_json::json!({ "ok": true, "unlocked": true, "found": true })
                        }
                        "get" => {
                            let k = format!(
                                "{}/{}",
                                req["app"].as_str().unwrap_or(""),
                                req["key"].as_str().unwrap_or("")
                            );
                            if let Some(v) = entries.get(&k) {
                                serde_json::json!({
                                    "ok": true, "unlocked": true, "found": true,
                                    "title": v["title"], "username": v["username"],
                                    "url": v["url"], "secret": v["secret"],
                                    "secondary_secret": v["secondary_secret"],
                                    "metadata": v["metadata"]
                                })
                            } else {
                                serde_json::json!({ "ok": true, "unlocked": true, "found": false })
                            }
                        }
                        "delete" => {
                            let k = format!(
                                "{}/{}",
                                req["app"].as_str().unwrap_or(""),
                                req["key"].as_str().unwrap_or("")
                            );
                            let existed = entries.remove(&k).is_some();
                            serde_json::json!({ "ok": true, "unlocked": true, "found": existed })
                        }
                        _ => serde_json::json!({ "ok": false, "error": "unknown op" }),
                    }
                };
                let mut out = resp.to_string();
                out.push('\n');
                let _ = stream.write_all(out.as_bytes());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&sock_path)
        && meta.file_type().is_socket()
    {
        let _ = std::fs::remove_file(&sock_path);
    }
    renku_calendar_core::keychain::secure_delete_file(&tok_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use renku_calendar_core::model::CalendarWorkspace;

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

    #[test]
    fn cli_edits_moves_and_deletes_events_across_google_caldav_and_local() {
        let server = MockSyncServer::start(0).unwrap();
        let base = server.base_url();
        let dir = std::env::temp_dir().join(format!(
            "renku_cal_cli_cross_provider_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let dir_s = dir.to_string_lossy().into_owned();
        let store = CalendarStore::new(dir.clone());

        let mut ws = CalendarWorkspace::new_default();
        ws.accounts.push(CalendarAccount {
            id: "acc-g".to_string(),
            provider: AccountProvider::GoogleCalendar,
            display_name: "Google Work".to_string(),
            username: "alex@gmail.com".to_string(),
            server_url: base.clone(),
            oauth_client_id: "cid".to_string(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        ws.accounts.push(CalendarAccount {
            id: "acc-dav".to_string(),
            provider: AccountProvider::AppleIcloud,
            display_name: "iCloud".to_string(),
            username: "alex@icloud.com".to_string(),
            server_url: format!("{base}/icloud/"),
            oauth_client_id: String::new(),
            sync_tasks: true,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        store.save_calendar_domain(&ws).unwrap();
        store
            .save_credential(AccountCredential {
                account_id: "acc-g".to_string(),
                secret: SecretString::new("ya29.mock-tok"),
                refresh_token: SecretString::new("1//mock-ref"),
                token_expires_at: now_unix_secs() + 3600,
            })
            .unwrap();
        store
            .save_credential(AccountCredential {
                account_id: "acc-dav".to_string(),
                secret: SecretString::new("app-pass"),
                refresh_token: SecretString::default(),
                token_expires_at: 0,
            })
            .unwrap();

        run_cli("sync", &["--data-dir".into(), dir_s.clone()]).unwrap();
        let synced = store.load_workspace().unwrap();
        let dav_cal_id = synced
            .calendars
            .iter()
            .find(|c| c.account_id == "acc-dav")
            .unwrap()
            .id
            .clone();

        // Edit Google event title + time
        run_cli(
            "edit",
            &[
                "--data-dir".into(),
                dir_s.clone(),
                "--uid".into(),
                "gcal-ev-1".into(),
                "--title".into(),
                "CLI Edited Google Event".into(),
                "--date".into(),
                "2026-12-31".into(),
                "--start".into(),
                "16:00".into(),
                "--end".into(),
                "17:00".into(),
            ],
        )
        .unwrap();

        // Move it from Google -> iCloud/CalDAV
        run_cli(
            "move",
            &[
                "--data-dir".into(),
                dir_s.clone(),
                "--uid".into(),
                "gcal-ev-1".into(),
                "--calendar".into(),
                dav_cal_id.clone(),
            ],
        )
        .unwrap();

        // Re-sync and verify persistence on iCloud/CalDAV
        run_cli("sync", &["--data-dir".into(), dir_s.clone()]).unwrap();
        let after_move = store.load_workspace().unwrap();
        let moved_ev = after_move.event_by_uid("gcal-ev-1").unwrap();
        assert_eq!(moved_ev.calendar_id, dav_cal_id);
        assert_eq!(moved_ev.title, "CLI Edited Google Event");

        // Delete it and verify re-sync does not resurrect it
        run_cli(
            "delete",
            &[
                "--data-dir".into(),
                dir_s.clone(),
                "--uid".into(),
                "gcal-ev-1".into(),
            ],
        )
        .unwrap();
        run_cli("sync", &["--data-dir".into(), dir_s.clone()]).unwrap();
        let after_del = store.load_workspace().unwrap();
        assert!(after_del.event_by_uid("gcal-ev-1").is_none());

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
