# RenkuCalendar & RenkuTasks

Native BeOS-style **Calendar** (`apps/Calendar`) and **Tasks** (`apps/Tasks`) desktop applications for **RenkuOS / Haiku**, built in pure Rust (`#![forbid(unsafe_code)]`) on `renku-gpui`.

## Features

### Calendar (`apps/Calendar`, `bin/renku-calendar`)
- **Day, Week, Month & Year Views** with mini-month navigator, all-day event strip, red current-time indicator, and right event inspector.
- **Account Sync Providers (`Accounts → Add Account…` / `+ Add Account…`):**
  - **On This Computer** — offline-first RFC 5545 `.ics` storage with atomic `0600` writes.
  - **Google Calendar (Google Agenda)** — OAuth 2.0 PKCE + Google Calendar REST API v3.
  - **Apple iCloud Calendar** — pre-configured `https://caldav.icloud.com/` CalDAV with app-specific password (`PROPFIND` / `REPORT` / `PUT`).
  - **Generic CalDAV** — Nextcloud, Fastmail, Radicale, Baïkal, or any HTTPS CalDAV server with optional `VTODO` sync.
  - **ICS / `webcal://` Subscriptions** — read-only RFC 5545 calendar feeds plus local `.ics` import/export.
- **Recurrence (`RRULE`) & Alerts (`VALARM`)** with bounded expansion.
- **Bidirectional Linking** to companion tasks in **Tasks**.

### Tasks (`apps/Tasks`, `bin/renku-tasks`)
- **2×2 Smart Summary Cards** (`Today`, `Scheduled`, `All`, `Flagged`) + color-coded `LISTS` + `Completed`.
- **Subtasks**, priorities (`Low / Med / High`), due date & time, `COMPLETED TODAY` section, and pinned `+ Add a task…` quick-add bar.
- **Shared RFC 5545 `VTODO` Storage & CalDAV Sync** with Calendar, plus linked Calendar Event chips.

### Integration & Craft
- **5-Locale Localization** (`en`, `fr`, `de`, `es`, `ja` `.catkeys`) and Light/Dark Haiku theme support.
- **SpotLight Plugin** (`renku-calendar-plugin`) for instant search and `task <title>` quick-add.
- **Zero `unsafe`**, zero `Arc<Mutex<...>>`, HTTPS-only remote transport via `rustls` + Mozilla WebPKI roots, and `0600` isolated credentials storage.
