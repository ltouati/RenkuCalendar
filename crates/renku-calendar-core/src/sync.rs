// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust HTTP/1.1 + `rustls` TLS sync engine for:
//! - **Google Calendar (Google Agenda)**: OAuth 2.0 PKCE + Google Calendar REST API v3
//! - **Apple iCloud Calendar**: CalDAV (`https://caldav.icloud.com/`, including sharded
//!   `pNN-caldav.icloud.com` hosts) + app-specific password
//! - **Generic CalDAV**: Nextcloud, Fastmail, Radicale, Baïkal (`PROPFIND` / `REPORT` / `PUT`)
//! - **ICS / `webcal://` Subscriptions**: read-only RFC 5545 feeds
//!
//! Security invariants:
//! - HTTPS (verified against cached Mozilla WebPKI roots via `rustls` + `rustls-rustcrypto`)
//!   is required for all non-loopback hosts. Plain HTTP is allowed strictly for loopback IPs
//!   (verified post-DNS via `ip().is_loopback()`).
//! - HTTP status/header/chunk lines are strictly bounded (8 KiB/line, 128 headers, 8 MiB body),
//!   rejecting `Transfer-Encoding` + `Content-Length` smuggling and duplicate `Content-Length`.
//! - Request-line / header injection (spaces, controls, CRLF, `:`) and HTTPS→HTTP downgrades
//!   are rejected; calendar/list IDs use SHA-256 hashes to prevent Nextcloud prefix collisions;
//!   event/task upserts are strictly scoped to `(calendar_id, uid)` / `(list_id, uid)`.

use crate::datetime::now_unix_secs;
use crate::fs_util::{sanitize_display_text, stable_hash_hex};
use crate::google_calendar::{
    self, DEFAULT_API_BASE, DEFAULT_APP_NAME, DEFAULT_TOKEN_ENDPOINT, GoogleCalendarClient,
    GoogleIncrementalResult, GoogleOAuthConfig, StoredTokens, default_tokens_path,
    google_event_to_shared, load_tokens, run_async, tokens_path_in_dir,
};
use crate::icloud_calendar::{
    IcloudCalendarClient, IcloudCredentials, SyncCollectionResult, default_icloud_config_path,
    icloud_config_path_in_dir, icloud_event_to_shared, load_icloud_credentials,
    resolve_icloud_href, validate_icloud_url,
};
use crate::ics::{parse_ics, serialize_ics};
use crate::model::{
    AccountCredential, AccountProvider, COLOR_BLUE, COLOR_GREEN, COLOR_TEAL, CalendarAccount,
    CalendarEvent, CalendarSource, CalendarWorkspace, PALETTE_COLORS, TaskItem, TaskList,
};
use crate::secret::PkcePair;
use crate::store::CalendarStore;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use quick_xml::Reader;
use quick_xml::events::Event as XmlEvent;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;
use zeroize::Zeroizing;

const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTTP_LINE_BYTES: usize = 8 * 1024;
const MAX_HTTP_HEADERS: usize = 128;
const MAX_HTTP_CHUNKS: usize = 8192;
const MAX_XML_DEPTH: usize = 64;
const MAX_COLLECTIONS_PER_ACCOUNT: usize = 64;
const MAX_RESOURCES_PER_COLLECTION: usize = 4096;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

static TLS_CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7f || b == b'#')
        {
            return Err("URL contains forbidden whitespace, control, or fragment characters".to_string());
        }

        let lower_prefix = trimmed.get(..10).unwrap_or(trimmed).to_ascii_lowercase();
        let (https, rest) = if lower_prefix.starts_with("webcal://") {
            (true, &trimmed[9..])
        } else if lower_prefix.starts_with("https://") {
            (true, &trimmed[8..])
        } else if lower_prefix.starts_with("http://") {
            (false, &trimmed[7..])
        } else {
            return Err("URL must begin with https://, webcal://, or http://localhost".to_string());
        };

        let (authority, path_and_query) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/".to_string()),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err("URL authority must not be empty or contain embedded credentials".to_string());
        }

        let (host, port) = if authority.starts_with('[') {
            let bracket_end = authority
                .find(']')
                .ok_or_else(|| "unterminated IPv6 bracket in URL".to_string())?;
            let h = authority[..=bracket_end].to_string();
            let tail = &authority[bracket_end + 1..];
            let p = if tail.is_empty() {
                if https { 443 } else { 80 }
            } else if let Some(port_str) = tail.strip_prefix(':') {
                port_str
                    .parse::<u16>()
                    .map_err(|_| "invalid port in URL".to_string())?
            } else {
                return Err("malformed authority after IPv6 literal".to_string());
            };
            (h, p)
        } else if authority.contains(']') {
            return Err("malformed bracket in URL authority".to_string());
        } else if let Some((h, port_str)) = authority.rsplit_once(':') {
            let p = port_str
                .parse::<u16>()
                .map_err(|_| "invalid port in URL".to_string())?;
            (h.to_string(), p)
        } else {
            (authority.to_string(), if https { 443 } else { 80 })
        };

        if host.is_empty() {
            return Err("URL host is empty".to_string());
        }

        let is_loopback = matches!(
            host.to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "[::1]"
        );
        if !https && !is_loopback {
            return Err(format!(
                "refusing insecure http:// connection to non-loopback host '{host}'; use https://"
            ));
        }

        Ok(Self {
            https,
            host,
            port,
            path_and_query,
        })
    }

    pub fn host_header(&self) -> String {
        let default_port = if self.https { 443 } else { 80 };
        if self.port == default_port {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn to_url_string(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!("{scheme}://{}{}", self.host_header(), self.path_and_query)
    }

    pub fn resolve_href(&self, href: &str) -> Result<Self, String> {
        let h = href.trim();
        if h.is_empty() || h.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'#') {
            return Err("href contains forbidden whitespace or control characters".to_string());
        }
        let low = h.get(..8).unwrap_or(h).to_ascii_lowercase();
        if low.starts_with("https://") || low.starts_with("http://") {
            let target = Self::parse(h)?;
            if target.https != self.https {
                return Err("refusing cross-scheme href redirect".to_string());
            }
            let same_origin =
                target.host.eq_ignore_ascii_case(&self.host) && target.port == self.port;
            let icloud_shard = self.https
                && target.https
                && is_icloud_caldav_host(&self.host)
                && is_icloud_caldav_host(&target.host);
            if !same_origin && !icloud_shard {
                return Err(format!(
                    "refusing cross-origin href to '{}' from '{}'",
                    target.host, self.host
                ));
            }
            return Ok(target);
        }
        let path = if h.starts_with('/') {
            h.to_string()
        } else {
            let base = self
                .path_and_query
                .rsplit_once('/')
                .map_or("/", |(p, _)| p);
            format!("{base}/{h}")
        };
        Ok(Self {
            https: self.https,
            host: self.host.clone(),
            port: self.port,
            path_and_query: path,
        })
    }
}

fn is_icloud_caldav_host(host: &str) -> bool {
    crate::icloud_calendar::is_icloud_caldav_host(host)
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn tls_client_config() -> Result<Arc<ClientConfig>, String> {
    TLS_CONFIG
        .get_or_init(|| {
            let mut root_store = RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls_rustcrypto::provider());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("TLS protocol config failed: {e}"))?
                .with_root_certificates(root_store)
                .with_no_client_auth();
            Ok(Arc::new(cfg))
        })
        .clone()
}

fn is_valid_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_private_or_link_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Performs a single bounded HTTP/1.1 request (over TLS for `https://`, or TCP for verified loopback `http://`).
pub fn http_request(
    method: &str,
    url: &ParsedUrl,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpResponse, String> {
    if !is_valid_http_token(method) {
        return Err("invalid HTTP method".to_string());
    }
    for (k, v) in extra_headers {
        if !is_valid_http_token(k) || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err("invalid HTTP header characters".to_string());
        }
    }

    // Keep IPv6 brackets intact for `to_socket_addrs` (e.g. `[::1]:8080`).
    let addr_str = format!("{}:{}", url.host, url.port);
    let sock_addr = addr_str
        .to_socket_addrs()
        .map_err(|e| format!("DNS resolution failed for {}: {e}", url.host))?
        .next()
        .ok_or_else(|| format!("no address found for {}", url.host))?;

    if !url.https && !sock_addr.ip().is_loopback() {
        return Err(format!(
            "refusing insecure http:// connection to non-loopback address {}",
            sock_addr.ip()
        ));
    }
    let host_is_loopback = matches!(
        url.host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]"
    );
    if url.https && !host_is_loopback && is_private_or_link_local_ip(sock_addr.ip()) {
        return Err(format!(
            "refusing connection to loopback/link-local address {}",
            sock_addr.ip()
        ));
    }

    let stream = TcpStream::connect_timeout(&sock_addr, HTTP_TIMEOUT)
        .map_err(|e| format!("connection failed to {}: {e}", url.host))?;
    let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));

    let mut req = Zeroizing::new(String::with_capacity(512));
    req.push_str(&format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: RenkuCalendar/0.1\r\nConnection: close\r\n",
        url.path_and_query,
        url.host_header()
    ));
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PROPFIND" | "REPORT") {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    if url.https {
        let cfg = tls_client_config()?;
        let sni = ServerName::try_from(url.host.trim_matches(['[', ']']).to_string())
            .map_err(|_| format!("invalid TLS server name '{}'", url.host))?;
        let conn = ClientConnection::new(cfg, sni).map_err(|e| format!("TLS init failed: {e}"))?;
        let mut tls = StreamOwned::new(conn, stream);
        tls.write_all(req.as_bytes())
            .and_then(|()| tls.write_all(body))
            .and_then(|()| tls.flush())
            .map_err(|e| format!("TLS write failed: {e}"))?;
        read_http_response(tls)
    } else {
        let mut tcp = stream;
        tcp.write_all(req.as_bytes())
            .and_then(|()| tcp.write_all(body))
            .and_then(|()| tcp.flush())
            .map_err(|e| format!("HTTP write failed: {e}"))?;
        read_http_response(tcp)
    }
}

/// Reads a single LF-terminated line up to `max_bytes`, returning `Err` on overflow (prevents OOM DoS).
fn read_line_capped<R: BufRead>(br: &mut R, max_bytes: usize) -> Result<Option<String>, String> {
    let mut raw = Vec::new();
    let n = br
        .take((max_bytes as u64) + 1)
        .read_until(b'\n', &mut raw)
        .map_err(|e| format!("HTTP line read failed: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if raw.len() > max_bytes {
        return Err("HTTP header/status line exceeds 8 KiB limit".to_string());
    }
    Ok(Some(String::from_utf8_lossy(&raw).into_owned()))
}

fn read_http_response<R: Read>(reader: R) -> Result<HttpResponse, String> {
    let mut br = BufReader::new(reader);
    let status_line = read_line_capped(&mut br, MAX_HTTP_LINE_BYTES)?
        .ok_or_else(|| "empty HTTP response".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "malformed HTTP status line".to_string())?;

    let mut headers = Vec::new();
    let mut content_len: Option<usize> = None;
    let mut chunked = false;
    let mut seen_blank = false;

    for _ in 0..MAX_HTTP_HEADERS {
        let Some(line) = read_line_capped(&mut br, MAX_HTTP_LINE_BYTES)? else {
            break;
        };
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            seen_blank = true;
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                let parsed = val
                    .parse::<usize>()
                    .map_err(|_| "invalid Content-Length header".to_string())?;
                if let Some(prev) = content_len
                    && prev != parsed
                {
                    return Err("conflicting duplicate Content-Length headers".to_string());
                }
                content_len = Some(parsed);
            } else if key.eq_ignore_ascii_case("transfer-encoding") {
                let last_coding = val
                    .rsplit(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if last_coding == "chunked" {
                    chunked = true;
                } else {
                    return Err(format!("unsupported Transfer-Encoding '{val}'"));
                }
            }
            headers.push((key, val));
        }
    }

    if !seen_blank {
        return Err("HTTP response exceeded maximum header count (128)".to_string());
    }
    if chunked && content_len.is_some() {
        return Err("HTTP response contains both Transfer-Encoding and Content-Length".to_string());
    }

    let body = if chunked {
        read_chunked_body(&mut br)?
    } else if let Some(len) = content_len {
        if len > MAX_HTTP_RESPONSE_BYTES {
            return Err("HTTP response exceeds maximum allowed size".to_string());
        }
        let mut buf = vec![0u8; len];
        br.read_exact(&mut buf)
            .map_err(|e| format!("truncated HTTP response body: {e}"))?;
        buf
    } else {
        let mut buf = Vec::new();
        br.take((MAX_HTTP_RESPONSE_BYTES as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed reading HTTP response body: {e}"))?;
        if buf.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err("HTTP response exceeds maximum allowed size".to_string());
        }
        buf
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn read_chunked_body<R: BufRead>(br: &mut R) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for _ in 0..MAX_HTTP_CHUNKS {
        let size_line = read_line_capped(br, MAX_HTTP_LINE_BYTES)?
            .ok_or_else(|| "premature EOF in chunked HTTP body".to_string())?;
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(hex, 16)
            .map_err(|_| "invalid chunked encoding length".to_string())?;
        if sz == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(sz) > MAX_HTTP_RESPONSE_BYTES {
            return Err("chunked HTTP response exceeds maximum allowed size".to_string());
        }
        let start = out.len();
        out.resize(start + sz, 0);
        br.read_exact(&mut out[start..])
            .map_err(|e| format!("chunked payload read failed: {e}"))?;
        let mut crlf = [0u8; 2];
        br.read_exact(&mut crlf)
            .map_err(|e| format!("missing chunk CRLF terminator: {e}"))?;
        if crlf != *b"\r\n" {
            return Err("malformed chunk terminator (expected CRLF)".to_string());
        }
    }
    Err("chunked HTTP response exceeded maximum chunk count".to_string())
}

fn basic_auth_header(username: &str, password: &str) -> Result<Zeroizing<String>, String> {
    if username.contains(':') || username.contains('\r') || username.contains('\n') {
        return Err("Basic Auth username must not contain ':' or newlines".to_string());
    }
    let raw = Zeroizing::new(format!("{username}:{password}"));
    Ok(Zeroizing::new(format!("Basic {}", B64.encode(raw.as_bytes()))))
}

/// Builds the Google Calendar OAuth 2.0 PKCE authorization URL via `crate::google_calendar`.
pub fn build_google_oauth_url(
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkcePair,
    state: &str,
) -> String {
    let cfg = GoogleOAuthConfig::new(client_id, "");
    google_calendar::build_authorization_url(&cfg, redirect_uri, pkce, state)
        .map(|u| u.to_string())
        .unwrap_or_default()
}

/// Exchanges a Google OAuth 2.0 PKCE authorization code for access + refresh tokens.
#[derive(Debug, Clone, Deserialize)]
pub struct OAuthTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: u64,
}

pub fn exchange_google_oauth_code(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<OAuthTokenResponse, String> {
    ParsedUrl::parse(token_endpoint)?;
    let cfg = GoogleOAuthConfig::new(client_id, "").with_token_endpoint(token_endpoint);
    let code_s = code.to_string();
    let redir_s = redirect_uri.to_string();
    let ver_s = code_verifier.to_string();
    let stored = run_async(async move {
        let http = google_calendar::build_http_client()?;
        google_calendar::exchange_code_for_tokens(&http, &cfg, &code_s, &redir_s, &ver_s).await
    })?;
    Ok(OAuthTokenResponse {
        access_token: stored.access_token.expose().to_string(),
        refresh_token: (!stored.refresh_token.is_empty())
            .then(|| stored.refresh_token.expose().to_string()),
        expires_in: stored.expires_at_unix.saturating_sub(now_unix_secs()),
    })
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Summary of a completed account sync.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub account_id: String,
    pub provider: String,
    pub calendars_discovered: usize,
    pub events_synced: usize,
    pub tasks_synced: usize,
}

/// Synchronizes a single account using `CalendarStore` (resolving `tokens.json` and saving
/// refreshed Google OAuth tokens automatically).
pub fn sync_account_with_store(
    ws: &mut CalendarWorkspace,
    store: &CalendarStore,
    account_id: &str,
) -> Result<SyncReport, String> {
    let cred = store.get_credential(account_id)?;
    let report = sync_account_inner(ws, account_id, cred.as_ref(), Some(store))?;
    Ok(report)
}

/// Synchronizes a single account (`GoogleCalendar`, `AppleIcloud`, `CalDav`, or `IcsSubscription`)
/// into `ws` and returns a `SyncReport`.
pub fn sync_account(
    ws: &mut CalendarWorkspace,
    account_id: &str,
    credential: Option<&AccountCredential>,
) -> Result<SyncReport, String> {
    sync_account_inner(ws, account_id, credential, None)
}

fn sync_account_inner(
    ws: &mut CalendarWorkspace,
    account_id: &str,
    credential: Option<&AccountCredential>,
    store: Option<&CalendarStore>,
) -> Result<SyncReport, String> {
    let account = ws
        .account_by_id(account_id)
        .cloned()
        .ok_or_else(|| format!("unknown account '{account_id}'"))?;

    let report = match account.provider {
        AccountProvider::Local => SyncReport {
            account_id: account.id.clone(),
            provider: "local".to_string(),
            calendars_discovered: ws
                .calendars
                .iter()
                .filter(|c| c.account_id == account.id)
                .count(),
            events_synced: 0,
            tasks_synced: 0,
        },
        AccountProvider::GoogleCalendar => {
            sync_google_calendar(ws, &account, credential, store)?
        }
        AccountProvider::AppleIcloud => sync_icloud_account(ws, &account, credential, store)?,
        AccountProvider::CalDav => sync_caldav_account(ws, &account, credential)?,
        AccountProvider::IcsSubscription => sync_ics_subscription(ws, &account)?,
    };

    if let Some(acc) = ws.accounts.iter_mut().find(|a| a.id == account_id) {
        acc.last_sync_unix = now_unix_secs();
        acc.last_sync_error = None;
    }
    Ok(report)
}

fn resolve_google_config_and_tokens(
    account: &CalendarAccount,
    credential: Option<&AccountCredential>,
    tokens_dir: Option<&Path>,
) -> Result<(GoogleOAuthConfig, StoredTokens, Option<PathBuf>), String> {
    let api_base = if account.server_url.trim().is_empty() {
        DEFAULT_API_BASE.to_string()
    } else {
        account.server_url.trim_end_matches('/').to_string()
    };
    let parsed_api = ParsedUrl::parse(&api_base)?;
    if parsed_api.https && !parsed_api.host.eq_ignore_ascii_case("www.googleapis.com") {
        return Err(format!(
            "refusing non-Google API host '{}' for Google Calendar account",
            parsed_api.host
        ));
    }
    let token_endpoint = if !parsed_api.https {
        format!("{api_base}/oauth2/token")
    } else {
        DEFAULT_TOKEN_ENDPOINT.to_string()
    };

    let mut cfg = tokens_dir
        .and_then(GoogleOAuthConfig::load_from_env_or_dir)
        .unwrap_or_else(|| GoogleOAuthConfig::new(&account.oauth_client_id, ""));
    if !account.oauth_client_id.trim().is_empty() {
        cfg.client_id = account.oauth_client_id.trim().to_string();
    }
    cfg.api_base = api_base;
    cfg.token_endpoint = token_endpoint;

    let tok_path = tokens_dir
        .map(tokens_path_in_dir)
        .or_else(|| Some(default_tokens_path(DEFAULT_APP_NAME)));
    let disk_tokens = tok_path
        .as_deref()
        .and_then(|p| load_tokens(p).ok().flatten());

    let tokens = if let Some(cred) = credential
        && (!cred.secret.is_empty() || !cred.refresh_token.is_empty())
    {
        StoredTokens {
            access_token: cred.secret.clone(),
            refresh_token: if !cred.refresh_token.is_empty() {
                cred.refresh_token.clone()
            } else {
                disk_tokens
                    .as_ref()
                    .map(|t| t.refresh_token.clone())
                    .unwrap_or_default()
            },
            expires_at_unix: cred.token_expires_at,
            token_type: "Bearer".to_string(),
            scope: cfg.scope.clone(),
            client_id: if !cfg.client_id.is_empty() {
                cfg.client_id.clone()
            } else {
                disk_tokens
                    .as_ref()
                    .map(|t| t.client_id.clone())
                    .unwrap_or_default()
            },
            client_secret: if !cfg.client_secret.is_empty() {
                cfg.client_secret.clone()
            } else {
                disk_tokens
                    .as_ref()
                    .map(|t| t.client_secret.clone())
                    .unwrap_or_default()
            },
        }
    } else if let Some(disk) = disk_tokens {
        disk
    } else {
        return Err(
            "Google Calendar requires OAuth sign-in (tokens.json or access token missing)"
                .to_string(),
        );
    };

    if cfg.client_id.is_empty() && !tokens.client_id.is_empty() {
        cfg.client_id = tokens.client_id.clone();
    }
    if cfg.client_secret.is_empty() && !tokens.client_secret.is_empty() {
        cfg.client_secret = tokens.client_secret.clone();
    }
    Ok((cfg, tokens, tok_path))
}

fn persist_refreshed_google_credential(
    store: Option<&CalendarStore>,
    account_id: &str,
    tokens: &StoredTokens,
) {
    if let Some(st) = store {
        let _ = st.save_credential(AccountCredential {
            account_id: account_id.to_string(),
            secret: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            token_expires_at: tokens.expires_at_unix,
        });
    }
}

fn sync_google_calendar(
    ws: &mut CalendarWorkspace,
    account: &CalendarAccount,
    credential: Option<&AccountCredential>,
    store: Option<&CalendarStore>,
) -> Result<SyncReport, String> {
    let (cfg, tokens, tok_path) =
        resolve_google_config_and_tokens(account, credential, store.map(CalendarStore::root))?;
    let acc_id = account.id.clone();
    let existing_tokens: std::collections::HashMap<String, String> = ws
        .calendars
        .iter()
        .filter(|c| c.account_id == account.id && !c.sync_token.trim().is_empty())
        .map(|c| (c.id.clone(), c.sync_token.clone()))
        .collect();

    let (calendars, events_by_cal, final_tokens) = run_async(async move {
        let mut client = GoogleCalendarClient::new(cfg, tokens, tok_path)?;
        let cals = client.list_calendars().await?;
        let mut fetched = Vec::new();
        for gcal in cals.iter().take(MAX_COLLECTIONS_PER_ACCOUNT) {
            let cal_id = format!("gcal-{acc_id}-{}", stable_hash_hex(&gcal.id));
            let prior_tok = existing_tokens.get(&cal_id).map(String::as_str);
            let res = match client
                .list_events_incremental(&gcal.id, prior_tok, Some(""))
                .await?
            {
                GoogleIncrementalResult::SyncTokenExpired => {
                    client.list_events_incremental(&gcal.id, None, Some("")).await?
                }
                other => other,
            };
            fetched.push((gcal.id.clone(), res));
        }
        Ok((cals, fetched, client.tokens().clone()))
    })?;
    persist_refreshed_google_credential(store, &account.id, &final_tokens);

    let mut report = SyncReport {
        account_id: account.id.clone(),
        provider: "google".to_string(),
        ..SyncReport::default()
    };

    for (idx, gcal) in calendars
        .iter()
        .take(MAX_COLLECTIONS_PER_ACCOUNT)
        .enumerate()
    {
        let cal_id = format!("gcal-{}-{}", account.id, stable_hash_hex(&gcal.id));
        let color = gcal
            .background_color
            .as_deref()
            .and_then(parse_hex_rgb)
            .unwrap_or(PALETTE_COLORS[idx % PALETTE_COLORS.len()]);
        let read_only = matches!(gcal.access_role.as_deref(), Some("reader" | "freeBusyReader"));
        let name = if gcal.summary.trim().is_empty() {
            sanitize_display_text(&gcal.id, false)
        } else {
            sanitize_display_text(&gcal.summary, false)
        };

        if let Some(existing) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
            existing.name = name;
            existing.color_rgb = color;
            existing.read_only = read_only;
            existing.remote_href = sanitize_display_text(&gcal.id, false);
        } else {
            ws.calendars.push(CalendarSource {
                id: cal_id.clone(),
                account_id: account.id.clone(),
                name,
                color_rgb: color,
                visible: true,
                remote_href: sanitize_display_text(&gcal.id, false),
                sync_token: String::new(),
                read_only,
            });
        }
        report.calendars_discovered += 1;

        if let Some((_, res)) = events_by_cal.iter().find(|(id, _)| id == &gcal.id) {
            match res {
                GoogleIncrementalResult::Delta {
                    items,
                    next_sync_token,
                } => {
                    for item in items.iter().take(MAX_RESOURCES_PER_COLLECTION).cloned() {
                        if item.status.as_deref() == Some("cancelled") {
                            ws.events.retain(|e| {
                                !(e.calendar_id == cal_id
                                    && (e.uid == item.id || e.remote_href == item.id))
                            });
                            continue;
                        }
                        if let Some(ev) = google_event_to_shared(&cal_id, item) {
                            upsert_event(ws, ev);
                            report.events_synced += 1;
                        }
                    }
                    if let Some(tok) = next_sync_token
                        && let Some(c) = ws.calendars.iter_mut().find(|c| c.id == cal_id)
                    {
                        c.sync_token = tok.clone();
                    }
                }
                GoogleIncrementalResult::Full {
                    items,
                    next_sync_token,
                    truncated,
                } => {
                    let mut seen_ids = std::collections::HashSet::new();
                    for item in items.iter().take(MAX_RESOURCES_PER_COLLECTION).cloned() {
                        if item.status.as_deref() == Some("cancelled") {
                            ws.events.retain(|e| {
                                !(e.calendar_id == cal_id
                                    && (e.uid == item.id || e.remote_href == item.id))
                            });
                            continue;
                        }
                        if let Some(ev) = google_event_to_shared(&cal_id, item) {
                            seen_ids.insert(ev.uid.clone());
                            if !ev.remote_href.is_empty() {
                                seen_ids.insert(ev.remote_href.clone());
                            }
                            upsert_event(ws, ev);
                            report.events_synced += 1;
                        }
                    }
                    if !truncated {
                        ws.events.retain(|e| {
                            e.calendar_id != cal_id
                                || seen_ids.contains(&e.uid)
                                || (!e.remote_href.is_empty() && seen_ids.contains(&e.remote_href))
                                || e.remote_href.is_empty()
                        });
                    }
                    if let Some(c) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
                        c.sync_token = next_sync_token.clone().unwrap_or_default();
                    }
                }
                GoogleIncrementalResult::SyncTokenExpired => {}
            }
        }
    }

    Ok(report)
}

/// Pushes a single event to Google Calendar (`POST /calendars/{id}/events`) via `GoogleCalendarClient`.
pub fn push_event_to_google(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    credential: &AccountCredential,
    event: &CalendarEvent,
) -> Result<String, String> {
    let remote_cal = if calendar.remote_href.is_empty() {
        "primary"
    } else {
        calendar.remote_href.as_str()
    };
    let (cfg, tokens, tok_path) =
        resolve_google_config_and_tokens(account, Some(credential), None)?;
    let cal_s = remote_cal.to_string();
    let ev_clone = event.clone();
    let created = run_async(async move {
        let mut client = GoogleCalendarClient::new(cfg, tokens, tok_path)?;
        client.create_event(&cal_s, &ev_clone).await
    })?;
    Ok(sanitize_display_text(
        created.etag.as_deref().unwrap_or(&created.id),
        false,
    ))
}

/// Outcome of a remote event create/update/move operation on the shared `CalendarEvent` model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEventSyncOutcome {
    pub remote_href: String,
    pub etag: String,
}

/// Applies `RemoteEventSyncOutcome` back onto the shared event inside `ws`.
pub fn apply_remote_outcome(
    ws: &mut CalendarWorkspace,
    uid: &str,
    outcome: &RemoteEventSyncOutcome,
) {
    if let Some(ev) = ws.event_by_uid_mut(uid) {
        if !outcome.remote_href.is_empty() {
            ev.remote_href = outcome.remote_href.clone();
        }
        if !outcome.etag.is_empty() {
            ev.etag = outcome.etag.clone();
        }
    }
}

/// Creates or updates `event` on its calendar's remote provider (`Local` is a no-op,
/// `GoogleCalendar` uses API v3 `POST`/`PATCH`, `AppleIcloud`/`CalDav` uses `PUT`).
pub fn sync_event_upsert(
    ws: &CalendarWorkspace,
    store: &CalendarStore,
    event: &CalendarEvent,
) -> Result<Option<RemoteEventSyncOutcome>, String> {
    let cal = ws
        .calendar_by_id(&event.calendar_id)
        .ok_or_else(|| format!("unknown calendar '{}'", event.calendar_id))?;
    if ws.is_calendar_read_only(&cal.id) {
        return Err("cannot modify events on a read-only calendar".to_string());
    }
    let acc = ws
        .account_by_id(&cal.account_id)
        .ok_or_else(|| format!("unknown account '{}'", cal.account_id))?;
    match acc.provider {
        AccountProvider::Local => Ok(None),
        AccountProvider::IcsSubscription => {
            Err("cannot modify events on a read-only ICS subscription".to_string())
        }
        AccountProvider::GoogleCalendar => {
            let cred = store.get_credential(&acc.id)?;
            let (cfg, tokens, tok_path) =
                resolve_google_config_and_tokens(acc, cred.as_ref(), Some(store.root()))?;
            let remote_cal = if cal.remote_href.is_empty() {
                "primary".to_string()
            } else {
                cal.remote_href.clone()
            };
            let ev_clone = event.clone();
            let (res, final_tokens) = run_async(async move {
                let mut client = GoogleCalendarClient::new(cfg, tokens, tok_path)?;
                let item = if !ev_clone.remote_href.is_empty() {
                    match client
                        .update_event(&remote_cal, &ev_clone.remote_href, &ev_clone)
                        .await
                    {
                        Ok(updated) => updated,
                        Err(err) if err.contains("404") || err.contains("410") => {
                            client.create_event(&remote_cal, &ev_clone).await?
                        }
                        Err(err) => return Err(err),
                    }
                } else {
                    client.create_event(&remote_cal, &ev_clone).await?
                };
                Ok((item, client.tokens().clone()))
            })?;
            persist_refreshed_google_credential(Some(store), &acc.id, &final_tokens);
            Ok(Some(RemoteEventSyncOutcome {
                remote_href: sanitize_display_text(&res.id, false),
                etag: sanitize_display_text(res.etag.as_deref().unwrap_or(""), false),
            }))
        }
        AccountProvider::AppleIcloud => {
            let cred = store.get_credential(&acc.id)?;
            let (ic_creds, cfg_path) =
                resolve_icloud_credentials(acc, cred.as_ref(), Some(store.root()))?;
            let cal_url = resolve_icloud_calendar_url(&ic_creds.server_url, &cal.remote_href)?;
            let cal_name = cal.name.clone();
            let ev_clone = event.clone();
            let (href, etag) = run_async(async move {
                let client = IcloudCalendarClient::new(ic_creds, cfg_path)?;
                client.update_event(&cal_url, &cal_name, &ev_clone).await
            })?;
            Ok(Some(RemoteEventSyncOutcome {
                remote_href: href,
                etag,
            }))
        }
        AccountProvider::CalDav => {
            let cred = store
                .get_credential(&acc.id)?
                .ok_or_else(|| "CalDAV account requires stored credentials".to_string())?;
            let (href, etag) = push_event_to_caldav_with_href(acc, cal, &cred, event)?;
            Ok(Some(RemoteEventSyncOutcome {
                remote_href: href,
                etag,
            }))
        }
    }
}

/// Syncs an RSVP status change (`Accept` / `Maybe` / `Decline`) to the owning remote provider.
/// For Google Calendar, sends a minimal `attendees`-only PATCH so both organizers and invited
/// guests can respond cleanly without HTTP 403 or accidental duplicate creation.
pub fn sync_event_rsvp(
    ws: &CalendarWorkspace,
    store: &CalendarStore,
    event: &CalendarEvent,
) -> Result<Option<RemoteEventSyncOutcome>, String> {
    let cal = ws
        .calendar_by_id(&event.calendar_id)
        .ok_or_else(|| format!("unknown calendar '{}'", event.calendar_id))?;
    if ws.is_calendar_read_only(&cal.id) {
        return Err("cannot modify events on a read-only calendar".to_string());
    }
    let acc = ws
        .account_by_id(&cal.account_id)
        .ok_or_else(|| format!("unknown account '{}'", cal.account_id))?;
    if acc.provider == AccountProvider::GoogleCalendar && !event.remote_href.is_empty() {
        let cred = store.get_credential(&acc.id)?;
        let (cfg, tokens, tok_path) =
            resolve_google_config_and_tokens(acc, cred.as_ref(), Some(store.root()))?;
        let remote_cal = if cal.remote_href.is_empty() {
            "primary".to_string()
        } else {
            cal.remote_href.clone()
        };
        let ev_href = event.remote_href.clone();
        let atts = event.attendees.clone();
        let (item, final_tokens) = run_async(async move {
            let mut client = GoogleCalendarClient::new(cfg, tokens, tok_path)?;
            let item = client.patch_event_rsvp(&remote_cal, &ev_href, &atts).await?;
            Ok((item, client.tokens().clone()))
        })?;
        persist_refreshed_google_credential(Some(store), &acc.id, &final_tokens);
        return Ok(Some(RemoteEventSyncOutcome {
            remote_href: sanitize_display_text(&item.id, false),
            etag: sanitize_display_text(item.etag.as_deref().unwrap_or(""), false),
        }));
    }
    sync_event_upsert(ws, store, event)
}

/// Deletes `event` from its calendar's remote provider (`Local` is a no-op,
/// `GoogleCalendar` uses API v3 `DELETE`, `AppleIcloud`/`CalDav` uses `DELETE`).
pub fn sync_event_delete(
    ws: &CalendarWorkspace,
    store: &CalendarStore,
    event: &CalendarEvent,
) -> Result<(), String> {
    let cal = ws
        .calendar_by_id(&event.calendar_id)
        .ok_or_else(|| format!("unknown calendar '{}'", event.calendar_id))?;
    if ws.is_calendar_read_only(&cal.id) {
        return Err("cannot delete events on a read-only calendar".to_string());
    }
    let acc = ws
        .account_by_id(&cal.account_id)
        .ok_or_else(|| format!("unknown account '{}'", cal.account_id))?;
    match acc.provider {
        AccountProvider::Local => Ok(()),
        AccountProvider::IcsSubscription => {
            Err("cannot delete events on a read-only ICS subscription".to_string())
        }
        AccountProvider::GoogleCalendar => {
            if event.remote_href.is_empty() {
                return Ok(());
            }
            let cred = store.get_credential(&acc.id)?;
            let (cfg, tokens, tok_path) =
                resolve_google_config_and_tokens(acc, cred.as_ref(), Some(store.root()))?;
            let remote_cal = if cal.remote_href.is_empty() {
                "primary".to_string()
            } else {
                cal.remote_href.clone()
            };
            let ev_id = event.remote_href.clone();
            let final_tokens = run_async(async move {
                let mut client = GoogleCalendarClient::new(cfg, tokens, tok_path)?;
                client.delete_event(&remote_cal, &ev_id).await?;
                Ok(client.tokens().clone())
            })?;
            persist_refreshed_google_credential(Some(store), &acc.id, &final_tokens);
            Ok(())
        }
        AccountProvider::AppleIcloud => {
            let cred = store.get_credential(&acc.id)?;
            let (ic_creds, cfg_path) =
                resolve_icloud_credentials(acc, cred.as_ref(), Some(store.root()))?;
            let cal_url = resolve_icloud_calendar_url(&ic_creds.server_url, &cal.remote_href)?;
            let ev_clone = event.clone();
            run_async(async move {
                let client = IcloudCalendarClient::new(ic_creds, cfg_path)?;
                client.delete_event(&cal_url, &ev_clone).await
            })
        }
        AccountProvider::CalDav => {
            let cred = store
                .get_credential(&acc.id)?
                .ok_or_else(|| "CalDAV account requires stored credentials".to_string())?;
            delete_event_from_caldav(acc, cal, &cred, event)
        }
    }
}

/// Synchronizes moving/editing an event across the same calendar or across ANY two writable
/// calendars (`Local`, `GoogleCalendar`, `AppleIcloud`, `CalDav`).
pub fn sync_event_move(
    ws: &CalendarWorkspace,
    store: &CalendarStore,
    previous: &CalendarEvent,
    updated: &CalendarEvent,
) -> Result<Option<RemoteEventSyncOutcome>, String> {
    if previous.calendar_id == updated.calendar_id {
        return sync_event_upsert(ws, store, updated);
    }
    let src_cal = ws
        .calendar_by_id(&previous.calendar_id)
        .ok_or_else(|| format!("unknown source calendar '{}'", previous.calendar_id))?;
    let dst_cal = ws
        .calendar_by_id(&updated.calendar_id)
        .ok_or_else(|| format!("unknown destination calendar '{}'", updated.calendar_id))?;
    if ws.is_calendar_read_only(&src_cal.id) || ws.is_calendar_read_only(&dst_cal.id) {
        return Err("cannot move events to or from a read-only calendar".to_string());
    }
    let src_acc = ws
        .account_by_id(&src_cal.account_id)
        .ok_or_else(|| format!("unknown source account '{}'", src_cal.account_id))?;
    let dst_acc = ws
        .account_by_id(&dst_cal.account_id)
        .ok_or_else(|| format!("unknown destination account '{}'", dst_cal.account_id))?;

    // Fast path: move between two calendars in the SAME Google account using Google's move API.
    if src_acc.provider == AccountProvider::GoogleCalendar
        && dst_acc.id == src_acc.id
        && !previous.remote_href.is_empty()
    {
        let cred = store.get_credential(&src_acc.id)?;
        let (cfg, tokens, tok_path) =
            resolve_google_config_and_tokens(src_acc, cred.as_ref(), Some(store.root()))?;
        let src_remote = if src_cal.remote_href.is_empty() {
            "primary".to_string()
        } else {
            src_cal.remote_href.clone()
        };
        let dst_remote = if dst_cal.remote_href.is_empty() {
            "primary".to_string()
        } else {
            dst_cal.remote_href.clone()
        };
        let ev_id = previous.remote_href.clone();
        let upd_clone = updated.clone();
        let (res, final_tokens) = run_async(async move {
            let mut client = GoogleCalendarClient::new(cfg, tokens, tok_path)?;
            let moved = client
                .move_event_to_calendar(&src_remote, &ev_id, &dst_remote)
                .await?;
            let final_id = if moved.id.is_empty() { ev_id } else { moved.id };
            let patched = client.update_event(&dst_remote, &final_id, &upd_clone).await?;
            Ok((patched, client.tokens().clone()))
        })?;
        persist_refreshed_google_credential(Some(store), &src_acc.id, &final_tokens);
        return Ok(Some(RemoteEventSyncOutcome {
            remote_href: sanitize_display_text(&res.id, false),
            etag: sanitize_display_text(res.etag.as_deref().unwrap_or(""), false),
        }));
    }

    // Cross-provider or cross-account move: create on destination first, then remove from source.
    let mut dst_ev = updated.clone();
    dst_ev.remote_href.clear();
    dst_ev.etag.clear();
    let outcome = sync_event_upsert(ws, store, &dst_ev)?;
    sync_event_delete(ws, store, previous)?;
    Ok(outcome)
}

fn resolve_icloud_credentials(
    account: &CalendarAccount,
    credential: Option<&AccountCredential>,
    config_dir: Option<&Path>,
) -> Result<(IcloudCredentials, Option<PathBuf>), String> {
    let cfg_path = config_dir
        .map(icloud_config_path_in_dir)
        .or_else(|| Some(default_icloud_config_path(DEFAULT_APP_NAME)));
    let disk = cfg_path
        .as_deref()
        .and_then(|p| load_icloud_credentials(p).ok().flatten());

    let apple_id = if !account.username.trim().is_empty() {
        account.username.trim().to_string()
    } else if let Some(ref d) = disk {
        d.apple_id.clone()
    } else {
        String::new()
    };

    let app_pw = if let Some(c) = credential
        && !c.secret.is_empty()
    {
        c.secret.clone()
    } else if let Some(ref d) = disk
        && !d.app_specific_password.is_empty()
    {
        d.app_specific_password.clone()
    } else {
        return Err(
            "Apple iCloud Calendar requires an App-Specific Password (generate one at account.apple.com)"
                .to_string(),
        );
    };

    let server_url = if !account.server_url.trim().is_empty() {
        account.server_url.trim().to_string()
    } else if let Some(ref d) = disk
        && !d.server_url.trim().is_empty()
    {
        d.server_url.clone()
    } else {
        AccountProvider::AppleIcloud.default_server_url().to_string()
    };

    let cached_home = disk
        .as_ref()
        .and_then(|d| d.calendar_home_set.clone())
        .filter(|h| {
            // Only reuse cached calendar-home-set if it matches the configured server origin (or iCloud shards).
            if let Ok(base) = validate_icloud_url(&server_url) {
                resolve_icloud_href(&base, h).is_ok()
            } else {
                false
            }
        });

    Ok((
        IcloudCredentials {
            apple_id,
            app_specific_password: app_pw,
            server_url,
            calendar_home_set: cached_home,
        },
        cfg_path,
    ))
}

fn resolve_icloud_calendar_url(server_url: &str, cal_href: &str) -> Result<url::Url, String> {
    if cal_href.starts_with("https://") || cal_href.starts_with("http://") {
        validate_icloud_url(cal_href)
    } else {
        let base = validate_icloud_url(server_url)?;
        resolve_icloud_href(&base, cal_href)
    }
}

#[derive(Debug, Clone, Default)]
struct CalDavSyncCursor {
    ctag: Option<String>,
    sync_token: Option<String>,
}

impl CalDavSyncCursor {
    fn parse(raw: &str) -> Self {
        let mut out = Self::default();
        for part in raw.split('|') {
            if let Some(v) = part.strip_prefix("ctag:")
                && !v.trim().is_empty()
            {
                out.ctag = Some(v.trim().to_string());
            } else if let Some(v) = part.strip_prefix("tok:")
                && !v.trim().is_empty()
            {
                out.sync_token = Some(v.trim().to_string());
            }
        }
        out
    }

    fn encode(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ref c) = self.ctag
            && !c.is_empty()
        {
            parts.push(format!("ctag:{}", c.replace('|', "")));
        }
        if let Some(ref t) = self.sync_token
            && !t.is_empty()
        {
            parts.push(format!("tok:{}", t.replace('|', "")));
        }
        parts.join("|")
    }
}

enum IcloudEventsFetch {
    Unchanged,
    Delta {
        upserts: Vec<crate::icloud_calendar::IcloudEvent>,
        deleted_hrefs: Vec<String>,
        next_cursor: String,
    },
    Full {
        items: Vec<crate::icloud_calendar::IcloudEvent>,
        next_cursor: String,
    },
}

fn sync_icloud_account(
    ws: &mut CalendarWorkspace,
    account: &CalendarAccount,
    credential: Option<&AccountCredential>,
    store: Option<&CalendarStore>,
) -> Result<SyncReport, String> {
    let (ic_creds, cfg_path) =
        resolve_icloud_credentials(account, credential, store.map(CalendarStore::root))?;
    let sync_tasks = account.sync_tasks;
    let acc_id = account.id.clone();
    let existing_cursors: std::collections::HashMap<String, CalDavSyncCursor> = ws
        .calendars
        .iter()
        .filter(|c| c.account_id == account.id && !c.sync_token.trim().is_empty())
        .map(|c| (c.id.clone(), CalDavSyncCursor::parse(&c.sync_token)))
        .collect();

    let (calendars, events_by_cal, tasks_by_cal) = run_async(async move {
        let mut client = IcloudCalendarClient::new(ic_creds, cfg_path)?;
        let cals = client.list_calendars().await?;
        let mut evs = Vec::new();
        let mut tks = Vec::new();
        for col in cals.iter().take(MAX_COLLECTIONS_PER_ACCOUNT) {
            let col_url = validate_icloud_url(&col.url)?;
            let hash_key = stable_hash_hex(&col.url);
            let cal_id = format!("dav-{acc_id}-{hash_key}");
            let list_id = format!("davlist-{acc_id}-{hash_key}");
            let prior = existing_cursors.get(&cal_id).cloned().unwrap_or_default();
            let ctag_unchanged = prior.ctag.is_some()
                && col.ctag.is_some()
                && prior.ctag.as_deref() == col.ctag.as_deref();

            if col.supports_vevent {
                if ctag_unchanged {
                    evs.push((col.url.clone(), IcloudEventsFetch::Unchanged));
                } else {
                    let mut fetched_delta = None;
                    if let Some(ref tok) = prior.sync_token
                        && let Ok(SyncCollectionResult::Delta {
                            changed_hrefs,
                            deleted_hrefs,
                            next_sync_token,
                        }) = client.sync_collection(&col_url, tok).await
                    {
                        let upserts = client.multiget_events(&col_url, &changed_hrefs).await?;
                        let next_cursor = CalDavSyncCursor {
                            ctag: col.ctag.clone(),
                            sync_token: next_sync_token.or_else(|| col.sync_token.clone()),
                        }
                        .encode();
                        fetched_delta = Some(IcloudEventsFetch::Delta {
                            upserts,
                            deleted_hrefs,
                            next_cursor,
                        });
                    }
                    if let Some(delta) = fetched_delta {
                        evs.push((col.url.clone(), delta));
                    } else {
                        let col_events = client.list_events(&col_url, None, None).await?;
                        let next_cursor = CalDavSyncCursor {
                            ctag: col.ctag.clone(),
                            sync_token: col.sync_token.clone(),
                        }
                        .encode();
                        evs.push((
                            col.url.clone(),
                            IcloudEventsFetch::Full {
                                items: col_events,
                                next_cursor,
                            },
                        ));
                    }
                }
            }
            if sync_tasks && col.supports_vtodo && !ctag_unchanged {
                let col_tasks = client.list_tasks(&col_url, &cal_id, &list_id).await?;
                tks.push((col.url.clone(), col_tasks));
            }
        }
        Ok((cals, evs, tks))
    })?;

    let mut report = SyncReport {
        account_id: account.id.clone(),
        provider: "icloud".to_string(),
        ..SyncReport::default()
    };

    for (idx, col) in calendars
        .into_iter()
        .take(MAX_COLLECTIONS_PER_ACCOUNT)
        .enumerate()
    {
        let full_col_url = col.url.clone();
        let color = col.color_rgb.unwrap_or_else(|| {
            if idx == 0 {
                COLOR_GREEN
            } else {
                PALETTE_COLORS[idx % PALETTE_COLORS.len()]
            }
        });
        let display_name = if col.display_name.trim().is_empty() {
            format!("Calendar {}", idx + 1)
        } else {
            sanitize_display_text(&col.display_name, false)
        };
        let hash_key = stable_hash_hex(&full_col_url);
        let cal_id = format!("dav-{}-{hash_key}", account.id);
        let list_id = format!("davlist-{}-{hash_key}", account.id);

        if col.supports_vevent {
            if let Some(existing) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
                existing.name = display_name.clone();
                existing.color_rgb = color;
                existing.remote_href = full_col_url.clone();
            } else {
                ws.calendars.push(CalendarSource {
                    id: cal_id.clone(),
                    account_id: account.id.clone(),
                    name: display_name.clone(),
                    color_rgb: color,
                    visible: true,
                    remote_href: full_col_url.clone(),
                    sync_token: String::new(),
                    read_only: false,
                });
            }
            report.calendars_discovered += 1;

            if let Some((_, fetch)) = events_by_cal.iter().find(|(u, _)| u == &full_col_url) {
                let col_parsed = validate_icloud_url(&full_col_url).ok();
                let self_email = account.username.trim();
                let mark_self_attendee = |ev: &mut CalendarEvent| {
                    if !self_email.is_empty() {
                        for att in &mut ev.attendees {
                            if att.email.eq_ignore_ascii_case(self_email) {
                                att.is_self = true;
                            }
                        }
                    }
                };
                match fetch {
                    IcloudEventsFetch::Unchanged => {}
                    IcloudEventsFetch::Delta {
                        upserts,
                        deleted_hrefs,
                        next_cursor,
                    } => {
                        let norm_deleted: std::collections::HashSet<String> = deleted_hrefs
                            .iter()
                            .filter_map(|dh| {
                                let col_u = col_parsed.as_ref()?;
                                let resolved =
                                    crate::icloud_calendar::resolve_icloud_href(col_u, dh).ok()?;
                                crate::icloud_calendar::verify_url_within_collection(
                                    col_u, &resolved,
                                )
                                .ok()?;
                                Some(resolved.path().to_string())
                            })
                            .collect();
                        if !norm_deleted.is_empty() {
                            ws.events.retain(|e| {
                                if e.calendar_id != cal_id || e.remote_href.is_empty() {
                                    return true;
                                }
                                let ev_path = col_parsed
                                    .as_ref()
                                    .and_then(|cu| {
                                        crate::icloud_calendar::resolve_icloud_href(
                                            cu,
                                            &e.remote_href,
                                        )
                                        .ok()
                                    })
                                    .map(|u| u.path().to_string())
                                    .unwrap_or_else(|| e.remote_href.clone());
                                !norm_deleted.contains(&ev_path)
                            });
                        }
                        for item in upserts.iter().take(MAX_RESOURCES_PER_COLLECTION).cloned() {
                            let mut ev = icloud_event_to_shared(&cal_id, item);
                            mark_self_attendee(&mut ev);
                            upsert_event(ws, ev);
                            report.events_synced += 1;
                        }
                        if let Some(c) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
                            c.sync_token = next_cursor.clone();
                        }
                    }
                    IcloudEventsFetch::Full { items, next_cursor } => {
                        let mut seen_uids = std::collections::HashSet::new();
                        for item in items.iter().take(MAX_RESOURCES_PER_COLLECTION).cloned() {
                            let mut ev = icloud_event_to_shared(&cal_id, item);
                            mark_self_attendee(&mut ev);
                            seen_uids.insert(ev.uid.clone());
                            upsert_event(ws, ev);
                            report.events_synced += 1;
                        }
                        ws.events.retain(|e| {
                            e.calendar_id != cal_id
                                || seen_uids.contains(&e.uid)
                                || e.remote_href.is_empty()
                        });
                        if let Some(c) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
                            c.sync_token = next_cursor.clone();
                        }
                    }
                }
            }
        }

        if account.sync_tasks && col.supports_vtodo {
            if let Some(existing) = ws.task_lists.iter_mut().find(|l| l.id == list_id) {
                existing.name = display_name.clone();
                existing.color_rgb = color;
                existing.remote_href = full_col_url.clone();
            } else {
                ws.task_lists.push(TaskList {
                    id: list_id.clone(),
                    account_id: account.id.clone(),
                    name: display_name,
                    color_rgb: color,
                    remote_href: full_col_url.clone(),
                });
            }
            if let Some((_, tasks)) = tasks_by_cal.iter().find(|(u, _)| u == &full_col_url) {
                let mut seen_task_uids = std::collections::HashSet::new();
                for task in tasks.iter().take(MAX_RESOURCES_PER_COLLECTION).cloned() {
                    seen_task_uids.insert(task.uid.clone());
                    upsert_task(ws, task);
                    report.tasks_synced += 1;
                }
                ws.tasks.retain(|t| {
                    t.list_id != list_id
                        || seen_task_uids.contains(&t.uid)
                        || t.remote_href.is_empty()
                });
            }
        }
    }

    Ok(report)
}

#[derive(Debug, Clone, Default)]
struct DavCollection {
    href: String,
    display_name: String,
    color_rgb: Option<u32>,
    is_calendar: bool,
    supports_vevent: bool,
    supports_vtodo: bool,
    principal_href: Option<String>,
    calendar_home_href: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct DavResource {
    href: String,
    etag: String,
    calendar_data: String,
}

fn sync_caldav_account(
    ws: &mut CalendarWorkspace,
    account: &CalendarAccount,
    credential: Option<&AccountCredential>,
) -> Result<SyncReport, String> {
    let password = credential
        .map(|c| c.secret.expose())
        .ok_or_else(|| "CalDAV / iCloud account requires a password".to_string())?;
    let auth = basic_auth_header(&account.username, password)?;

    let root_url = ParsedUrl::parse(&account.server_url)?;
    let home_url = discover_caldav_home(&root_url, &auth)?;

    let propfind_cals = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
    <a:calendar-color/>
    <c:supported-calendar-component-set/>
  </d:prop>
</d:propfind>"#;

    let resp = http_request(
        "PROPFIND",
        &home_url,
        &[
            ("Authorization", &auth),
            ("Depth", "1"),
            ("Content-Type", "application/xml; charset=utf-8"),
        ],
        propfind_cals.as_bytes(),
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "CalDAV calendar discovery failed (HTTP {})",
            resp.status
        ));
    }

    let collections = parse_dav_collections(&resp.body_text());
    let mut report = SyncReport {
        account_id: account.id.clone(),
        provider: account.provider.as_str().to_string(),
        ..SyncReport::default()
    };

    for (idx, col) in collections
        .into_iter()
        .filter(|c| c.is_calendar)
        .take(MAX_COLLECTIONS_PER_ACCOUNT)
        .enumerate()
    {
        let col_url = home_url.resolve_href(&col.href)?;
        let full_col_url = col_url.to_url_string();
        let default_color = if account.provider == AccountProvider::AppleIcloud {
            COLOR_GREEN
        } else {
            COLOR_TEAL
        };
        let color = col.color_rgb.unwrap_or_else(|| {
            if idx == 0 {
                default_color
            } else {
                PALETTE_COLORS[idx % PALETTE_COLORS.len()]
            }
        });
        let display_name = if col.display_name.trim().is_empty() {
            format!("Calendar {}", idx + 1)
        } else {
            sanitize_display_text(&col.display_name, false)
        };

        let wants_events = col.supports_vevent || !col.supports_vtodo;
        let wants_tasks = account.sync_tasks && col.supports_vtodo;

        let hash_key = stable_hash_hex(&full_col_url);
        let cal_id = format!("dav-{}-{hash_key}", account.id);
        let list_id = format!("davlist-{}-{hash_key}", account.id);

        if wants_events {
            if let Some(existing) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
                existing.name = display_name.clone();
                existing.color_rgb = color;
                existing.remote_href = full_col_url.clone();
            } else {
                ws.calendars.push(CalendarSource {
                    id: cal_id.clone(),
                    account_id: account.id.clone(),
                    name: display_name.clone(),
                    color_rgb: color,
                    visible: true,
                    remote_href: full_col_url.clone(),
                    sync_token: String::new(),
                    read_only: false,
                });
            }
            report.calendars_discovered += 1;

            let report_body = r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
  <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"/></c:comp-filter></c:filter>
</c:calendar-query>"#;
            let r = http_request(
                "REPORT",
                &col_url,
                &[
                    ("Authorization", &auth),
                    ("Depth", "1"),
                    ("Content-Type", "application/xml; charset=utf-8"),
                ],
                report_body.as_bytes(),
            )?;
            if !(200..300).contains(&r.status) {
                return Err(format!("CalDAV VEVENT REPORT failed (HTTP {})", r.status));
            }
            let mut seen_uids = std::collections::HashSet::new();
            for res in parse_dav_resources(&r.body_text())
                .into_iter()
                .take(MAX_RESOURCES_PER_COLLECTION)
            {
                let parsed = parse_ics(&res.calendar_data, &cal_id, &list_id);
                for mut ev in parsed.events {
                    ev.etag = sanitize_display_text(&res.etag, false);
                    ev.remote_href = sanitize_display_text(&res.href, false);
                    seen_uids.insert(ev.uid.clone());
                    upsert_event(ws, ev);
                    report.events_synced += 1;
                }
            }
            ws.events.retain(|e| {
                e.calendar_id != cal_id || seen_uids.contains(&e.uid) || e.remote_href.is_empty()
            });
        }

        if wants_tasks {
            if let Some(existing) = ws.task_lists.iter_mut().find(|l| l.id == list_id) {
                existing.name = display_name.clone();
                existing.color_rgb = color;
                existing.remote_href = full_col_url.clone();
            } else {
                ws.task_lists.push(TaskList {
                    id: list_id.clone(),
                    account_id: account.id.clone(),
                    name: display_name,
                    color_rgb: color,
                    remote_href: full_col_url,
                });
            }

            let todo_body = r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
  <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VTODO"/></c:comp-filter></c:filter>
</c:calendar-query>"#;
            let r = http_request(
                "REPORT",
                &col_url,
                &[
                    ("Authorization", &auth),
                    ("Depth", "1"),
                    ("Content-Type", "application/xml; charset=utf-8"),
                ],
                todo_body.as_bytes(),
            )?;
            if !(200..300).contains(&r.status) {
                return Err(format!("CalDAV VTODO REPORT failed (HTTP {})", r.status));
            }
            let mut seen_task_uids = std::collections::HashSet::new();
            for res in parse_dav_resources(&r.body_text())
                .into_iter()
                .take(MAX_RESOURCES_PER_COLLECTION)
            {
                let parsed = parse_ics(&res.calendar_data, &cal_id, &list_id);
                for mut task in parsed.tasks {
                    task.etag = sanitize_display_text(&res.etag, false);
                    task.remote_href = sanitize_display_text(&res.href, false);
                    seen_task_uids.insert(task.uid.clone());
                    upsert_task(ws, task);
                    report.tasks_synced += 1;
                }
            }
            ws.tasks.retain(|t| {
                t.list_id != list_id
                    || seen_task_uids.contains(&t.uid)
                    || t.remote_href.is_empty()
            });
        }
    }

    Ok(report)
}

fn discover_caldav_home(root: &ParsedUrl, auth: &str) -> Result<ParsedUrl, String> {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop>
    <d:current-user-principal/>
    <c:calendar-home-set/>
  </d:prop>
</d:propfind>"#;

    let resp = http_request(
        "PROPFIND",
        root,
        &[
            ("Authorization", auth),
            ("Depth", "0"),
            ("Content-Type", "application/xml; charset=utf-8"),
        ],
        body.as_bytes(),
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "CalDAV authentication/discovery failed (HTTP {})",
            resp.status
        ));
    }

    let cols = parse_dav_collections(&resp.body_text());
    if let Some(home) = cols.iter().find_map(|c| c.calendar_home_href.as_deref()) {
        return root.resolve_href(home);
    }
    if let Some(principal) = cols.iter().find_map(|c| c.principal_href.as_deref()) {
        let p_url = root.resolve_href(principal)?;
        let p_resp = http_request(
            "PROPFIND",
            &p_url,
            &[
                ("Authorization", auth),
                ("Depth", "0"),
                ("Content-Type", "application/xml; charset=utf-8"),
            ],
            body.as_bytes(),
        )?;
        if (200..300).contains(&p_resp.status) {
            let p_cols = parse_dav_collections(&p_resp.body_text());
            if let Some(home) = p_cols.iter().find_map(|c| c.calendar_home_href.as_deref()) {
                return p_url.resolve_href(home);
            }
        }
    }
    Ok(root.clone())
}

fn resolve_caldav_event_url(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    event: &CalendarEvent,
) -> Result<ParsedUrl, String> {
    let base = if calendar.remote_href.starts_with("https://")
        || calendar.remote_href.starts_with("http://")
    {
        ParsedUrl::parse(&calendar.remote_href)?
    } else {
        ParsedUrl::parse(&account.server_url)?.resolve_href(&calendar.remote_href)?
    };
    let mut base_path = base.path_and_query.clone();
    if let Some(q_idx) = base_path.find('?') {
        base_path.truncate(q_idx);
    }
    if !base_path.ends_with('/') {
        base_path.push('/');
    }
    if !event.remote_href.trim().is_empty() {
        let resolved = base.resolve_href(&event.remote_href)?;
        let res_path = resolved
            .path_and_query
            .split('?')
            .next()
            .unwrap_or(&resolved.path_and_query);
        if !res_path.starts_with(&base_path) || res_path == base_path {
            return Err(format!(
                "refusing CalDAV event href outside target calendar collection: {res_path}"
            ));
        }
        return Ok(resolved);
    }
    let safe_uid: String = event
        .uid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    let uid_part = if safe_uid.is_empty() {
        stable_hash_hex(&event.uid)
    } else {
        safe_uid
    };
    base.resolve_href(&format!("{base_path}{uid_part}.ics"))
}

fn push_event_to_caldav_with_href(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    credential: &AccountCredential,
    event: &CalendarEvent,
) -> Result<(String, String), String> {
    let target = resolve_caldav_event_url(account, calendar, event)?;
    let auth = basic_auth_header(&account.username, credential.secret.expose())?;
    let ics = serialize_ics(&calendar.name, &[event], &[]);
    let resp = http_request(
        "PUT",
        &target,
        &[
            ("Authorization", &auth),
            ("Content-Type", "text/calendar; charset=utf-8"),
        ],
        ics.as_bytes(),
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("CalDAV PUT failed (HTTP {})", resp.status));
    }
    let etag = sanitize_display_text(resp.header("etag").unwrap_or(""), false);
    Ok((target.path_and_query, etag))
}

/// Pushes a single `VEVENT` to a CalDAV collection via `PUT`.
pub fn push_event_to_caldav(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    credential: &AccountCredential,
    event: &CalendarEvent,
) -> Result<String, String> {
    let (_href, etag) = push_event_to_caldav_with_href(account, calendar, credential, event)?;
    Ok(etag)
}

/// Deletes a single `VEVENT` from a CalDAV / Apple iCloud collection via `DELETE`.
pub fn delete_event_from_caldav(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    credential: &AccountCredential,
    event: &CalendarEvent,
) -> Result<(), String> {
    let target = resolve_caldav_event_url(account, calendar, event)?;
    let auth = basic_auth_header(&account.username, credential.secret.expose())?;
    let resp = http_request("DELETE", &target, &[("Authorization", &auth)], &[])?;
    if (200..300).contains(&resp.status) || resp.status == 404 || resp.status == 410 {
        return Ok(());
    }
    Err(format!("CalDAV DELETE failed (HTTP {})", resp.status))
}

fn sync_ics_subscription(
    ws: &mut CalendarWorkspace,
    account: &CalendarAccount,
) -> Result<SyncReport, String> {
    let url = ParsedUrl::parse(&account.server_url)?;
    let resp = http_request("GET", &url, &[("Accept", "text/calendar")], &[])?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("ICS subscription fetch failed (HTTP {})", resp.status));
    }
    let cal_id = format!("ics-{}", account.id);
    let parsed = parse_ics(&resp.body_text(), &cal_id, "list-inbox");
    let name = parsed
        .calendar_name
        .unwrap_or_else(|| account.display_name.clone());

    if let Some(existing) = ws.calendars.iter_mut().find(|c| c.id == cal_id) {
        existing.name = name;
        existing.read_only = true;
    } else {
        ws.calendars.push(CalendarSource {
            id: cal_id.clone(),
            account_id: account.id.clone(),
            name,
            color_rgb: COLOR_BLUE,
            visible: true,
            remote_href: account.server_url.clone(),
            sync_token: String::new(),
            read_only: true,
        });
    }

    let mut events_synced = 0usize;
    for ev in parsed.events.into_iter().take(MAX_RESOURCES_PER_COLLECTION) {
        upsert_event(ws, ev);
        events_synced += 1;
    }
    Ok(SyncReport {
        account_id: account.id.clone(),
        provider: "ics".to_string(),
        calendars_discovered: 1,
        events_synced,
        tasks_synced: 0,
    })
}

/// Upserts strictly scoped to `(calendar_id, uid)` so one calendar cannot overwrite another.
/// Merges synced remote account state from `synced` into the live `live` workspace:
/// - Updates account metadata, calendars, task lists, events, and tasks for every account
///   in `succeeded_accounts`.
/// - **Removes** remote events and tasks (as well as deleted remote calendars/lists) that
///   disappeared from `synced` on the server, while preserving local-only accounts, accounts
///   whose sync failed, and unsynced brand-new local drafts (`remote_href.is_empty()`).
pub fn merge_synced_workspace(
    live: &mut CalendarWorkspace,
    synced: CalendarWorkspace,
    succeeded_accounts: &[String],
) {
    let empty = std::collections::HashSet::new();
    merge_synced_workspace_preserving(live, synced, succeeded_accounts, &empty);
}

/// Like [`merge_synced_workspace`], except events whose `uid` is in `protected_uids`
/// (e.g., edited or created locally while an async background sync was in flight) are
/// never overwritten or pruned by stale in-flight sync results.
pub fn merge_synced_workspace_preserving(
    live: &mut CalendarWorkspace,
    synced: CalendarWorkspace,
    succeeded_accounts: &[String],
    protected_uids: &std::collections::HashSet<String>,
) {
    use std::collections::HashSet;

    // Always mirror last_sync_unix / last_sync_error for all accounts (including failed ones)
    for src_acc in &synced.accounts {
        if let Some(dst_acc) = live.accounts.iter_mut().find(|a| a.id == src_acc.id) {
            dst_acc.last_sync_unix = src_acc.last_sync_unix;
            dst_acc.last_sync_error = src_acc.last_sync_error.clone();
        }
    }

    if succeeded_accounts.is_empty() {
        return;
    }
    let ok_set: HashSet<&str> = succeeded_accounts.iter().map(String::as_str).collect();

    // 1. Reconcile calendars & task lists for succeeded accounts (upsert + prune deleted collections)
    let synced_cal_ids: HashSet<String> = synced
        .calendars
        .iter()
        .filter(|c| ok_set.contains(c.account_id.as_str()))
        .map(|c| c.id.clone())
        .collect();
    for cal in synced
        .calendars
        .iter()
        .filter(|c| ok_set.contains(c.account_id.as_str()))
    {
        if let Some(dst) = live.calendars.iter_mut().find(|c| c.id == cal.id) {
            dst.name = cal.name.clone();
            dst.color_rgb = cal.color_rgb;
            dst.read_only = cal.read_only;
            dst.remote_href = cal.remote_href.clone();
            dst.sync_token = cal.sync_token.clone();
        } else {
            live.calendars.push(cal.clone());
        }
    }
    live.calendars
        .retain(|c| !ok_set.contains(c.account_id.as_str()) || synced_cal_ids.contains(&c.id));

    let synced_list_ids: HashSet<String> = synced
        .task_lists
        .iter()
        .filter(|l| ok_set.contains(l.account_id.as_str()))
        .map(|l| l.id.clone())
        .collect();
    for list in synced
        .task_lists
        .iter()
        .filter(|l| ok_set.contains(l.account_id.as_str()))
    {
        if let Some(dst) = live.task_lists.iter_mut().find(|l| l.id == list.id) {
            dst.name = list.name.clone();
            dst.color_rgb = list.color_rgb;
            dst.remote_href = list.remote_href.clone();
        } else {
            live.task_lists.push(list.clone());
        }
    }
    live.task_lists
        .retain(|l| !ok_set.contains(l.account_id.as_str()) || synced_list_ids.contains(&l.id));

    // 2. Reconcile events for succeeded accounts: PRUNE remote deletions + UPSERT remote changes
    let all_live_succeeded_cals: HashSet<String> = live
        .calendars
        .iter()
        .filter(|c| ok_set.contains(c.account_id.as_str()))
        .map(|c| c.id.clone())
        .collect();
    let synced_events_in_scope: Vec<CalendarEvent> = synced
        .events
        .into_iter()
        .filter(|e| synced_cal_ids.contains(&e.calendar_id))
        .collect();
    live.events.retain(|e| {
        if protected_uids.contains(&e.uid) {
            return true;
        }
        if !all_live_succeeded_cals.contains(&e.calendar_id) {
            // Also drop events orphaned from a deleted remote calendar of a succeeded account
            return live.calendars.iter().any(|c| c.id == e.calendar_id);
        }
        e.remote_href.is_empty()
            || synced_events_in_scope
                .iter()
                .any(|s| events_match_same_identity(e, s))
    });
    for ev in synced_events_in_scope {
        if protected_uids.contains(&ev.uid) {
            continue;
        }
        // If an existing live event matches this remote event (including by `remote_href`
        // for Google-created events whose local `uid` differs from Google's server ID)
        // and is currently protected in-flight, keep the local copy without duplicating.
        if live
            .events
            .iter()
            .any(|e| events_match_same_identity(e, &ev) && protected_uids.contains(&e.uid))
        {
            continue;
        }
        upsert_event(live, ev);
    }
    live.deduplicate_remote_events();

    // 3. Reconcile tasks for succeeded accounts: PRUNE remote deletions + UPSERT remote changes
    let all_live_succeeded_lists: HashSet<String> = live
        .task_lists
        .iter()
        .filter(|l| ok_set.contains(l.account_id.as_str()))
        .map(|l| l.id.clone())
        .collect();
    let synced_task_keys: HashSet<(String, String)> = synced
        .tasks
        .iter()
        .filter(|t| synced_list_ids.contains(&t.list_id))
        .map(|t| (t.list_id.clone(), t.uid.clone()))
        .collect();
    live.tasks.retain(|t| {
        if !all_live_succeeded_lists.contains(&t.list_id) {
            return live.task_lists.iter().any(|l| l.id == t.list_id);
        }
        synced_task_keys.contains(&(t.list_id.clone(), t.uid.clone()))
            || t.remote_href.is_empty()
    });
    for tk in synced
        .tasks
        .into_iter()
        .filter(|t| synced_list_ids.contains(&t.list_id))
    {
        if let Some(dst) = live
            .tasks
            .iter_mut()
            .find(|t| t.list_id == tk.list_id && t.uid == tk.uid)
        {
            *dst = tk;
        } else {
            live.tasks.push(tk);
        }
    }
}

use crate::model::events_match_same_identity;

fn upsert_event(ws: &mut CalendarWorkspace, mut ev: CalendarEvent) {
    if let Some(first_idx) = ws
        .events
        .iter()
        .position(|e| events_match_same_identity(e, &ev))
    {
        let existing_uid = ws.events[first_idx].uid.clone();
        let existing_linked_task = ws.events[first_idx].linked_task_id.clone();
        ev.uid = existing_uid;
        if ev.linked_task_id.is_none() {
            ev.linked_task_id = existing_linked_task;
        }
        ws.events[first_idx] = ev.clone();
        // Heal any pre-existing duplicate entries referencing the same remote event.
        let mut idx = 0;
        ws.events.retain(|e| {
            let keep = idx == first_idx || !events_match_same_identity(e, &ev);
            idx += 1;
            keep
        });
    } else {
        ws.events.push(ev);
    }
}

/// Upserts strictly scoped to `(list_id, uid)` so one task list cannot overwrite another.
fn upsert_task(ws: &mut CalendarWorkspace, task: TaskItem) {
    if let Some(existing) = ws
        .tasks
        .iter_mut()
        .find(|t| t.list_id == task.list_id && t.uid == task.uid)
    {
        *existing = task;
    } else {
        ws.tasks.push(task);
    }
}

fn local_name_of(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.rsplit(':').next().unwrap_or(&s).to_ascii_lowercase()
}

fn parse_dav_collections(xml: &str) -> Vec<DavCollection> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut cur: Option<DavCollection> = None;
    let mut stack: Vec<String> = Vec::new();
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                if stack.len() >= MAX_XML_DEPTH {
                    break;
                }
                let name = local_name_of(e.name().as_ref());
                if name == "response" {
                    cur = Some(DavCollection::default());
                } else if name == "calendar"
                    && stack.iter().any(|s| s == "resourcetype")
                    && let Some(c) = cur.as_mut()
                {
                    c.is_calendar = true;
                } else if name == "comp"
                    && let Some(c) = cur.as_mut()
                {
                    for attr in e.attributes().flatten() {
                        if local_name_of(attr.key.as_ref()) == "name" {
                            let val = String::from_utf8_lossy(&attr.value).to_ascii_uppercase();
                            if val == "VEVENT" {
                                c.supports_vevent = true;
                            } else if val == "VTODO" {
                                c.supports_vtodo = true;
                            }
                        }
                    }
                }
                stack.push(name);
                text_buf.clear();
            }
            Ok(XmlEvent::Empty(e)) => {
                let name = local_name_of(e.name().as_ref());
                if name == "calendar"
                    && stack.iter().any(|s| s == "resourcetype")
                    && let Some(c) = cur.as_mut()
                {
                    c.is_calendar = true;
                } else if name == "comp"
                    && let Some(c) = cur.as_mut()
                {
                    for attr in e.attributes().flatten() {
                        if local_name_of(attr.key.as_ref()) == "name" {
                            let val = String::from_utf8_lossy(&attr.value).to_ascii_uppercase();
                            if val == "VEVENT" {
                                c.supports_vevent = true;
                            } else if val == "VTODO" {
                                c.supports_vtodo = true;
                            }
                        }
                    }
                }
            }
            Ok(XmlEvent::Text(t)) => {
                if text_buf.len() < 8192
                    && let Ok(decoded) = t.unescape()
                {
                    text_buf.push_str(&decoded);
                }
            }
            Ok(XmlEvent::CData(c)) => {
                if text_buf.len() < 8192 {
                    text_buf.push_str(&String::from_utf8_lossy(c.as_ref()));
                }
            }
            Ok(XmlEvent::End(e)) => {
                let name = local_name_of(e.name().as_ref());
                let val = text_buf.trim().to_string();
                if let Some(c) = cur.as_mut() {
                    let parent = stack.len().checked_sub(2).and_then(|i| stack.get(i));
                    match name.as_str() {
                        "href" => match parent.map(String::as_str) {
                            Some("current-user-principal") => c.principal_href = Some(val),
                            Some("calendar-home-set") => c.calendar_home_href = Some(val),
                            Some("response") => c.href = val,
                            _ => {}
                        },
                        "displayname" => c.display_name = val,
                        "calendar-color" => c.color_rgb = parse_hex_rgb(&val),
                        _ => {}
                    }
                }
                if name == "response"
                    && let Some(c) = cur.take()
                {
                    out.push(c);
                    if out.len() >= MAX_COLLECTIONS_PER_ACCOUNT {
                        break;
                    }
                }
                stack.pop();
                text_buf.clear();
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn parse_dav_resources(xml: &str) -> Vec<DavResource> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut cur: Option<DavResource> = None;
    let mut depth = 0usize;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    break;
                }
                let name = local_name_of(e.name().as_ref());
                if name == "response" {
                    cur = Some(DavResource::default());
                }
                text_buf.clear();
            }
            Ok(XmlEvent::Text(t)) => {
                if text_buf.len() < 256 * 1024
                    && let Ok(decoded) = t.unescape()
                {
                    text_buf.push_str(&decoded);
                }
            }
            Ok(XmlEvent::CData(c)) => {
                if text_buf.len() < 256 * 1024 {
                    text_buf.push_str(&String::from_utf8_lossy(c.as_ref()));
                }
            }
            Ok(XmlEvent::End(e)) => {
                depth = depth.saturating_sub(1);
                let name = local_name_of(e.name().as_ref());
                if let Some(c) = cur.as_mut() {
                    match name.as_str() {
                        "href" if c.href.is_empty() => {
                            c.href = sanitize_display_text(text_buf.trim(), false);
                        }
                        "getetag" => {
                            c.etag = sanitize_display_text(text_buf.trim().trim_matches('"'), false);
                        }
                        "calendar-data" => c.calendar_data = text_buf.clone(),
                        _ => {}
                    }
                }
                if name == "response"
                    && let Some(c) = cur.take()
                    && !c.calendar_data.trim().is_empty()
                {
                    out.push(c);
                    if out.len() >= MAX_RESOURCES_PER_COLLECTION {
                        break;
                    }
                }
                text_buf.clear();
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn parse_hex_rgb(raw: &str) -> Option<u32> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    let prefix = hex.get(..6)?;
    if prefix.is_ascii() {
        u32::from_str_radix(prefix, 16).ok()
    } else {
        None
    }
}

/// Deterministic loopback HTTP server mocking **Apple iCloud / CalDAV**, **Google Calendar REST v3**,
/// **Google OAuth2 PKCE**, and **ICS subscriptions** for host unit tests and QEMU E2E tests.
pub struct MockSyncServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockSyncServer {
    pub fn start(bind_port: u16) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", bind_port))
            .map_err(|e| format!("failed binding mock sync server: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("local_addr failed: {e}"))?
            .port();
        let _ = listener.set_nonblocking(true);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut state = MockServerState::new_default();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_mock_conn(stream, &mut state);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            port,
            stop,
            handle: Some(handle),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MockSyncServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct MockServerState {
    uploaded_count: usize,
    google_events: Vec<(String, serde_json::Value)>,
    caldav_events: Vec<(String, String)>,
}

impl MockServerState {
    fn new_default() -> Self {
        let initial_google = serde_json::json!({
            "id": "gcal-ev-1",
            "summary": "Google Agenda Standup",
            "location": "Google Meet",
            "description": "Synced via Google Calendar API v3",
            "etag": "\"g-etag-1\"",
            "start": { "dateTime": "2026-12-29T10:00:00Z" },
            "end": { "dateTime": "2026-12-29T10:45:00Z" },
            "recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=TU"]
        });
        let initial_dav = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:dav-ev-1\nDTSTART:20261230T100000Z\nDTEND:20261230T111500Z\nSUMMARY:Release Sync (CalDAV)\nLOCATION:Nextcloud Room\nDESCRIPTION:Synced over RFC 4791 CalDAV\nEND:VEVENT\nEND:VCALENDAR".to_string();
        Self {
            uploaded_count: 0,
            google_events: vec![("primary".to_string(), initial_google)],
            caldav_events: vec![("/dav/calendars/alex/team/ev1.ics".to_string(), initial_dav)],
        }
    }
}

fn parse_mock_google_path(path: &str) -> Option<(String, Option<String>, bool)> {
    let clean = path.split('?').next().unwrap_or(path);
    let idx = clean.find("/calendars/")?;
    let tail = &clean[idx + "/calendars/".len()..];
    let (cal_id, rest) = tail.split_once("/events")?;
    if rest.is_empty() || rest == "/" {
        return Some((cal_id.to_string(), None, false));
    }
    let after = rest.strip_prefix('/')?;
    if let Some(ev_id) = after.strip_suffix("/move") {
        Some((cal_id.to_string(), Some(ev_id.to_string()), true))
    } else {
        Some((cal_id.to_string(), Some(after.to_string()), false))
    }
}

fn handle_mock_conn(mut stream: TcpStream, state: &mut MockServerState) {
    let mut br = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let Ok(Some(req_line)) = read_line_capped(&mut br, MAX_HTTP_LINE_BYTES) else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut content_len = 0usize;
    let mut depth = String::new();
    let mut auth = String::new();
    for _ in 0..64 {
        let Ok(Some(line)) = read_line_capped(&mut br, MAX_HTTP_LINE_BYTES) else {
            break;
        };
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(1024 * 1024);
            } else if k.eq_ignore_ascii_case("depth") {
                depth = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = v.trim().to_string();
            }
        }
    }
    let mut req_body = vec![0u8; content_len];
    if content_len > 0 && br.read_exact(&mut req_body).is_err() {
        return;
    }
    let body_str = String::from_utf8_lossy(&req_body);

    let (status, ctype, resp_body) = match (method.as_str(), path.as_str()) {
        ("POST", "/oauth2/token") => (
            "200 OK",
            "application/json",
            r#"{"access_token":"ya29.mock-renku-token","refresh_token":"1//mock-refresh","expires_in":3600,"token_type":"Bearer"}"#
                .to_string(),
        ),
        ("GET", p) if p.ends_with("/users/me/calendarList") => {
            if !auth.starts_with("Bearer ") {
                (
                    "401 Unauthorized",
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_string(),
                )
            } else {
                (
                    "200 OK",
                    "application/json",
                    r##"{"items":[{"id":"primary","summary":"Google Work","backgroundColor":"#2B73E6","accessRole":"owner","primary":true}]}"##
                        .to_string(),
                )
            }
        }
        ("GET", p) if parse_mock_google_path(p).is_some() => {
            if !auth.starts_with("Bearer ") {
                (
                    "401 Unauthorized",
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_string(),
                )
            } else if let Some((cal_id, _, _)) = parse_mock_google_path(p) {
                let items: Vec<serde_json::Value> = state
                    .google_events
                    .iter()
                    .filter(|(cid, _)| cid == &cal_id)
                    .map(|(_, v)| v.clone())
                    .collect();
                (
                    "200 OK",
                    "application/json",
                    serde_json::json!({ "items": items }).to_string(),
                )
            } else {
                (
                    "400 Bad Request",
                    "application/json",
                    r#"{"error":"bad_request"}"#.to_string(),
                )
            }
        }
        ("POST", p) if parse_mock_google_path(p).is_some() => {
            if !auth.starts_with("Bearer ") {
                (
                    "401 Unauthorized",
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_string(),
                )
            } else if let Some((cal_id, ev_id_opt, is_move)) = parse_mock_google_path(p) {
                if is_move {
                    let dst_cal = p
                        .split_once("destination=")
                        .map_or("primary", |(_, d)| d.split('&').next().unwrap_or("primary"))
                        .to_string();
                    let ev_id = ev_id_opt.unwrap_or_default();
                    if let Some((cid, val)) = state.google_events.iter_mut().find(|(c, v)| {
                        c == &cal_id && v.get("id").and_then(|x| x.as_str()) == Some(ev_id.as_str())
                    }) {
                        *cid = dst_cal;
                        ("200 OK", "application/json", val.to_string())
                    } else {
                        ("404 Not Found", "application/json", r#"{"error":"not_found"}"#.to_string())
                    }
                } else {
                    state.uploaded_count += 1;
                    let new_id = format!("gcal-pushed-{}", state.uploaded_count);
                    let new_etag = format!("\"g-pushed-{}\"", state.uploaded_count);
                    let mut val: serde_json::Value =
                        serde_json::from_slice(&req_body).unwrap_or_else(|_| serde_json::json!({}));
                    val["id"] = serde_json::Value::String(new_id);
                    val["etag"] = serde_json::Value::String(new_etag);
                    state.google_events.push((cal_id, val.clone()));
                    ("200 OK", "application/json", val.to_string())
                }
            } else {
                (
                    "400 Bad Request",
                    "application/json",
                    r#"{"error":"bad_request"}"#.to_string(),
                )
            }
        }
        ("PATCH", p) if parse_mock_google_path(p).is_some() => {
            if !auth.starts_with("Bearer ") {
                (
                    "401 Unauthorized",
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_string(),
                )
            } else if let Some((cal_id, ev_id_opt, _)) = parse_mock_google_path(p) {
                let ev_id = ev_id_opt.unwrap_or_default();
                let patch: serde_json::Value =
                    serde_json::from_slice(&req_body).unwrap_or_else(|_| serde_json::json!({}));
                if let Some((_, val)) = state.google_events.iter_mut().find(|(c, v)| {
                    c == &cal_id && v.get("id").and_then(|x| x.as_str()) == Some(ev_id.as_str())
                }) {
                    if let (Some(dst), Some(src)) = (val.as_object_mut(), patch.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                        state.uploaded_count += 1;
                        dst.insert(
                            "etag".to_string(),
                            serde_json::Value::String(format!("\"g-patch-{}\"", state.uploaded_count)),
                        );
                    }
                    ("200 OK", "application/json", val.to_string())
                } else {
                    ("404 Not Found", "application/json", r#"{"error":"not_found"}"#.to_string())
                }
            } else {
                (
                    "400 Bad Request",
                    "application/json",
                    r#"{"error":"bad_request"}"#.to_string(),
                )
            }
        }
        ("DELETE", p) if parse_mock_google_path(p).is_some() => {
            if !auth.starts_with("Bearer ") {
                (
                    "401 Unauthorized",
                    "application/json",
                    r#"{"error":"unauthorized"}"#.to_string(),
                )
            } else if let Some((cal_id, ev_id_opt, _)) = parse_mock_google_path(p) {
                let ev_id = ev_id_opt.unwrap_or_default();
                state.google_events.retain(|(c, v)| {
                    !(c == &cal_id && v.get("id").and_then(|x| x.as_str()) == Some(ev_id.as_str()))
                });
                ("204 No Content", "application/json", String::new())
            } else {
                (
                    "400 Bad Request",
                    "application/json",
                    r#"{"error":"bad_request"}"#.to_string(),
                )
            }
        }
        ("PROPFIND", "/dav/" | "/icloud/") if depth == "0" => {
            if !auth.starts_with("Basic ") {
                ("401 Unauthorized", "text/plain", "auth required".to_string())
            } else {
                (
                    "207 Multi-Status",
                    "application/xml; charset=utf-8",
                    r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/dav/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/dav/principals/alex/</d:href></d:current-user-principal></d:prop></d:propstat></d:response></d:multistatus>"#
                        .to_string(),
                )
            }
        }
        ("PROPFIND", "/dav/principals/alex/") => (
            "207 Multi-Status",
            "application/xml; charset=utf-8",
            r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/dav/principals/alex/</d:href><d:propstat><d:prop><c:calendar-home-set><d:href>/dav/calendars/alex/</d:href></c:calendar-home-set></d:prop></d:propstat></d:response></d:multistatus>"#
                .to_string(),
        ),
        ("PROPFIND", "/dav/calendars/alex/") => (
            "207 Multi-Status",
            "application/xml; charset=utf-8",
            r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/"><d:response><d:href>/dav/calendars/alex/team/</d:href><d:propstat><d:prop><d:displayname>Team CalDAV</d:displayname><d:resourcetype><d:collection/><c:calendar/></d:resourcetype><a:calendar-color>#1D9A9AFF</a:calendar-color><c:supported-calendar-component-set><c:comp name="VEVENT"/><c:comp name="VTODO"/></c:supported-calendar-component-set></d:prop></d:propstat></d:response></d:multistatus>"#
                .to_string(),
        ),
        ("REPORT", "/dav/calendars/alex/team/") => {
            if body_str.contains("VTODO") {
                (
                    "207 Multi-Status",
                    "application/xml; charset=utf-8",
                    r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/dav/calendars/alex/team/todo1.ics</d:href><d:propstat><d:prop><d:getetag>"vtodo-etag-1"</d:getetag><c:calendar-data><![CDATA[BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VTODO
UID:dav-todo-1
SUMMARY:Verify iCloud & CalDAV VTODO sync
DESCRIPTION:Synced over RFC 4791 CalDAV
DUE:20261229T170000Z
PRIORITY:1
STATUS:NEEDS-ACTION
X-RENKU-FLAGGED:1
END:VTODO
END:VCALENDAR]]></c:calendar-data></d:prop></d:propstat></d:response></d:multistatus>"#
                        .to_string(),
                )
            } else {
                let mut xml = String::from(
                    r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">"#,
                );
                for (idx, (href, ics)) in state.caldav_events.iter().enumerate() {
                    xml.push_str(&format!(
                        r#"<d:response><d:href>{href}</d:href><d:propstat><d:prop><d:getetag>"vevent-etag-{}"</d:getetag><c:calendar-data><![CDATA[{ics}]]></c:calendar-data></d:prop></d:propstat></d:response>"#,
                        idx + 1
                    ));
                }
                xml.push_str("</d:multistatus>");
                ("207 Multi-Status", "application/xml; charset=utf-8", xml)
            }
        }
        ("PUT", p) if p.starts_with("/dav/calendars/") => {
            if !auth.starts_with("Basic ") {
                ("401 Unauthorized", "text/plain", "auth required".to_string())
            } else {
                state.uploaded_count += 1;
                if let Some((_, existing)) = state.caldav_events.iter_mut().find(|(h, _)| h == p) {
                    *existing = body_str.into_owned();
                } else {
                    state
                        .caldav_events
                        .push((p.to_string(), body_str.into_owned()));
                }
                ("201 Created", "text/plain", String::new())
            }
        }
        ("DELETE", p) if p.starts_with("/dav/calendars/") => {
            if !auth.starts_with("Basic ") {
                ("401 Unauthorized", "text/plain", "auth required".to_string())
            } else {
                state.caldav_events.retain(|(h, _)| h != p);
                ("204 No Content", "text/plain", String::new())
            }
        }
        ("GET", "/holidays.ics") => (
            "200 OK",
            "text/calendar; charset=utf-8",
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Holidays\r\nBEGIN:VEVENT\r\nUID:hol-newyear\r\nDTSTART;VALUE=DATE:20270101\r\nDTEND;VALUE=DATE:20270102\r\nSUMMARY:New Year's Day\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
                .to_string(),
        ),
        _ => ("404 Not Found", "text/plain", "not found".to_string()),
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nETag: \"mock-etag\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datetime::{CivilDate, CivilTime};
    use crate::secret::SecretString;

    #[test]
    fn url_validation_enforces_https_icloud_shards_and_utf8_color_safety() {
        let icloud = ParsedUrl::parse("https://caldav.icloud.com/").unwrap();
        // Apple iCloud shard redirect allowed over HTTPS
        let shard = icloud
            .resolve_href("https://p42-caldav.icloud.com/12345/calendars/")
            .unwrap();
        assert_eq!(shard.host, "p42-caldav.icloud.com");
        // Scheme downgrade rejected
        assert!(icloud
            .resolve_href("http://p42-caldav.icloud.com/12345/calendars/")
            .is_err());
        // Cross-origin host rejected
        assert!(icloud.resolve_href("https://evil.example.com/dav/").is_err());

        // Malformed IPv6 / spaces / remote http rejected
        assert!(ParsedUrl::parse("http://[::1]evil.com/").is_err());
        assert!(ParsedUrl::parse("https://example.com/a b").is_err());
        assert!(ParsedUrl::parse("http://evil.example.com/dav/").is_err());
        assert!(ParsedUrl::parse("https://user:pass@example.com/").is_err());
        assert!(ParsedUrl::parse("https://example.com/\r\nInjected: 1").is_err());
        assert!(ParsedUrl::parse("webcal://example.org/cal.ics").unwrap().https);
        assert!(ParsedUrl::parse("http://127.0.0.1:8080/dav/").is_ok());

        // Non-ASCII hex color must not panic
        assert_eq!(parse_hex_rgb("#12345é"), None);
        assert_eq!(parse_hex_rgb("#1D9A9AFF"), Some(0x1D9A9A));

        // Basic Auth rejects colon in username
        assert!(basic_auth_header("bad:user", "pw").is_err());
    }

    #[test]
    fn syncs_google_calendar_icloud_caldav_vtodo_and_ics_against_mock_server() {
        let server = MockSyncServer::start(0).unwrap();
        let base = server.base_url();

        let pkce = PkcePair::generate().unwrap();
        let auth_url =
            build_google_oauth_url("client-123", "http://127.0.0.1:9999/cb", &pkce, "st1");
        assert!(auth_url.contains("code_challenge_method=S256"));
        let tok = exchange_google_oauth_code(
            &format!("{base}/oauth2/token"),
            "client-123",
            "auth-code",
            "http://127.0.0.1:9999/cb",
            &pkce.verifier,
        )
        .unwrap();
        assert_eq!(tok.access_token, "ya29.mock-renku-token");

        let mut ws = CalendarWorkspace::new_default();
        ws.accounts.push(CalendarAccount {
            id: "acc-g".to_string(),
            provider: AccountProvider::GoogleCalendar,
            display_name: "Google Work".to_string(),
            username: "alex@gmail.com".to_string(),
            server_url: base.clone(),
            oauth_client_id: "client-123".to_string(),
            sync_tasks: true,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        let g_cred = AccountCredential {
            account_id: "acc-g".to_string(),
            secret: SecretString::new(tok.access_token),
            refresh_token: SecretString::default(),
            token_expires_at: 0,
        };
        let g_rep = sync_account(&mut ws, "acc-g", Some(&g_cred)).unwrap();
        assert_eq!(g_rep.calendars_discovered, 1);
        assert_eq!(g_rep.events_synced, 1);
        assert!(ws.events.iter().any(|e| e.title == "Google Agenda Standup"));

        ws.accounts.push(CalendarAccount {
            id: "acc-dav".to_string(),
            provider: AccountProvider::AppleIcloud,
            display_name: "iCloud".to_string(),
            username: "alex@icloud.com".to_string(),
            server_url: format!("{base}/icloud/"),
            oauth_client_id: String::new(),
            sync_tasks: true,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        let dav_cred = AccountCredential {
            account_id: "acc-dav".to_string(),
            secret: SecretString::new("abcd-efgh-ijkl-mnop"),
            refresh_token: SecretString::default(),
            token_expires_at: 0,
        };
        let d_rep = sync_account(&mut ws, "acc-dav", Some(&dav_cred)).unwrap();
        assert_eq!(d_rep.calendars_discovered, 1);
        assert_eq!(d_rep.events_synced, 1);
        assert_eq!(d_rep.tasks_synced, 1);
        assert!(ws.events.iter().any(|e| e.title == "Release Sync (CalDAV)"));
        assert!(ws
            .tasks
            .iter()
            .any(|t| t.title == "Verify iCloud & CalDAV VTODO sync"));

        let dav_cal = ws
            .calendars
            .iter()
            .find(|c| c.account_id == "acc-dav")
            .unwrap()
            .clone();
        let new_ev = CalendarEvent::new(
            &dav_cal.id,
            "Pushed Event",
            CivilDate::new(2026, 12, 31).unwrap(),
            CivilTime::new(16, 0).unwrap(),
            CivilDate::new(2026, 12, 31).unwrap(),
            CivilTime::new(17, 0).unwrap(),
        )
        .unwrap();
        let etag = push_event_to_caldav(
            ws.account_by_id("acc-dav").unwrap(),
            &dav_cal,
            &dav_cred,
            &new_ev,
        )
        .unwrap();
        assert!(!etag.is_empty());

        ws.accounts.push(CalendarAccount {
            id: "acc-ics".to_string(),
            provider: AccountProvider::IcsSubscription,
            display_name: "Holidays".to_string(),
            username: String::new(),
            server_url: format!("{base}/holidays.ics"),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        let ics_rep = sync_account(&mut ws, "acc-ics", None).unwrap();
        assert_eq!(ics_rep.events_synced, 1);
        assert!(ws.events.iter().any(|e| e.title == "New Year's Day"));

        // Cross-calendar UID isolation: same UID in two different calendars must NOT overwrite
        let mut e1 = new_ev.clone();
        e1.calendar_id = "cal-personal".to_string();
        e1.uid = "shared-uid".to_string();
        e1.title = "Private Local".to_string();
        upsert_event(&mut ws, e1);
        let mut e2 = new_ev;
        e2.calendar_id = "ics-acc-ics".to_string();
        e2.uid = "shared-uid".to_string();
        e2.title = "External Feed".to_string();
        upsert_event(&mut ws, e2);
        assert_eq!(
            ws.events
                .iter()
                .filter(|e| e.uid == "shared-uid")
                .count(),
            2
        );

        server.stop();
    }

    #[test]
    fn shared_model_edit_move_and_delete_work_uniformly_across_google_caldav_and_local() {
        let server = MockSyncServer::start(0).unwrap();
        let base = server.base_url();
        let dir = std::env::temp_dir().join(format!(
            "renku_cal_shared_crud_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(dir.clone());

        let mut ws = CalendarWorkspace::new_default();
        ws.accounts.push(CalendarAccount {
            id: "acc-g".to_string(),
            provider: AccountProvider::GoogleCalendar,
            display_name: "Google Work".to_string(),
            username: "alex@gmail.com".to_string(),
            server_url: base.clone(),
            oauth_client_id: "client-123".to_string(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        store
            .save_credential(AccountCredential {
                account_id: "acc-g".to_string(),
                secret: SecretString::new("ya29.mock-renku-token"),
                refresh_token: SecretString::new("1//mock-refresh"),
                token_expires_at: now_unix_secs() + 3600,
            })
            .unwrap();

        ws.accounts.push(CalendarAccount {
            id: "acc-dav".to_string(),
            provider: AccountProvider::AppleIcloud,
            display_name: "iCloud".to_string(),
            username: "alex@icloud.com".to_string(),
            server_url: format!("{base}/icloud/"),
            oauth_client_id: String::new(),
            sync_tasks: true,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        store
            .save_credential(AccountCredential {
                account_id: "acc-dav".to_string(),
                secret: SecretString::new("abcd-efgh-ijkl-mnop"),
                refresh_token: SecretString::default(),
                token_expires_at: 0,
            })
            .unwrap();

        sync_account_with_store(&mut ws, &store, "acc-g").unwrap();
        sync_account_with_store(&mut ws, &store, "acc-dav").unwrap();

        let gcal_id = ws
            .calendars
            .iter()
            .find(|c| c.account_id == "acc-g")
            .unwrap()
            .id
            .clone();
        let dav_cal_id = ws
            .calendars
            .iter()
            .find(|c| c.account_id == "acc-dav")
            .unwrap()
            .id
            .clone();

        // 0. Create a brand-new local event in Google Calendar, push to mock Google server
        //    (which assigns a distinct server ID), apply_remote_outcome, and re-sync:
        //    must reuse the exact same instance without creating a duplicate!
        let g_count_before = ws.events.iter().filter(|e| e.calendar_id == gcal_id).count();
        let mut brand_new = CalendarEvent::new(
            &gcal_id,
            "Created In Renku",
            CivilDate::new(2026, 12, 30).unwrap(),
            crate::datetime::CivilTime::new(11, 0).unwrap(),
            CivilDate::new(2026, 12, 30).unwrap(),
            crate::datetime::CivilTime::new(12, 0).unwrap(),
        )
        .unwrap();
        brand_new.uid = "ev-local-g-new".to_string();
        ws.events.push(brand_new.clone());
        let create_out = sync_event_upsert(&ws, &store, &brand_new).unwrap().unwrap();
        assert_ne!(create_out.remote_href, "ev-local-g-new");
        apply_remote_outcome(&mut ws, "ev-local-g-new", &create_out);
        sync_account_with_store(&mut ws, &store, "acc-g").unwrap();
        let g_count_after = ws.events.iter().filter(|e| e.calendar_id == gcal_id).count();
        assert_eq!(
            g_count_after,
            g_count_before + 1,
            "creating an event in Google Calendar and re-syncing must not create a second entry"
        );
        let created_after = ws.event_by_uid("ev-local-g-new").unwrap().clone();
        sync_event_delete(&ws, &store, &created_after).unwrap();
        ws.events.retain(|e| e.uid != "ev-local-g-new");

        // 1. Edit + time-move an existing Google event and verify server persists it on re-sync
        let g_before = ws.event_by_uid("gcal-ev-1").unwrap().clone();
        ws.reschedule_event(
            "gcal-ev-1",
            g_before.start_date,
            CivilDate::new(2026, 12, 31).unwrap(),
            Some(crate::datetime::CivilTime::new(15, 0).unwrap()),
        )
        .unwrap();
        ws.event_by_uid_mut("gcal-ev-1").unwrap().title = "Edited Google Standup".to_string();
        let g_after = ws.event_by_uid("gcal-ev-1").unwrap().clone();
        let out = sync_event_move(&ws, &store, &g_before, &g_after)
            .unwrap()
            .unwrap();
        apply_remote_outcome(&mut ws, "gcal-ev-1", &out);

        // Re-sync Google and confirm the server returns our edited title and new date
        sync_account_with_store(&mut ws, &store, "acc-g").unwrap();
        let synced_g = ws.event_by_uid("gcal-ev-1").unwrap();
        assert_eq!(synced_g.title, "Edited Google Standup");
        assert_eq!(synced_g.start_date, CivilDate::new(2026, 12, 31).unwrap());
        assert_eq!(synced_g.start_time, crate::datetime::CivilTime::new(15, 0).unwrap());

        // 2. Move the event cross-provider from Google -> Apple iCloud/CalDAV
        let prev_g = synced_g.clone();
        ws.move_event_to_calendar("gcal-ev-1", &dav_cal_id).unwrap();
        let moved_to_dav = ws.event_by_uid("gcal-ev-1").unwrap().clone();
        let dav_out = sync_event_move(&ws, &store, &prev_g, &moved_to_dav)
            .unwrap()
            .unwrap();
        apply_remote_outcome(&mut ws, "gcal-ev-1", &dav_out);

        // Re-sync both Google and CalDAV: removed from Google, present on CalDAV!
        sync_account_with_store(&mut ws, &store, "acc-g").unwrap();
        sync_account_with_store(&mut ws, &store, "acc-dav").unwrap();
        assert!(!ws
            .events
            .iter()
            .any(|e| e.calendar_id == gcal_id && e.uid == "gcal-ev-1"));
        assert!(ws
            .events
            .iter()
            .any(|e| e.calendar_id == dav_cal_id && e.title == "Edited Google Standup"));

        // 3. Delete the moved event on CalDAV and confirm re-sync reflects deletion
        let to_delete = ws
            .events
            .iter()
            .find(|e| e.calendar_id == dav_cal_id && e.uid == "gcal-ev-1")
            .unwrap()
            .clone();
        sync_event_delete(&ws, &store, &to_delete).unwrap();
        ws.events
            .retain(|e| !(e.calendar_id == dav_cal_id && e.uid == "gcal-ev-1"));
        sync_account_with_store(&mut ws, &store, "acc-dav").unwrap();
        assert!(!ws
            .events
            .iter()
            .any(|e| e.calendar_id == dav_cal_id && e.uid == "gcal-ev-1"));

        // 4. Local calendar upsert & delete succeed as clean no-ops
        let local_ev = CalendarEvent::new(
            "cal-personal",
            "Local Only",
            CivilDate::new(2026, 12, 30).unwrap(),
            crate::datetime::CivilTime::new(9, 0).unwrap(),
            CivilDate::new(2026, 12, 30).unwrap(),
            crate::datetime::CivilTime::new(10, 0).unwrap(),
        )
        .unwrap();
        assert_eq!(sync_event_upsert(&ws, &store, &local_ev).unwrap(), None);
        sync_event_delete(&ws, &store, &local_ev).unwrap();

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_synced_workspace_propagates_remote_icloud_deletions_and_edits() {
        let day = CivilDate::new(2026, 12, 31).unwrap();
        let mut live = CalendarWorkspace::new_default();
        live.accounts.push(CalendarAccount {
            id: "acc-ic".to_string(),
            provider: AccountProvider::AppleIcloud,
            display_name: "iCloud".to_string(),
            username: "alex@icloud.com".to_string(),
            server_url: "https://caldav.icloud.com/".to_string(),
            oauth_client_id: String::new(),
            sync_tasks: true,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        live.calendars.push(CalendarSource {
            id: "dav-ic-home".to_string(),
            account_id: "acc-ic".to_string(),
            name: "Home".to_string(),
            color_rgb: COLOR_GREEN,
            visible: true,
            remote_href: "https://p72-caldav.icloud.com/1/calendars/personal/".to_string(),
            sync_token: String::new(),
            read_only: false,
        });
        live.task_lists.push(TaskList {
            id: "davlist-ic-home".to_string(),
            account_id: "acc-ic".to_string(),
            name: "Home".to_string(),
            color_rgb: COLOR_GREEN,
            remote_href: "https://p72-caldav.icloud.com/1/calendars/personal/".to_string(),
        });

        // Local-only event (must stay untouched)
        let local_ev = CalendarEvent::new(
            "cal-personal",
            "Local Keep",
            day,
            crate::datetime::CivilTime::new(9, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(10, 0).unwrap(),
        )
        .unwrap();
        live.events.push(local_ev);

        // Two synced iCloud events + one unsynced draft
        let mut ic_keep = CalendarEvent::new(
            "dav-ic-home",
            "Original Title",
            day,
            crate::datetime::CivilTime::new(11, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(12, 0).unwrap(),
        )
        .unwrap();
        ic_keep.uid = "ic-ev-edit".to_string();
        ic_keep.remote_href = "/1/calendars/personal/ic-ev-edit.ics".to_string();

        let mut ic_del = CalendarEvent::new(
            "dav-ic-home",
            "Deleted On iPhone",
            day,
            crate::datetime::CivilTime::new(14, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(15, 0).unwrap(),
        )
        .unwrap();
        ic_del.uid = "ic-ev-deleted".to_string();
        ic_del.remote_href = "/1/calendars/personal/ic-ev-deleted.ics".to_string();

        let mut ic_draft = CalendarEvent::new(
            "dav-ic-home",
            "Unsynced Draft",
            day,
            crate::datetime::CivilTime::new(16, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(17, 0).unwrap(),
        )
        .unwrap();
        ic_draft.uid = "ic-ev-draft".to_string();

        live.events.push(ic_keep.clone());
        live.events.push(ic_del);
        live.events.push(ic_draft);

        let mut ic_task_del = TaskItem::new("davlist-ic-home", "Deleted Remote Task").unwrap();
        ic_task_del.uid = "ic-task-del".to_string();
        ic_task_del.remote_href = "/1/calendars/personal/ic-task-del.ics".to_string();
        live.tasks.push(ic_task_del);

        // Simulate synced workspace after another device edited ic-ev-edit and deleted ic-ev-deleted + ic-task-del
        let mut synced = live.clone();
        synced.events.retain(|e| e.uid != "ic-ev-deleted");
        if let Some(e) = synced.event_by_uid_mut("ic-ev-edit") {
            e.title = "Edited On iPhone".to_string();
        }
        synced.tasks.retain(|t| t.uid != "ic-task-del");

        merge_synced_workspace(&mut live, synced, &["acc-ic".to_string()]);

        assert!(live.events.iter().any(|e| e.title == "Local Keep"));
        assert!(live.events.iter().any(|e| e.title == "Unsynced Draft"));
        assert_eq!(
            live.event_by_uid("ic-ev-edit").unwrap().title,
            "Edited On iPhone"
        );
        assert!(
            live.event_by_uid("ic-ev-deleted").is_none(),
            "remotely deleted iCloud event must be removed on refresh!"
        );
        assert!(
            live.task_by_uid("ic-task-del").is_none(),
            "remotely deleted iCloud task must be removed on refresh!"
        );
    }

    #[test]
    fn google_created_event_reuses_same_instance_on_delta_full_and_merge_resync() {
        let day = crate::datetime::CivilDate::new(2026, 12, 31).unwrap();
        let mut live = CalendarWorkspace::new_default();
        live.accounts.push(CalendarAccount {
            id: "acc-g".to_string(),
            provider: AccountProvider::GoogleCalendar,
            display_name: "Google".to_string(),
            username: "me@gmail.com".to_string(),
            server_url: "https://www.googleapis.com/calendar/v3".to_string(),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 0,
            last_sync_error: None,
        });
        live.calendars.push(CalendarSource {
            id: "cal-g".to_string(),
            account_id: "acc-g".to_string(),
            name: "Primary".to_string(),
            color_rgb: 0x2B73E6,
            visible: true,
            remote_href: "primary".to_string(),
            sync_token: "tok-1".to_string(),
            read_only: false,
        });

        // 1. User creates an event locally -> gets local UUID `ev-local-1`, then Google create_event
        //    returns server-assigned id `g-server-42` applied via `apply_remote_outcome`.
        let mut created = CalendarEvent::new(
            "cal-g",
            "Dentist",
            day,
            crate::datetime::CivilTime::new(10, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(11, 0).unwrap(),
        )
        .unwrap();
        created.uid = "ev-local-1".to_string();
        created.linked_task_id = Some("task-keep-1".to_string());
        live.events.push(created);
        apply_remote_outcome(
            &mut live,
            "ev-local-1",
            &RemoteEventSyncOutcome {
                remote_href: "g-server-42".to_string(),
                etag: "\"e1\"".to_string(),
            },
        );

        // 2. Re-sync receives the same event from Google with `uid == remote_href == "g-server-42"`.
        let mut from_google = CalendarEvent::new(
            "cal-g",
            "Dentist (Updated)",
            day,
            crate::datetime::CivilTime::new(10, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(11, 0).unwrap(),
        )
        .unwrap();
        from_google.uid = "g-server-42".to_string();
        from_google.remote_href = "g-server-42".to_string();
        from_google.etag = "\"e2\"".to_string();

        // upsert_event (used by Delta and Full sync) MUST update in place and NEVER create a duplicate!
        let mut ws_delta = live.clone();
        upsert_event(&mut ws_delta, from_google.clone());
        assert_eq!(
            ws_delta.events.len(),
            1,
            "re-syncing a Google-created event must not create a second entry"
        );
        assert_eq!(ws_delta.events[0].uid, "ev-local-1");
        assert_eq!(ws_delta.events[0].remote_href, "g-server-42");
        assert_eq!(ws_delta.events[0].title, "Dentist (Updated)");
        assert_eq!(
            ws_delta.events[0].linked_task_id.as_deref(),
            Some("task-keep-1")
        );

        // 3. merge_synced_workspace_preserving MUST also match by remote_href (both unprotected and protected)
        let mut synced = live.clone();
        synced.events = vec![from_google.clone()];
        let mut live_merge = live.clone();
        merge_synced_workspace(&mut live_merge, synced.clone(), &["acc-g".to_string()]);
        assert_eq!(
            live_merge.events.len(),
            1,
            "merge_synced_workspace must reuse the existing instance instead of duplicating"
        );
        assert_eq!(live_merge.events[0].title, "Dentist (Updated)");

        let mut protected = std::collections::HashSet::new();
        protected.insert("ev-local-1".to_string());
        let mut live_prot = live.clone();
        merge_synced_workspace_preserving(
            &mut live_prot,
            synced,
            &["acc-g".to_string()],
            &protected,
        );
        assert_eq!(
            live_prot.events.len(),
            1,
            "protected in-flight Google event must not be duplicated by server copy"
        );
        assert_eq!(live_prot.events[0].title, "Dentist");

        // 4. CalDAV/iCloud RECURRENCE-ID override sharing the same .ics remote_href must NOT be collapsed!
        let mut master = CalendarEvent::new(
            "cal-g",
            "Weekly",
            day,
            crate::datetime::CivilTime::new(9, 0).unwrap(),
            day,
            crate::datetime::CivilTime::new(9, 30).unwrap(),
        )
        .unwrap();
        master.uid = "series-1".to_string();
        master.remote_href = "/cal/series.ics".to_string();
        let mut ov = master.clone();
        ov.uid = "series-1#20261231".to_string();
        ov.title = "Moved Weekly".to_string();
        let mut ws_rec = CalendarWorkspace::new_default();
        upsert_event(&mut ws_rec, master);
        upsert_event(&mut ws_rec, ov);
        assert_eq!(ws_rec.events.len(), 2);

        // 5. Pre-existing duplicate pair already on disk (local UUID + canonical server ID sharing
        //    remote_href) must be healed automatically by deduplicate_remote_events()!
        let mut stale_disk = live.clone();
        stale_disk.events.push(from_google.clone());
        assert_eq!(stale_disk.events.len(), 2);
        stale_disk.deduplicate_remote_events();
        assert_eq!(stale_disk.events.len(), 1);
        assert_eq!(stale_disk.events[0].uid, "g-server-42");
        assert_eq!(
            stale_disk.events[0].linked_task_id.as_deref(),
            Some("task-keep-1")
        );
    }
}
