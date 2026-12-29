# RenkuCalendar & RenkuTasks Agent Instructions

- **License:** MIT (`SPDX-License-Identifier: MIT` required on every source/script/rdef file).
- **Safety:** `#![forbid(unsafe_code)]` across all workspace crates; zero `Arc<Mutex<...>>`.
- **Security:** Account credentials & OAuth refresh tokens stored strictly in `0o700` dirs / `0o600` files using `O_NOFOLLOW` atomic writes, never logged, never passed in raw CLI argv (always via `--password-env` / `--token-env` or stdin), HTTPS-only for remote endpoints (plain HTTP allowed strictly for loopback `127.0.0.1` / `[::1]` tests), and SSRF/redirect bounds enforced.
- **TDD:** Write unit/integration tests for every RFC 5545 parser, RRULE expansion, CalDAV/iCloud/Google sync protocol, and store invariant.
- **CI:** Verify `cargo test --locked --workspace --target x86_64-unknown-linux-gnu` and `cargo clippy --locked --workspace --target x86_64-unknown-linux-gnu --all-targets -- -D warnings`.
