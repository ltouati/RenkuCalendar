// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Bounded Undo / Redo history stack for Calendar mutations (create, edit,
//! drag-move, resize, delete, and single-occurrence recurring detaches).

use renku_calendar_core::model::CalendarEvent;

const MAX_HISTORY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryEntry {
    CreateEvent {
        event: Box<CalendarEvent>,
    },
    UpdateEvent {
        before: Box<CalendarEvent>,
        after: Box<CalendarEvent>,
    },
    DeleteEvent {
        event: Box<CalendarEvent>,
    },
    DetachOccurrence {
        parent_before: Box<CalendarEvent>,
        parent_after: Box<CalendarEvent>,
        override_event: Box<CalendarEvent>,
    },
}

impl HistoryEntry {
    pub fn create(event: CalendarEvent) -> Self {
        Self::CreateEvent {
            event: Box::new(event),
        }
    }

    pub fn update(before: CalendarEvent, after: CalendarEvent) -> Self {
        Self::UpdateEvent {
            before: Box::new(before),
            after: Box::new(after),
        }
    }

    pub fn delete(event: CalendarEvent) -> Self {
        Self::DeleteEvent {
            event: Box::new(event),
        }
    }

    pub fn detach(
        parent_before: CalendarEvent,
        parent_after: CalendarEvent,
        override_event: CalendarEvent,
    ) -> Self {
        Self::DetachOccurrence {
            parent_before: Box::new(parent_before),
            parent_after: Box::new(parent_after),
            override_event: Box::new(override_event),
        }
    }
}

#[derive(Debug, Default)]
pub struct UndoStack {
    undo: Vec<HistoryEntry>,
    redo: Vec<HistoryEntry>,
}

impl UndoStack {
    pub fn push(&mut self, entry: HistoryEntry) {
        self.redo.clear();
        if self.undo.len() >= MAX_HISTORY {
            self.undo.remove(0);
        }
        self.undo.push(entry);
    }

    pub fn pop_undo(&mut self) -> Option<HistoryEntry> {
        let entry = self.undo.pop()?;
        if self.redo.len() >= MAX_HISTORY {
            self.redo.remove(0);
        }
        self.redo.push(entry.clone());
        Some(entry)
    }

    pub fn pop_redo(&mut self) -> Option<HistoryEntry> {
        let entry = self.redo.pop()?;
        if self.undo.len() >= MAX_HISTORY {
            self.undo.remove(0);
        }
        self.undo.push(entry.clone());
        Some(entry)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// Updates `remote_href` and `etag` across queued history snapshots for `uid` after an async
    /// remote create/update finishes so a subsequent Undo/Redo targets the live remote resource.
    pub fn update_remote_metadata(&mut self, uid: &str, remote_href: &str, etag: &str) {
        let patch = |ev: &mut CalendarEvent| {
            if ev.uid == uid {
                if !remote_href.is_empty() {
                    ev.remote_href = remote_href.to_string();
                }
                if !etag.is_empty() {
                    ev.etag = etag.to_string();
                }
            }
        };
        for entry in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            match entry {
                HistoryEntry::CreateEvent { event } | HistoryEntry::DeleteEvent { event } => {
                    patch(event);
                }
                HistoryEntry::UpdateEvent { before, after } => {
                    patch(before);
                    patch(after);
                }
                HistoryEntry::DetachOccurrence {
                    parent_before,
                    parent_after,
                    override_event,
                } => {
                    patch(parent_before);
                    patch(parent_after);
                    patch(override_event);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use renku_calendar_core::datetime::{CivilDate, CivilTime};

    fn ev(title: &str) -> CalendarEvent {
        let d = CivilDate::new(2026, 12, 31).unwrap();
        CalendarEvent::new(
            "cal-personal",
            title,
            d,
            CivilTime::new(10, 0).unwrap(),
            d,
            CivilTime::new(11, 0).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn undo_redo_stack_tracks_mutations_and_clears_redo_on_new_push() {
        let mut stack = UndoStack::default();
        assert!(!stack.can_undo());
        assert!(!stack.can_redo());

        let e1 = ev("First");
        let e2 = ev("Second");
        stack.push(HistoryEntry::create(e1.clone()));
        stack.push(HistoryEntry::update(e1.clone(), e2.clone()));
        assert!(stack.can_undo());

        let u1 = stack.pop_undo().unwrap();
        assert_eq!(u1, HistoryEntry::update(e1.clone(), e2.clone()));
        assert!(stack.can_redo());

        let r1 = stack.pop_redo().unwrap();
        assert_eq!(r1, HistoryEntry::update(e1, e2));
        assert!(!stack.can_redo());

        // New mutation clears redo branch
        let _ = stack.pop_undo();
        assert!(stack.can_redo());
        stack.push(HistoryEntry::delete(ev("Third")));
        assert!(!stack.can_redo());
    }
}
