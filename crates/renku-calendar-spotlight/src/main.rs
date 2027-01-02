// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! RenkuSpotLight capability plugin for RenkuCalendar & RenkuTasks.
//! Installed at `/boot/system/add-ons/RenkuSpotLight/renku-calendar-plugin`.

#![forbid(unsafe_code)]

use renku_calendar_core::datetime::today_utc;
use renku_calendar_core::fs_util::{sanitize_display_text, validate_abs_path};
use renku_calendar_core::i18n::Catalog;
use renku_calendar_core::model::{TaskItem, default_data_dir};
use renku_calendar_core::store::CalendarStore;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const APP_CALENDAR_PATH: &str = "/boot/system/apps/Calendar";
const APP_TASKS_PATH: &str = "/boot/system/apps/Tasks";

fn query_items(data_dir: &Path, query: &str) -> Vec<serde_json::Value> {
    let catalog = Catalog::load_for_locale(None);
    query_items_with_catalog(data_dir, query, &catalog)
}

fn query_items_with_catalog(
    data_dir: &Path,
    query: &str,
    catalog: &Catalog,
) -> Vec<serde_json::Value> {
    let store = CalendarStore::new(data_dir.to_path_buf());
    let Ok(ws) = store.load_workspace() else {
        return Vec::new();
    };
    let q = query.trim().to_ascii_lowercase();
    let mut results = Vec::new();

    if let Some(rest) = query
        .trim()
        .strip_prefix("todo ")
        .or_else(|| query.trim().strip_prefix("task "))
    {
        let title = sanitize_display_text(rest.trim(), false);
        if !title.is_empty() {
            results.push(serde_json::json!({
                "id": format!("add-task:{title}"),
                "title": catalog.tr_fmt("Add Task: {title}", &[("{title}", &title)]),
                "subtitle": catalog.tr("Create in Tasks (Today)"),
                "category": catalog.tr("Tasks"),
                "action": "add_task",
                "payload": title
            }));
        }
    }

    let today = today_utc();
    for occ in ws.occurrences_in_range(today.add_days(-7), today.add_days(90), &q) {
        if let Some(ev) = ws.event_by_uid(&occ.event_uid) {
            results.push(serde_json::json!({
                "id": format!("event:{}", ev.uid),
                "title": ev.title,
                "subtitle": format!("{} {} – {}", occ.occurrence_date, ev.start_time, ev.end_time),
                "category": catalog.tr("Calendar"),
                "action": "open_calendar"
            }));
            if results.len() >= 8 {
                break;
            }
        }
    }

    for task in ws.tasks.iter().filter(|t| !t.completed) {
        if q.is_empty() || task.title.to_ascii_lowercase().contains(&q) {
            let due = task
                .due_date
                .map_or_else(|| catalog.tr("No due date").to_string(), |d| d.to_iso());
            results.push(serde_json::json!({
                "id": format!("task:{}", task.uid),
                "title": task.title,
                "subtitle": catalog.tr_fmt("Task • Due {due}", &[("{due}", &due)]),
                "category": catalog.tr("Tasks"),
                "action": "open_tasks"
            }));
            if results.len() >= 12 {
                break;
            }
        }
    }

    results
}

fn launch_detached_app(primary_path: &str) -> Result<(), String> {
    let target = if Path::new(primary_path).is_file() {
        primary_path
    } else if primary_path == APP_CALENDAR_PATH {
        "renku-calendar"
    } else if primary_path == APP_TASKS_PATH {
        "renku-tasks"
    } else {
        primary_path
    };
    Command::new(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch '{target}': {e}"))
}

fn execute_action(data_dir: &Path, action: &str, payload: &str) -> Result<String, String> {
    execute_action_with_launcher(data_dir, action, payload, launch_detached_app)
}

fn execute_action_with_launcher<F>(
    data_dir: &Path,
    action: &str,
    payload: &str,
    mut launch: F,
) -> Result<String, String>
where
    F: FnMut(&str) -> Result<(), String>,
{
    match action {
        "add_task" => {
            let title = sanitize_display_text(payload.trim(), false);
            if title.is_empty() {
                return Err("task title cannot be empty".to_string());
            }
            let store = CalendarStore::new(data_dir.to_path_buf());
            let mut ws = store.load_workspace()?;
            let list_id = ws
                .task_lists
                .first()
                .map(|l| l.id.clone())
                .unwrap_or_else(|| "list-inbox".to_string());
            let mut task = TaskItem::new(&list_id, &title)?;
            task.due_date = Some(today_utc());
            ws.tasks.push(task);
            store.save_tasks_domain(&ws)?;
            Ok(serde_json::json!({"ok": true, "added_task": title}).to_string())
        }
        "open_calendar" => {
            launch(APP_CALENDAR_PATH)?;
            Ok(serde_json::json!({
                "ok": true,
                "action": "open_calendar",
                "launched": APP_CALENDAR_PATH
            })
            .to_string())
        }
        "open_tasks" => {
            launch(APP_TASKS_PATH)?;
            Ok(serde_json::json!({
                "ok": true,
                "action": "open_tasks",
                "launched": APP_TASKS_PATH
            })
            .to_string())
        }
        other => Ok(serde_json::json!({"ok": true, "action": other}).to_string()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut data_dir: Option<PathBuf> = None;
    let mut manifest = false;
    let mut query: Option<String> = None;
    let mut execute: Option<String> = None;
    let mut payload = String::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" => {
                manifest = true;
                i += 1;
            }
            "--data-dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --data-dir");
                    std::process::exit(1);
                };
                match validate_abs_path(v, "--data-dir") {
                    Ok(p) => data_dir = Some(p),
                    Err(e) => {
                        eprintln!("[ERROR] {e}");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            "--query" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --query");
                    std::process::exit(1);
                };
                query = Some(v.clone());
                i += 2;
            }
            "--execute" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --execute");
                    std::process::exit(1);
                };
                execute = Some(v.clone());
                i += 2;
            }
            "--payload" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --payload");
                    std::process::exit(1);
                };
                payload = v.clone();
                i += 2;
            }
            other => {
                eprintln!("[ERROR] unknown option '{other}'");
                std::process::exit(1);
            }
        }
    }

    if manifest {
        let catalog = Catalog::load_for_locale(None);
        println!(
            "{}",
            serde_json::json!({
                "id": "renku-calendar-tasks",
                "name": catalog.tr("Calendar & Tasks"),
                "version": "0.1.0",
                "triggers": ["cal", "calendar", "event", "task", "todo"]
            })
        );
        return;
    }

    let dir = data_dir.unwrap_or_else(default_data_dir);

    if let Some(action) = execute {
        match execute_action(&dir, &action, &payload) {
            Ok(out) => println!("{out}"),
            Err(e) => {
                eprintln!("[ERROR] {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let q = query.as_deref().unwrap_or("");
    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({ "results": query_items(&dir, q) }))
            .unwrap_or_default()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotlight_plugin_queries_and_rejects_empty_quick_add() {
        let dir = std::env::temp_dir().join("renku_cal_spotlight_test");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(execute_action(&dir, "add_task", "   ").is_err());
        let out = execute_action(&dir, "add_task", "Buy milk").unwrap();
        assert!(out.contains("Buy milk"));
        let res = query_items(&dir, "milk");
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["title"], "Buy milk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spotlight_plugin_launches_calendar_and_tasks_apps() {
        let dir = std::env::temp_dir().join("renku_cal_spotlight_launch_test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut launched = Vec::new();
        let cal_out = execute_action_with_launcher(&dir, "open_calendar", "", |path| {
            launched.push(path.to_string());
            Ok(())
        })
        .unwrap();
        assert!(cal_out.contains("\"ok\":true"));
        assert!(cal_out.contains("/boot/system/apps/Calendar"));
        assert_eq!(launched, vec!["/boot/system/apps/Calendar".to_string()]);

        let tasks_out = execute_action_with_launcher(&dir, "open_tasks", "", |path| {
            launched.push(path.to_string());
            Ok(())
        })
        .unwrap();
        assert!(tasks_out.contains("\"ok\":true"));
        assert!(tasks_out.contains("/boot/system/apps/Tasks"));
        assert_eq!(
            launched,
            vec![
                "/boot/system/apps/Calendar".to_string(),
                "/boot/system/apps/Tasks".to_string(),
            ]
        );

        let err = execute_action_with_launcher(&dir, "open_calendar", "", |_| {
            Err("spawn failed".to_string())
        })
        .unwrap_err();
        assert!(err.contains("spawn failed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spotlight_plugin_localizes_quick_add_and_tasks_via_catalog() {
        let dir = std::env::temp_dir().join("renku_cal_spotlight_i18n_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(dir.clone());
        let mut ws = store.load_workspace().unwrap();
        let task = TaskItem::new("list-inbox", "Préparer démo").unwrap();
        ws.tasks.push(task);
        store.save_tasks_domain(&ws).unwrap();

        let fr = Catalog::load_for_locale(Some("fr"));
        let quick = query_items_with_catalog(&dir, "todo Acheter du pain", &fr);
        assert_eq!(quick[0]["title"], "Ajouter une tâche : Acheter du pain");
        assert_eq!(quick[0]["subtitle"], "Créer dans Tâches (Aujourd’hui)");
        assert_eq!(quick[0]["category"], "Tâches");

        let listed = query_items_with_catalog(&dir, "Préparer", &fr);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["subtitle"], "Tâche • Échéance : Aucune échéance");
        assert_eq!(listed[0]["category"], "Tâches");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
