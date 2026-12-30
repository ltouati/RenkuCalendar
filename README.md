# RenkuCalendar & RenkuTasks (`Calendar` / `Tasks`)

[![CI](https://github.com/ltouati/RenkuCalendar/actions/workflows/ci.yml/badge.svg)](https://github.com/ltouati/RenkuCalendar/actions/workflows/ci.yml)

Native BeOS-style **Calendar** (`apps/Calendar`) and **Tasks** (`apps/Tasks`) desktop suite for **RenkuOS / Haiku**, built in pure Rust (`#![forbid(unsafe_code)]`, zero `Arc<Mutex<...>>`) on **GPUI** (`renku-gpui`).

Designed for offline-first RFC 5545 (`.ics`) reliability with direct sync for **Google Calendar (Google Agenda)**, **Apple iCloud Calendar**, **CalDAV** (`VEVENT` + `VTODO`), and **ICS / `webcal://` subscriptions**, plus cross-app event/task linking, **RenkuSpotLight** integration, and 5-locale `.catkeys` localization.

## Screenshots

| Calendar — Week View (Light, EN) | Calendar — Week View (Dark, FR) |
| :---: | :---: |
| [![Calendar Week Light EN](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_week_light_en.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_week_light_en.png) | [![Calendar Week Dark FR](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_week_dark_fr.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_week_dark_fr.png) |

| Calendar — Month View (Light, EN) | Add Account Modal (Google / iCloud / CalDAV / ICS) |
| :---: | :---: |
| [![Calendar Month Light EN](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_month_light_en.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_month_light_en.png) | [![Add Account Modal](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/calendar_modal_add_account.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/calendar_modal_add_account.png) |

| Tasks — Today View (Light, EN) | Tasks — Today View (Dark, FR) |
| :---: | :---: |
| [![Tasks Today Light EN](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/tasks_today_light_en.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/tasks_today_light_en.png) | [![Tasks Today Dark FR](https://raw.githubusercontent.com/ltouati/RenkuCalendar/e2e-screenshots/screenshots/tasks_today_dark_fr.png)](https://github.com/ltouati/RenkuCalendar/blob/e2e-screenshots/screenshots/tasks_today_dark_fr.png) |

## Features

### Calendar (`apps/Calendar`, `bin/renku-calendar`)
- **Day, Week, Month & Year Views:** Interactive mini-month navigator, all-day event strip, red current-time indicator, color-coded BeOS event cards, and right event inspector with right-click context menus.
- **Sync Providers (`Accounts → Add Account…` / `+ Add Account…`):**
  - **On This Computer** — offline-first local storage with domain-scoped atomic writes so Calendar and Tasks never overwrite each other.
  - **Google Calendar (Google Agenda)** — OAuth 2.0 Desktop loopback (`127.0.0.1:<ephemeral>`) + PKCE SHA-256 (`reqwest` + pure-Rust `rustls`, zero OpenSSL) and full **Google Calendar API v3** sync, creation, editing, moving, and deletion, with automatic token refresh on expiry or HTTP `401 Unauthorized`.
  - **Apple iCloud Calendar** — pre-configured `https://caldav.icloud.com/` with app-specific password and sharded `pNN-caldav.icloud.com` discovery (`PROPFIND` / `REPORT` / `PUT` / `DELETE`).
  - **Generic CalDAV** — Nextcloud, Fastmail, Radicale, Baïkal, or any HTTPS CalDAV server with optional `VTODO` task sync.
  - **ICS / `webcal://` Subscriptions** — read-only RFC 5545 feeds plus local `.ics` import and export.
- **Unified Event Model Across All Calendars:** Create, edit, drag-and-drop reschedule, resize, move across calendars (`Local ↔ Google ↔ iCloud ↔ CalDAV`), and delete events uniformly from the same UI & CLI, with automatic push-back to the remote provider.

### Google Calendar OAuth 2.0 Setup (Desktop App Credentials)

To sign in with a real Google account on RenkuOS / Haiku:

1. Open **Google Cloud Console → APIs & Services → Enabled APIs & Services** and enable the **Google Calendar API**.
2. Go to **APIs & Services → Credentials → Create Credentials → OAuth client ID** and choose **Application type: Desktop app**.
3. Copy the generated **`client_id`** and **`client_secret`** and place them in one of three places:
   - **Recommended (`google_oauth.json`, `chmod 600`):** create `/boot/home/config/settings/RenkuCalendar/google_oauth.json` (or `<data-dir>/google_oauth.json`):
     ```json
     {
       "client_id": "YOUR_CLIENT_ID.apps.googleusercontent.com",
       "client_secret": "GOCSPX-YOUR_CLIENT_SECRET"
     }
     ```
     (Optional: add `"scope": "https://www.googleapis.com/auth/calendar.readonly"` to restrict access to read-only; by default `https://www.googleapis.com/auth/calendar` is requested so creating, editing, moving, and deleting events sync back to Google.)
   - **Environment variables:** export `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`.
   - **In-app UI / CLI:** paste them directly in **Accounts → Add Account… → Google Calendar** and click **Sign in with Google**, or run `renku-calendar google-auth --client-id <ID> --client-secret-env GOOGLE_CLIENT_SECRET`.
4. Calendar binds a temporary loopback listener on `127.0.0.1:0`, opens Google's consent screen via Haiku's native `open` command, verifies CSRF `state` + PKCE `S256`, and saves private (`0600`) OAuth tokens in:
   - `/boot/home/config/settings/RenkuCalendar/tokens.json` (or `<data-dir>/tokens.json` when using `--data-dir`).

### Apple Calendar (iCloud) CalDAV Setup (App-Specific Password)

Apple iCloud Calendar uses HTTP Basic Auth over HTTPS (`https://caldav.icloud.com/`) with an **App-Specific Password** (do **not** use your main Apple Account password; iCloud returns `401 Unauthorized` without an App-Specific Password):

1. Sign in at **[account.apple.com](https://account.apple.com)**.
2. Open **Sign-In and Security → App-Specific Passwords** and click **Generate an app-specific password**.
3. Give it a label (for example `RenkuCalendar`) and copy the generated `xxxx-xxxx-xxxx-xxxx` password.
4. Connect it using either:
   - **In-app UI:** **Accounts → Add Account… → Apple iCloud Calendar**, enter your Apple Account email and App-Specific Password, and click **Connect Account**.
   - **CLI:** `ICLOUD_APP_PASS="xxxx-xxxx-xxxx-xxxx" renku-calendar icloud-auth --email you@icloud.com --password-env ICLOUD_APP_PASS`
   - **Settings file (`chmod 600`):** `/boot/home/config/settings/RenkuCalendar/icloud.json` (or `<data-dir>/icloud.json`):
     ```json
     {
       "apple_id": "you@icloud.com",
       "app_specific_password": "xxxx-xxxx-xxxx-xxxx"
     }
     ```
5. Calendar automatically discovers `current-user-principal` and `calendar-home-set` (handling Apple's `pNN-caldav.icloud.com` shards safely over pure-Rust `rustls` TLS) and caches `calendar_home_set` in `icloud.json`.
- **Recurrence (`RRULE`) & Alerts (`VALARM`):** RFC 5545 recurrence expansion with fast-forward and bounded occurrence caps.
- **Cross-App Task Linking:** Attach tasks to calendar events and jump seamlessly between Calendar and Tasks.

### Tasks (`apps/Tasks`, `bin/renku-tasks`)
- **2×2 Smart Summary Cards:** Instant filtering for **Today**, **Scheduled**, **All**, and **Flagged**, alongside color-coded **Lists** and **Completed** history.
- **Rich Task Inspector:** Notes, due date & time, priority (`Low`, `Medium`, `High`), list reassignment, interactive **Subtasks**, and linked Calendar Event chips.
- **Fast Capture:** `COMPLETED TODAY` summary section and a pinned `+ Add a task…` quick-add bar.

### Desktop Integration & Security
- **RenkuPasswords Encrypted Vault Storage:** When **Passwords** (`apps/Passwords`) is unlocked (or `renku-passwords secret-daemon` is running), all Calendar secrets — Apple iCloud App-Specific Passwords, Google OAuth client secrets & access/refresh tokens, and CalDAV credentials — are saved exclusively inside your encrypted **KeePass KDBX 4** vault (`RenkuOS Apps` group) via `/boot/home/config/var/run/renku/passwords-secrets.sock`, and any legacy plaintext files (`credentials.json`, `icloud.json`, `google_oauth.json`, `tokens.json`) are securely wiped and deleted. Run `renku-calendar migrate-secrets` to migrate existing files explicitly.
- **RenkuSpotLight Plugin (`renku-calendar-plugin`):** Search upcoming recurring events and open tasks directly from SpotLight, or type `task <title>` for instant quick-add.
- **Native Haiku Look & 5 Locales:** Follows live Haiku Light/Dark themes and HiDPI font scaling, with synchronized `.catkeys` catalogs for **English (`en`), French (`fr`), German (`de`), Spanish (`es`), and Japanese (`ja`)** and custom HVIF Deskbar icons.
- **Hardened Storage & Transport:** `#![forbid(unsafe_code)]`, pure-Rust HTTPS via `rustls` + Mozilla WebPKI roots, isolated `0600` credentials storage with `Zeroizing` secrets, `O_NOFOLLOW | O_NONBLOCK` file I/O, and CLI rejection of raw secret flags on argv.

## Keyboard Shortcuts

All `Alt+` shortcuts also accept `Ctrl` / `Cmd`.

### Calendar
| Action | Shortcut |
| :--- | :--- |
| New Event | `Alt+N` |
| Edit Event / Copy Title | `Alt+E` / `Alt+C` |
| Day / Week / Month / Year View | `Alt+1` / `Alt+2` / `Alt+3` / `Alt+4` |
| Jump to Today | `Alt+T` |
| Previous / Next Period | `Left` / `Right` |
| Search Events… | `Alt+F` |
| Add Account… / Sync All Now | `Alt+A` / `Alt+R` |
| Quit | `Alt+Q` |

### Tasks
| Action | Shortcut |
| :--- | :--- |
| New Task / New List | `Alt+N` / `Alt+L` |
| Edit Task / Copy Title | `Alt+E` / `Alt+C` |
| Today / Scheduled / All / Flagged / Completed | `Alt+1` – `Alt+5` |
| Mark Complete / Toggle Flag | `Alt+D` / `Alt+G` |
| Search Tasks… | `Alt+F` |
| Quit | `Alt+Q` |

## CLI Usage

Both apps install CLI symlinks (`/boot/system/bin/renku-calendar` and `/boot/system/bin/renku-tasks`) for scripting, `.ics` import/export, and headless sync:

```bash
# Calendar
renku-calendar list --from 2026-12-01 --to 2026-12-31 --json
renku-calendar add --title "Release Review" --date 2026-12-30 --start 10:00 --end 11:00 --rrule "FREQ=WEEKLY;COUNT=4"
renku-calendar edit --uid <EVENT_UID> --title "Updated Review" --start 11:00 --end 12:00
renku-calendar move --uid <EVENT_UID> --date 2026-12-31 --calendar <TARGET_CAL_ID>
renku-calendar delete --uid <EVENT_UID>
renku-calendar import-ics --file ~/Downloads/team.ics
renku-calendar export-ics --file ~/Desktop/backup.ics
renku-calendar google-auth --client-id <CLIENT_ID> --client-secret-env GOOGLE_CLIENT_SECRET
renku-calendar icloud-auth --email you@icloud.com --password-env ICLOUD_APP_PASS
renku-calendar account-add --provider icloud --name "iCloud" --user you@icloud.com --password-env ICLOUD_APP_PASS
renku-calendar sync --json

# Tasks
renku-tasks list --filter today --json
renku-tasks add --title "Verify CalDAV sync" --due 2026-12-30 --priority high --flagged --subtask "Test Nextcloud"
renku-tasks done --uid <TASK_UID>
renku-tasks add-list --name "Release"
```

GUI launch options shared by both binaries: `--data-dir <DIR>`, `--demo`, `--date <YYYY-MM-DD>`, `--dark` / `--light`, `--locale <en|fr|de|es|ja>`, and `--view <day|week|month|year>` (Calendar).

## Installation (RenkuOS `x86_64`)

Prebuilt `.hpkg` archives and SHA-256 checksums are published on the [GitHub Releases](https://github.com/ltouati/RenkuCalendar/releases) page, or install directly via `renku-auto-update`:

```bash
renku-auto-update --only calendar
```

Or install a downloaded package manually:

```bash
pkgman install -y renku_calendar-<version>-1-x86_64.hpkg
```

## Building, Testing & Packaging

### Host Unit Tests & Clippy
```bash
cargo test --locked --workspace --target x86_64-unknown-linux-gnu
cargo clippy --locked --workspace --target x86_64-unknown-linux-gnu --all-targets -- -D warnings
```

### Cross-Compile & Package `.hpkg` for RenkuOS `x86_64`
```bash
HAIKU_SYSROOT=/path/to/cross-tools-x86_64/sysroot \
  cargo build --locked -Z build-std=std,panic_unwind --release --workspace --target x86_64-unknown-haiku

VERSION=0.1.1~dev1 bash scripts/build-hpkg.sh
```

### Automated QEMU E2E Testing
GitHub Actions runs [tests/e2e/run-e2e.sh](tests/e2e/run-e2e.sh) inside a live RenkuOS `x86_64` QEMU image built from `renku-reverse-venus`, verifying local event/task CRUD, cross-app linking, loopback mock Google Calendar / Apple iCloud / CalDAV / ICS sync, RFC 5545 `.ics` round-trip, SpotLight queries, and Light/Dark + EN/FR visual rendering before publishing each `.hpkg` release.

## Project Layout

- `crates/renku-calendar-core/` — Pure-Rust civil date/time, RFC 5545 `RRULE` & `.ics` parser/serializer, domain-scoped store, `rustls` Google/iCloud/CalDAV/ICS sync engine, `MockSyncServer`, hardened file I/O, and `.catkeys` i18n
- `crates/renku-calendar-app/` — GPUI **Calendar** application (`apps/Calendar`) and `renku-calendar` CLI
- `crates/renku-tasks-app/` — GPUI **Tasks** application (`apps/Tasks`) and `renku-tasks` CLI
- `crates/renku-calendar-spotlight/` — **RenkuSpotLight** add-on (`renku-calendar-plugin`)
- `data/catalogs/` — Synchronized 5-locale `.catkeys` translation catalogs (`en`, `fr`, `de`, `es`, `ja`)
- `packaging/`, `scripts/` & `tests/e2e/` — Validated HVIF `.rdef` resources, `PackageInfo.in`, `.hpkg` builder, and QEMU E2E harness

## License

MIT — see [LICENSE](LICENSE).
