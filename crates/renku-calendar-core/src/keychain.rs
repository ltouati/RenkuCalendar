// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Client for the **RenkuPasswords** System Secret Store (`passwords-secrets.sock`).
//!
//! Stores all RenkuCalendar secrets (Apple iCloud App-Specific Passwords, Google OAuth
//! client secrets & refresh/access tokens, and CalDAV account passwords) inside the user's
//! encrypted KeePass KDBX 4 vault in **Passwords** (`RenkuOS Apps` group) instead of
//! plaintext JSON files on disk.
//!
//! Security invariants:
//! - `#![forbid(unsafe_code)]`, lock-free synchronous Unix-socket IPC.
//! - Once secrets are stored in **Passwords** (`.passwords_vault_active` marker), Calendar
//!   never silently downgrades back to plaintext secret files if Passwords is locked or closed.
//! - Legacy plaintext secret files (`credentials.json`, `icloud.json`, `tokens.json`,
//!   `google_oauth.json`) are overwritten with zeros and unlinked after migration.

use crate::fs_util::atomic_write_file;
use crate::secret::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
#[cfg(target_os = "haiku")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

static PROMPT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static LAST_PROMPT_CANCEL_SECS: AtomicU64 = AtomicU64::new(0);
static EFFECTIVE_UID: OnceLock<u32> = OnceLock::new();
const PROMPT_CANCEL_COOLDOWN_SECS: u64 = 15;

pub const APP_NAMESPACE: &str = "RenkuCalendar";
pub const VAULT_ACTIVE_MARKER: &str = ".passwords_vault_active";
const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
const MAX_TOKEN_FILE_BYTES: usize = 256;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Returns the kernel-verified effective UID of the current process in 100% safe Rust
/// (`#![forbid(unsafe_code)]`) for multi-user ownership verification.
pub(crate) fn current_effective_uid() -> Result<u32, String> {
    if let Some(&uid) = EFFECTIVE_UID.get() {
        return Ok(uid);
    }
    if let Ok(meta) = std::fs::metadata("/proc/self") {
        let uid = meta.uid();
        let _ = EFFECTIVE_UID.set(uid);
        return Ok(uid);
    }
    let probe = std::env::temp_dir().join(format!(
        ".renku-cal-uid-probe-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .map_err(|e| format!("failed creating UID probe file: {e}"))?;
    let uid_res = f.metadata().map(|m| m.uid());
    drop(f);
    let _ = std::fs::remove_file(&probe);
    let uid = uid_res.map_err(|e| format!("failed reading UID from probe file: {e}"))?;
    let _ = EFFECTIVE_UID.set(uid);
    Ok(uid)
}

#[cfg(target_os = "haiku")]
pub fn haiku_user_home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("HOME")
        && !h.trim().is_empty()
    {
        let p = PathBuf::from(h.trim());
        if p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir)) {
            return p;
        }
    }
    PathBuf::from("/boot/home")
}

/// Companion `0o600` per-daemon 256-bit capability token file stored alongside `socket_path`.
pub fn socket_token_path(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".token");
    PathBuf::from(os)
}

/// Verifies before connecting that `socket_path` and its parent directory are real (non-symlink),
/// owned by the current effective UID, and strictly private (`0700` dir / `0600` socket).
pub fn verify_owned_private_socket(socket_path: &Path) -> Result<(), String> {
    let my_uid = current_effective_uid()?;
    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("socket path has no parent: {}", socket_path.display()))?;
    let pmeta = std::fs::symlink_metadata(parent)
        .map_err(|e| format!("cannot stat socket parent {}: {e}", parent.display()))?;
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Err(format!("socket parent {} is not a real directory", parent.display()));
    }
    if pmeta.uid() != my_uid {
        return Err(format!(
            "refusing socket in directory owned by uid {} (expected uid {my_uid})",
            pmeta.uid()
        ));
    }
    let pmode = pmeta.permissions().mode() & 0o777;
    if pmode & 0o077 != 0 {
        return Err(format!(
            "refusing socket in non-private directory {} (mode {:04o})",
            parent.display(),
            pmode
        ));
    }
    let smeta = std::fs::symlink_metadata(socket_path)
        .map_err(|e| format!("cannot stat socket {}: {e}", socket_path.display()))?;
    if smeta.file_type().is_symlink() || !smeta.file_type().is_socket() {
        return Err(format!("path {} is not a Unix domain socket", socket_path.display()));
    }
    if smeta.uid() != my_uid {
        return Err(format!(
            "refusing socket {} owned by uid {} (expected uid {my_uid})",
            socket_path.display(),
            smeta.uid()
        ));
    }
    let smode = smeta.permissions().mode() & 0o777;
    if smode & 0o077 != 0 {
        return Err(format!(
            "refusing socket {} with insecure permissions {:04o} (expected 0600)",
            socket_path.display(),
            smode
        ));
    }
    Ok(())
}

fn read_socket_auth_token(socket_path: &Path) -> Result<Option<Zeroizing<String>>, String> {
    let tok_path = socket_token_path(socket_path);
    if !tok_path.exists() {
        return Ok(None);
    }
    let my_uid = current_effective_uid()?;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tok_path)
        .map_err(|e| format!("cannot open socket token {}: {e}", tok_path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("cannot stat socket token {}: {e}", tok_path.display()))?;
    if !meta.is_file() {
        return Err(format!("refusing non-regular socket token {}", tok_path.display()));
    }
    if meta.uid() != my_uid {
        return Err(format!(
            "refusing socket token owned by uid {} (expected uid {my_uid})",
            meta.uid()
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "refusing socket token {} with insecure permissions {:04o} (expected 0600)",
            tok_path.display(),
            mode
        ));
    }
    let mut raw = Zeroizing::new(Vec::new());
    f.take((MAX_TOKEN_FILE_BYTES as u64) + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("failed reading socket token: {e}"))?;
    if raw.len() > MAX_TOKEN_FILE_BYTES {
        return Err("oversized socket token file".to_string());
    }
    let s = Zeroizing::new(
        String::from_utf8(raw.to_vec())
            .map_err(|_| "socket token is not valid UTF-8".to_string())?
            .trim()
            .to_string(),
    );
    Ok(Some(s))
}

/// Returns the default per-user Unix socket path for the RenkuPasswords System Secret Store.
pub fn default_passwords_socket_path() -> PathBuf {
    if let Ok(over) = std::env::var("RENKU_PASSWORDS_SOCKET")
        && !over.trim().is_empty()
    {
        return PathBuf::from(over.trim());
    }
    #[cfg(target_os = "haiku")]
    {
        haiku_user_home_dir()
            .join("config")
            .join("var")
            .join("run")
            .join("renku")
            .join("passwords-secrets.sock")
    }
    #[cfg(not(target_os = "haiku"))]
    {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR")
            && !dir.trim().is_empty()
        {
            return PathBuf::from(dir)
                .join("renku")
                .join("passwords-secrets.sock");
        }
        let uid = current_effective_uid().unwrap_or(0);
        std::env::temp_dir()
            .join(format!("renku-passwords-run-{uid}"))
            .join("passwords-secrets.sock")
    }
}

#[derive(Serialize)]
struct WireEnvelope<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_token: Option<&'a str>,
    #[serde(flatten)]
    req: &'a WireRequest,
}

/// Wire request matching `renku_passwords_core::secret_store::SecretRequest`.
#[derive(Clone, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WireRequest {
    Status,
    Get {
        app: String,
        key: String,
    },
    Set {
        app: String,
        key: String,
        title: String,
        username: String,
        url: String,
        secret: SecretString,
        secondary_secret: SecretString,
        metadata: BTreeMap<String, String>,
    },
    Delete {
        app: String,
        key: String,
    },
}

/// Wire response matching `renku_passwords_core::secret_store::SecretResponse`.
#[derive(Clone, Default, Deserialize)]
pub struct StoredSecretEntry {
    pub ok: bool,
    #[serde(default)]
    pub unlocked: bool,
    #[serde(default)]
    pub vault: String,
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub secret: SecretString,
    #[serde(default)]
    pub secondary_secret: SecretString,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub pin_configured: bool,
}

/// Parameters for storing a secret entry inside RenkuPasswords.
#[derive(Clone, Default)]
pub struct SecretPutParams {
    pub key: String,
    pub title: String,
    pub username: String,
    pub url: String,
    pub secret: SecretString,
    pub secondary_secret: SecretString,
    pub metadata: BTreeMap<String, String>,
}

/// Availability state of the RenkuPasswords System Secret Store.
pub enum KeychainState {
    /// Passwords is running and unlocked — use it for all secret reads/writes.
    Unlocked(PasswordsKeychain),
    /// Passwords is running (or required via marker) but currently locked.
    Locked(String),
    /// Passwords is not running and this data directory has not opted into vault-only storage.
    Unavailable,
}

/// Pure-Rust Unix-socket client for RenkuPasswords.
#[derive(Debug, Clone)]
pub struct PasswordsKeychain {
    socket_path: PathBuf,
}

impl PasswordsKeychain {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn status(&self) -> Result<StoredSecretEntry, String> {
        self.send(&WireRequest::Status)
    }

    pub fn get(&self, key: &str) -> Result<Option<StoredSecretEntry>, String> {
        let req = WireRequest::Get {
            app: APP_NAMESPACE.to_string(),
            key: key.to_string(),
        };
        let resp = self.send_with_prompt(&req, request_interactive_unlock_or_approval)?;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| "Passwords vault rejected secret read".to_string()));
        }
        Ok(resp.found.then_some(resp))
    }

    pub fn set(&self, params: SecretPutParams) -> Result<(), String> {
        let req = WireRequest::Set {
            app: APP_NAMESPACE.to_string(),
            key: params.key,
            title: params.title,
            username: params.username,
            url: params.url,
            secret: params.secret,
            secondary_secret: params.secondary_secret,
            metadata: params.metadata,
        };
        let resp = self.send_with_prompt(&req, request_interactive_unlock_or_approval)?;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| "Passwords vault rejected secret write".to_string()));
        }
        Ok(())
    }

    pub fn delete(&self, key: &str) -> Result<(), String> {
        let req = WireRequest::Delete {
            app: APP_NAMESPACE.to_string(),
            key: key.to_string(),
        };
        let resp = self.send_with_prompt(&req, request_interactive_unlock_or_approval)?;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| "Passwords vault rejected secret delete".to_string()));
        }
        Ok(())
    }

    fn send_with_prompt<F>(&self, req: &WireRequest, mut prompt: F) -> Result<StoredSecretEntry, String>
    where
        F: FnMut(&str, &Path) -> bool,
    {
        let resp = self.send(req)?;
        if !resp.ok && (resp.approval_required || !resp.unlocked) && prompt(APP_NAMESPACE, &self.socket_path)
        {
            return self.send(req);
        }
        Ok(resp)
    }

    fn send(&self, req: &WireRequest) -> Result<StoredSecretEntry, String> {
        verify_owned_private_socket(&self.socket_path)?;
        let auth_token = read_socket_auth_token(&self.socket_path)?;
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            format!(
                "cannot connect to RenkuPasswords secret store ({}): {e}",
                self.socket_path.display()
            )
        })?;
        let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));
        let env = WireEnvelope {
            auth_token: auth_token.as_deref().map(String::as_str),
            req,
        };
        let mut line = Zeroizing::new(
            serde_json::to_string(&env).map_err(|e| format!("serialize keychain request: {e}"))?,
        );
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| format!("keychain socket write failed: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut raw = Zeroizing::new(Vec::new());
        let n = reader
            .by_ref()
            .take((MAX_IPC_LINE_BYTES as u64) + 1)
            .read_until(b'\n', &mut raw)
            .map_err(|e| format!("keychain socket read failed: {e}"))?;
        if n == 0 || raw.len() > MAX_IPC_LINE_BYTES {
            return Err("empty or oversized keychain response".to_string());
        }
        serde_json::from_slice(&raw).map_err(|e| format!("invalid keychain response JSON: {e}"))
    }
}

/// Checks whether `<data_dir>` has been marked as storing secrets exclusively in RenkuPasswords.
pub fn is_vault_storage_active(data_dir: &Path) -> bool {
    data_dir.join(VAULT_ACTIVE_MARKER).is_file()
}

/// Records the non-secret marker indicating `<data_dir>` stores secrets in RenkuPasswords.
pub fn mark_vault_storage_active(data_dir: &Path) {
    let _ = atomic_write_file(
        &data_dir.join(VAULT_ACTIVE_MARKER),
        b"vault=RenkuPasswords\n",
        0o600,
        true,
    );
}

/// Overwrites a legacy plaintext secret file with zero bytes and removes it from disk.
pub fn secure_delete_file(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    let len = (meta.len() as usize).min(256 * 1024);
    if len > 0
        && let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path)
    {
        let zeros = vec![0u8; len];
        let _ = f.write_all(&zeros);
        let _ = f.sync_all();
    }
    let _ = std::fs::remove_file(path);
}

/// Verifies that an executable helper binary is a real regular file (not a symlink),
/// not group/world-writable (`mode & 0o022 == 0`), and owned by root (`uid 0`) or the current user.
pub(crate) fn verify_trusted_executable(path: &Path) -> bool {
    let Ok(my_uid) = current_effective_uid() else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let owner = meta.uid();
    if owner != 0 && owner != my_uid {
        return false;
    }
    let mode = meta.permissions().mode() & 0o777;
    (mode & 0o022) == 0
}

/// Locates the RenkuPasswords GUI binary for on-demand unlock/approval prompts.
fn resolve_passwords_gui_bin() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("RENKU_PASSWORDS_BIN")
        && !custom.trim().is_empty()
    {
        let p = PathBuf::from(custom.trim());
        if verify_trusted_executable(&p) {
            return Some(p);
        }
    }
    #[cfg(target_os = "haiku")]
    {
        let home_candidate = haiku_user_home_dir()
            .join("config")
            .join("non-packaged")
            .join("apps")
            .join("Passwords");
        for p in [PathBuf::from("/boot/system/apps/Passwords"), home_candidate] {
            if verify_trusted_executable(&p) {
                return Some(p);
            }
        }
    }
    None
}

/// Launches the compact `Passwords --unlock-prompt --for-app <app>` modal and waits for completion.
///
/// Returns `true` if the user unlocked the vault and approved `<app>`. Suppressed during headless
/// tests or when `RENKU_PASSWORDS_NO_PROMPT=1` is set.
pub fn request_interactive_unlock_or_approval(app: &str, socket_path: &Path) -> bool {
    if matches!(
        std::env::var("RENKU_PASSWORDS_NO_PROMPT").ok().as_deref(),
        Some("1" | "true" | "TRUE")
    ) {
        return false;
    }
    if cfg!(test) && std::env::var_os("RENKU_PASSWORDS_BIN").is_none() {
        return false;
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let last_cancel = LAST_PROMPT_CANCEL_SECS.load(Ordering::Acquire);
    if last_cancel > 0 && now_secs.saturating_sub(last_cancel) < PROMPT_CANCEL_COOLDOWN_SECS {
        return false;
    }
    if PROMPT_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let Some(bin) = resolve_passwords_gui_bin() else {
        PROMPT_IN_FLIGHT.store(false, Ordering::Release);
        return false;
    };
    let ok = Command::new(bin)
        .arg("--unlock-prompt")
        .arg("--for-app")
        .arg(app)
        .env("RENKU_PASSWORDS_SOCKET", socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    if ok {
        LAST_PROMPT_CANCEL_SECS.store(0, Ordering::Release);
    } else {
        let cancel_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs().max(1));
        LAST_PROMPT_CANCEL_SECS.store(cancel_ts, Ordering::Release);
    }
    PROMPT_IN_FLIGHT.store(false, Ordering::Release);
    ok
}

/// Probes the RenkuPasswords System Secret Store for `data_dir`.
///
/// - If Passwords is reachable and unlocked -> `KeychainState::Unlocked`.
/// - If Passwords is locked (or closed while vault storage is active), automatically pops the
///   compact `Passwords --unlock-prompt --for-app RenkuCalendar` dialog once and re-probes.
/// - If still locked/unreachable, returns `KeychainState::Locked` when `data_dir` already
///   migrated to Passwords (preventing plaintext downgrade), otherwise `KeychainState::Unavailable`.
pub fn probe_keychain(data_dir: Option<&Path>) -> KeychainState {
    let sock = default_passwords_socket_path();
    let require_vault = std::env::var("RENKU_PASSWORDS_REQUIRE").ok().as_deref() == Some("1")
        || data_dir.is_some_and(is_vault_storage_active);
    probe_keychain_with(&sock, require_vault, request_interactive_unlock_or_approval)
}

/// Non-interactive probe used by silent background auto-sync so it never pops an
/// unsolicited unlock prompt while the user is working in another app.
pub fn probe_keychain_quiet(data_dir: Option<&Path>) -> KeychainState {
    let sock = default_passwords_socket_path();
    let require_vault = std::env::var("RENKU_PASSWORDS_REQUIRE").ok().as_deref() == Some("1")
        || data_dir.is_some_and(is_vault_storage_active);
    probe_keychain_with(&sock, require_vault, |_app, _sock| false)
}

fn probe_keychain_with<F>(sock: &Path, require_vault: bool, mut prompt: F) -> KeychainState
where
    F: FnMut(&str, &Path) -> bool,
{
    let mut locked_msg: Option<String> = None;
    let mut saw_daemon = false;

    if sock.exists() {
        let client = PasswordsKeychain::new(sock.to_path_buf());
        match client.status() {
            Ok(st) if st.ok && st.unlocked => return KeychainState::Unlocked(client),
            Ok(st) => {
                saw_daemon = true;
                locked_msg = Some(st.error.unwrap_or_else(|| {
                    "Passwords vault is locked. Unlock Passwords to access Calendar secrets."
                        .to_string()
                }));
            }
            Err(_) => {}
        }
    }

    if (saw_daemon || require_vault) && prompt(APP_NAMESPACE, sock) && sock.exists() {
        let client = PasswordsKeychain::new(sock.to_path_buf());
        if let Ok(st) = client.status()
            && st.ok
            && st.unlocked
        {
            return KeychainState::Unlocked(client);
        }
    }

    if let Some(msg) = locked_msg {
        return KeychainState::Locked(msg);
    }

    if require_vault {
        KeychainState::Locked(
            "Passwords is locked or closed. Open and unlock Passwords to access Calendar secrets."
                .to_string(),
        )
    } else {
        KeychainState::Unavailable
    }
}

/// Builds a stable, readable RenkuPasswords key for a calendar account credential.
pub fn account_credential_key(account_id: &str) -> String {
    format!("account/{account_id}")
}

/// Summary returned by [`migrate_all_secrets_to_passwords`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub accounts_migrated: usize,
    pub icloud_migrated: bool,
    pub google_oauth_migrated: bool,
    pub google_tokens_migrated: bool,
    pub plaintext_files_removed: usize,
}

/// Migrates all legacy plaintext secrets inside `data_dir` (`credentials.json`, `icloud.json`,
/// `google_oauth.json`, `tokens.json`) into the unlocked **RenkuPasswords** KDBX 4 vault and
/// securely deletes every migrated plaintext file.
pub fn migrate_all_secrets_to_passwords(data_dir: &Path) -> Result<MigrationReport, String> {
    let kc = match probe_keychain(Some(data_dir)) {
        KeychainState::Unlocked(c) => c,
        KeychainState::Locked(msg) => return Err(msg),
        KeychainState::Unavailable => {
            return Err(
                "RenkuPasswords is not running. Open and unlock Passwords (or start `renku-passwords secret-daemon`) first."
                    .to_string(),
            );
        }
    };
    migrate_all_secrets_with_client(data_dir, &kc)
}

/// Migrates all legacy plaintext secrets in `data_dir` using an explicit [`PasswordsKeychain`].
pub fn migrate_all_secrets_with_client(
    data_dir: &Path,
    kc: &PasswordsKeychain,
) -> Result<MigrationReport, String> {
    let mut report = MigrationReport::default();

    // 1. Account credentials (credentials.json)
    let cred_path = data_dir.join("credentials.json");
    if cred_path.is_file() {
        let store = crate::store::CalendarStore::new(data_dir.to_path_buf());
        let legacy_creds = store.load_plaintext_credentials_file()?;
        let ws = store.load_workspace().ok();
        for cred in legacy_creds {
            let acc_meta = ws
                .as_ref()
                .and_then(|w| w.account_by_id(&cred.account_id));
            let title = acc_meta.map_or_else(
                || format!("Calendar — Account ({})", cred.account_id),
                |a| format!("Calendar — {} ({})", a.display_name, a.provider.as_str()),
            );
            let mut meta = BTreeMap::new();
            meta.insert("account_id".to_string(), cred.account_id.clone());
            if cred.token_expires_at > 0 {
                meta.insert(
                    "token_expires_at".to_string(),
                    cred.token_expires_at.to_string(),
                );
            }
            kc.set(SecretPutParams {
                key: account_credential_key(&cred.account_id),
                title,
                username: acc_meta.map_or_default(|a| a.username.clone()),
                url: acc_meta.map_or_default(|a| a.server_url.clone()),
                secret: cred.secret,
                secondary_secret: cred.refresh_token,
                metadata: meta,
            })?;
            report.accounts_migrated += 1;
        }
        secure_delete_file(&cred_path);
        report.plaintext_files_removed += 1;
    }

    // 2. Apple iCloud credentials (icloud.json)
    let icloud_path = data_dir.join("icloud.json");
    if icloud_path.is_file()
        && let Some(ic) = crate::icloud_calendar::load_icloud_credentials_from_file(&icloud_path)?
    {
        crate::icloud_calendar::store_icloud_in_keychain(kc, &ic)?;
        secure_delete_file(&icloud_path);
        report.icloud_migrated = true;
        report.plaintext_files_removed += 1;
    }

    // 3. Google OAuth client config (google_oauth.json)
    let goauth_path = data_dir.join("google_oauth.json");
    if goauth_path.is_file()
        && let Some(cfg) = crate::google_calendar::load_oauth_config_from_file(&goauth_path)
    {
        crate::google_calendar::store_oauth_config_in_keychain(kc, &cfg)?;
        secure_delete_file(&goauth_path);
        report.google_oauth_migrated = true;
        report.plaintext_files_removed += 1;
    }

    // 4. Google OAuth tokens (tokens.json)
    let tok_path = data_dir.join("tokens.json");
    if tok_path.is_file()
        && let Some(toks) = crate::google_calendar::load_tokens_from_file(&tok_path)?
    {
        crate::google_calendar::store_tokens_in_keychain(kc, &toks)?;
        secure_delete_file(&tok_path);
        report.google_tokens_migrated = true;
        report.plaintext_files_removed += 1;
    }

    mark_vault_storage_active(data_dir);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_calendar::{GoogleOAuthConfig, StoredTokens};
    use crate::icloud_calendar::IcloudCredentials;
    use crate::model::AccountCredential;
    use crate::store::CalendarStore;
    use std::collections::HashMap;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    fn spawn_mock_passwords_server(
        sock_path: PathBuf,
        unlocked_flag: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).expect("bind mock passwords socket");
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let mut entries: HashMap<String, serde_json::Value> = HashMap::new();
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut br = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if br.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let req: serde_json::Value =
                            serde_json::from_str(&line).unwrap_or_else(|_| serde_json::json!({}));
                        let op = req["op"].as_str().unwrap_or("");
                        let unlocked = unlocked_flag.load(Ordering::Acquire);
                        let resp = match op {
                            "status" => serde_json::json!({
                                "ok": true, "unlocked": unlocked, "vault": "Personal"
                            }),
                            _ if !unlocked => serde_json::json!({
                                "ok": false, "unlocked": false,
                                "error": "Passwords vault is locked."
                            }),
                            "set" => {
                                let k = format!(
                                    "{}/{}",
                                    req["app"].as_str().unwrap_or(""),
                                    req["key"].as_str().unwrap_or("")
                                );
                                entries.insert(k, req);
                                serde_json::json!({ "ok": true, "unlocked": true, "found": true })
                            }
                            "get" => {
                                let k = format!(
                                    "{}/{}",
                                    req["app"].as_str().unwrap_or(""),
                                    req["key"].as_str().unwrap_or("")
                                );
                                if let Some(v) = entries.get(&k) {
                                    serde_json::json!({
                                        "ok": true, "unlocked": true, "found": true,
                                        "title": v["title"], "username": v["username"],
                                        "url": v["url"], "secret": v["secret"],
                                        "secondary_secret": v["secondary_secret"],
                                        "metadata": v["metadata"]
                                    })
                                } else {
                                    serde_json::json!({ "ok": true, "unlocked": true, "found": false })
                                }
                            }
                            "delete" => {
                                let k = format!(
                                    "{}/{}",
                                    req["app"].as_str().unwrap_or(""),
                                    req["key"].as_str().unwrap_or("")
                                );
                                let existed = entries.remove(&k).is_some();
                                serde_json::json!({ "ok": true, "unlocked": true, "found": existed })
                            }
                            _ => serde_json::json!({ "ok": false, "error": "unknown op" }),
                        };
                        let mut out = resp.to_string();
                        out.push('\n');
                        let _ = stream.write_all(out.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
    }

    #[test]
    fn migrates_all_plaintext_secrets_to_passwords_and_prevents_plaintext_downgrade() {
        let dir = std::env::temp_dir().join(format!("renku_cal_kc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Write all 4 legacy plaintext secret files
        let store = CalendarStore::new(dir.clone());
        store
            .save_credential(AccountCredential {
                account_id: "acc-caldav".to_string(),
                secret: SecretString::new("caldav-secret-1"),
                refresh_token: SecretString::default(),
                token_expires_at: 0,
            })
            .unwrap();
        crate::icloud_calendar::save_icloud_credentials(
            &dir.join("icloud.json"),
            &IcloudCredentials::new("alex@icloud.com", "aaaa-bbbb-cccc-dddd")
                .with_cached_home_set(Some("https://p42-caldav.icloud.com/123/calendars/".into())),
        )
        .unwrap();
        GoogleOAuthConfig::new("cid-123", "csec-456")
            .save_to_dir(&dir)
            .unwrap();
        crate::google_calendar::save_tokens(
            &dir.join("tokens.json"),
            &StoredTokens {
                access_token: SecretString::new("ya29.tok"),
                refresh_token: SecretString::new("1//ref"),
                expires_at_unix: 2_000_000_000,
                token_type: "Bearer".to_string(),
                scope: crate::google_calendar::SCOPE_CALENDAR_READWRITE.to_string(),
                client_id: "cid-123".to_string(),
                client_secret: SecretString::new("csec-456"),
            },
        )
        .unwrap();

        assert!(dir.join("credentials.json").is_file());
        assert!(dir.join("icloud.json").is_file());
        assert!(dir.join("google_oauth.json").is_file());
        assert!(dir.join("tokens.json").is_file());

        // Start mock RenkuPasswords socket and migrate all secrets
        let sock = dir.join("passwords-secrets.sock");
        let unlocked = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let srv = spawn_mock_passwords_server(sock.clone(), Arc::clone(&unlocked), Arc::clone(&stop));
        let kc = PasswordsKeychain::new(sock.clone());

        let rep = migrate_all_secrets_with_client(&dir, &kc).expect("migrate all secrets");
        assert_eq!(rep.accounts_migrated, 1);
        assert!(rep.icloud_migrated);
        assert!(rep.google_oauth_migrated);
        assert!(rep.google_tokens_migrated);
        assert_eq!(rep.plaintext_files_removed, 4);

        // Every plaintext secret file must be wiped & deleted from disk!
        assert!(!dir.join("credentials.json").exists());
        assert!(!dir.join("icloud.json").exists());
        assert!(!dir.join("google_oauth.json").exists());
        assert!(!dir.join("tokens.json").exists());
        assert!(is_vault_storage_active(&dir));

        // Verify all secrets are readable back from RenkuPasswords
        let acc = kc.get("account/acc-caldav").unwrap().unwrap();
        assert_eq!(acc.secret.expose(), "caldav-secret-1");
        let ic = kc.get("icloud/primary").unwrap().unwrap();
        assert_eq!(ic.username, "alex@icloud.com");
        assert_eq!(ic.secret.expose(), "aaaa-bbbb-cccc-dddd");
        let gt = kc.get("google/tokens").unwrap().unwrap();
        assert_eq!(gt.secret.expose(), "ya29.tok");
        assert_eq!(gt.secondary_secret.expose(), "1//ref");
        let gc = kc.get("google/oauth_client").unwrap().unwrap();
        assert_eq!(gc.username, "cid-123");
        assert_eq!(gc.secret.expose(), "csec-456");

        // When locked, keychain refuses reads/writes and store refuses plaintext downgrade
        unlocked.store(false, Ordering::Release);
        assert!(kc.get("icloud/primary").is_err());
        assert!(matches!(probe_keychain(Some(&dir)), KeychainState::Locked(_)));

        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompts_on_demand_for_locked_vault_and_app_approval_and_retries() {
        let dir = std::env::temp_dir().join(format!("renku_cal_prompt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.join("passwords-secrets.sock");

        let unlocked = Arc::new(AtomicBool::new(false));
        let approved = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let listener = UnixListener::bind(&sock).expect("bind mock socket");
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        let tok_path = socket_token_path(&sock);
        atomic_write_file(&tok_path, b"test-256bit-session-token", 0o600, true).unwrap();
        listener.set_nonblocking(true).unwrap();
        let u_srv = Arc::clone(&unlocked);
        let a_srv = Arc::clone(&approved);
        let s_srv = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            while !s_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut br = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if br.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let req: serde_json::Value =
                            serde_json::from_str(&line).unwrap_or_else(|_| serde_json::json!({}));
                        let op = req["op"].as_str().unwrap_or("");
                        let is_u = u_srv.load(Ordering::Acquire);
                        let is_a = a_srv.load(Ordering::Acquire);
                        let resp = match op {
                            "status" => serde_json::json!({
                                "ok": true, "unlocked": is_u, "vault": "Personal", "pin_configured": true
                            }),
                            _ if !is_u => serde_json::json!({
                                "ok": false, "unlocked": false, "error": "Passwords vault is locked."
                            }),
                            _ if !is_a => serde_json::json!({
                                "ok": false, "unlocked": true, "approval_required": true,
                                "error": "App not yet approved."
                            }),
                            "get" => serde_json::json!({
                                "ok": true, "unlocked": true, "found": true,
                                "title": "iCloud", "username": "alex@icloud.com",
                                "secret": "aaaa-bbbb-cccc-dddd"
                            }),
                            _ => serde_json::json!({ "ok": true, "unlocked": true }),
                        };
                        let mut out = resp.to_string();
                        out.push('\n');
                        let _ = stream.write_all(out.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        // 1. Locked daemon + canceled prompt -> stays Locked
        let st_cancel = probe_keychain_with(&sock, true, |_app, _sock| false);
        assert!(matches!(st_cancel, KeychainState::Locked(_)));

        // 2. Locked daemon + prompt succeeds -> unlocks and returns Unlocked
        let mut prompt_calls = 0usize;
        let st_ok = probe_keychain_with(&sock, true, |app, _sock| {
            assert_eq!(app, APP_NAMESPACE);
            prompt_calls += 1;
            unlocked.store(true, Ordering::Release);
            true
        });
        assert_eq!(prompt_calls, 1);
        let kc = match st_ok {
            KeychainState::Unlocked(c) => c,
            _ => panic!("expected Unlocked after successful prompt"),
        };

        // 3. Vault unlocked but app not yet approved -> approval_required triggers prompt & retries!
        let req = WireRequest::Get {
            app: APP_NAMESPACE.to_string(),
            key: "icloud/primary".to_string(),
        };
        let mut approval_calls = 0usize;
        let resp = kc
            .send_with_prompt(&req, |app, _sock| {
                assert_eq!(app, APP_NAMESPACE);
                approval_calls += 1;
                approved.store(true, Ordering::Release);
                true
            })
            .expect("retry after approval");
        assert_eq!(approval_calls, 1);
        assert!(resp.ok && resp.found);
        assert_eq!(resp.secret.expose(), "aaaa-bbbb-cccc-dddd");

        // 4. Multi-user security checks: reject insecure 0660 socket, 0644 token, and 0777 binary!
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o660)).unwrap();
        assert!(verify_owned_private_socket(&sock).is_err());
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(verify_owned_private_socket(&sock).is_ok());

        let tok_path = socket_token_path(&sock);
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_socket_auth_token(&sock).is_err());
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_socket_auth_token(&sock).unwrap().as_deref().map(String::as_str),
            Some("test-256bit-session-token")
        );

        let fake_bin = dir.join("fake_passwords");
        std::fs::write(&fake_bin, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!verify_trusted_executable(&fake_bin));
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_trusted_executable(&fake_bin));

        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
