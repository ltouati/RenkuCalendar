// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! RenkuSpotLight capability plugin for RenkuCalendar & RenkuTasks.
//! Installed at `/boot/system/add-ons/RenkuSpotLight/renku-calendar-plugin`.

#![forbid(unsafe_code)]

use renku_calendar_core::datetime::today_utc;
use renku_calendar_core::fs_util::{sanitize_display_text, validate_abs_path};
use renku_calendar_core::model::{TaskItem, default_data_dir};
use renku_calendar_core::store::CalendarStore;
use std::path::{Path, PathBuf};

fn query_items(data_dir: &Path, query: &str) -> Vec<serde_json::Value> {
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
                "title": format!("Add Task: {title}"),
                "subtitle": "Create in Renku Tasks (Today)",
                "category": "Tasks",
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
                "category": "Calendar",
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
                .map_or_else(|| "No due date".to_string(), |d| d.to_iso());
            results.push(serde_json::json!({
                "id": format!("task:{}", task.uid),
                "title": task.title,
                "subtitle": format!("Task • Due {due}"),
                "category": "Tasks",
                "action": "open_tasks"
            }));
            if results.len() >= 12 {
                break;
            }
        }
    }

    results
}

fn execute_action(data_dir: &Path, action: &str, payload: &str) -> Result<String, String> {
    if action == "add_task" {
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
        return Ok(serde_json::json!({"ok": true, "added_task": title}).to_string());
    }
    Ok(serde_json::json!({"ok": true, "action": action}).to_string())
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
        println!(
            "{}",
            serde_json::json!({
                "id": "renku-calendar-tasks",
                "name": "Calendar & Tasks",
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
}
