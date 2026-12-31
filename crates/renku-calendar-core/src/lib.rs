// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

#![forbid(unsafe_code)]

//! Shared core library for RenkuOS **Calendar** (`apps/Calendar`) and **Tasks**
//! (`apps/Tasks`):
//! - Pure-Rust civil date/time and RFC 5545 `RRULE` recurrence expansion
//! - RFC 5545 iCalendar (`VEVENT` + `VTODO`) parser and serializer
//! - Hardened local storage (`0o700`/`0o600`, `O_NOFOLLOW`, atomic writes)
//! - Account & sync engine supporting **On This Computer**, **Google Calendar**
//!   (OAuth 2.0 PKCE + Calendar REST v3), **Apple iCloud Calendar** (CalDAV),
//!   and generic **CalDAV** servers (Nextcloud, Fastmail, Radicale, Baïkal)
//! - 5-locale `.catkeys` localization (`en`, `fr`, `de`, `es`, `ja`)

pub mod datetime;
pub mod fs_util;
pub mod google_calendar;
pub mod i18n;
pub mod icloud_calendar;
pub mod ics;
pub mod keychain;
pub mod model;
pub mod offline_queue;
pub mod reminders;
pub mod rrule;
pub mod secret;
pub mod store;
pub mod sync;
pub mod tz;
pub mod ui_common;
