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

use crate::datetime::{CivilDateTime, CivilTime, now_unix_secs};
use crate::fs_util::{sanitize_display_text, stable_hash_hex};
use crate::ics::{parse_ics, serialize_ics};
use crate::model::{
    AccountCredential, AccountProvider, COLOR_BLUE, COLOR_GREEN, COLOR_TEAL, CalendarAccount,
    CalendarEvent, CalendarSource, CalendarWorkspace, PALETTE_COLORS, TaskItem, TaskList,
};
use crate::rrule::RecurrenceRule;
use crate::secret::PkcePair;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use quick_xml::Reader;
use quick_xml::events::Event as XmlEvent;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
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
    let h = host.to_ascii_lowercase();
    h == "caldav.icloud.com" || h.ends_with("-caldav.icloud.com")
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

/// Builds the Google Calendar OAuth 2.0 PKCE authorization URL for browser sign-in.
pub fn build_google_oauth_url(
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkcePair,
    state: &str,
) -> String {
    format!(
        "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&access_type=offline&prompt=consent&state={}",
        percent_encode(client_id),
        percent_encode(redirect_uri),
        percent_encode(
            "https://www.googleapis.com/auth/calendar https://www.googleapis.com/auth/tasks"
        ),
        percent_encode(&pkce.challenge),
        percent_encode(state),
    )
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
    let url = ParsedUrl::parse(token_endpoint)?;
    let form = Zeroizing::new(format!(
        "grant_type=authorization_code&client_id={}&code={}&redirect_uri={}&code_verifier={}",
        percent_encode(client_id),
        percent_encode(code),
        percent_encode(redirect_uri),
        percent_encode(code_verifier),
    ));
    let resp = http_request(
        "POST",
        &url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        form.as_bytes(),
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("OAuth token exchange failed (HTTP {})", resp.status));
    }
    serde_json::from_slice(&resp.body).map_err(|e| format!("invalid OAuth token JSON: {e}"))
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

/// Synchronizes a single account (`GoogleCalendar`, `AppleIcloud`, `CalDav`, or `IcsSubscription`)
/// into `ws` and returns a `SyncReport`.
pub fn sync_account(
    ws: &mut CalendarWorkspace,
    account_id: &str,
    credential: Option<&AccountCredential>,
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
        AccountProvider::GoogleCalendar => sync_google_calendar(ws, &account, credential)?,
        AccountProvider::AppleIcloud | AccountProvider::CalDav => {
            sync_caldav_account(ws, &account, credential)?
        }
        AccountProvider::IcsSubscription => sync_ics_subscription(ws, &account)?,
    };

    if let Some(acc) = ws.accounts.iter_mut().find(|a| a.id == account_id) {
        acc.last_sync_unix = now_unix_secs();
        acc.last_sync_error = None;
    }
    Ok(report)
}

#[derive(Debug, Deserialize)]
struct GCalListResp {
    #[serde(default)]
    items: Vec<GCalCalendarEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GCalCalendarEntry {
    id: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    background_color: Option<String>,
    #[serde(default)]
    access_role: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GCalEventsResp {
    #[serde(default)]
    items: Vec<GCalEventItem>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GCalEventItem {
    id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    start: Option<GCalDateOrTime>,
    #[serde(default)]
    end: Option<GCalDateOrTime>,
    #[serde(default)]
    recurrence: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GCalDateOrTime {
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    date_time: Option<String>,
}

fn sync_google_calendar(
    ws: &mut CalendarWorkspace,
    account: &CalendarAccount,
    credential: Option<&AccountCredential>,
) -> Result<SyncReport, String> {
    let token = credential
        .map(|c| c.secret.expose())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Google Calendar requires an OAuth access token".to_string())?;
    let auth = Zeroizing::new(format!("Bearer {token}"));

    let base_raw = if account.server_url.trim().is_empty() {
        AccountProvider::GoogleCalendar.default_server_url()
    } else {
        account.server_url.trim_end_matches('/')
    };
    let list_url = ParsedUrl::parse(&format!("{base_raw}/users/me/calendarList"))?;
    let resp = http_request(
        "GET",
        &list_url,
        &[("Authorization", &auth), ("Accept", "application/json")],
        &[],
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "Google Calendar calendarList failed (HTTP {})",
            resp.status
        ));
    }
    let cal_list: GCalListResp = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("invalid Google calendarList: {e}"))?;

    let mut report = SyncReport {
        account_id: account.id.clone(),
        provider: "google".to_string(),
        ..SyncReport::default()
    };

    for (idx, gcal) in cal_list
        .items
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

        let mut page_token: Option<String> = None;
        for _page in 0..8 {
            let mut url_s = format!(
                "{base_raw}/calendars/{}/events?maxResults=250",
                percent_encode(&gcal.id)
            );
            if let Some(ref pt) = page_token {
                url_s.push_str("&pageToken=");
                url_s.push_str(&percent_encode(pt));
            }
            let ev_url = ParsedUrl::parse(&url_s)?;
            let ev_resp = http_request(
                "GET",
                &ev_url,
                &[("Authorization", &auth), ("Accept", "application/json")],
                &[],
            )?;
            if !(200..300).contains(&ev_resp.status) {
                return Err(format!(
                    "Google Calendar events fetch failed (HTTP {})",
                    ev_resp.status
                ));
            }
            let parsed: GCalEventsResp = serde_json::from_slice(&ev_resp.body)
                .map_err(|e| format!("invalid Google events JSON: {e}"))?;
            for item in parsed.items.into_iter().take(MAX_RESOURCES_PER_COLLECTION) {
                if item.status.as_deref() == Some("cancelled") {
                    ws.events
                        .retain(|e| !(e.calendar_id == cal_id && e.uid == item.id));
                    continue;
                }
                if let Some(ev) = gcal_item_to_event(&cal_id, item) {
                    upsert_event(ws, ev);
                    report.events_synced += 1;
                }
            }
            page_token = parsed.next_page_token.filter(|t| !t.is_empty());
            if page_token.is_none() {
                break;
            }
        }
    }

    Ok(report)
}

fn gcal_item_to_event(cal_id: &str, item: GCalEventItem) -> Option<CalendarEvent> {
    let start_raw = item
        .start
        .as_ref()
        .and_then(|s| s.date_time.as_deref().or(s.date.as_deref()))?;
    let (start_dt, all_day) = CivilDateTime::parse_flexible(start_raw)?;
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
            |(edt, e_all)| {
                if all_day || e_all {
                    let incl = if edt.date > start_dt.date {
                        edt.date.add_days(-1)
                    } else {
                        edt.date
                    };
                    (incl, CivilTime { hour: 23, minute: 59 })
                } else {
                    (edt.date, edt.time)
                }
            },
        );

    let rrule = item
        .recurrence
        .iter()
        .find_map(|r| RecurrenceRule::parse(r));

    Some(CalendarEvent {
        uid: sanitize_display_text(&item.id, false),
        calendar_id: cal_id.to_string(),
        title: sanitize_display_text(
            item.summary.as_deref().unwrap_or("Untitled Event"),
            false,
        ),
        start_date: start_dt.date,
        start_time: start_dt.time,
        end_date,
        end_time,
        all_day,
        location: sanitize_display_text(item.location.as_deref().unwrap_or(""), false),
        notes: sanitize_display_text(item.description.as_deref().unwrap_or(""), true),
        rrule,
        alert_minutes: Some(15),
        linked_task_id: None,
        etag: sanitize_display_text(item.etag.as_deref().unwrap_or(""), false),
        remote_href: sanitize_display_text(&item.id, false),
        modified_unix: now_unix_secs(),
    })
}

/// Pushes a single event to a Google Calendar endpoint (`POST /calendars/{id}/events`).
pub fn push_event_to_google(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    credential: &AccountCredential,
    event: &CalendarEvent,
) -> Result<String, String> {
    let base_raw = if account.server_url.trim().is_empty() {
        AccountProvider::GoogleCalendar.default_server_url()
    } else {
        account.server_url.trim_end_matches('/')
    };
    let remote_cal = if calendar.remote_href.is_empty() {
        "primary"
    } else {
        calendar.remote_href.as_str()
    };
    let url = ParsedUrl::parse(&format!(
        "{base_raw}/calendars/{}/events",
        percent_encode(remote_cal)
    ))?;
    let auth = Zeroizing::new(format!("Bearer {}", credential.secret.expose()));
    let payload = if event.all_day {
        serde_json::json!({
            "summary": event.title,
            "location": event.location,
            "description": event.notes,
            "start": { "date": event.start_date.to_iso() },
            "end": { "date": event.end_date.add_days(1).to_iso() },
        })
    } else {
        serde_json::json!({
            "summary": event.title,
            "location": event.location,
            "description": event.notes,
            "start": { "dateTime": CivilDateTime::new(event.start_date, event.start_time).to_rfc3339_utc() },
            "end": { "dateTime": CivilDateTime::new(event.end_date, event.end_time).to_rfc3339_utc() },
        })
    };
    let body = serde_json::to_vec(&payload).map_err(|e| format!("encode event JSON failed: {e}"))?;
    let resp = http_request(
        "POST",
        &url,
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("Google Calendar event push failed (HTTP {})", resp.status));
    }
    Ok(sanitize_display_text(resp.header("etag").unwrap_or(""), false))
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
            for res in parse_dav_resources(&r.body_text())
                .into_iter()
                .take(MAX_RESOURCES_PER_COLLECTION)
            {
                let parsed = parse_ics(&res.calendar_data, &cal_id, &list_id);
                for mut ev in parsed.events {
                    ev.etag = sanitize_display_text(&res.etag, false);
                    ev.remote_href = sanitize_display_text(&res.href, false);
                    upsert_event(ws, ev);
                    report.events_synced += 1;
                }
            }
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
            for res in parse_dav_resources(&r.body_text())
                .into_iter()
                .take(MAX_RESOURCES_PER_COLLECTION)
            {
                let parsed = parse_ics(&res.calendar_data, &cal_id, &list_id);
                for mut task in parsed.tasks {
                    task.etag = sanitize_display_text(&res.etag, false);
                    task.remote_href = sanitize_display_text(&res.href, false);
                    upsert_task(ws, task);
                    report.tasks_synced += 1;
                }
            }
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

/// Pushes a single `VEVENT` to a CalDAV collection via `PUT`.
pub fn push_event_to_caldav(
    account: &CalendarAccount,
    calendar: &CalendarSource,
    credential: &AccountCredential,
    event: &CalendarEvent,
) -> Result<String, String> {
    let base = if calendar.remote_href.starts_with("https://")
        || calendar.remote_href.starts_with("http://")
    {
        ParsedUrl::parse(&calendar.remote_href)?
    } else {
        ParsedUrl::parse(&account.server_url)?.resolve_href(&calendar.remote_href)?
    };
    let mut base_path = base.path_and_query.clone();
    if !base_path.ends_with('/') {
        base_path.push('/');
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
    let target = base.resolve_href(&format!("{base_path}{uid_part}.ics"))?;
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
    Ok(sanitize_display_text(resp.header("etag").unwrap_or(""), false))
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
fn upsert_event(ws: &mut CalendarWorkspace, ev: CalendarEvent) {
    if let Some(existing) = ws
        .events
        .iter_mut()
        .find(|e| e.calendar_id == ev.calendar_id && e.uid == ev.uid)
    {
        *existing = ev;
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
            let mut uploaded_count: usize = 0;
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_mock_conn(stream, &mut uploaded_count);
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

fn handle_mock_conn(mut stream: TcpStream, uploaded_count: &mut usize) {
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
            r#"{"access_token":"ya29.mock-renku-token","refresh_token":"1//mock-refresh","expires_in":3600}"#
                .to_string(),
        ),
        ("GET", p) if p.ends_with("/users/me/calendarList") => {
            if !auth.starts_with("Bearer ") {
                ("401 Unauthorized", "application/json", r#"{"error":"unauthorized"}"#.to_string())
            } else {
                (
                    "200 OK",
                    "application/json",
                    r##"{"items":[{"id":"primary","summary":"Google Work","backgroundColor":"#2B73E6","accessRole":"owner"}]}"##
                        .to_string(),
                )
            }
        }
        ("GET", p) if p.contains("/calendars/") && p.contains("/events") => {
            if !auth.starts_with("Bearer ") {
                ("401 Unauthorized", "application/json", r#"{"error":"unauthorized"}"#.to_string())
            } else {
                (
                    "200 OK",
                    "application/json",
                    r#"{"items":[{"id":"gcal-ev-1","summary":"Google Agenda Standup","location":"Google Meet","description":"Synced via Google Calendar API v3","etag":"\"g-etag-1\"","start":{"dateTime":"2026-12-29T10:00:00Z"},"end":{"dateTime":"2026-12-29T10:45:00Z"},"recurrence":["RRULE:FREQ=WEEKLY;BYDAY=TU"]}]}"#
                        .to_string(),
                )
            }
        }
        ("POST", p) if p.contains("/calendars/") && p.contains("/events") => {
            if !auth.starts_with("Bearer ") {
                ("401 Unauthorized", "application/json", r#"{"error":"unauthorized"}"#.to_string())
            } else {
                *uploaded_count += 1;
                (
                    "200 OK",
                    "application/json",
                    format!(
                        r#"{{"id":"gcal-pushed-{}","etag":"\"g-pushed-{}\""}}"#,
                        *uploaded_count, *uploaded_count
                    ),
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
                (
                    "207 Multi-Status",
                    "application/xml; charset=utf-8",
                    r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/dav/calendars/alex/team/ev1.ics</d:href><d:propstat><d:prop><d:getetag>"vevent-etag-1"</d:getetag><c:calendar-data><![CDATA[BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:dav-ev-1
DTSTART:20261230T100000Z
DTEND:20261230T111500Z
SUMMARY:Release Sync (CalDAV)
LOCATION:Nextcloud Room
DESCRIPTION:Synced over RFC 4791 CalDAV
END:VEVENT
END:VCALENDAR]]></c:calendar-data></d:prop></d:propstat></d:response></d:multistatus>"#
                        .to_string(),
                )
            }
        }
        ("PUT", p) if p.starts_with("/dav/calendars/") => {
            if !auth.starts_with("Basic ") {
                ("401 Unauthorized", "text/plain", "auth required".to_string())
            } else {
                *uploaded_count += 1;
                ("201 Created", "text/plain", String::new())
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
    use crate::datetime::CivilDate;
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
}
