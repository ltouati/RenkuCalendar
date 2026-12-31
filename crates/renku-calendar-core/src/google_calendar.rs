// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Google Calendar API v3 client with OAuth 2.0 Desktop loopback + PKCE flow for Haiku / RenkuOS.
//!
//! # Where to place Google Cloud Console credentials
//! 1. In Google Cloud Console → **APIs & Services → Credentials → Create Credentials →
//!    OAuth client ID → Application type: Desktop app**, obtain `client_id` and `client_secret`.
//! 2. Provide them via either:
//!    - `/boot/home/config/settings/RenkuCalendar/google_oauth.json` (`0o600`):
//!      `{"client_id":"...apps.googleusercontent.com","client_secret":"GOCSPX-..."}`
//!    - Environment variables `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`, or
//!    - The **Add Calendar Account → Google Calendar** modal / `renku-calendar google-auth`.
//!
//! OAuth tokens are persisted privately (`0o600`) at
//! `/boot/home/config/settings/RenkuCalendar/tokens.json` (or `<data_dir>/tokens.json` when an
//! explicit `--data-dir` is used).

use crate::datetime::{CivilDate, CivilDateTime, CivilTime, now_unix_secs};
use crate::fs_util::{
    atomic_write_file, read_regular_text_bounded, read_reqwest_bytes_bounded, sanitize_display_text,
};
use crate::keychain::{
    KeychainState, PasswordsKeychain, SecretPutParams, mark_vault_storage_active, probe_keychain,
    secure_delete_file, verify_trusted_executable,
};
use crate::model::{AttendeeStatus, CalendarEvent, EventAttendee, extract_meeting_url};
use crate::rrule::RecurrenceRule;
use crate::secret::{PkcePair, SecretString};
use crate::tz::normalize_tzid;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use url::Url;
use zeroize::Zeroizing;

pub const DEFAULT_APP_NAME: &str = "RenkuCalendar";
pub const DEFAULT_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_API_BASE: &str = "https://www.googleapis.com/calendar/v3";

/// Read-only Google Calendar scope (easy to switch to [`SCOPE_CALENDAR_READWRITE`]).
pub const SCOPE_CALENDAR_READONLY: &str = "https://www.googleapis.com/auth/calendar.readonly";
/// Full read/write Google Calendar scope (enables creating, editing, moving, and deleting events).
pub const SCOPE_CALENDAR_READWRITE: &str = "https://www.googleapis.com/auth/calendar";

const MAX_TOKEN_FILE_BYTES: usize = 64 * 1024;
const TOKEN_REFRESH_SKEW_SECS: u64 = 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);

static CRYPTO_INSTALLED: OnceLock<()> = OnceLock::new();
static SHARED_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

/// Runs an async future on a shared multi-threaded Tokio runtime for sync/UI/CLI callers.
pub fn run_async<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let rt = SHARED_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|e| format!("failed to initialize tokio runtime: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)?;
    rt.block_on(fut)
}

/// Ensures the pure-Rust `rustls-rustcrypto` provider is installed once (no OpenSSL/C crypto).
pub fn ensure_rustls_provider() {
    CRYPTO_INSTALLED.get_or_init(|| {
        let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
    });
}

/// Builds a bounded `reqwest::Client` using pure-Rust TLS (`rustls` + WebPKI roots).
pub fn build_http_client() -> Result<Client, String> {
    ensure_rustls_provider();
    Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("RenkuCalendar/0.1")
        .build()
        .map_err(|e| format!("failed to construct reqwest client: {e}"))
}

/// Desktop app OAuth 2.0 configuration for Google Calendar API v3.
#[derive(Clone)]
pub struct GoogleOAuthConfig {
    pub client_id: String,
    pub client_secret: SecretString,
    pub scope: String,
    pub auth_endpoint: String,
    pub token_endpoint: String,
    pub api_base: String,
}

impl fmt::Debug for GoogleOAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleOAuthConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("scope", &self.scope)
            .field("auth_endpoint", &self.auth_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("api_base", &self.api_base)
            .finish()
    }
}

/// On-disk Desktop OAuth client credentials file (`google_oauth.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleClientCredentialsFile {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: SecretString,
    #[serde(default)]
    pub scope: Option<String>,
}

impl GoogleOAuthConfig {
    /// Creates a config with read-write calendar scope so events can be created, edited, moved, and deleted.
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into().trim().to_string(),
            client_secret: SecretString::new(client_secret.into().trim()),
            scope: SCOPE_CALENDAR_READWRITE.to_string(),
            auth_endpoint: DEFAULT_AUTH_ENDPOINT.to_string(),
            token_endpoint: DEFAULT_TOKEN_ENDPOINT.to_string(),
            api_base: DEFAULT_API_BASE.to_string(),
        }
    }

    /// Creates a config with read-only scope (`calendar.readonly`).
    pub fn readonly(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self::new(client_id, client_secret).with_scope(SCOPE_CALENDAR_READONLY)
    }

    /// Switches OAuth scope (e.g. [`SCOPE_CALENDAR_READONLY`] vs [`SCOPE_CALENDAR_READWRITE`]).
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = scope.into();
        self
    }

    /// Overrides the Google Calendar API v3 base URL (used for loopback mock servers in tests).
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self
    }

    /// Overrides the OAuth token endpoint (used for loopback mock servers in tests).
    pub fn with_token_endpoint(mut self, token_endpoint: impl Into<String>) -> Self {
        self.token_endpoint = token_endpoint.into();
        self
    }

    /// Loads `client_id` / `client_secret` from env (`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`),
    /// **RenkuPasswords** (`google/oauth_client`), `<settings_dir>/google_oauth.json`, or
    /// compile-time app credentials (`RENKU_GOOGLE_OAUTH_CLIENT_ID`).
    pub fn load_from_env_or_dir(settings_dir: &Path) -> Option<Self> {
        if let Ok(cid) = std::env::var("GOOGLE_CLIENT_ID")
            && !cid.trim().is_empty()
        {
            let secret = std::env::var("GOOGLE_CLIENT_SECRET").unwrap_or_default();
            return Some(Self::new(cid, secret));
        }
        let path = settings_dir.join("google_oauth.json");
        let resolved = match probe_keychain(Some(settings_dir)) {
            KeychainState::Unlocked(kc) => {
                if let Ok(Some(entry)) = kc.get("google/oauth_client")
                    && !entry.username.trim().is_empty()
                {
                    let mut cfg = Self::new(entry.username, entry.secret.expose());
                    if let Some(scope) = entry.metadata.get("scope").filter(|s| !s.trim().is_empty())
                    {
                        cfg.scope = scope.clone();
                    }
                    Some(cfg)
                } else if let Some(cfg) = load_oauth_config_from_file(&path) {
                    if store_oauth_config_in_keychain(&kc, &cfg).is_ok() {
                        secure_delete_file(&path);
                        mark_vault_storage_active(settings_dir);
                    }
                    Some(cfg)
                } else {
                    None
                }
            }
            KeychainState::Locked(_) => None,
            KeychainState::Unavailable => load_oauth_config_from_file(&path),
        };
        if resolved.is_some() {
            return resolved;
        }
        if let Some(cid) = option_env!("RENKU_GOOGLE_OAUTH_CLIENT_ID")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let secret = option_env!("RENKU_GOOGLE_OAUTH_CLIENT_SECRET").unwrap_or("");
            return Some(Self::new(cid, secret));
        }
        None
    }

    /// Persists `client_id` / `client_secret` in **RenkuPasswords** when unlocked (scrubbing
    /// `google_oauth.json`), or falls back to `<settings_dir>/google_oauth.json` (`0o600`).
    pub fn save_to_dir(&self, settings_dir: &Path) -> Result<(), String> {
        if self.client_id.trim().is_empty() {
            return Ok(());
        }
        let path = settings_dir.join("google_oauth.json");
        match probe_keychain(Some(settings_dir)) {
            KeychainState::Unlocked(kc) => {
                store_oauth_config_in_keychain(&kc, self)?;
                secure_delete_file(&path);
                mark_vault_storage_active(settings_dir);
                Ok(())
            }
            KeychainState::Locked(msg) => Err(msg),
            KeychainState::Unavailable => {
                let file = GoogleClientCredentialsFile {
                    client_id: self.client_id.clone(),
                    client_secret: self.client_secret.clone(),
                    scope: Some(self.scope.clone()),
                };
                let json = Zeroizing::new(
                    serde_json::to_string_pretty(&file)
                        .map_err(|e| format!("failed to serialize google_oauth.json: {e}"))?,
                );
                atomic_write_file(&path, json.as_bytes(), 0o600, true)
            }
        }
    }
}

pub(crate) fn load_oauth_config_from_file(path: &Path) -> Option<GoogleOAuthConfig> {
    let raw = read_regular_text_bounded(path, MAX_TOKEN_FILE_BYTES).ok()?;
    let parsed: GoogleClientCredentialsFile = serde_json::from_str(&raw).ok()?;
    if parsed.client_id.trim().is_empty() {
        return None;
    }
    let mut cfg = GoogleOAuthConfig::new(parsed.client_id, parsed.client_secret.expose());
    if let Some(scope) = parsed.scope.filter(|s| !s.trim().is_empty()) {
        cfg.scope = scope;
    }
    Some(cfg)
}

pub(crate) fn store_oauth_config_in_keychain(
    kc: &PasswordsKeychain,
    cfg: &GoogleOAuthConfig,
) -> Result<(), String> {
    let mut metadata = std::collections::BTreeMap::new();
    metadata.insert("scope".to_string(), cfg.scope.clone());
    kc.set(SecretPutParams {
        key: "google/oauth_client".to_string(),
        title: "Calendar — Google OAuth Client".to_string(),
        username: cfg.client_id.clone(),
        url: cfg.auth_endpoint.clone(),
        secret: cfg.client_secret.clone(),
        secondary_secret: SecretString::default(),
        metadata,
    })
}

/// Persisted OAuth 2.0 tokens stored in `/boot/home/config/settings/<app_name>/tokens.json`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: SecretString,
    #[serde(default)]
    pub refresh_token: SecretString,
    #[serde(default)]
    pub expires_at_unix: u64,
    #[serde(default)]
    pub token_type: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: SecretString,
}

impl fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredTokens")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at_unix", &self.expires_at_unix)
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("client_id", &self.client_id)
            .finish()
    }
}

impl StoredTokens {
    /// Returns `true` when the access token is empty or within 60 seconds of expiry.
    pub fn is_expired(&self, now_unix: u64) -> bool {
        if self.access_token.is_empty() {
            return true;
        }
        self.expires_at_unix != 0
            && now_unix.saturating_add(TOKEN_REFRESH_SKEW_SECS) >= self.expires_at_unix
    }
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    token_type: String,
    #[serde(default)]
    scope: String,
}

/// Returns Haiku's user settings token path: `/boot/home/config/settings/<app_name>/tokens.json`
/// (with clean `$HOME/.config/<app_name>/tokens.json` fallback on non-Haiku hosts).
pub fn default_tokens_path(app_name: &str) -> PathBuf {
    let clean = sanitize_app_name(app_name);
    #[cfg(target_os = "haiku")]
    {
        PathBuf::from(format!("/boot/home/config/settings/{clean}/tokens.json"))
    }
    #[cfg(not(target_os = "haiku"))]
    {
        if Path::new("/boot/home/config/settings").is_dir() {
            return PathBuf::from(format!("/boot/home/config/settings/{clean}/tokens.json"));
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".config")
                .join(clean)
                .join("tokens.json");
        }
        PathBuf::from(format!("/tmp/{clean}/tokens.json"))
    }
}

/// Returns `<dir>/tokens.json` for custom `--data-dir` or per-account storage.
pub fn tokens_path_in_dir(dir: &Path) -> PathBuf {
    dir.join("tokens.json")
}

fn sanitize_app_name(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(48)
        .collect();
    if clean.is_empty() {
        DEFAULT_APP_NAME.to_string()
    } else {
        clean
    }
}

pub(crate) fn load_tokens_from_file(path: &Path) -> Result<Option<StoredTokens>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = read_regular_text_bounded(path, MAX_TOKEN_FILE_BYTES)?;
    let parsed: StoredTokens =
        serde_json::from_str(&raw).map_err(|e| format!("invalid tokens.json: {e}"))?;
    Ok(Some(parsed))
}

pub(crate) fn store_tokens_in_keychain(
    kc: &PasswordsKeychain,
    tokens: &StoredTokens,
) -> Result<(), String> {
    let mut metadata = std::collections::BTreeMap::new();
    metadata.insert("expires_at_unix".to_string(), tokens.expires_at_unix.to_string());
    metadata.insert("token_type".to_string(), tokens.token_type.clone());
    metadata.insert("scope".to_string(), tokens.scope.clone());
    if !tokens.client_id.is_empty() {
        metadata.insert("client_id".to_string(), tokens.client_id.clone());
    }
    kc.set(SecretPutParams {
        key: "google/tokens".to_string(),
        title: "Calendar — Google OAuth Tokens".to_string(),
        username: tokens.client_id.clone(),
        url: DEFAULT_TOKEN_ENDPOINT.to_string(),
        secret: tokens.access_token.clone(),
        secondary_secret: tokens.refresh_token.clone(),
        metadata,
    })?;
    if !tokens.client_id.is_empty() && !tokens.client_secret.is_empty() {
        let cfg = GoogleOAuthConfig::new(&tokens.client_id, tokens.client_secret.expose())
            .with_scope(if tokens.scope.is_empty() {
                SCOPE_CALENDAR_READWRITE
            } else {
                &tokens.scope
            });
        store_oauth_config_in_keychain(kc, &cfg)?;
    }
    Ok(())
}

/// Loads persisted OAuth tokens from **RenkuPasswords** (auto-migrating `tokens.json`) or `path`.
pub fn load_tokens(path: &Path) -> Result<Option<StoredTokens>, String> {
    let dir = path.parent();
    match probe_keychain(dir) {
        KeychainState::Unlocked(kc) => {
            if let Some(entry) = kc.get("google/tokens")? {
                let client_secret = kc
                    .get("google/oauth_client")
                    .ok()
                    .flatten()
                    .map(|c| c.secret)
                    .unwrap_or_default();
                let expires_at_unix = entry
                    .metadata
                    .get("expires_at_unix")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let client_id = entry
                    .metadata
                    .get("client_id")
                    .cloned()
                    .unwrap_or(entry.username);
                return Ok(Some(StoredTokens {
                    access_token: entry.secret,
                    refresh_token: entry.secondary_secret,
                    expires_at_unix,
                    token_type: entry
                        .metadata
                        .get("token_type")
                        .cloned()
                        .unwrap_or_else(|| "Bearer".to_string()),
                    scope: entry.metadata.get("scope").cloned().unwrap_or_default(),
                    client_id,
                    client_secret,
                }));
            }
            if let Some(legacy) = load_tokens_from_file(path)? {
                store_tokens_in_keychain(&kc, &legacy)?;
                secure_delete_file(path);
                if let Some(d) = dir {
                    mark_vault_storage_active(d);
                }
                return Ok(Some(legacy));
            }
            Ok(None)
        }
        KeychainState::Locked(msg) => Err(msg),
        KeychainState::Unavailable => load_tokens_from_file(path),
    }
}

/// Saves OAuth tokens into **RenkuPasswords** when unlocked (removing `tokens.json`),
/// or atomically with `0o600` permissions when standalone.
pub fn save_tokens(path: &Path, tokens: &StoredTokens) -> Result<(), String> {
    let dir = path.parent();
    match probe_keychain(dir) {
        KeychainState::Unlocked(kc) => {
            store_tokens_in_keychain(&kc, tokens)?;
            secure_delete_file(path);
            if let Some(d) = dir {
                mark_vault_storage_active(d);
            }
            Ok(())
        }
        KeychainState::Locked(msg) => Err(msg),
        KeychainState::Unavailable => {
            let json = Zeroizing::new(
                serde_json::to_string_pretty(tokens)
                    .map_err(|e| format!("failed to serialize tokens: {e}"))?,
            );
            atomic_write_file(path, json.as_bytes(), 0o600, true)
        }
    }
}

/// Generates a cryptographically random URL-safe CSRF `state` token.
pub fn generate_csrf_state() -> Result<String, String> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|e| format!("CSPRNG failed: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

/// Binds an ephemeral `127.0.0.1:0` loopback listener and returns `(listener, redirect_uri)`.
pub fn bind_loopback_listener() -> Result<(TcpListener, String), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("failed to bind OAuth loopback listener: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed reading loopback port: {e}"))?
        .port();
    Ok((listener, format!("http://127.0.0.1:{port}")))
}

/// Builds the Google OAuth 2.0 PKCE authorization URL using `url::Url`.
pub fn build_authorization_url(
    cfg: &GoogleOAuthConfig,
    redirect_uri: &str,
    pkce: &PkcePair,
    state: &str,
) -> Result<Url, String> {
    if cfg.client_id.trim().is_empty() {
        return Err("Google OAuth client_id is required".to_string());
    }
    let mut url = Url::parse(&cfg.auth_endpoint)
        .map_err(|e| format!("invalid auth_endpoint URL: {e}"))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &cfg.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &cfg.scope)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("state", state);
    Ok(url)
}

/// Launches the Google authorization URL in the user's browser via Haiku's native `open` command.
pub fn launch_browser_haiku(auth_url: &Url) -> Result<(), String> {
    if auth_url.scheme() != "https" {
        return Err("refusing non-HTTPS Google OAuth authorization URL".to_string());
    }
    let open_path = Path::new("/boot/system/bin/open");
    if verify_trusted_executable(open_path) {
        return Command::new(open_path)
            .arg(auth_url.as_str())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to launch browser via `/boot/system/bin/open`: {e}"));
    }
    #[cfg(not(target_os = "haiku"))]
    {
        Command::new("open")
            .arg(auth_url.as_str())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to launch browser via `open`: {e}"))
    }
    #[cfg(target_os = "haiku")]
    {
        Err("trusted /boot/system/bin/open executable not found".to_string())
    }
}

/// Parses an OAuth callback URL path/query (e.g. `/?code=abc&state=xyz`), verifies CSRF `state`,
/// and returns the authorization `code`.
pub fn parse_callback_target(target: &str, expected_state: &str) -> Result<String, String> {
    let full = if target.starts_with("http://") || target.starts_with("https://") {
        target.to_string()
    } else if target.starts_with('/') {
        format!("http://127.0.0.1{target}")
    } else {
        format!("http://127.0.0.1/{target}")
    };
    let parsed = Url::parse(&full).map_err(|e| format!("malformed OAuth callback URL: {e}"))?;
    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            _ => {}
        }
    }
    if let Some(err) = error {
        return Err(format!("Google OAuth denied: {err}"));
    }
    if state.as_deref() != Some(expected_state) {
        return Err("OAuth CSRF state mismatch".to_string());
    }
    code.filter(|c| !c.is_empty())
        .ok_or_else(|| "OAuth callback missing authorization code".to_string())
}

/// Extracts and validates the OAuth authorization `code` from an HTTP/1.1 request line.
pub fn parse_callback_request_line(
    request_line: &str,
    expected_state: &str,
) -> Result<String, String> {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" || target.is_empty() {
        return Err("unexpected HTTP method on OAuth loopback callback".to_string());
    }
    parse_callback_target(target, expected_state)
}

/// Waits for a single loopback HTTP callback, validates `state`, replies with a minimal `200 OK`
/// HTML page, and closes the listener.
pub fn accept_loopback_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed setting nonblocking on loopback listener: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let req_line = read_callback_line(&stream)?;
                // Ignore browser favicon requests while waiting for the real OAuth redirect.
                if req_line.contains(" /favicon.ico") {
                    write_loopback_response(&mut stream, "404 Not Found", "Not found");
                    continue;
                }
                let result = parse_callback_request_line(&req_line, expected_state);
                match &result {
                    Ok(_) => write_loopback_response(
                        &mut stream,
                        "200 OK",
                        "<!doctype html><html><body><h3>Authenticated &mdash; you can close this tab.</h3></body></html>",
                    ),
                    Err(_) => write_loopback_response(
                        &mut stream,
                        "400 Bad Request",
                        "<!doctype html><html><body><h3>Authentication failed. You may close this tab.</h3></body></html>",
                    ),
                }
                return result;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err("timed out waiting for Google OAuth browser callback".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("OAuth loopback accept failed: {e}")),
        }
    }
}

fn read_callback_line(stream: &std::net::TcpStream) -> Result<String, String> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = std::io::Read::take(&mut reader, 8192)
        .read_line(&mut line)
        .map_err(|e| format!("failed reading OAuth callback request: {e}"))?;
    if n == 0 {
        return Err("empty OAuth loopback callback".to_string());
    }
    Ok(line)
}

fn write_loopback_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Exchanges an OAuth 2.0 authorization `code` + PKCE `code_verifier` for access/refresh tokens.
pub async fn exchange_code_for_tokens(
    client: &Client,
    cfg: &GoogleOAuthConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<StoredTokens, String> {
    let mut params = vec![
        ("grant_type", "authorization_code"),
        ("client_id", cfg.client_id.as_str()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];
    if !cfg.client_secret.is_empty() {
        params.push(("client_secret", cfg.client_secret.expose()));
    }
    let resp = client
        .post(&cfg.token_endpoint)
        .form(&params)
        .send()
        .await
        .map_err(|e| format!("OAuth token exchange request failed: {}", e.without_url()))?;
    parse_token_response(resp, cfg, None).await
}

/// Refreshes an expired `access_token` using `refresh_token`.
pub async fn refresh_access_token(
    client: &Client,
    cfg: &GoogleOAuthConfig,
    existing: &StoredTokens,
) -> Result<StoredTokens, String> {
    if existing.refresh_token.is_empty() {
        return Err("missing Google OAuth refresh_token; please sign in again".to_string());
    }
    let cid = if !cfg.client_id.is_empty() {
        cfg.client_id.as_str()
    } else {
        existing.client_id.as_str()
    };
    let secret = if !cfg.client_secret.is_empty() {
        cfg.client_secret.expose()
    } else {
        existing.client_secret.expose()
    };
    let mut params = vec![
        ("grant_type", "refresh_token"),
        ("client_id", cid),
        ("refresh_token", existing.refresh_token.expose()),
    ];
    if !secret.is_empty() {
        params.push(("client_secret", secret));
    }
    let resp = client
        .post(&cfg.token_endpoint)
        .form(&params)
        .send()
        .await
        .map_err(|e| format!("OAuth token refresh request failed: {}", e.without_url()))?;
    parse_token_response(resp, cfg, Some(existing)).await
}

async fn parse_token_response(
    resp: reqwest::Response,
    cfg: &GoogleOAuthConfig,
    previous: Option<&StoredTokens>,
) -> Result<StoredTokens, String> {
    let status = resp.status();
    let bytes = read_reqwest_bytes_bounded(resp, 64 * 1024).await?;
    if !status.is_success() {
        return Err(format!("Google OAuth token endpoint returned HTTP {status}"));
    }
    let parsed: TokenEndpointResponse =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid OAuth token JSON: {e}"))?;
    let refresh = parsed
        .refresh_token
        .filter(|s| !s.is_empty())
        .map(SecretString::new)
        .or_else(|| previous.map(|p| p.refresh_token.clone()))
        .unwrap_or_default();
    let expires_at_unix = if parsed.expires_in > 0 {
        now_unix_secs().saturating_add(parsed.expires_in)
    } else {
        0
    };
    Ok(StoredTokens {
        access_token: SecretString::new(parsed.access_token),
        refresh_token: refresh,
        expires_at_unix,
        token_type: if parsed.token_type.is_empty() {
            "Bearer".to_string()
        } else {
            parsed.token_type
        },
        scope: if parsed.scope.is_empty() {
            cfg.scope.clone()
        } else {
            parsed.scope
        },
        client_id: if !cfg.client_id.is_empty() {
            cfg.client_id.clone()
        } else {
            previous.map(|p| p.client_id.clone()).unwrap_or_default()
        },
        client_secret: if !cfg.client_secret.is_empty() {
            cfg.client_secret.clone()
        } else {
            previous
                .map(|p| p.client_secret.clone())
                .unwrap_or_default()
        },
    })
}

/// Executes the full Haiku OAuth 2.0 Desktop loopback + PKCE flow and persists `tokens.json`.
pub async fn authenticate_loopback(
    client: &Client,
    cfg: &GoogleOAuthConfig,
    tokens_path: &Path,
) -> Result<StoredTokens, String> {
    let (listener, redirect_uri) = bind_loopback_listener()?;
    let pkce = PkcePair::generate()?;
    let state = generate_csrf_state()?;
    let auth_url = build_authorization_url(cfg, &redirect_uri, &pkce, &state)?;
    launch_browser_haiku(&auth_url)?;
    let state_bg = state.clone();
    let code = tokio::task::spawn_blocking(move || {
        accept_loopback_callback(listener, &state_bg, CALLBACK_TIMEOUT)
    })
    .await
    .map_err(|e| format!("OAuth callback task failed: {e}"))??;
    let tokens = exchange_code_for_tokens(client, cfg, &code, &redirect_uri, &pkce.verifier).await?;
    save_tokens(tokens_path, &tokens)?;
    Ok(tokens)
}

/// Loads `tokens.json` and automatically refreshes the `access_token` if expired.
pub async fn load_valid_tokens(
    client: &Client,
    cfg: &GoogleOAuthConfig,
    tokens_path: &Path,
) -> Result<StoredTokens, String> {
    let tokens = load_tokens(tokens_path)?
        .ok_or_else(|| "Google Calendar is not authenticated (tokens.json missing)".to_string())?;
    if !tokens.is_expired(now_unix_secs()) {
        return Ok(tokens);
    }
    let refreshed = refresh_access_token(client, cfg, &tokens).await?;
    save_tokens(tokens_path, &refreshed)?;
    Ok(refreshed)
}

/// Google Calendar API v3 `start` / `end` date-time representation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDateTime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleAttendee {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub response_status: Option<String>,
    #[serde(default, rename = "self")]
    pub is_self: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleOrganizer {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleConferenceEntryPoint {
    #[serde(default)]
    pub entry_point_type: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleConferenceData {
    #[serde(default)]
    pub entry_points: Vec<GoogleConferenceEntryPoint>,
}

/// Google Calendar API v3 event resource.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleCalendarEvent {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub start: Option<EventDateTime>,
    #[serde(default)]
    pub end: Option<EventDateTime>,
    #[serde(default)]
    pub recurrence: Vec<String>,
    #[serde(default)]
    pub attendees: Vec<GoogleAttendee>,
    #[serde(default)]
    pub organizer: Option<GoogleOrganizer>,
    #[serde(default)]
    pub hangout_link: Option<String>,
    #[serde(default)]
    pub conference_data: Option<GoogleConferenceData>,
}

/// Google Calendar API v3 `events.list` response.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleEventListResponse {
    #[serde(default)]
    pub items: Vec<GoogleCalendarEvent>,
    #[serde(default)]
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub next_sync_token: Option<String>,
}

/// Result of an incremental (`syncToken`) or full Google Calendar `events.list` fetch.
#[derive(Debug, Clone)]
pub enum GoogleIncrementalResult {
    Full {
        items: Vec<GoogleCalendarEvent>,
        next_sync_token: Option<String>,
        truncated: bool,
    },
    Delta {
        items: Vec<GoogleCalendarEvent>,
        next_sync_token: Option<String>,
    },
    SyncTokenExpired,
}

/// Google Calendar API v3 `calendarList` entry.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleCalendarListEntry {
    pub id: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub background_color: Option<String>,
    #[serde(default)]
    pub access_role: Option<String>,
    #[serde(default)]
    pub primary: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GoogleCalendarListResponse {
    #[serde(default)]
    items: Vec<GoogleCalendarListEntry>,
}

/// Formats the current UTC instant as an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn now_rfc3339_utc() -> String {
    let secs = now_unix_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let date = CivilDate::from_days_since_epoch(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        date.year, date.month, date.day, hh, mm, ss
    )
}

/// Converts a Google Calendar API v3 event into the shared [`CalendarEvent`] model.
pub fn google_event_to_shared(calendar_id: &str, item: GoogleCalendarEvent) -> Option<CalendarEvent> {
    let start_raw = item
        .start
        .as_ref()
        .and_then(|s| s.date_time.as_deref().or(s.date.as_deref()))?;
    let (start_dt_raw, all_day) = CivilDateTime::parse_flexible(start_raw)?;
    let tzid = if all_day {
        None
    } else {
        item.start
            .as_ref()
            .and_then(|s| s.time_zone.as_deref())
            .and_then(normalize_tzid)
            .or_else(|| start_raw.trim().ends_with('Z').then(|| "UTC".to_string()))
    };
    let start_dt = if !all_day
        && let Some(ref tz) = tzid
        && tz != "UTC"
    {
        crate::tz::utc_to_tz(start_dt_raw, tz)
    } else {
        start_dt_raw
    };
    let (end_date, end_time) = item
        .end
        .as_ref()
        .and_then(|e| e.date_time.as_deref().or(e.date.as_deref()))
        .and_then(CivilDateTime::parse_flexible)
        .map_or(
            (
                start_dt.date,
                CivilTime::from_minutes(start_dt.time.minutes_since_midnight().saturating_add(60)),
            ),
            |(edt_raw, e_all)| {
                if all_day || e_all {
                    let incl = if edt_raw.date > start_dt.date {
                        edt_raw.date.add_days(-1)
                    } else {
                        edt_raw.date
                    };
                    (incl, CivilTime { hour: 23, minute: 59 })
                } else if let Some(ref tz) = tzid
                    && tz != "UTC"
                {
                    let edt = crate::tz::utc_to_tz(edt_raw, tz);
                    (edt.date, edt.time)
                } else {
                    (edt_raw.date, edt_raw.time)
                }
            },
        );
    let rrule = item
        .recurrence
        .iter()
        .find_map(|r| RecurrenceRule::parse(r));
    let mut exdates = Vec::new();
    for line in &item.recurrence {
        if let Some((_, rhs)) = line.split_once(':')
            && line.to_ascii_uppercase().starts_with("EXDATE")
        {
            for part in rhs.split(',') {
                if let Some((dt, _)) = CivilDateTime::parse_flexible(part.trim())
                    && !exdates.contains(&dt.date)
                {
                    exdates.push(dt.date);
                }
            }
        }
    }
    let attendees: Vec<EventAttendee> = crate::model::deduplicate_attendees(
        item.attendees
            .into_iter()
            .filter(|a| !a.email.trim().is_empty())
            .take(128)
            .map(|a| EventAttendee {
                email: sanitize_display_text(&a.email, false),
                name: sanitize_display_text(a.display_name.as_deref().unwrap_or(""), false),
                status: AttendeeStatus::parse(
                    a.response_status.as_deref().unwrap_or("needsAction"),
                ),
                is_self: a.is_self,
            })
            .collect(),
    );
    let organizer = item
        .organizer
        .and_then(|o| o.email.or(o.display_name))
        .map(|s| sanitize_display_text(&s, false))
        .filter(|s| !s.is_empty());
    let conf_uri = item
        .conference_data
        .as_ref()
        .and_then(|cd| {
            cd.entry_points
                .iter()
                .find(|ep| ep.entry_point_type.as_deref() == Some("video"))
                .or_else(|| cd.entry_points.first())
                .and_then(|ep| ep.uri.as_deref())
        })
        .or(item.hangout_link.as_deref());
    let loc = sanitize_display_text(item.location.as_deref().unwrap_or(""), false);
    let notes = sanitize_display_text(item.description.as_deref().unwrap_or(""), true);
    let meeting_url = extract_meeting_url(conf_uri, &loc, &notes);
    let clean_id = sanitize_display_text(&item.id, false);
    Some(CalendarEvent {
        uid: clean_id.clone(),
        calendar_id: calendar_id.to_string(),
        title: sanitize_display_text(item.summary.as_deref().unwrap_or("Untitled Event"), false),
        start_date: start_dt.date,
        start_time: start_dt.time,
        end_date,
        end_time,
        all_day,
        location: loc,
        notes,
        rrule,
        alert_minutes: Some(15),
        linked_task_id: None,
        etag: sanitize_display_text(item.etag.as_deref().unwrap_or(""), false),
        remote_href: clean_id,
        modified_unix: now_unix_secs(),
        tzid,
        exdates,
        attendees,
        meeting_url,
        organizer,
    })
}

/// Converts a shared [`CalendarEvent`] into a Google Calendar API v3 JSON body.
pub fn shared_event_to_google_payload(event: &CalendarEvent) -> serde_json::Value {
    let effective_tz = if event.all_day {
        None
    } else {
        Some(
            event
                .tzid
                .as_deref()
                .and_then(normalize_tzid)
                .unwrap_or_else(crate::tz::system_tzid),
        )
    };
    let (start, end) = if event.all_day {
        (
            serde_json::json!({ "date": event.start_date.to_iso() }),
            serde_json::json!({ "date": event.end_date.add_days(1).to_iso() }),
        )
    } else {
        let tz = effective_tz.as_deref().unwrap_or("UTC");
        let s_dt = CivilDateTime::new(event.start_date, event.start_time);
        let e_dt = CivilDateTime::new(event.end_date, event.end_time);
        let s_utc = crate::tz::tz_to_utc(s_dt, tz).to_rfc3339_utc();
        let e_utc = crate::tz::tz_to_utc(e_dt, tz).to_rfc3339_utc();
        (
            serde_json::json!({ "dateTime": s_utc, "timeZone": tz }),
            serde_json::json!({ "dateTime": e_utc, "timeZone": tz }),
        )
    };
    let mut payload = serde_json::json!({
        "summary": event.title,
        "location": event.location,
        "description": event.notes,
        "start": start,
        "end": end,
    });
    let mut rec_lines = Vec::new();
    if let Some(ref rr) = event.rrule {
        rec_lines.push(format!("RRULE:{}", rr.to_ics()));
    }
    if !event.exdates.is_empty() {
        if event.all_day {
            let ds: Vec<String> = event.exdates.iter().map(|d| d.to_ics_date()).collect();
            rec_lines.push(format!("EXDATE;VALUE=DATE:{}", ds.join(",")));
        } else if let Some(ref tz) = event.tzid.as_deref().and_then(normalize_tzid) {
            if tz == "UTC" {
                let vals: Vec<String> = event
                    .exdates
                    .iter()
                    .map(|d| CivilDateTime::new(*d, event.start_time).to_ics_utc())
                    .collect();
                rec_lines.push(format!("EXDATE:{}", vals.join(",")));
            } else {
                let vals: Vec<String> = event
                    .exdates
                    .iter()
                    .map(|d| {
                        format!(
                            "{}T{:02}{:02}00",
                            d.to_ics_date(),
                            event.start_time.hour,
                            event.start_time.minute
                        )
                    })
                    .collect();
                rec_lines.push(format!("EXDATE;TZID={tz}:{}", vals.join(",")));
            }
        } else {
            let vals: Vec<String> = event
                .exdates
                .iter()
                .map(|d| CivilDateTime::new(*d, event.start_time).to_ics_utc())
                .collect();
            rec_lines.push(format!("EXDATE:{}", vals.join(",")));
        }
    }
    if !rec_lines.is_empty() {
        payload["recurrence"] = serde_json::json!(rec_lines);
    }
    let atts: Vec<serde_json::Value> = event
        .attendees
        .iter()
        .map(|a| {
            let mut o = serde_json::json!({
                "email": a.email,
                "responseStatus": a.status.as_google_status(),
            });
            if !a.name.is_empty() {
                o["displayName"] = serde_json::json!(a.name);
            }
            o
        })
        .collect();
    payload["attendees"] = serde_json::json!(atts);
    payload
}

/// Builds a minimal Google Calendar API v3 PATCH payload updating only `attendees`
/// so invited guests (who cannot modify title/time) can cleanly Accept, Maybe, or Decline.
pub fn attendees_rsvp_google_payload(attendees: &[EventAttendee]) -> serde_json::Value {
    let atts: Vec<serde_json::Value> = attendees
        .iter()
        .map(|a| {
            let mut o = serde_json::json!({
                "email": a.email,
                "responseStatus": a.status.as_google_status(),
            });
            if !a.name.is_empty() {
                o["displayName"] = serde_json::json!(a.name);
            }
            o
        })
        .collect();
    serde_json::json!({ "attendees": atts })
}

/// Async Google Calendar API v3 client with automatic token refresh on expiry or HTTP 401.
pub struct GoogleCalendarClient {
    http: Client,
    config: GoogleOAuthConfig,
    tokens: StoredTokens,
    tokens_path: Option<PathBuf>,
}

impl GoogleCalendarClient {
    /// Creates a client using in-memory tokens (optionally persisting refreshes to `tokens_path`).
    pub fn new(
        config: GoogleOAuthConfig,
        tokens: StoredTokens,
        tokens_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        Ok(Self {
            http: build_http_client()?,
            config,
            tokens,
            tokens_path,
        })
    }

    /// Loads tokens from `tokens_path` (refreshing if expired) and returns a ready client.
    pub async fn from_tokens_file(
        config: GoogleOAuthConfig,
        tokens_path: PathBuf,
    ) -> Result<Self, String> {
        let http = build_http_client()?;
        let tokens = load_valid_tokens(&http, &config, &tokens_path).await?;
        Ok(Self {
            http,
            config,
            tokens,
            tokens_path: Some(tokens_path),
        })
    }

    pub fn tokens(&self) -> &StoredTokens {
        &self.tokens
    }

    async fn ensure_fresh_token(&mut self) -> Result<(), String> {
        if !self.tokens.is_expired(now_unix_secs()) {
            return Ok(());
        }
        self.force_refresh_token().await
    }

    async fn force_refresh_token(&mut self) -> Result<(), String> {
        let refreshed = refresh_access_token(&self.http, &self.config, &self.tokens).await?;
        if let Some(ref path) = self.tokens_path {
            save_tokens(path, &refreshed)?;
        }
        self.tokens = refreshed;
        Ok(())
    }

    async fn send_authed(
        &mut self,
        method: Method,
        url: Url,
        json_body: Option<&serde_json::Value>,
    ) -> Result<(StatusCode, Vec<u8>), String> {
        self.ensure_fresh_token().await?;
        for attempt in 0..2 {
            let auth = Zeroizing::new(format!("Bearer {}", self.tokens.access_token.expose()));
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .header(AUTHORIZATION, auth.as_str())
                .header(ACCEPT, "application/json");
            if let Some(body) = json_body {
                req = req.header(CONTENT_TYPE, "application/json").json(body);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("Google Calendar API request failed: {}", e.without_url()))?;
            let status = resp.status();
            let bytes = read_reqwest_bytes_bounded(resp, 8 * 1024 * 1024).await?;
            if status == StatusCode::UNAUTHORIZED
                && attempt == 0
                && !self.tokens.refresh_token.is_empty()
            {
                self.force_refresh_token().await?;
                continue;
            }
            return Ok((status, bytes));
        }
        Err("Google Calendar API request failed after token refresh retry".to_string())
    }

    /// Lists all calendars accessible to the authenticated Google account.
    pub async fn list_calendars(&mut self) -> Result<Vec<GoogleCalendarListEntry>, String> {
        let url = Url::parse(&format!("{}/users/me/calendarList", self.config.api_base))
            .map_err(|e| format!("invalid calendarList URL: {e}"))?;
        let (status, bytes) = self.send_authed(Method::GET, url, None).await?;
        if !status.is_success() {
            return Err(format!("Google Calendar calendarList failed (HTTP {status})"));
        }
        let parsed: GoogleCalendarListResponse = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Google calendarList JSON: {e}"))?;
        Ok(parsed.items)
    }

    /// Lists upcoming events from `calendar_id` (`singleEvents=true`, `orderBy=startTime`,
    /// `timeMin` defaulting to the current RFC 3339 timestamp).
    pub async fn list_events(
        &mut self,
        calendar_id: &str,
        time_min_rfc3339: Option<&str>,
    ) -> Result<Vec<GoogleCalendarEvent>, String> {
        let default_time_min = now_rfc3339_utc();
        let time_min = time_min_rfc3339.unwrap_or(&default_time_min);
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..8 {
            let mut url = calendar_events_url(&self.config.api_base, calendar_id)?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("singleEvents", "true");
                q.append_pair("orderBy", "startTime");
                q.append_pair("maxResults", "250");
                if !time_min.is_empty() {
                    q.append_pair("timeMin", time_min);
                }
                if let Some(ref pt) = page_token {
                    q.append_pair("pageToken", pt);
                }
            }
            let (status, bytes) = self.send_authed(Method::GET, url, None).await?;
            if !status.is_success() {
                return Err(format!("Google Calendar events fetch failed (HTTP {status})"));
            }
            let parsed: GoogleEventListResponse = serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid Google events JSON: {e}"))?;
            all.extend(parsed.items);
            page_token = parsed.next_page_token.filter(|t| !t.is_empty());
            if page_token.is_none() {
                break;
            }
        }
        Ok(all)
    }

    /// Lists events incrementally when `sync_token` is supplied (returning `SyncTokenExpired`
    /// on HTTP 410 Gone so the caller can fall back to a full sync), or performs a full
    /// sync-token-capable sync (omitting `singleEvents`/`orderBy` per Google Calendar API v3
    /// so `nextSyncToken` is returned and master recurring events are preserved cleanly).
    pub async fn list_events_incremental(
        &mut self,
        calendar_id: &str,
        sync_token: Option<&str>,
        time_min_rfc3339: Option<&str>,
    ) -> Result<GoogleIncrementalResult, String> {
        let is_delta = sync_token.is_some_and(|t| !t.trim().is_empty());
        let time_min = time_min_rfc3339.unwrap_or("");
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;
        let mut next_sync_token: Option<String> = None;
        for _ in 0..40 {
            let mut url = calendar_events_url(&self.config.api_base, calendar_id)?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("maxResults", "250");
                if let Some(tok) = sync_token.filter(|t| !t.trim().is_empty()) {
                    q.append_pair("syncToken", tok.trim());
                    q.append_pair("showDeleted", "true");
                } else if !time_min.is_empty() {
                    q.append_pair("timeMin", time_min);
                }
                if let Some(ref pt) = page_token {
                    q.append_pair("pageToken", pt);
                }
            }
            let (status, bytes) = self.send_authed(Method::GET, url, None).await?;
            if status == StatusCode::GONE && is_delta {
                return Ok(GoogleIncrementalResult::SyncTokenExpired);
            }
            if !status.is_success() {
                return Err(format!("Google Calendar events fetch failed (HTTP {status})"));
            }
            let parsed: GoogleEventListResponse = serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid Google events JSON: {e}"))?;
            all.extend(parsed.items);
            if let Some(nst) = parsed.next_sync_token.filter(|s| !s.trim().is_empty()) {
                next_sync_token = Some(sanitize_display_text(&nst, false));
            }
            page_token = parsed.next_page_token.filter(|t| !t.is_empty());
            if page_token.is_none() {
                break;
            }
        }
        let truncated = page_token.is_some();
        if is_delta {
            Ok(GoogleIncrementalResult::Delta {
                items: all,
                next_sync_token: if truncated { None } else { next_sync_token },
            })
        } else {
            Ok(GoogleIncrementalResult::Full {
                items: all,
                next_sync_token: if truncated { None } else { next_sync_token },
                truncated,
            })
        }
    }

    /// Convenience wrapper listing upcoming events from the user's `"primary"` calendar.
    pub async fn list_primary_events(&mut self) -> Result<Vec<GoogleCalendarEvent>, String> {
        self.list_events("primary", None).await
    }

    /// Creates a new event on Google Calendar (`POST /calendars/{id}/events`).
    pub async fn create_event(
        &mut self,
        calendar_id: &str,
        event: &CalendarEvent,
    ) -> Result<GoogleCalendarEvent, String> {
        let url = calendar_events_url(&self.config.api_base, calendar_id)?;
        let payload = shared_event_to_google_payload(event);
        let (status, bytes) = self.send_authed(Method::POST, url, Some(&payload)).await?;
        if !status.is_success() {
            return Err(format!("Google Calendar create event failed (HTTP {status})"));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Google create event JSON: {e}"))
    }

    /// Updates an existing event on Google Calendar (`PATCH /calendars/{id}/events/{eventId}`).
    pub async fn update_event(
        &mut self,
        calendar_id: &str,
        event_id: &str,
        event: &CalendarEvent,
    ) -> Result<GoogleCalendarEvent, String> {
        let url = calendar_event_item_url(&self.config.api_base, calendar_id, event_id)?;
        let payload = shared_event_to_google_payload(event);
        let (status, bytes) = self.send_authed(Method::PATCH, url, Some(&payload)).await?;
        if !status.is_success() {
            return Err(format!("Google Calendar update event failed (HTTP {status})"));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Google update event JSON: {e}"))
    }

    /// Patches only the `attendees` RSVP list on Google Calendar (`PATCH /calendars/{id}/events/{eventId}`),
    /// allowing both organizers and non-organizer guests to Accept / Maybe / Decline without HTTP 403.
    pub async fn patch_event_rsvp(
        &mut self,
        calendar_id: &str,
        event_id: &str,
        attendees: &[EventAttendee],
    ) -> Result<GoogleCalendarEvent, String> {
        let url = calendar_event_item_url(&self.config.api_base, calendar_id, event_id)?;
        let payload = attendees_rsvp_google_payload(attendees);
        let (status, bytes) = self.send_authed(Method::PATCH, url, Some(&payload)).await?;
        if !status.is_success() {
            return Err(format!("Google Calendar RSVP update failed (HTTP {status})"));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Google RSVP update JSON: {e}"))
    }

    /// Deletes an event from Google Calendar (`DELETE /calendars/{id}/events/{eventId}`).
    pub async fn delete_event(&mut self, calendar_id: &str, event_id: &str) -> Result<(), String> {
        let url = calendar_event_item_url(&self.config.api_base, calendar_id, event_id)?;
        let (status, _) = self.send_authed(Method::DELETE, url, None).await?;
        if status.is_success() || status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
            return Ok(());
        }
        Err(format!("Google Calendar delete event failed (HTTP {status})"))
    }

    /// Moves an event between two calendars within the same Google account.
    pub async fn move_event_to_calendar(
        &mut self,
        src_calendar_id: &str,
        event_id: &str,
        dst_calendar_id: &str,
    ) -> Result<GoogleCalendarEvent, String> {
        let mut url = calendar_event_item_url(&self.config.api_base, src_calendar_id, event_id)?;
        url.path_segments_mut()
            .map_err(|()| "invalid Google Calendar API base URL".to_string())?
            .push("move");
        url.query_pairs_mut()
            .append_pair("destination", dst_calendar_id);
        let (status, bytes) = self.send_authed(Method::POST, url, None).await?;
        if !status.is_success() {
            return Err(format!("Google Calendar move event failed (HTTP {status})"));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid Google move event JSON: {e}"))
    }
}

fn validate_google_path_id(id: &str, label: &str) -> Result<(), String> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || id.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(format!("invalid Google Calendar {label}"));
    }
    Ok(())
}

fn calendar_events_url(api_base: &str, calendar_id: &str) -> Result<Url, String> {
    validate_google_path_id(calendar_id, "calendar_id")?;
    let mut url = Url::parse(api_base).map_err(|e| format!("invalid api_base URL: {e}"))?;
    url.path_segments_mut()
        .map_err(|()| "api_base cannot be a base URL".to_string())?
        .pop_if_empty()
        .push("calendars")
        .push(calendar_id)
        .push("events");
    Ok(url)
}

fn calendar_event_item_url(
    api_base: &str,
    calendar_id: &str,
    event_id: &str,
) -> Result<Url, String> {
    validate_google_path_id(event_id, "event_id")?;
    let mut url = calendar_events_url(api_base, calendar_id)?;
    url.path_segments_mut()
        .map_err(|()| "api_base cannot be a base URL".to_string())?
        .push(event_id);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    #[test]
    fn build_authorization_url_includes_pkce_offline_consent_and_state() {
        let cfg = GoogleOAuthConfig::readonly("client-123.apps.googleusercontent.com", "sec-456");
        let pkce = PkcePair {
            verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".to_string(),
            challenge: PkcePair::s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        };
        let url = build_authorization_url(&cfg, "http://127.0.0.1:43210", &pkce, "csrf-xyz")
            .expect("build auth url");
        let pairs: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            pairs.get("client_id").map(String::as_str),
            Some("client-123.apps.googleusercontent.com")
        );
        assert_eq!(
            pairs.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:43210")
        );
        assert_eq!(
            pairs.get("scope").map(String::as_str),
            Some(SCOPE_CALENDAR_READONLY)
        );
        assert_eq!(
            pairs.get("code_challenge").map(String::as_str),
            Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
        );
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(pairs.get("access_type").map(String::as_str), Some("offline"));
        assert_eq!(pairs.get("prompt").map(String::as_str), Some("consent"));
        assert_eq!(pairs.get("state").map(String::as_str), Some("csrf-xyz"));
    }

    #[test]
    fn parse_callback_request_validates_state_and_extracts_code() {
        let code = parse_callback_request_line(
            "GET /?state=csrf-ok&code=4%2F0AfJohX_abc&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcalendar HTTP/1.1\r\n",
            "csrf-ok",
        )
        .expect("valid callback");
        assert_eq!(code, "4/0AfJohX_abc");

        assert!(parse_callback_request_line(
            "GET /?state=wrong&code=abc HTTP/1.1\r\n",
            "csrf-ok"
        )
        .is_err());
        assert!(parse_callback_request_line(
            "GET /?error=access_denied&state=csrf-ok HTTP/1.1\r\n",
            "csrf-ok"
        )
        .is_err());
        assert!(parse_callback_request_line(
            "POST /?state=csrf-ok&code=abc HTTP/1.1\r\n",
            "csrf-ok"
        )
        .is_err());
    }

    #[test]
    fn token_serialization_persistence_and_expiry_work_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "renku-gcal-tok-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let path = tokens_path_in_dir(&dir);
        let tokens = StoredTokens {
            access_token: SecretString::new("ya29.test-access"),
            refresh_token: SecretString::new("1//test-refresh"),
            expires_at_unix: 2_000_000_000,
            token_type: "Bearer".to_string(),
            scope: SCOPE_CALENDAR_READWRITE.to_string(),
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csec"),
        };
        assert!(!format!("{tokens:?}").contains("ya29.test-access"));
        assert!(!tokens.is_expired(1_999_999_000));
        assert!(tokens.is_expired(1_999_999_950));

        save_tokens(&path, &tokens).expect("save tokens");
        let loaded = load_tokens(&path).expect("load").expect("present");
        assert_eq!(loaded.access_token.expose(), "ya29.test-access");
        assert_eq!(loaded.refresh_token.expose(), "1//test-refresh");
        assert_eq!(loaded.expires_at_unix, 2_000_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn google_event_deserializes_and_roundtrips_with_shared_calendar_event() {
        let json = r#"{
            "id": "evt-42",
            "summary": "Design Review",
            "location": "Studio B",
            "description": "Discuss Q1 roadmap",
            "etag": "\"etag-42\"",
            "start": { "dateTime": "2026-12-30T14:00:00Z" },
            "end": { "dateTime": "2026-12-30T15:30:00Z" },
            "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=WE"]
        }"#;
        let g_ev: GoogleCalendarEvent = serde_json::from_str(json).expect("deserialize");
        let shared = google_event_to_shared("cal-google", g_ev).expect("convert to shared");
        assert_eq!(shared.uid, "evt-42");
        assert_eq!(shared.calendar_id, "cal-google");
        assert_eq!(shared.title, "Design Review");
        assert_eq!(shared.start_date, CivilDate::new(2026, 12, 30).unwrap());
        assert_eq!(shared.start_time, CivilTime { hour: 14, minute: 0 });
        assert_eq!(shared.end_time, CivilTime { hour: 15, minute: 30 });

        let payload = shared_event_to_google_payload(&shared);
        assert_eq!(payload["summary"], "Design Review");
        assert_eq!(payload["start"]["dateTime"], "2026-12-30T14:00:00Z");
        assert_eq!(payload["end"]["dateTime"], "2026-12-30T15:30:00Z");

        // Floating local event (tzid: None) must serialize with system_tzid() and round-trip
        // back to the exact same local wall-clock time without a timezone shift!
        let local_day = CivilDate::new(2027, 1, 2).unwrap();
        let local_ev = CalendarEvent::new(
            "cal-google",
            "Local Time Check",
            local_day,
            CivilTime { hour: 11, minute: 15 },
            local_day,
            CivilTime { hour: 12, minute: 0 },
        )
        .unwrap();
        assert!(local_ev.tzid.is_none());
        let local_payload = shared_event_to_google_payload(&local_ev);
        assert_eq!(
            local_payload["start"]["timeZone"].as_str(),
            Some(crate::tz::system_tzid().as_str())
        );
        let round_item: GoogleCalendarEvent = serde_json::from_value(serde_json::json!({
            "id": "g-local-rt",
            "summary": local_payload["summary"],
            "start": local_payload["start"],
            "end": local_payload["end"],
        }))
        .unwrap();
        let round_shared = google_event_to_shared("cal-google", round_item).unwrap();
        let (disp_d, disp_st, _, disp_et) = round_shared.display_local_bounds();
        assert_eq!(disp_d, local_day);
        assert_eq!(disp_st, CivilTime { hour: 11, minute: 15 });
        assert_eq!(disp_et, CivilTime { hour: 12, minute: 0 });
    }

    #[tokio::test]
    async fn loopback_callback_token_refresh_on_401_and_crud_end_to_end() {
        // 1. Verify loopback callback server accepts GET, checks state, returns 200 OK HTML
        let (cb_listener, redirect_uri) = bind_loopback_listener().expect("bind loopback");
        let cb_task = tokio::task::spawn_blocking(move || {
            accept_loopback_callback(cb_listener, "state-99", Duration::from_secs(5))
        });
        let http = build_http_client().expect("http client");
        let cb_resp = http
            .get(format!("{redirect_uri}/?code=auth-code-7&state=state-99"))
            .send()
            .await
            .expect("send loopback callback");
        assert_eq!(cb_resp.status(), StatusCode::OK);
        let html = cb_resp.text().await.expect("html");
        assert!(html.contains("Authenticated"));
        assert_eq!(cb_task.await.unwrap().unwrap(), "auth-code-7");

        // 2. Spin up a local mock Google OAuth + Calendar API v3 server to test 401 refresh + CRUD
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock google");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (rd, mut wr) = sock.split();
                let mut br = tokio::io::BufReader::new(rd);
                let mut req_line = String::new();
                if br.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let mut auth = String::new();
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if br.read_line(&mut h).await.unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_string();
                        } else if k.eq_ignore_ascii_case("content-length") {
                            clen = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = br.read_exact(&mut body).await;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let (status, resp_body) = if method == "POST" && path == "/token" {
                    (
                        "200 OK",
                        r#"{"access_token":"fresh-tok","expires_in":3600,"token_type":"Bearer"}"#,
                    )
                } else if auth != "Bearer fresh-tok" {
                    ("401 Unauthorized", r#"{"error":"invalid_token"}"#)
                } else if method == "GET" && path.contains("/calendars/primary/events") {
                    assert!(path.contains("singleEvents=true"));
                    assert!(path.contains("orderBy=startTime"));
                    assert!(path.contains("timeMin="));
                    (
                        "200 OK",
                        r#"{"items":[{"id":"g1","summary":"Primary Meeting","start":{"dateTime":"2026-12-30T11:00:00Z"},"end":{"dateTime":"2026-12-30T12:00:00Z"}}]}"#,
                    )
                } else if method == "POST" && path.ends_with("/move?destination=work") {
                    ("200 OK", r#"{"id":"g1","summary":"Primary Meeting"}"#)
                } else if method == "POST" && path.ends_with("/calendars/primary/events") {
                    ("200 OK", r#"{"id":"g2","summary":"Created"}"#)
                } else if method == "PATCH" && path.ends_with("/calendars/primary/events/g2") {
                    ("200 OK", r#"{"id":"g2","summary":"Updated"}"#)
                } else if method == "DELETE" && path.ends_with("/calendars/primary/events/g2") {
                    ("204 No Content", "")
                } else {
                    ("404 Not Found", r#"{"error":"not_found"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = wr.write_all(resp.as_bytes()).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("renku-gcal-e2e-{}", std::process::id()));
        let tok_path = tokens_path_in_dir(&dir);
        let cfg = GoogleOAuthConfig::new("cid-1", "csec-1")
            .with_token_endpoint(format!("http://{addr}/token"))
            .with_api_base(format!("http://{addr}"));
        let stale = StoredTokens {
            access_token: SecretString::new("stale-tok"),
            refresh_token: SecretString::new("refresh-1"),
            expires_at_unix: now_unix_secs() + 3600,
            token_type: "Bearer".to_string(),
            scope: SCOPE_CALENDAR_READWRITE.to_string(),
            client_id: "cid-1".to_string(),
            client_secret: SecretString::new("csec-1"),
        };
        let mut gcal = GoogleCalendarClient::new(cfg, stale, Some(tok_path.clone())).unwrap();

        // First call gets 401 -> auto-refreshes to "fresh-tok" -> retries & succeeds!
        let events = gcal.list_primary_events().await.expect("list_primary_events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].summary.as_deref(), Some("Primary Meeting"));
        let persisted = load_tokens(&tok_path).unwrap().unwrap();
        assert_eq!(persisted.access_token.expose(), "fresh-tok");
        assert_eq!(persisted.refresh_token.expose(), "refresh-1");

        // Shared CalendarEvent Create -> Patch -> Move -> Delete
        let d = CivilDate::new(2026, 12, 30).unwrap();
        let ev = CalendarEvent::new(
            "cal-g",
            "Created",
            d,
            CivilTime { hour: 9, minute: 0 },
            d,
            CivilTime { hour: 10, minute: 0 },
        )
        .unwrap();
        let created = gcal.create_event("primary", &ev).await.expect("create");
        assert_eq!(created.id, "g2");
        let updated = gcal.update_event("primary", "g2", &ev).await.expect("update");
        assert_eq!(updated.summary.as_deref(), Some("Updated"));
        let rsvp_patched = gcal
            .patch_event_rsvp(
                "primary",
                "g2",
                &[crate::model::EventAttendee {
                    email: "me@example.com".to_string(),
                    name: "Me".to_string(),
                    status: AttendeeStatus::Tentative,
                    is_self: true,
                }],
            )
            .await
            .expect("patch_event_rsvp");
        assert_eq!(rsvp_patched.id, "g2");
        let moved = gcal
            .move_event_to_calendar("primary", "g1", "work")
            .await
            .expect("move");
        assert_eq!(moved.id, "g1");
        gcal.delete_event("primary", "g2").await.expect("delete");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn google_event_parses_tzid_attendees_and_hangout_link() {
        let json = r#"{
            "id": "g-meet-1",
            "summary": "Design Sync",
            "start": { "dateTime": "2026-12-31T14:00:00Z", "timeZone": "Europe/Paris" },
            "end": { "dateTime": "2026-12-31T15:00:00Z", "timeZone": "Europe/Paris" },
            "hangoutLink": "https://meet.google.com/xyz-abcd-efg",
            "organizer": { "email": "lead@example.com" },
            "attendees": [
                { "email": "me@example.com", "responseStatus": "accepted", "self": true },
                { "email": "ME@example.com", "displayName": "Me", "responseStatus": "needsAction" },
                { "email": "dev@example.com", "responseStatus": "needsAction" }
            ],
            "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=TH", "EXDATE;VALUE=DATE:20270107"]
        }"#;
        let item: GoogleCalendarEvent = serde_json::from_str(json).unwrap();
        let shared = google_event_to_shared("cal-g", item).unwrap();
        assert_eq!(shared.tzid.as_deref(), Some("Europe/Paris"));
        // 14:00Z in winter Europe/Paris (UTC+1) must be stored as 15:00 wall time,
        // and round-trip back to 14:00:00Z with zero drift!
        assert_eq!(shared.start_time, CivilTime { hour: 15, minute: 0 });
        assert_eq!(shared.end_time, CivilTime { hour: 16, minute: 0 });
        assert_eq!(
            shared.meeting_url.as_deref(),
            Some("https://meet.google.com/xyz-abcd-efg")
        );
        assert_eq!(shared.organizer.as_deref(), Some("lead@example.com"));
        assert_eq!(shared.attendees.len(), 2);
        assert!(shared.attendees[0].is_self);
        assert_eq!(shared.attendees[0].status, AttendeeStatus::Accepted);
        assert_eq!(shared.exdates, vec![CivilDate::new(2027, 1, 7).unwrap()]);

        let payload = shared_event_to_google_payload(&shared);
        assert_eq!(payload["start"]["timeZone"], "Europe/Paris");
        assert_eq!(payload["start"]["dateTime"], "2026-12-31T14:00:00Z");
        assert_eq!(payload["end"]["dateTime"], "2026-12-31T15:00:00Z");
        assert_eq!(payload["attendees"][0]["responseStatus"], "accepted");
        assert_eq!(
            payload["recurrence"][1],
            "EXDATE;TZID=Europe/Paris:20270107T150000"
        );

        // Minimal RSVP PATCH payload only carries attendees (safe for invited non-organizers)
        let rsvp_patch = attendees_rsvp_google_payload(&shared.attendees);
        assert!(rsvp_patch.get("summary").is_none());
        assert_eq!(rsvp_patch["attendees"].as_array().unwrap().len(), 2);
        assert_eq!(rsvp_patch["attendees"][0]["responseStatus"], "accepted");
        assert_eq!(rsvp_patch["attendees"][1]["responseStatus"], "needsAction");

        // Clearing all participants emits an explicit empty attendees array so Google deletes them
        let mut cleared = shared.clone();
        cleared.attendees.clear();
        let cleared_payload = shared_event_to_google_payload(&cleared);
        assert_eq!(cleared_payload["attendees"], serde_json::json!([]));

        assert!(calendar_events_url(DEFAULT_API_BASE, "..").is_err());
        assert!(calendar_event_item_url(DEFAULT_API_BASE, "primary", ".").is_err());
    }
}
