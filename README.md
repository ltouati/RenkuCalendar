# RenkuCalendar & RenkuTasks

[![CI](https://github.com/ltouati/RenkuCalendar/actions/workflows/ci.yml/badge.svg)](https://github.com/ltouati/RenkuCalendar/actions/workflows/ci.yml)

Native BeOS-style **Calendar** (`apps/Calendar`) and **Tasks** (`apps/Tasks`) suite for **RenkuOS / Haiku** — offline-first, pure Rust on **GPUI**, with live sync for **Google Calendar**, **Apple iCloud**, **CalDAV**, and **ICS subscriptions**, plus native desktop reminders, **Control Center "Up Next"**, **SpotLight** search, and encrypted **RenkuPasswords** vault storage.

---

## Install on RenkuOS (`x86_64`)

```bash
renku-auto-update --only calendar
```

Or download a release from [GitHub Releases](https://github.com/ltouati/RenkuCalendar/releases) and install with `pkgman install -y renku_calendar-<version>-1-x86_64.hpkg`.

---

## Screenshots

| Calendar — Week (Light, EN) | Calendar — Week (Dark, FR) |
| :---: | :---: |
| [![Calendar Week Light EN](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_week_light_en.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_week_light_en.png) | [![Calendar Week Dark FR](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_week_dark_fr.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_week_dark_fr.png) |

| Calendar — Month (Light, EN) | Add Account (Google / iCloud / CalDAV / ICS) |
| :---: | :---: |
| [![Calendar Month Light EN](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_month_light_en.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_month_light_en.png) | [![Add Account Modal](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_modal_add_account.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_modal_add_account.png) |

| Tasks — Today (Light, EN) | Tasks — Today (Dark, FR) |
| :---: | :---: |
| [![Tasks Today Light EN](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/tasks_today_light_en.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/tasks_today_light_en.png) | [![Tasks Today Dark FR](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/tasks_today_dark_fr.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/tasks_today_dark_fr.png) |

---

## What You Can Do

### Calendar (`apps/Calendar`)

- **Four Views, Instant Navigation:** Switch between **Day**, **Week**, **Month**, and **Year** views with a mini-month sidebar, all-day strip, red current-time line, and global live **Search**.
- **Direct Manipulation:**
  - **Drag to create:** Press and drag up or down on any empty Day/Week slot to schedule a timed event.
  - **Drag to reschedule & resize:** Drag timed, all-day, or month events to a new time or day (including onto the mini-calendar), or drag the bottom edge to resize in 15-minute steps.
  - **Undo / Redo (`Alt+Z` / `Alt+Shift+Z`):** Undo or redo creates, edits, moves, resizes, RSVPs, deletes, and single-occurrence splits — synced back to your remote calendar.
- **Rich Event Editor:**
  - **Inline pickers:** Visual date picker, multi-day end dates, quick hour/minute time picker, and full IANA **Timezone** picker (DST-aware conversions across timezones).
  - **Recurring events:** Daily, Weekly, Monthly, and Yearly rules; editing or deleting a recurring event lets you choose **This Event Only** or **All Events**.
  - **Participants & RSVP:** Add or remove participants by email (with inline validation and automatic full-name deduplication). Respond with **Accept**, **Maybe**, or **Decline** directly in the Inspector across Local, Google, iCloud, and CalDAV.
  - **At-a-glance RSVP states:**
    - **Accepted** — solid tinted card + emerald badge.
    - **Maybe** — warm amber tint + amber `?` badge.
    - **Declined** — hollow card, strikethrough title, crimson `×` badge, hides **Join Meeting**, and silences reminders & Control Center "Up Next".
    - **Awaiting Reply** — hollow card with crisp calendar outline + `?` badge.
  - **One-Click Join Meeting:** Automatically detects Google Meet, Zoom, Teams, Jitsi, and Webex links and surfaces a green **Join Meeting** button.
- **Tasks Right on Your Schedule:** Toggle **Show Tasks** in the sidebar to view and check off dated tasks inside Week, Day, and Month grids, or link any task bidirectionally to an event.
- **Manage Accounts & Local Calendars:** Create, rename, recolor, and delete local calendars from the sidebar (`+` / `…`), or reconnect and remove synced accounts in **Accounts → Manage Accounts…**.
- **`.ics` Invites:** Double-click or open any `.ics` file to preview its events and choose a destination calendar before importing.

### Tasks (`apps/Tasks`)

- **2×2 Smart Cards:** One-click filters for **Today**, **Scheduled**, **All**, and **Flagged**, plus custom color-coded **Lists** and **Completed** history.
- **Fast Capture & Subtasks:** Pinned `+ Add a task…` quick-add bar, due date & time, alert lead time, priority (`Low` / `Medium` / `High`), interactive **Subtasks**, delete confirmation warnings, and bidirectional links to Calendar events.

### Desktop & Sync Integration

- **Four Sync Providers + Offline Queue:** Sync **Google Calendar**, **Apple iCloud**, **CalDAV** (Nextcloud, Fastmail, Radicale, Baïkal — events + tasks), and read-only **ICS / `webcal://`** feeds. Edits made offline are queued automatically and replayed when you reconnect; remote edits and deletions sync cleanly via incremental deltas.
- **Native Reminders (`VALARM`):** Background reminder service posts native RenkuOS notifications for upcoming events and due tasks, deduplicates alerts, re-arms automatically when rescheduled, and stays silent for completed tasks or declined events.
- **Control Center "Up Next" Widget:** Shows your next imminent meeting (with one-click **Join Meeting**) or upcoming events and tasks directly in RenkuShell's Control Center.
- **RenkuSpotLight Search:** Find upcoming recurring events and open tasks from SpotLight, or type `task <title>` to capture a task instantly.
- **Encrypted Credentials (`RenkuPasswords`):** All account passwords and OAuth tokens are stored inside your encrypted **Passwords** vault (prompting on demand to unlock when needed, never silently downgrading to plaintext).
- **Native Theme & 5 Languages:** Live Light/Dark theme switching, HiDPI scaling, and full localization in **English, French, German, Spanish, and Japanese**.

---

## Connect Your Accounts

Open **Accounts → Add Account…** (`Alt+A`) and pick your provider:

| Provider | How to Connect |
| :--- | :--- |
| **Google Calendar** | Select **Google Calendar** and click **Sign in with Google**. Your browser opens Google's sign-in screen and returns to Calendar automatically. |
| **Apple iCloud** | 1. Go to [account.apple.com](https://account.apple.com) → **Sign-In and Security → App-Specific Passwords** and generate a password (`xxxx-xxxx-xxxx-xxxx`).<br>2. Select **Apple iCloud Calendar**, enter your Apple Account email and App-Specific Password, and click **Connect Account**. *(Do not use your main Apple password.)* |
| **CalDAV Server** | Select **CalDAV Server**, enter your server `https://…` URL, username, and password, and optionally check **Also sync Tasks (VTODO)**. |
| **ICS Subscription** | Select **ICS Subscription** and paste any `https://` or `webcal://` `.ics` feed URL (read-only). |

<details>
<summary><strong>Self-built binaries: using your own Google Cloud OAuth credentials</strong></summary>

Official GitHub Releases include built-in OAuth credentials so **Sign in with Google** works out of the box. If you compile from source without them:

1. In **Google Cloud Console**, enable the **Google Calendar API** and create an **OAuth client ID** of type **Desktop app**.
2. Provide `client_id` and `client_secret` via either:
   - Environment variables `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`, or
   - `/boot/home/config/settings/RenkuCalendar/google_oauth.json` (`chmod 600`):
     ```json
     {
       "client_id": "YOUR_CLIENT_ID.apps.googleusercontent.com",
       "client_secret": "GOCSPX-YOUR_CLIENT_SECRET"
     }
     ```
     *(Add `"scope": "https://www.googleapis.com/auth/calendar.readonly"` to restrict access to read-only.)*

</details>

---

## Keyboard Shortcuts

All `Alt+` shortcuts also accept `Ctrl` or `Cmd`.

| Action | Calendar | Tasks |
| :--- | :--- | :--- |
| New Event / New Task | `Alt+N` | `Alt+N` |
| New List | — | `Alt+L` |
| Edit Selected / Delete Selected | `Alt+E` / `Delete` | `Alt+E` / `Delete` |
| Undo / Redo | `Alt+Z` / `Alt+Shift+Z` | — |
| Copy Title | `Alt+C` | `Alt+C` |
| Switch Views / Smart Lists | `Alt+1`–`4` (Day/Week/Month/Year) | `Alt+1`–`5` (Today/Scheduled/All/Flagged/Completed) |
| Mark Complete / Toggle Flag | — | `Alt+D` / `Alt+G` |
| Jump to Today / Prev / Next | `Alt+T` / `Left` / `Right` | — |
| Search | `Alt+F` | `Alt+F` |
| Add Account / Sync All Now | `Alt+A` / `Alt+R` | — |
| Dismiss Modal or Search / Quit | `Esc` / `Alt+Q` | `Esc` / `Alt+Q` |

---

## CLI, Building & Architecture

<details>
<summary><strong>CLI commands (<code>renku-calendar</code> &amp; <code>renku-tasks</code>)</strong></summary>

Both apps install CLI symlinks at `/boot/system/bin/renku-calendar` and `/boot/system/bin/renku-tasks` (passwords/secrets must always be passed via `*-env` variables, never raw argv flags):

```bash
# Calendar
renku-calendar list --from 2026-12-01 --to 2026-12-31 --json
renku-calendar add --title "Release Review" --date 2026-12-30 --start 10:00 --end 11:00 --alert 15 --rrule "FREQ=WEEKLY;COUNT=4"
renku-calendar edit --uid <EVENT_UID> --title "Updated Review" --start 11:00 --end 12:00
renku-calendar move --uid <EVENT_UID> --date 2026-12-31 --calendar <TARGET_CAL_ID>
renku-calendar delete --uid <EVENT_UID>
renku-calendar import-ics --file ~/Downloads/team.ics
renku-calendar export-ics --file ~/Desktop/backup.ics
renku-calendar sync --json
renku-calendar check-reminders --json
renku-calendar reminder-daemon --interval-secs 30
renku-calendar migrate-secrets

# Tasks
renku-tasks list --filter today --json
renku-tasks add --title "Verify CalDAV sync" --due 2026-12-30 --time 14:00 --alert 15 --priority high --flagged --subtask "Test Nextcloud"
renku-tasks done --uid <TASK_UID>
renku-tasks add-list --name "Release"
```

Shared GUI launch flags: `--data-dir <DIR>`, `--demo`, `--date <YYYY-MM-DD>`, `--dark` / `--light`, `--locale <en|fr|de|es|ja>`, and `--view <day|week|month|year>` (Calendar). Passing a `.ics` path opens the Import Preview modal directly.

</details>

<details>
<summary><strong>Building, testing &amp; packaging from source</strong></summary>

```bash
# Host unit, integration & headless GPUI tests + Clippy
cargo test --locked --workspace --target x86_64-unknown-linux-gnu
cargo clippy --locked --workspace --target x86_64-unknown-linux-gnu --all-targets -- -D warnings

# Cross-compile & package .hpkg for RenkuOS x86_64
HAIKU_SYSROOT=/path/to/cross-tools-x86_64/sysroot \
  CARGO_TARGET_X86_64_UNKNOWN_HAIKU_RUSTFLAGS="--cfg vulkan" \
  cargo build --locked -Z build-std=std,panic_unwind --release --workspace --target x86_64-unknown-haiku

VERSION=0.1.0~dev1 bash scripts/build-hpkg.sh
```

CI runs host tests, Clippy `-D warnings`, 5-locale `.catkeys` validation, SPDX/safety checks, `x86_64-unknown-haiku` cross-compilation, and a 15-case live QEMU E2E suite ([tests/e2e/run-e2e.sh](tests/e2e/run-e2e.sh)) before publishing each `.hpkg` release.

</details>

<details>
<summary><strong>Architecture &amp; security hardening</strong></summary>

- **Safety & Transport:** `#![forbid(unsafe_code)]`, zero `Arc<Mutex<...>>`, pure-Rust TLS (`rustls` + WebPKI roots, zero OpenSSL), `Zeroizing` secrets, `0600` private storage, `O_NOFOLLOW | O_NONBLOCK` atomic file I/O, and fail-closed `RenkuPasswords` IPC vault integration.
- **Workspace Crates:**
  - `crates/renku-calendar-core/` — Civil date/time, TZif v2 timezones, RFC 5545 `RRULE`/`EXDATE`/`.ics` parser & serializer, domain-scoped store, offline write queue, Google/iCloud/CalDAV/ICS incremental sync engine, `VALARM` reminders, `RenkuPasswords` client, and `.catkeys` i18n.
  - `crates/renku-calendar-app/` — GPUI **Calendar** (`apps/Calendar`) & `renku-calendar` CLI.
  - `crates/renku-tasks-app/` — GPUI **Tasks** (`apps/Tasks`) & `renku-tasks` CLI.
  - `crates/renku-calendar-cc-widget/` — RenkuShell Control Center **Up Next** widget (`renku-calendar-widget`).
  - `crates/renku-calendar-spotlight/` — **RenkuSpotLight** plugin (`renku-calendar-plugin`).
  - `data/catalogs/`, `packaging/`, `scripts/`, `tests/e2e/` — 5-locale `.catkeys`, HVIF `.rdef` resources, `.hpkg` packaging, and QEMU E2E suite.

</details>

## License

MIT — see [LICENSE](LICENSE).
