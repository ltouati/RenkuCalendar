// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Hardened local persistence for RenkuCalendar & RenkuTasks.
//!
//! Layout inside `data_dir` (`0o700`):
//! - `index.json` (`0o600`): accounts metadata, calendar sources, task lists
//! - `credentials.json` (`0o600`): account passwords & OAuth tokens (isolated from exports)
//! - `calendars/<id>.ics` (`0o600`): RFC 5545 `VEVENT` storage per calendar
//! - `tasks/<id>.ics` (`0o600`): RFC 5545 `VTODO` storage per task list
//!
//! Supports domain-scoped saves (`save_calendar_domain`, `save_tasks_domain`) so
//! concurrent edits in Calendar, Tasks, and SpotLight never clobber each other's files.

use crate::fs_util::{
    atomic_write_file, ensure_private_dir, read_regular_text_bounded, sanitize_id_filename,
};
use crate::ics::{parse_ics, serialize_ics};
use crate::model::{
    AccountCredential, CalendarAccount, CalendarEvent, CalendarSource, CalendarWorkspace, TaskItem,
    TaskList,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_ICS_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspaceIndex {
    version: u32,
    accounts: Vec<CalendarAccount>,
    calendars: Vec<CalendarSource>,
    task_lists: Vec<TaskList>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CredentialBundle {
    version: u32,
    credentials: Vec<AccountCredential>,
}

pub struct CalendarStore {
    root: PathBuf,
}

impl CalendarStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_layout(&self) -> Result<(), String> {
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.root.join("calendars"))?;
        ensure_private_dir(&self.root.join("tasks"))?;
        Ok(())
    }

    fn load_index_if_present(&self) -> Result<Option<WorkspaceIndex>, String> {
        let index_path = self.root.join("index.json");
        match std::fs::symlink_metadata(&index_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot stat index.json: {e}")),
            Ok(_) => {}
        }
        let raw = read_regular_text_bounded(&index_path, MAX_JSON_BYTES)?;
        let idx: WorkspaceIndex =
            serde_json::from_str(&raw).map_err(|e| format!("corrupt index.json: {e}"))?;
        Ok(Some(idx))
    }

    pub fn load_workspace(&self) -> Result<CalendarWorkspace, String> {
        let Some(idx) = self.load_index_if_present()? else {
            return Ok(CalendarWorkspace::new_default());
        };

        let mut ws = CalendarWorkspace {
            accounts: if idx.accounts.is_empty() {
                vec![CalendarAccount::local_default()]
            } else {
                idx.accounts
            },
            calendars: idx.calendars,
            events: Vec::new(),
            task_lists: idx.task_lists,
            tasks: Vec::new(),
        };

        for cal in &ws.calendars {
            let p = self
                .root
                .join("calendars")
                .join(format!("{}.ics", sanitize_id_filename(&cal.id)));
            match std::fs::symlink_metadata(&p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot stat calendar file {}: {e}", p.display())),
                Ok(_) => {}
            }
            let text = read_regular_text_bounded(&p, MAX_ICS_BYTES)?;
            let parsed = parse_ics(&text, &cal.id, "list-inbox");
            ws.events.extend(parsed.events);
        }

        for list in &ws.task_lists {
            let p = self
                .root
                .join("tasks")
                .join(format!("{}.ics", sanitize_id_filename(&list.id)));
            match std::fs::symlink_metadata(&p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot stat task list file {}: {e}", p.display())),
                Ok(_) => {}
            }
            let text = read_regular_text_bounded(&p, MAX_ICS_BYTES)?;
            let parsed = parse_ics(&text, "cal-personal", &list.id);
            ws.tasks.extend(parsed.tasks);
        }

        Ok(ws)
    }

    /// Saves ONLY accounts, calendars, and `calendars/*.ics` while preserving any
    /// `task_lists` and `tasks/*.ics` modified concurrently by `Tasks` or `SpotLight`.
    pub fn save_calendar_domain(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        self.ensure_layout()?;
        let task_lists = self
            .load_index_if_present()?
            .map_or_else(|| ws.task_lists.clone(), |idx| idx.task_lists);
        let idx = WorkspaceIndex {
            version: 1,
            accounts: ws.accounts.clone(),
            calendars: ws.calendars.clone(),
            task_lists,
        };
        let json = serde_json::to_string_pretty(&idx)
            .map_err(|e| format!("serialize index.json failed: {e}"))?;
        atomic_write_file(&self.root.join("index.json"), json.as_bytes(), 0o600, true)?;
        self.write_calendar_ics_files(ws)
    }

    /// Saves ONLY `task_lists` and `tasks/*.ics` while preserving any accounts,
    /// calendars, and `calendars/*.ics` modified concurrently by `Calendar`.
    pub fn save_tasks_domain(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        self.ensure_layout()?;
        let (accounts, calendars) = match self.load_index_if_present()? {
            Some(idx) => (idx.accounts, idx.calendars),
            None => (ws.accounts.clone(), ws.calendars.clone()),
        };
        let idx = WorkspaceIndex {
            version: 1,
            accounts,
            calendars,
            task_lists: ws.task_lists.clone(),
        };
        let json = serde_json::to_string_pretty(&idx)
            .map_err(|e| format!("serialize index.json failed: {e}"))?;
        atomic_write_file(&self.root.join("index.json"), json.as_bytes(), 0o600, true)?;
        self.write_task_ics_files(ws)
    }

    /// Saves the complete workspace (both calendars and tasks).
    pub fn save_workspace(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        self.ensure_layout()?;
        let idx = WorkspaceIndex {
            version: 1,
            accounts: ws.accounts.clone(),
            calendars: ws.calendars.clone(),
            task_lists: ws.task_lists.clone(),
        };
        let json = serde_json::to_string_pretty(&idx)
            .map_err(|e| format!("serialize index.json failed: {e}"))?;
        atomic_write_file(&self.root.join("index.json"), json.as_bytes(), 0o600, true)?;
        self.write_calendar_ics_files(ws)?;
        self.write_task_ics_files(ws)?;
        Ok(())
    }

    fn write_calendar_ics_files(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        for cal in &ws.calendars {
            let evs: Vec<&CalendarEvent> = ws
                .events
                .iter()
                .filter(|e| e.calendar_id == cal.id)
                .collect();
            let ics = serialize_ics(&cal.name, &evs, &[]);
            let p = self
                .root
                .join("calendars")
                .join(format!("{}.ics", sanitize_id_filename(&cal.id)));
            atomic_write_file(&p, ics.as_bytes(), 0o600, true)?;
        }
        Ok(())
    }

    fn write_task_ics_files(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        for list in &ws.task_lists {
            let ts: Vec<&TaskItem> = ws.tasks.iter().filter(|t| t.list_id == list.id).collect();
            let ics = serialize_ics(&list.name, &[], &ts);
            let p = self
                .root
                .join("tasks")
                .join(format!("{}.ics", sanitize_id_filename(&list.id)));
            atomic_write_file(&p, ics.as_bytes(), 0o600, true)?;
        }
        Ok(())
    }

    pub fn load_credentials(&self) -> Result<Vec<AccountCredential>, String> {
        let p = self.root.join("credentials.json");
        match std::fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("cannot stat credentials.json: {e}")),
            Ok(_) => {}
        }
        let raw = Zeroizing::new(read_regular_text_bounded(&p, MAX_JSON_BYTES)?);
        let bundle: CredentialBundle =
            serde_json::from_str(&raw).map_err(|e| format!("corrupt credentials.json: {e}"))?;
        Ok(bundle.credentials)
    }

    pub fn get_credential(&self, account_id: &str) -> Result<Option<AccountCredential>, String> {
        let all = self.load_credentials()?;
        Ok(all.into_iter().find(|c| c.account_id == account_id))
    }

    pub fn save_credential(&self, cred: AccountCredential) -> Result<(), String> {
        self.ensure_layout()?;
        let mut all = self.load_credentials()?;
        all.retain(|c| c.account_id != cred.account_id);
        all.push(cred);
        let bundle = CredentialBundle {
            version: 1,
            credentials: all,
        };
        let json = Zeroizing::new(
            serde_json::to_string_pretty(&bundle)
                .map_err(|e| format!("serialize credentials failed: {e}"))?,
        );
        atomic_write_file(
            &self.root.join("credentials.json"),
            json.as_bytes(),
            0o600,
            true,
        )
    }

    pub fn delete_credential(&self, account_id: &str) -> Result<(), String> {
        let mut all = self.load_credentials()?;
        let before = all.len();
        all.retain(|c| c.account_id != account_id);
        if all.len() == before {
            return Ok(());
        }
        let bundle = CredentialBundle {
            version: 1,
            credentials: all,
        };
        let json = Zeroizing::new(
            serde_json::to_string_pretty(&bundle)
                .map_err(|e| format!("serialize credentials failed: {e}"))?,
        );
        atomic_write_file(
            &self.root.join("credentials.json"),
            json.as_bytes(),
            0o600,
            true,
        )
    }

    /// Imports an external `.ics` file into `calendar_id` and `list_id` (scoping upserts
    /// per calendar/list so untrusted feeds cannot hijack items in other calendars).
    pub fn import_ics_file(
        &self,
        ws: &mut CalendarWorkspace,
        ics_path: &Path,
        calendar_id: &str,
        list_id: &str,
    ) -> Result<(usize, usize), String> {
        let text = read_regular_text_bounded(ics_path, MAX_ICS_BYTES)?;
        let parsed = parse_ics(&text, calendar_id, list_id);
        let mut ev_added = 0usize;
        let mut task_added = 0usize;

        for ev in parsed.events {
            if let Some(existing) = ws
                .events
                .iter_mut()
                .find(|e| e.calendar_id == ev.calendar_id && e.uid == ev.uid)
            {
                *existing = ev;
            } else {
                ws.events.push(ev);
                ev_added += 1;
            }
        }
        for t in parsed.tasks {
            if let Some(existing) = ws
                .tasks
                .iter_mut()
                .find(|x| x.list_id == t.list_id && x.uid == t.uid)
            {
                *existing = t;
            } else {
                ws.tasks.push(t);
                task_added += 1;
            }
        }
        self.save_workspace(ws)?;
        Ok((ev_added, task_added))
    }

    /// Exports a calendar's events (or all calendars when `calendar_id` is `None`) to an `.ics` file
    /// without altering the target parent directory's permissions.
    pub fn export_ics_file(
        &self,
        ws: &CalendarWorkspace,
        ics_path: &Path,
        calendar_id: Option<&str>,
    ) -> Result<usize, String> {
        let evs: Vec<&CalendarEvent> = ws
            .events
            .iter()
            .filter(|e| calendar_id.is_none_or(|cid| e.calendar_id == cid))
            .collect();
        let tasks: Vec<&TaskItem> = if calendar_id.is_none() {
            ws.tasks.iter().collect()
        } else {
            Vec::new()
        };
        let cal_name = calendar_id
            .and_then(|cid| ws.calendar_by_id(cid))
            .map_or("RenkuCalendar", |c| c.name.as_str());
        let ics = serialize_ics(cal_name, &evs, &tasks);
        atomic_write_file(ics_path, ics.as_bytes(), 0o600, false)?;
        Ok(evs.len() + tasks.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datetime::{CivilDate, CivilTime};
    use crate::secret::SecretString;

    #[test]
    fn store_round_trips_workspace_credentials_and_ics_import_export() {
        let dir = std::env::temp_dir().join("renku_cal_store_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(dir.clone());

        let today = CivilDate::new(2026, 12, 29).unwrap();
        let ws = CalendarWorkspace::build_demo_workspace(today);
        store.save_workspace(&ws).unwrap();

        store
            .save_credential(AccountCredential {
                account_id: "acc-icloud".to_string(),
                secret: SecretString::new("xxxx-yyyy-zzzz-wwww"),
                refresh_token: SecretString::default(),
                token_expires_at: 0,
            })
            .unwrap();

        let reloaded = store.load_workspace().unwrap();
        assert_eq!(reloaded.accounts.len(), ws.accounts.len());
        assert_eq!(reloaded.calendars.len(), ws.calendars.len());
        assert_eq!(reloaded.events.len(), ws.events.len());
        assert_eq!(reloaded.tasks.len(), ws.tasks.len());

        let cred = store.get_credential("acc-icloud").unwrap().unwrap();
        assert_eq!(cred.secret.expose(), "xxxx-yyyy-zzzz-wwww");

        let exp_path = dir.join("export.ics");
        let n = store.export_ics_file(&reloaded, &exp_path, None).unwrap();
        assert_eq!(n, ws.events.len() + ws.tasks.len());

        let mut fresh = CalendarWorkspace::new_default();
        let (ea, ta) = store
            .import_ics_file(&mut fresh, &exp_path, "cal-personal", "list-inbox")
            .unwrap();
        assert_eq!(ea, ws.events.len());
        assert_eq!(ta, ws.tasks.len());

        store.delete_credential("acc-icloud").unwrap();
        assert!(store.get_credential("acc-icloud").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn domain_scoped_saves_prevent_cross_app_lost_updates() {
        let dir = std::env::temp_dir().join("renku_cal_cross_app_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(dir.clone());
        let initial = CalendarWorkspace::new_default();
        store.save_workspace(&initial).unwrap();

        // Both Calendar and Tasks load at the same time
        let mut cal_ws = store.load_workspace().unwrap();
        let mut tasks_ws = store.load_workspace().unwrap();

        // Tasks adds a task and saves via tasks domain
        tasks_ws
            .tasks
            .push(TaskItem::new("list-inbox", "Concurrent Task").unwrap());
        store.save_tasks_domain(&tasks_ws).unwrap();

        // Calendar adds an event from its stale snapshot and saves via calendar domain
        cal_ws.events.push(
            CalendarEvent::new(
                "cal-personal",
                "Concurrent Event",
                CivilDate::new(2026, 12, 29).unwrap(),
                CivilTime::new(10, 0).unwrap(),
                CivilDate::new(2026, 12, 29).unwrap(),
                CivilTime::new(11, 0).unwrap(),
            )
            .unwrap(),
        );
        store.save_calendar_domain(&cal_ws).unwrap();

        // Reloading must preserve BOTH the event AND the task!
        let merged = store.load_workspace().unwrap();
        assert!(merged.events.iter().any(|e| e.title == "Concurrent Event"));
        assert!(merged.tasks.iter().any(|t| t.title == "Concurrent Task"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
