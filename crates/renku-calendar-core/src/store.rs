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
use crate::keychain::{
    KeychainState, SecretPutParams, account_credential_key, mark_vault_storage_active,
    probe_keychain, secure_delete_file,
};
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
        ws.deduplicate_remote_events();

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

    /// Returns a lightweight change stamp (mtime + size hash) of `index.json` and `.ics`
    /// files so the open Calendar GUI can hot-reload external writes from `renku-remindersd`
    /// or `Tasks`.
    pub fn workspace_stamp(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, v: u64| {
            *h ^= v;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        let mut probe_file = |p: &Path| {
            if let Ok(m) = std::fs::symlink_metadata(p) {
                mix(&mut h, m.len());
                if let Ok(t) = m.modified()
                    && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
                {
                    mix(&mut h, d.as_secs());
                    mix(&mut h, u64::from(d.subsec_nanos()));
                }
            }
        };
        probe_file(&self.root.join("index.json"));
        for sub in ["calendars", "tasks"] {
            let dir = self.root.join(sub);
            if let Ok(rd) = std::fs::read_dir(&dir) {
                let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    if p.extension().and_then(|e| e.to_str()) == Some("ics") {
                        probe_file(&p);
                    }
                }
            }
        }
        h
    }

    fn write_calendar_ics_files(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        let mut expected = std::collections::HashSet::new();
        for cal in &ws.calendars {
            let evs: Vec<&CalendarEvent> = ws
                .events
                .iter()
                .filter(|e| e.calendar_id == cal.id)
                .collect();
            let ics = serialize_ics(&cal.name, &evs, &[]);
            let fname = format!("{}.ics", sanitize_id_filename(&cal.id));
            let p = self.root.join("calendars").join(&fname);
            atomic_write_file(&p, ics.as_bytes(), 0o600, true)?;
            expected.insert(fname);
        }
        if let Ok(rd) = std::fs::read_dir(self.root.join("calendars")) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("ics")
                    && let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && !expected.contains(name)
                {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        Ok(())
    }

    fn write_task_ics_files(&self, ws: &CalendarWorkspace) -> Result<(), String> {
        let mut expected = std::collections::HashSet::new();
        for list in &ws.task_lists {
            let ts: Vec<&TaskItem> = ws.tasks.iter().filter(|t| t.list_id == list.id).collect();
            let ics = serialize_ics(&list.name, &[], &ts);
            let fname = format!("{}.ics", sanitize_id_filename(&list.id));
            let p = self.root.join("tasks").join(&fname);
            atomic_write_file(&p, ics.as_bytes(), 0o600, true)?;
            expected.insert(fname);
        }
        if let Ok(rd) = std::fs::read_dir(self.root.join("tasks")) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("ics")
                    && let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && !expected.contains(name)
                {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn load_plaintext_credentials_file(&self) -> Result<Vec<AccountCredential>, String> {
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

    pub fn load_credentials(&self) -> Result<Vec<AccountCredential>, String> {
        self.load_plaintext_credentials_file()
    }

    fn credential_from_keychain_entry(
        account_id: &str,
        entry: crate::keychain::StoredSecretEntry,
    ) -> AccountCredential {
        let expires = entry
            .metadata
            .get("token_expires_at")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        AccountCredential {
            account_id: account_id.to_string(),
            secret: entry.secret,
            refresh_token: entry.secondary_secret,
            token_expires_at: expires,
        }
    }

    fn store_credential_in_keychain(
        &self,
        kc: &crate::keychain::PasswordsKeychain,
        cred: &AccountCredential,
    ) -> Result<(), String> {
        let idx = self.load_index_if_present().ok().flatten();
        let acc_meta = idx
            .as_ref()
            .and_then(|i| i.accounts.iter().find(|a| a.id == cred.account_id));
        let title = acc_meta.map_or_else(
            || format!("Calendar — Account ({})", cred.account_id),
            |a| format!("Calendar — {} ({})", a.display_name, a.provider.as_str()),
        );
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert("account_id".to_string(), cred.account_id.clone());
        if cred.token_expires_at > 0 {
            metadata.insert(
                "token_expires_at".to_string(),
                cred.token_expires_at.to_string(),
            );
        }
        kc.set(SecretPutParams {
            key: account_credential_key(&cred.account_id),
            title,
            username: acc_meta.map_or_default(|a| a.username.clone()),
            url: acc_meta.map_or_default(|a| a.server_url.clone()),
            secret: cred.secret.clone(),
            secondary_secret: cred.refresh_token.clone(),
            metadata,
        })
    }

    pub fn get_credential(&self, account_id: &str) -> Result<Option<AccountCredential>, String> {
        match probe_keychain(Some(&self.root)) {
            KeychainState::Unlocked(kc) => {
                if let Some(entry) = kc.get(&account_credential_key(account_id))? {
                    return Ok(Some(Self::credential_from_keychain_entry(account_id, entry)));
                }
                // Auto-migrate any legacy plaintext credentials.json into RenkuPasswords.
                let legacy = self.load_plaintext_credentials_file()?;
                if !legacy.is_empty() {
                    let mut matched = None;
                    for c in legacy {
                        self.store_credential_in_keychain(&kc, &c)?;
                        if c.account_id == account_id {
                            matched = Some(c);
                        }
                    }
                    secure_delete_file(&self.root.join("credentials.json"));
                    mark_vault_storage_active(&self.root);
                    return Ok(matched);
                }
                Ok(None)
            }
            KeychainState::Locked(msg) => Err(msg),
            KeychainState::Unavailable => {
                let all = self.load_plaintext_credentials_file()?;
                Ok(all.into_iter().find(|c| c.account_id == account_id))
            }
        }
    }

    pub fn save_credential(&self, cred: AccountCredential) -> Result<(), String> {
        self.ensure_layout()?;
        match probe_keychain(Some(&self.root)) {
            KeychainState::Unlocked(kc) => {
                self.store_credential_in_keychain(&kc, &cred)?;
                // Migrate any remaining legacy credentials and remove plaintext file.
                let legacy = self.load_plaintext_credentials_file()?;
                for other in legacy {
                    if other.account_id != cred.account_id {
                        self.store_credential_in_keychain(&kc, &other)?;
                    }
                }
                secure_delete_file(&self.root.join("credentials.json"));
                mark_vault_storage_active(&self.root);
                Ok(())
            }
            KeychainState::Locked(msg) => Err(msg),
            KeychainState::Unavailable => {
                let mut all = self.load_plaintext_credentials_file()?;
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
        }
    }

    pub fn delete_credential(&self, account_id: &str) -> Result<(), String> {
        match probe_keychain(Some(&self.root)) {
            KeychainState::Unlocked(kc) => {
                kc.delete(&account_credential_key(account_id))?;
                let p = self.root.join("credentials.json");
                if p.is_file() {
                    secure_delete_file(&p);
                }
                Ok(())
            }
            KeychainState::Locked(msg) => Err(msg),
            KeychainState::Unavailable => {
                let mut all = self.load_plaintext_credentials_file()?;
                let before = all.len();
                all.retain(|c| c.account_id != account_id);
                if all.len() == before {
                    return Ok(());
                }
                if all.is_empty() {
                    secure_delete_file(&self.root.join("credentials.json"));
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
        }
    }

    /// Completely purges an account's stored credentials from RenkuPasswords and/or disk,
    /// including provider-global slots (`icloud/primary` + `icloud.json`, `google/tokens` +
    /// `tokens.json`) when no other account of the same provider remains.
    /// Returns `Err` (fail-closed) if RenkuPasswords is locked so callers can abort account removal.
    pub fn purge_account_credentials(
        &self,
        account_id: &str,
        provider: crate::model::AccountProvider,
        has_remaining_same_provider: bool,
    ) -> Result<(), String> {
        self.delete_credential(account_id)?;
        if has_remaining_same_provider {
            return Ok(());
        }
        match provider {
            crate::model::AccountProvider::AppleIcloud => {
                match probe_keychain(Some(&self.root)) {
                    KeychainState::Unlocked(kc) => {
                        kc.delete("icloud/primary")?;
                    }
                    KeychainState::Locked(msg) => return Err(msg),
                    KeychainState::Unavailable => {}
                }
                secure_delete_file(&self.root.join("icloud.json"));
            }
            crate::model::AccountProvider::GoogleCalendar => {
                match probe_keychain(Some(&self.root)) {
                    KeychainState::Unlocked(kc) => {
                        kc.delete("google/tokens")?;
                    }
                    KeychainState::Locked(msg) => return Err(msg),
                    KeychainState::Unavailable => {}
                }
                secure_delete_file(&self.root.join("tokens.json"));
            }
            _ => {}
        }
        Ok(())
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

        for mut ev in parsed.events {
            // External .ics files must never inject remote CalDAV/Google hrefs, etags, or internal task links.
            ev.remote_href.clear();
            ev.etag.clear();
            ev.linked_task_id = None;
            if let Some(existing) = ws
                .events
                .iter_mut()
                .find(|e| e.calendar_id == ev.calendar_id && e.uid == ev.uid)
            {
                ev.remote_href = existing.remote_href.clone();
                ev.etag = existing.etag.clone();
                *existing = ev;
            } else {
                ws.events.push(ev);
                ev_added += 1;
            }
        }
        for mut t in parsed.tasks {
            t.remote_href.clear();
            t.etag.clear();
            t.linked_event_id = None;
            if let Some(existing) = ws
                .tasks
                .iter_mut()
                .find(|x| x.list_id == t.list_id && x.uid == t.uid)
            {
                t.remote_href = existing.remote_href.clone();
                t.etag = existing.etag.clone();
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
