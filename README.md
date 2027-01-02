# RenkuCalendar & RenkuTasks

[![CI](https://github.com/ltouati/RenkuCalendar/actions/workflows/ci.yml/badge.svg)](https://github.com/ltouati/RenkuCalendar/actions/workflows/ci.yml)

Native Calendar and Tasks apps for RenkuOS that work offline first and sync cleanly with Google Calendar, Apple iCloud, CalDAV servers, and `.ics` feeds.

![Calendar — Week View (Light)](docs/screenshots/calendar-week-light.png)

| Calendar — Week (Dark, French) | Calendar — Month (Light) |
| :---: | :---: |
| ![Calendar Week Dark FR](docs/screenshots/calendar-week-dark-fr.png) | ![Calendar Month Light](docs/screenshots/calendar-month-light.png) |

| Tasks — Today (Light) | Tasks — Today (Dark, French) |
| :---: | :---: |
| ![Tasks Today Light](docs/screenshots/tasks-today-light.png) | ![Tasks Today Dark FR](docs/screenshots/tasks-today-dark-fr.png) |

## What It Does

- **Four Calendar views with direct manipulation:** Switch between **Day**, **Week**, **Month**, and **Year** views; drag on the grid to create, move, or resize events in 15-minute steps; undo/redo (`Alt+Z` / `Alt+Shift+Z`); and read long all-day event titles cleanly with ellipsis truncation.
- **Rich event editor, RSVPs & one-click meetings:** Inline date, time, and DST-aware IANA timezone pickers; daily/weekly/monthly/yearly recurrence (**This Event Only** or **All Events**); at-a-glance **Accepted / Maybe / Declined / Awaiting** badges; automatic **Join Meeting** links (Meet, Zoom, Teams, Jitsi, Webex); and `.ics` invite preview & import.
- **Companion Tasks app (`apps/Tasks`):** 2×2 smart cards (**Today**, **Scheduled**, **All**, **Flagged**), custom color-coded lists, quick-add bar, due dates & alerts, priorities, interactive subtasks, and optional display/linking of dated tasks directly inside Calendar.
- **Offline-first sync across 4 providers:** Sync **Google Calendar**, **Apple iCloud**, **CalDAV** (events + tasks), and read-only **ICS / `webcal://`** feeds with an automatic offline write queue; optional custom Google OAuth fields stay tucked behind a collapsible **Advanced** toggle.
- **Deep RenkuOS desktop integration:** Native desktop reminders (`VALARM`), Control Center **"Up Next"** widget, **RenkuSpotLight** search & quick `task <title>` capture, and encrypted credential storage in **RenkuPasswords**.
- **Native look, 5 languages & 0 Hz idle efficiency:** Automatically detects your RenkuOS language (**English, French, German, Spanish, Japanese**), adapts live to Light/Dark themes and HiDPI font sizes, and uses blinking text carets that disarm to **0 Hz** when unfocused.

## Quick Start

Install on RenkuOS (`x86_64`) from [GitHub Releases](https://github.com/ltouati/RenkuCalendar/releases):

```bash
pkgman install -y renku_calendar-<version>-1-x86_64.hpkg
```

*(Or run `renku-auto-update --only calendar` if you use RenkuOS Auto Update.)*

Open **Calendar** or **Tasks** from Deskbar **Applications → Calendar** / **Applications → Tasks**, or launch `renku-calendar` / `renku-tasks` from Terminal.

### Connect Your Accounts

Open **Accounts → Add Account…** (`Alt+A`) and pick your provider:

![Add Account Modal](docs/screenshots/calendar-add-account.png)

| Provider | How to Connect |
| :--- | :--- |
| **Google Calendar** | Click **Sign in with Google**; your browser signs in and returns automatically. Expand **Advanced** only if using custom OAuth credentials. |
| **Apple iCloud** | Generate an App-Specific Password at [account.apple.com](https://account.apple.com) (`xxxx-xxxx-xxxx-xxxx`), enter your Apple Account email and password, and click **Connect Account**. |
| **CalDAV Server** | Enter your server `https://…` URL, username, and password; optionally check **Also sync Tasks**. |
| **ICS Subscription** | Paste any `https://` or `webcal://` `.ics` feed URL (read-only). |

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

<details>
<summary><strong>Command-Line Options</strong></summary>

Both apps install CLI commands at `/boot/system/bin/renku-calendar` and `/boot/system/bin/renku-tasks` (secrets are passed via `*-env` variables, never raw argv flags):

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

GUI launch flags: `--data-dir <DIR>`, `--demo`, `--date <YYYY-MM-DD>`, `--dark` / `--light`, `--locale <en|fr|de|es|ja>`, and `--view <day|week|month|year>` (Calendar). Passing a `.ics` file path opens the Import Preview modal directly.

</details>

<details>
<summary><strong>Building from Source &amp; Custom Google OAuth Credentials</strong></summary>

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

Official releases bundle Google OAuth credentials. For self-built binaries, create a Desktop OAuth client in Google Cloud Console (Google Calendar API enabled) and either enter it under **Add Account → Google Calendar → Advanced**, set `GOOGLE_CLIENT_ID` / `GOOGLE_CLIENT_SECRET`, or place a `0600` file at `/boot/home/config/settings/RenkuCalendar/google_oauth.json`:

```json
{
  "client_id": "YOUR_CLIENT_ID.apps.googleusercontent.com",
  "client_secret": "GOCSPX-YOUR_CLIENT_SECRET"
}
```

</details>

<details>
<summary><strong>Architecture &amp; Privacy/Security</strong></summary>

- **Workspace Crates:**
  - `crates/renku-calendar-core/` — Civil date/time, TZif v2 timezones, RFC 5545 `RRULE`/`EXDATE`/`.ics` codec, local store, offline write queue, Google/iCloud/CalDAV/ICS sync engine, `VALARM` reminders, `RenkuPasswords` IPC client, and `.catkeys` i18n.
  - `crates/renku-calendar-app/` — GPUI **Calendar** (`apps/Calendar`) and `renku-calendar` CLI.
  - `crates/renku-tasks-app/` — GPUI **Tasks** (`apps/Tasks`) and `renku-tasks` CLI.
  - `crates/renku-calendar-cc-widget/` — Control Center **Up Next** widget (`renku-calendar-widget`).
  - `crates/renku-calendar-spotlight/` — **RenkuSpotLight** plugin (`renku-calendar-plugin`).
- **Security Hardening:** `#![forbid(unsafe_code)]`, pure-Rust TLS (`rustls` + WebPKI roots), `Zeroizing` in-memory secrets, `0600` private storage, `O_NOFOLLOW | O_NONBLOCK` atomic file I/O, and fail-closed `RenkuPasswords` vault storage (never silently downgrading to plaintext).

</details>

## License

MIT — see [LICENSE](LICENSE).
