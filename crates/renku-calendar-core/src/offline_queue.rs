// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Persistent offline write queue for remote calendar mutations (create, update,
//! move, delete) with per-UID coalescing and capped exponential backoff.

use crate::datetime::now_unix_secs;
use crate::fs_util::{
    acquire_data_dir_lock, atomic_write_file, is_regular_file_nofollow, read_regular_text_bounded,
    sanitize_display_text,
};
use crate::model::{CalendarEvent, CalendarWorkspace};
use crate::store::CalendarStore;
use crate::sync::{
    RemoteEventSyncOutcome, apply_remote_outcome, sync_event_delete, sync_event_move,
    sync_event_rsvp, sync_event_upsert,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

const QUEUE_FILE: &str = "offline_queue.json";
const MAX_QUEUE_BYTES: usize = 1024 * 1024;
const MAX_QUEUE_OPS: usize = 512;
const BASE_BACKOFF_SECS: u64 = 15;
const MAX_BACKOFF_SECS: u64 = 600;
const MAX_PERMANENT_ATTEMPTS: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OfflineOpKind {
    UpsertEvent {
        event: Box<CalendarEvent>,
    },
    RsvpEvent {
        event: Box<CalendarEvent>,
    },
    MoveEvent {
        previous: Box<CalendarEvent>,
        updated: Box<CalendarEvent>,
    },
    DeleteEvent {
        event: Box<CalendarEvent>,
    },
}

impl OfflineOpKind {
    pub fn event_uid(&self) -> &str {
        match self {
            Self::UpsertEvent { event }
            | Self::RsvpEvent { event }
            | Self::DeleteEvent { event } => &event.uid,
            Self::MoveEvent { updated, .. } => &updated.uid,
        }
    }

    pub fn calendar_id(&self) -> &str {
        match self {
            Self::UpsertEvent { event }
            | Self::RsvpEvent { event }
            | Self::DeleteEvent { event } => &event.calendar_id,
            Self::MoveEvent { updated, .. } => &updated.calendar_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineMutation {
    pub id: String,
    pub account_id: String,
    pub op: OfflineOpKind,
    pub attempts: u32,
    pub next_retry_unix: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    pub created_unix: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OfflineQueue {
    pub version: u32,
    #[serde(default)]
    pub ops: Vec<OfflineMutation>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlushReport {
    pub succeeded: usize,
    pub failed: usize,
    pub deferred: usize,
    pub dropped: usize,
}

/// Computes capped exponential backoff in seconds (`15, 30, 60, 120, 240, 480, 600`).
pub fn backoff_secs(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(6);
    BASE_BACKOFF_SECS.saturating_mul(1u64 << shift).min(MAX_BACKOFF_SECS)
}

/// Returns `true` when an error message represents a non-retryable permanent condition
/// (read-only calendar, removed account/calendar, or missing remote resource on delete).
pub fn is_permanent_sync_error(err: &str, is_delete: bool) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("read-only")
        || lower.contains("unknown calendar")
        || lower.contains("unknown account")
    {
        return true;
    }
    if is_delete && (lower.contains("404") || lower.contains("410")) {
        return true;
    }
    false
}

impl OfflineQueue {
    pub fn load_from_dir(data_dir: &Path) -> Self {
        let path = data_dir.join(QUEUE_FILE);
        read_regular_text_bounded(&path, MAX_QUEUE_BYTES)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .map(|mut q| {
                if q.ops.len() > MAX_QUEUE_OPS {
                    let drop_n = q.ops.len() - MAX_QUEUE_OPS;
                    q.ops.drain(..drop_n);
                }
                q
            })
            .unwrap_or(Self {
                version: 1,
                ops: Vec::new(),
            })
    }

    pub fn save_to_dir(&self, data_dir: &Path) -> Result<(), String> {
        let path = data_dir.join(QUEUE_FILE);
        if self.ops.is_empty() {
            if is_regular_file_nofollow(&path) {
                let _ = std::fs::remove_file(&path);
            }
            return Ok(());
        }
        let mut copy = self.clone();
        copy.version = 1;
        let json = serde_json::to_string_pretty(&copy)
            .map_err(|e| format!("serialize offline_queue.json failed: {e}"))?;
        atomic_write_file(&path, json.as_bytes(), 0o600, true)
    }

    pub fn pending_count(&self) -> usize {
        self.ops.len()
    }

    /// Enqueues a failed remote mutation with per-UID coalescing (last-write-wins):
    /// - Deleting a never-synced queued create cancels both out cleanly.
    /// - Deleting a queued MoveEvent(A->B) deletes the original remote event on A (or drops if unsynced).
    /// - Updating a queued UpsertEvent or MoveEvent updates it in place.
    /// - Updating a queued DeleteEvent (e.g., offline delete + Undo) converts it back to Upsert/Move.
    pub fn enqueue(
        &mut self,
        account_id: impl Into<String>,
        op: OfflineOpKind,
        last_error: Option<String>,
        now: u64,
    ) {
        let account_id = account_id.into();
        let uid = op.event_uid().to_string();
        let clean_err = last_error.map(|e| sanitize_display_text(&e, false));

        match &op {
            OfflineOpKind::DeleteEvent { event } => {
                // Check if there was a queued MoveEvent(A -> B): the event still lives on A remotely!
                let moved_origin = self.ops.iter().find_map(|m| {
                    if m.op.event_uid() == uid
                        && let OfflineOpKind::MoveEvent { previous, .. } = &m.op
                    {
                        Some((m.account_id.clone(), (**previous).clone()))
                    } else {
                        None
                    }
                });
                let had_unsynced_create = self.ops.iter().any(|m| {
                    m.op.event_uid() == uid
                        && matches!(&m.op, OfflineOpKind::UpsertEvent { event: e } if e.remote_href.is_empty())
                });
                self.ops.retain(|m| m.op.event_uid() != uid);
                if let Some((orig_acc, orig_prev)) = moved_origin {
                    if orig_prev.remote_href.is_empty() {
                        return;
                    }
                    let id = format!("oq-{now}-{}", self.ops.len());
                    self.ops.push(OfflineMutation {
                        id,
                        account_id: orig_acc,
                        op: OfflineOpKind::DeleteEvent {
                            event: Box::new(orig_prev),
                        },
                        attempts: 1,
                        next_retry_unix: now.saturating_add(BASE_BACKOFF_SECS),
                        last_error: clean_err,
                        created_unix: now,
                    });
                    return;
                }
                if had_unsynced_create && event.remote_href.is_empty() {
                    return;
                }
            }
            OfflineOpKind::RsvpEvent { event: new_ev } => {
                if let Some(existing) = self.ops.iter_mut().find(|m| m.op.event_uid() == uid) {
                    match &mut existing.op {
                        OfflineOpKind::RsvpEvent { event } | OfflineOpKind::UpsertEvent { event } => {
                            *event = new_ev.clone();
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                        OfflineOpKind::MoveEvent { updated, .. } => {
                            *updated = new_ev.clone();
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                        OfflineOpKind::DeleteEvent { .. } => {
                            existing.op = op;
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                    }
                }
            }
            OfflineOpKind::UpsertEvent { event: new_ev } => {
                if let Some(existing) = self.ops.iter_mut().find(|m| m.op.event_uid() == uid) {
                    match &mut existing.op {
                        OfflineOpKind::UpsertEvent { .. } | OfflineOpKind::RsvpEvent { .. } => {
                            existing.op = op;
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                        OfflineOpKind::MoveEvent { updated, .. } => {
                            *updated = new_ev.clone();
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                        OfflineOpKind::DeleteEvent { event: del_ev } => {
                            let mut restored = (**new_ev).clone();
                            if restored.remote_href.is_empty() && !del_ev.remote_href.is_empty() {
                                restored.remote_href = del_ev.remote_href.clone();
                                restored.etag = del_ev.etag.clone();
                            }
                            if del_ev.calendar_id == restored.calendar_id {
                                existing.op = OfflineOpKind::UpsertEvent {
                                    event: Box::new(restored),
                                };
                            } else {
                                existing.op = OfflineOpKind::MoveEvent {
                                    previous: del_ev.clone(),
                                    updated: Box::new(restored),
                                };
                            }
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                    }
                }
            }
            OfflineOpKind::MoveEvent { previous, updated } => {
                if let Some(existing) = self.ops.iter_mut().find(|m| m.op.event_uid() == uid) {
                    match &mut existing.op {
                        OfflineOpKind::UpsertEvent { event } | OfflineOpKind::RsvpEvent { event } => {
                            *event = updated.clone();
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                        OfflineOpKind::MoveEvent {
                            previous: orig_prev,
                            updated: slot_upd,
                        } => {
                            let _ = previous;
                            *slot_upd = updated.clone();
                            if orig_prev.calendar_id == updated.calendar_id {
                                existing.op = OfflineOpKind::UpsertEvent {
                                    event: updated.clone(),
                                };
                            }
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                        OfflineOpKind::DeleteEvent { event: del_ev } => {
                            let orig = del_ev.clone();
                            existing.op = OfflineOpKind::MoveEvent {
                                previous: orig,
                                updated: updated.clone(),
                            };
                            existing.account_id = account_id;
                            existing.last_error = clean_err;
                            existing.next_retry_unix = now.saturating_add(BASE_BACKOFF_SECS);
                            return;
                        }
                    }
                }
            }
        }

        if self.ops.len() >= MAX_QUEUE_OPS {
            self.ops.remove(0);
        }
        let id = format!("oq-{now}-{}", self.ops.len());
        self.ops.push(OfflineMutation {
            id,
            account_id,
            op,
            attempts: 1,
            next_retry_unix: now.saturating_add(BASE_BACKOFF_SECS),
            last_error: clean_err,
            created_unix: now,
        });
    }

    pub fn remove_account(&mut self, account_id: &str) {
        self.ops.retain(|m| m.account_id != account_id);
    }

    /// Replays all due mutations (`force_all` ignores backoff windows for manual Sync All).
    pub fn flush(
        &mut self,
        ws: &mut CalendarWorkspace,
        store: &CalendarStore,
        now: u64,
        force_all: bool,
    ) -> FlushReport {
        self.flush_with_outcomes(ws, store, now, force_all).0
    }

    /// Replays due mutations and also returns `(uid, RemoteSyncOutcome)` for every flushed upsert/move
    /// so callers can propagate fresh `remote_href`/`etag` metadata even if a subsequent pull sync fails.
    pub fn flush_with_outcomes(
        &mut self,
        ws: &mut CalendarWorkspace,
        store: &CalendarStore,
        now: u64,
        force_all: bool,
    ) -> (FlushReport, Vec<(String, RemoteEventSyncOutcome)>) {
        let mut report = FlushReport::default();
        let mut outcomes = Vec::new();
        let mut remaining = Vec::with_capacity(self.ops.len());

        for mut item in std::mem::take(&mut self.ops) {
            if !force_all && item.next_retry_unix > now {
                report.deferred += 1;
                remaining.push(item);
                continue;
            }
            let is_delete = matches!(item.op, OfflineOpKind::DeleteEvent { .. });
            let res = match &item.op {
                OfflineOpKind::UpsertEvent { event } => {
                    sync_event_upsert(ws, store, event).map(|o| (event.uid.clone(), o))
                }
                OfflineOpKind::RsvpEvent { event } => {
                    sync_event_rsvp(ws, store, event).map(|o| (event.uid.clone(), o))
                }
                OfflineOpKind::MoveEvent { previous, updated } => {
                    sync_event_move(ws, store, previous, updated).map(|o| (updated.uid.clone(), o))
                }
                OfflineOpKind::DeleteEvent { event } => {
                    sync_event_delete(ws, store, event).map(|()| (event.uid.clone(), None))
                }
            };
            match res {
                Ok((uid, outcome)) => {
                    if let Some(o) = outcome {
                        apply_remote_outcome(ws, &uid, &o);
                        outcomes.push((uid, o));
                    }
                    report.succeeded += 1;
                }
                Err(err) => {
                    if is_permanent_sync_error(&err, is_delete)
                        || item.attempts >= MAX_PERMANENT_ATTEMPTS
                    {
                        report.dropped += 1;
                    } else {
                        item.attempts = item.attempts.saturating_add(1);
                        item.next_retry_unix = now.saturating_add(backoff_secs(item.attempts));
                        item.last_error = Some(sanitize_display_text(&err, false));
                        report.failed += 1;
                        remaining.push(item);
                    }
                }
            }
        }
        self.ops = remaining;
        (report, outcomes)
    }
}

/// Atomically enqueues a single mutation under the data-dir lock so concurrent GUI and
/// `renku-remindersd` flushes never lose ops.
pub fn enqueue_offline_op(
    data_dir: &Path,
    account_id: impl Into<String>,
    op: OfflineOpKind,
    last_error: Option<String>,
) -> Result<usize, String> {
    let _lock = acquire_data_dir_lock(data_dir)?;
    let mut q = OfflineQueue::load_from_dir(data_dir);
    q.enqueue(account_id, op, last_error, now_unix_secs());
    q.save_to_dir(data_dir)?;
    Ok(q.pending_count())
}

/// Convenience helper: loads queue under lock, replays due ops without holding the lock across
/// network I/O, then re-acquires the lock to preserve any ops enqueued concurrently during flush.
pub fn flush_offline_queue(
    ws: &mut CalendarWorkspace,
    store: &CalendarStore,
    force_all: bool,
) -> Result<(FlushReport, Vec<(String, RemoteEventSyncOutcome)>), String> {
    let snapshot = {
        let _lock = acquire_data_dir_lock(store.root())?;
        OfflineQueue::load_from_dir(store.root())
    };
    if snapshot.ops.is_empty() {
        return Ok((FlushReport::default(), Vec::new()));
    }
    let snapshot_ids: std::collections::HashSet<String> =
        snapshot.ops.iter().map(|m| m.id.clone()).collect();
    let mut working = snapshot;
    let (report, outcomes) = working.flush_with_outcomes(ws, store, now_unix_secs(), force_all);

    {
        let _lock = acquire_data_dir_lock(store.root())?;
        let latest = OfflineQueue::load_from_dir(store.root());
        // Preserve any brand-new ops added concurrently while network replay was in flight.
        for concurrent in latest.ops {
            if !snapshot_ids.contains(&concurrent.id) {
                working.ops.push(concurrent);
            }
        }
        working.save_to_dir(store.root())?;
    }
    Ok((report, outcomes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datetime::{CivilDate, CivilTime};
    use crate::model::{AccountProvider, COLOR_BLUE, CalendarAccount, CalendarSource};

    fn sample_ev(uid: &str, title: &str, remote_href: &str) -> CalendarEvent {
        let day = CivilDate::new(2026, 12, 31).unwrap();
        let mut ev = CalendarEvent::new(
            "cal-remote",
            title,
            day,
            CivilTime::new(10, 0).unwrap(),
            day,
            CivilTime::new(11, 0).unwrap(),
        )
        .unwrap();
        ev.uid = uid.to_string();
        ev.remote_href = remote_href.to_string();
        ev
    }

    #[test]
    fn enqueue_coalesces_upserts_and_cancels_unsynced_deletes() {
        let mut q = OfflineQueue::default();
        q.enqueue(
            "acc-1",
            OfflineOpKind::UpsertEvent {
                event: Box::new(sample_ev("ev-1", "Draft v1", "")),
            },
            Some("network down".into()),
            1000,
        );
        q.enqueue(
            "acc-1",
            OfflineOpKind::UpsertEvent {
                event: Box::new(sample_ev("ev-1", "Draft v2", "")),
            },
            Some("still down".into()),
            1005,
        );
        assert_eq!(q.pending_count(), 1);
        match &q.ops[0].op {
            OfflineOpKind::UpsertEvent { event } => assert_eq!(event.title, "Draft v2"),
            other => panic!("unexpected op: {other:?}"),
        }

        // Deleting a never-synced queued create cancels both out cleanly
        q.enqueue(
            "acc-1",
            OfflineOpKind::DeleteEvent {
                event: Box::new(sample_ev("ev-1", "Draft v2", "")),
            },
            None,
            1010,
        );
        assert_eq!(q.pending_count(), 0);

        // Deleting an already-remote event stays queued
        q.enqueue(
            "acc-1",
            OfflineOpKind::DeleteEvent {
                event: Box::new(sample_ev("ev-2", "Remote", "/cal/ev-2.ics")),
            },
            Some("offline".into()),
            1015,
        );
        assert_eq!(q.pending_count(), 1);

        // Delete -> Upsert (offline delete + Undo) coalesces back to Upsert preserving remote_href
        q.enqueue(
            "acc-1",
            OfflineOpKind::UpsertEvent {
                event: Box::new(sample_ev("ev-2", "Restored", "")),
            },
            Some("offline".into()),
            1018,
        );
        assert_eq!(q.pending_count(), 1);
        match &q.ops[0].op {
            OfflineOpKind::UpsertEvent { event } => {
                assert_eq!(event.title, "Restored");
                assert_eq!(event.remote_href, "/cal/ev-2.ics");
            }
            other => panic!("expected UpsertEvent after Delete->Upsert, got {other:?}"),
        }

        // Move(cal A -> cal B) -> Upsert(cal B) -> Delete(cal B) must delete original on cal A!
        let mut orig_a = sample_ev("ev-3", "On A", "/cal-a/ev-3.ics");
        orig_a.calendar_id = "cal-a".into();
        let mut moved_b = orig_a.clone();
        moved_b.calendar_id = "cal-b".into();
        let mut edited_b = moved_b.clone();
        edited_b.title = "Edited on B".into();
        q.enqueue(
            "acc-1",
            OfflineOpKind::MoveEvent {
                previous: Box::new(orig_a.clone()),
                updated: Box::new(moved_b),
            },
            None,
            1020,
        );
        q.enqueue(
            "acc-1",
            OfflineOpKind::UpsertEvent {
                event: Box::new(edited_b.clone()),
            },
            None,
            1022,
        );
        assert!(q.ops.iter().any(|m| matches!(
            &m.op,
            OfflineOpKind::MoveEvent { updated, .. } if updated.uid == "ev-3" && updated.title == "Edited on B"
        )));
        q.enqueue(
            "acc-1",
            OfflineOpKind::DeleteEvent {
                event: Box::new(edited_b),
            },
            None,
            1025,
        );
        assert!(q.ops.iter().any(|m| matches!(
            &m.op,
            OfflineOpKind::DeleteEvent { event } if event.uid == "ev-3" && event.calendar_id == "cal-a"
        )));
    }

    #[test]
    fn queue_persists_with_0600_and_backoff_caps_cleanly() {
        let dir = std::env::temp_dir().join("renku_cal_offline_queue_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut q = OfflineQueue::default();
        q.enqueue(
            "acc-ic",
            OfflineOpKind::UpsertEvent {
                event: Box::new(sample_ev("ev-p", "Offline Event", "")),
            },
            Some("timeout".into()),
            5000,
        );
        q.save_to_dir(&dir).unwrap();
        let loaded = OfflineQueue::load_from_dir(&dir);
        assert_eq!(loaded.pending_count(), 1);
        assert_eq!(backoff_secs(1), 15);
        assert_eq!(backoff_secs(2), 30);
        assert_eq!(backoff_secs(3), 60);
        assert_eq!(backoff_secs(20), 600);

        // Clearing queue removes file on disk
        let mut empty = OfflineQueue::default();
        empty.remove_account("acc-ic");
        empty.save_to_dir(&dir).unwrap();
        assert!(!dir.join(QUEUE_FILE).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_replays_local_noop_and_defers_future_retries() {
        let dir = std::env::temp_dir().join("renku_cal_offline_flush_test");
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(dir.clone());
        let mut ws = CalendarWorkspace::new_default();
        ws.accounts.push(CalendarAccount {
            id: "acc-local-2".into(),
            provider: AccountProvider::Local,
            display_name: "Local 2".into(),
            username: String::new(),
            server_url: String::new(),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        ws.calendars.push(CalendarSource {
            id: "cal-remote".into(),
            account_id: "acc-local-2".into(),
            name: "Work".into(),
            color_rgb: COLOR_BLUE,
            visible: true,
            remote_href: String::new(),
            sync_token: String::new(),
            read_only: false,
        });

        let mut q = OfflineQueue::default();
        q.enqueue(
            "acc-local-2",
            OfflineOpKind::UpsertEvent {
                event: Box::new(sample_ev("ev-ok", "Queued", "")),
            },
            Some("offline".into()),
            1000,
        );
        // Deferred before backoff window
        let r1 = q.flush(&mut ws, &store, 1005, false);
        assert_eq!(r1.deferred, 1);
        assert_eq!(q.pending_count(), 1);
        // Replayed when due
        let r2 = q.flush(&mut ws, &store, 1020, false);
        assert_eq!(r2.succeeded, 1);
        assert_eq!(q.pending_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
