// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! CLI subcommands for `renku-tasks` (`list`, `add`, `done`, `lists`, `add-list`).

use renku_calendar_core::datetime::{CivilDate, CivilTime, now_unix_secs, today_utc};
use renku_calendar_core::fs_util::{sanitize_display_text, validate_abs_path};
use renku_calendar_core::model::{
    PALETTE_COLORS, SmartListFilter, Subtask, TaskItem, TaskList, TaskPriority, TaskSortOrder,
    default_data_dir,
};
use renku_calendar_core::secret::random_uuid_v4;
use renku_calendar_core::store::CalendarStore;
use std::collections::HashMap;
use std::path::PathBuf;

pub fn is_cli_subcommand(arg: &str) -> bool {
    matches!(arg, "list" | "add" | "done" | "lists" | "add-list")
}

pub fn print_help() {
    println!(
        "Tasks — Native BeOS-Style Tasks & Reminders for RenkuOS

Usage: renku-tasks [gui-options] | <command> [options]

GUI Options:
  --data-dir <DIR>          Use an isolated calendar/tasks data directory
  --demo                    Launch with showcase sample tasks (read-only)
  --date <YYYY-MM-DD>       Reference date for Today smart list
  --dark / --light          Force Dark or Light theme
  --locale <locale>         Override UI locale (en, fr, de, es, ja)
  --headless-frames <N>     Render N frames headlessly for verification

CLI Commands:
  list     [--data-dir <DIR>] [--filter today|scheduled|all|flagged|completed] [--list <ID>] [--json]
  add      [--data-dir <DIR>] --title <T> [--due YYYY-MM-DD] [--time HH:MM] [--alert <MINS|none>]
           [--priority low|med|high] [--list <ID>] [--notes <N>] [--subtask <S>] [--flagged] [--link-event <UID>]
  done     [--data-dir <DIR>] --uid <UID> [--undo]
  lists    [--data-dir <DIR>] [--json]
  add-list [--data-dir <DIR>] --name <N>
  -h, --help                Show this help message"
    );
}

struct ParsedArgs {
    vals: HashMap<String, String>,
    flags: Vec<String>,
    subtasks: Vec<String>,
}

impl ParsedArgs {
    fn parse(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Self, String> {
        let mut vals = HashMap::new();
        let mut flags = Vec::new();
        let mut subtasks = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let cur = args[i].as_str();
            if cur == "--subtask" {
                let Some(v) = args.get(i + 1) else {
                    return Err("missing value for --subtask".to_string());
                };
                subtasks.push(v.clone());
                i += 2;
            } else if value_flags.contains(&cur) {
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
        Ok(Self {
            vals,
            flags,
            subtasks,
        })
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
        "done" => cmd_done(args),
        "lists" => cmd_lists(args),
        "add-list" => cmd_add_list(args),
        other => Err(format!("unknown command '{other}'")),
    }
}

fn cmd_list(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--filter", "--list"], &["--json"])?;
    let store = CalendarStore::new(p.data_dir()?);
    let ws = store.load_workspace()?;
    let today = today_utc();
    let smart = match p.val("--filter").unwrap_or("all") {
        "today" => SmartListFilter::Today,
        "scheduled" => SmartListFilter::Scheduled,
        "flagged" => SmartListFilter::Flagged,
        "completed" => SmartListFilter::Completed,
        _ => SmartListFilter::All,
    };
    let tasks = ws.filtered_tasks(
        Some(smart),
        p.val("--list"),
        today,
        "",
        TaskSortOrder::DueDate,
        smart == SmartListFilter::Completed,
    );
    if p.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&tasks).unwrap_or_default()
        );
    } else {
        for t in tasks {
            let mark = if t.completed { "[x]" } else { "[ ]" };
            let due = t
                .due_date
                .map_or_else(|| "-".to_string(), CivilDate::to_iso);
            println!(
                "{mark} {} | due={} | prio={} | uid={}",
                t.title,
                due,
                t.priority.as_str(),
                t.uid
            );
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
            "--due",
            "--time",
            "--alert",
            "--priority",
            "--list",
            "--notes",
            "--link-event",
        ],
        &["--flagged"],
    )?;
    let title = p.val("--title").ok_or("--title is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let list_id = if let Some(lid) = p.val("--list") {
        if ws.task_list_by_id(lid).is_none() {
            return Err(format!("task list '{lid}' not found"));
        }
        lid.to_string()
    } else {
        ws.task_lists
            .first()
            .map(|l| l.id.clone())
            .unwrap_or_else(|| "list-inbox".to_string())
    };

    let mut task = TaskItem::new(&list_id, title)?;
    if let Some(d) = p.val("--due") {
        task.due_date = Some(CivilDate::parse(d).ok_or("invalid --due YYYY-MM-DD")?);
    }
    if let Some(tm) = p.val("--time") {
        task.due_time = Some(CivilTime::parse(tm).ok_or("invalid --time HH:MM")?);
    }
    if let Some(al) = p.val("--alert") {
        let t = al.trim().to_ascii_lowercase();
        task.alert_minutes = if t.is_empty() || t == "none" || t == "off" {
            None
        } else {
            let m: u32 = t
                .parse()
                .map_err(|_| format!("invalid --alert '{al}' (use minutes 0..10080 or 'none')"))?;
            Some(m.min(10_080))
        };
    }
    if let Some(prio) = p.val("--priority") {
        task.priority = TaskPriority::parse(prio);
    }
    if let Some(notes) = p.val("--notes") {
        task.notes = sanitize_display_text(notes, true);
    }
    task.flagged = p.has("--flagged");
    for st in &p.subtasks {
        task.subtasks.push(Subtask::new(st, false)?);
    }
    let linked = if let Some(ev_uid) = p.val("--link-event") {
        task.linked_event_id = Some(ev_uid.to_string());
        if let Some(ev) = ws.event_by_uid_mut(ev_uid) {
            ev.linked_task_id = Some(task.uid.clone());
        }
        true
    } else {
        false
    };
    let uid = task.uid.clone();
    ws.tasks.push(task);
    if linked {
        store.save_workspace(&ws)?;
    } else {
        store.save_tasks_domain(&ws)?;
    }
    println!("[OK] Added task '{title}' (uid={uid})");
    Ok(())
}

fn cmd_done(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--uid"], &["--undo"])?;
    let uid = p.val("--uid").ok_or("--uid is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let task = ws
        .task_by_uid_mut(uid)
        .ok_or_else(|| format!("task '{uid}' not found"))?;
    let completed = !p.has("--undo");
    task.completed = completed;
    task.completed_at_unix = completed.then(now_unix_secs);
    store.save_tasks_domain(&ws)?;
    println!(
        "[OK] Task '{uid}' marked {}",
        if completed { "completed" } else { "incomplete" }
    );
    Ok(())
}

fn cmd_lists(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir"], &["--json"])?;
    let store = CalendarStore::new(p.data_dir()?);
    let ws = store.load_workspace()?;
    if p.has("--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&ws.task_lists).unwrap_or_default()
        );
    } else {
        for l in &ws.task_lists {
            println!("{} | {} | open={}", l.id, l.name, ws.open_count_for_list(&l.id));
        }
    }
    Ok(())
}

fn cmd_add_list(args: &[String]) -> Result<(), String> {
    let p = ParsedArgs::parse(args, &["--data-dir", "--name"], &[])?;
    let name = p.val("--name").ok_or("--name is required")?;
    let store = CalendarStore::new(p.data_dir()?);
    let mut ws = store.load_workspace()?;
    let id = format!("list-{}", &random_uuid_v4()?[..8]);
    let color = PALETTE_COLORS[ws.task_lists.len() % PALETTE_COLORS.len()];
    ws.task_lists.push(TaskList {
        id: id.clone(),
        account_id: "local".to_string(),
        name: sanitize_display_text(name, false),
        color_rgb: color,
        remote_href: String::new(),
    });
    store.save_tasks_domain(&ws)?;
    println!("[OK] Added list '{name}' (id={id})");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_cli_adds_subtasks_completes_and_persists() {
        let dir = std::env::temp_dir().join("renku_tasks_cli_test");
        let _ = std::fs::remove_dir_all(&dir);
        let dir_s = dir.to_string_lossy().into_owned();

        run_cli(
            "add",
            &[
                "--data-dir".into(),
                dir_s.clone(),
                "--title".into(),
                "Ship Calendar & Tasks".into(),
                "--due".into(),
                "2026-12-29".into(),
                "--priority".into(),
                "high".into(),
                "--flagged".into(),
                "--subtask".into(),
                "Verify CalDAV".into(),
            ],
        )
        .unwrap();

        let store = CalendarStore::new(dir.clone());
        let ws = store.load_workspace().unwrap();
        assert_eq!(ws.tasks.len(), 1);
        assert_eq!(ws.tasks[0].subtasks.len(), 1);
        let uid = ws.tasks[0].uid.clone();

        run_cli("done", &["--data-dir".into(), dir_s, "--uid".into(), uid]).unwrap();
        let ws2 = store.load_workspace().unwrap();
        assert!(ws2.tasks[0].completed);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
