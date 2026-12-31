// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Apple Calendar (iCloud) CalDAV client for Haiku / RenkuOS using `reqwest` + pure-Rust
//! `rustls` (zero OpenSSL) and HTTP Basic Auth with an iCloud App-Specific Password.
//!
//! # How to generate an iCloud App-Specific Password
//! 1. Sign in to <https://account.apple.com> with your Apple Account.
//! 2. Open **Sign-In and Security → App-Specific Passwords** and click **Generate an app-specific password**.
//! 3. Name it (e.g., `RenkuCalendar`) and copy the generated `xxxx-xxxx-xxxx-xxxx` code.
//! 4. Configure it via **Accounts → Add Account… → Apple iCloud Calendar**, `renku-calendar icloud-auth`,
//!    or `/boot/home/config/settings/RenkuCalendar/icloud.json` (`0o600`):
//!    `{"apple_id":"you@icloud.com","app_specific_password":"xxxx-xxxx-xxxx-xxxx"}`

use crate::datetime::{CivilDate, CivilTime, now_unix_secs};
use crate::fs_util::{
    atomic_write_file, read_regular_text_bounded, read_reqwest_bytes_bounded, sanitize_display_text,
    stable_hash_hex,
};
use crate::google_calendar::build_http_client;
use crate::ics::{parse_ics, serialize_ics};
use crate::keychain::{
    KeychainState, PasswordsKeychain, SecretPutParams, mark_vault_storage_active, probe_keychain,
    secure_delete_file,
};
use crate::model::{CalendarEvent, EventAttendee, TaskItem, extract_meeting_url};
use crate::rrule::RecurrenceRule;
use crate::secret::SecretString;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use quick_xml::Reader;
use quick_xml::events::Event as XmlEvent;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, ETAG, HeaderName, LOCATION};
use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use url::Url;
use zeroize::Zeroizing;

pub const DEFAULT_APP_NAME: &str = "RenkuCalendar";
pub const DEFAULT_ICLOUD_CALDAV_URL: &str = "https://caldav.icloud.com/";

const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_XML_DEPTH: usize = 64;
const MAX_COLLECTIONS: usize = 64;
const MAX_RESOURCES: usize = 4096;
const MAX_REDIRECTS: usize = 3;

/// Persisted iCloud CalDAV credentials and cached `calendar-home-set` URL (`icloud.json`).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IcloudCredentials {
    pub apple_id: String,
    pub app_specific_password: SecretString,
    #[serde(default = "default_server_url_string")]
    pub server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_home_set: Option<String>,
}

fn default_server_url_string() -> String {
    DEFAULT_ICLOUD_CALDAV_URL.to_string()
}

impl fmt::Debug for IcloudCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IcloudCredentials")
            .field("apple_id", &self.apple_id)
            .field("app_specific_password", &"[REDACTED]")
            .field("server_url", &self.server_url)
            .field("calendar_home_set", &self.calendar_home_set)
            .finish()
    }
}

impl IcloudCredentials {
    pub fn new(apple_id: impl Into<String>, app_specific_password: impl Into<String>) -> Self {
        Self {
            apple_id: apple_id.into().trim().to_string(),
            app_specific_password: SecretString::new(app_specific_password.into().trim()),
            server_url: DEFAULT_ICLOUD_CALDAV_URL.to_string(),
            calendar_home_set: None,
        }
    }

    pub fn with_server_url(mut self, server_url: impl Into<String>) -> Self {
        self.server_url = server_url.into().trim().to_string();
        self
    }

    pub fn with_cached_home_set(mut self, home_set: Option<String>) -> Self {
        self.calendar_home_set = home_set;
        self
    }
}

/// Discovered iCloud CalDAV calendar collection metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IcloudCalendarInfo {
    pub href: String,
    pub url: String,
    pub display_name: String,
    pub color_rgb: Option<u32>,
    pub supports_vevent: bool,
    pub supports_vtodo: bool,
    pub ctag: Option<String>,
    pub sync_token: Option<String>,
}

/// Outcome of an RFC 6578 `REPORT sync-collection` query against an iCloud/CalDAV calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncCollectionResult {
    Delta {
        changed_hrefs: Vec<String>,
        deleted_hrefs: Vec<String>,
        next_sync_token: Option<String>,
    },
    UnsupportedOrExpired,
}

/// Raw CalDAV `REPORT` resource containing an `.ics` payload and ETag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IcloudCalendarResource {
    pub href: String,
    pub etag: String,
    pub calendar_data: String,
}

/// Clean Rust representation of a parsed iCloud CalDAV `VEVENT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcloudEvent {
    pub uid: String,
    pub summary: String,
    pub description: String,
    pub location: String,
    pub start_date: CivilDate,
    pub start_time: CivilTime,
    pub end_date: CivilDate,
    pub end_time: CivilTime,
    pub all_day: bool,
    pub rrule: Option<RecurrenceRule>,
    pub etag: String,
    pub href: String,
    pub tzid: Option<String>,
    pub exdates: Vec<CivilDate>,
    pub attendees: Vec<EventAttendee>,
    pub meeting_url: Option<String>,
    pub organizer: Option<String>,
}

/// Returns Haiku's user settings iCloud config path:
/// `/boot/home/config/settings/<app_name>/icloud.json` (with `$HOME/.config/<app_name>/icloud.json`
/// fallback on non-Haiku hosts).
pub fn default_icloud_config_path(app_name: &str) -> PathBuf {
    let clean = sanitize_app_name(app_name);
    #[cfg(target_os = "haiku")]
    {
        PathBuf::from(format!("/boot/home/config/settings/{clean}/icloud.json"))
    }
    #[cfg(not(target_os = "haiku"))]
    {
        if Path::new("/boot/home/config/settings").is_dir() {
            return PathBuf::from(format!("/boot/home/config/settings/{clean}/icloud.json"));
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".config")
                .join(clean)
                .join("icloud.json");
        }
        PathBuf::from(format!("/tmp/{clean}/icloud.json"))
    }
}

/// Returns `<dir>/icloud.json` for custom `--data-dir` storage.
pub fn icloud_config_path_in_dir(dir: &Path) -> PathBuf {
    dir.join("icloud.json")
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

pub(crate) fn load_icloud_credentials_from_file(
    path: &Path,
) -> Result<Option<IcloudCredentials>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = read_regular_text_bounded(path, MAX_CONFIG_BYTES)?;
    let parsed: IcloudCredentials =
        serde_json::from_str(&raw).map_err(|e| format!("invalid icloud.json: {e}"))?;
    Ok(Some(parsed))
}

pub(crate) fn store_icloud_in_keychain(
    kc: &PasswordsKeychain,
    creds: &IcloudCredentials,
) -> Result<(), String> {
    let mut metadata = std::collections::BTreeMap::new();
    if let Some(ref home) = creds.calendar_home_set
        && !home.trim().is_empty()
    {
        metadata.insert("calendar_home_set".to_string(), home.clone());
    }
    let title = if creds.apple_id.trim().is_empty() {
        "Calendar — Apple iCloud".to_string()
    } else {
        format!("Calendar — Apple iCloud ({})", creds.apple_id.trim())
    };
    kc.set(SecretPutParams {
        key: "icloud/primary".to_string(),
        title,
        username: creds.apple_id.clone(),
        url: if creds.server_url.trim().is_empty() {
            DEFAULT_ICLOUD_CALDAV_URL.to_string()
        } else {
            creds.server_url.clone()
        },
        secret: creds.app_specific_password.clone(),
        secondary_secret: SecretString::default(),
        metadata,
    })
}

/// Loads persisted iCloud credentials from **RenkuPasswords** (auto-migrating `icloud.json`) or `path`.
pub fn load_icloud_credentials(path: &Path) -> Result<Option<IcloudCredentials>, String> {
    let dir = path.parent();
    match probe_keychain(dir) {
        KeychainState::Unlocked(kc) => {
            if let Some(entry) = kc.get("icloud/primary")? {
                return Ok(Some(IcloudCredentials {
                    apple_id: entry.username,
                    app_specific_password: entry.secret,
                    server_url: if entry.url.trim().is_empty() {
                        DEFAULT_ICLOUD_CALDAV_URL.to_string()
                    } else {
                        entry.url
                    },
                    calendar_home_set: entry.metadata.get("calendar_home_set").cloned(),
                }));
            }
            if let Some(legacy) = load_icloud_credentials_from_file(path)? {
                store_icloud_in_keychain(&kc, &legacy)?;
                secure_delete_file(path);
                if let Some(d) = dir {
                    mark_vault_storage_active(d);
                }
                return Ok(Some(legacy));
            }
            Ok(None)
        }
        KeychainState::Locked(msg) => Err(msg),
        KeychainState::Unavailable => load_icloud_credentials_from_file(path),
    }
}

/// Persists iCloud credentials & cached `calendar-home-set` in **RenkuPasswords** when unlocked
/// (removing `icloud.json`), or atomically with `0o600` permissions when standalone.
pub fn save_icloud_credentials(path: &Path, creds: &IcloudCredentials) -> Result<(), String> {
    let dir = path.parent();
    match probe_keychain(dir) {
        KeychainState::Unlocked(kc) => {
            store_icloud_in_keychain(&kc, creds)?;
            secure_delete_file(path);
            if let Some(d) = dir {
                mark_vault_storage_active(d);
            }
            Ok(())
        }
        KeychainState::Locked(msg) => Err(msg),
        KeychainState::Unavailable => {
            let json = Zeroizing::new(
                serde_json::to_string_pretty(creds)
                    .map_err(|e| format!("failed to serialize icloud.json: {e}"))?,
            );
            atomic_write_file(path, json.as_bytes(), 0o600, true)
        }
    }
}

/// Returns `true` for `caldav.icloud.com` and Apple sharded hosts (`pNN-caldav.icloud.com`).
pub fn is_icloud_caldav_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "caldav.icloud.com" {
        return true;
    }
    if let Some(prefix) = h.strip_suffix("-caldav.icloud.com")
        && let Some(digits) = prefix.strip_prefix('p')
    {
        return !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]"
    )
}

/// Parses and validates an iCloud CalDAV URL (enforcing HTTPS for all non-loopback hosts
/// and rejecting embedded URL credentials).
pub fn validate_icloud_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid iCloud CalDAV URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("iCloud CalDAV URL must not contain embedded credentials".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "iCloud CalDAV URL missing host".to_string())?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_host(host) => Ok(parsed),
        _ => Err(format!(
            "refusing insecure non-HTTPS iCloud CalDAV URL for host '{host}'"
        )),
    }
}

/// Safely resolves a relative or absolute CalDAV `href` / redirect `Location` against `base`,
/// permitting sharded `pNN-caldav.icloud.com` hosts over HTTPS while blocking downgrades,
/// embedded credentials, and SSRF.
pub fn resolve_icloud_href(base: &Url, href: &str) -> Result<Url, String> {
    let h = href.trim();
    if h.is_empty() || h.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'#') {
        return Err("CalDAV href contains forbidden whitespace or control characters".to_string());
    }
    let target = base
        .join(h)
        .map_err(|e| format!("failed to resolve CalDAV href '{h}': {e}"))?;
    if !target.username().is_empty() || target.password().is_some() {
        return Err("refusing iCloud CalDAV href with embedded credentials".to_string());
    }
    if target.scheme() != base.scheme() {
        return Err("refusing cross-scheme iCloud CalDAV redirect/href".to_string());
    }
    let base_host = base.host_str().unwrap_or("");
    let target_host = target.host_str().unwrap_or("");
    let same_origin = target_host.eq_ignore_ascii_case(base_host)
        && target.port_or_known_default() == base.port_or_known_default();
    let icloud_shard = target.scheme() == "https"
        && is_icloud_caldav_host(base_host)
        && is_icloud_caldav_host(target_host);
    if !same_origin && !icloud_shard {
        return Err(format!(
            "refusing cross-origin iCloud CalDAV href to '{target_host}' from '{base_host}'"
        ));
    }
    Ok(target)
}

/// Verifies that `target`'s path is strictly inside `calendar_url`'s collection directory.
pub fn verify_url_within_collection(calendar_url: &Url, target: &Url) -> Result<(), String> {
    let mut prefix = calendar_url.path().to_string();
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    let target_path = target.path();
    if !target_path.starts_with(&prefix) || target_path == prefix {
        return Err(format!(
            "refusing CalDAV resource outside target calendar collection: {target_path}"
        ));
    }
    Ok(())
}

/// Builds an HTTP Basic Auth header for iCloud (`Apple ID` + App-Specific Password).
pub fn build_basic_auth_header(apple_id: &str, app_password: &str) -> Result<Zeroizing<String>, String> {
    let user = apple_id.trim();
    if user.is_empty() || user.contains(':') || user.contains('\r') || user.contains('\n') {
        return Err("Apple ID must be non-empty and must not contain ':' or newlines".to_string());
    }
    if app_password.trim().is_empty() {
        return Err(
            "iCloud App-Specific Password is required (generate one at account.apple.com)"
                .to_string(),
        );
    }
    let raw = Zeroizing::new(format!("{user}:{}", app_password.trim()));
    Ok(Zeroizing::new(format!("Basic {}", B64.encode(raw.as_bytes()))))
}

fn local_name_of(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    s.rsplit(':').next().unwrap_or(&s).to_ascii_lowercase()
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

/// Extracts the `<current-user-principal><href>...</href></current-user-principal>` value from XML.
pub fn extract_principal_href(xml: &str) -> Option<String> {
    extract_nested_href(xml, "current-user-principal")
}

/// Extracts the `<calendar-home-set><href>...</href></calendar-home-set>` value from XML.
pub fn extract_calendar_home_href(xml: &str) -> Option<String> {
    extract_nested_href(xml, "calendar-home-set")
}

fn extract_nested_href(xml: &str, container_tag: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<String> = Vec::new();
    let mut text_buf = String::new();
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                if stack.len() >= MAX_XML_DEPTH {
                    break;
                }
                stack.push(local_name_of(e.name().as_ref()));
                text_buf.clear();
            }
            Ok(XmlEvent::Text(t)) => {
                if text_buf.len() < 4096
                    && let Ok(decoded) = t.unescape()
                {
                    text_buf.push_str(&decoded);
                }
            }
            Ok(XmlEvent::End(e)) => {
                let name = local_name_of(e.name().as_ref());
                let parent = stack.len().checked_sub(2).and_then(|i| stack.get(i));
                if name == "href"
                    && parent.map(String::as_str) == Some(container_tag)
                    && !text_buf.trim().is_empty()
                {
                    return Some(text_buf.trim().to_string());
                }
                stack.pop();
                text_buf.clear();
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
    }
    None
}

#[derive(Default)]
struct RawDavCol {
    href: String,
    display_name: String,
    color_rgb: Option<u32>,
    is_calendar: bool,
    supports_vevent: bool,
    supports_vtodo: bool,
    ctag: Option<String>,
    sync_token: Option<String>,
}

fn apply_comp_tag(col: &mut RawDavCol, elem: &quick_xml::events::BytesStart<'_>) {
    for attr in elem.attributes().flatten() {
        if local_name_of(attr.key.as_ref()) == "name" {
            let val = String::from_utf8_lossy(&attr.value).to_ascii_uppercase();
            if val == "VEVENT" {
                col.supports_vevent = true;
            } else if val == "VTODO" {
                col.supports_vtodo = true;
            }
        }
    }
}

/// Parses a Depth:1 `PROPFIND` `multistatus` XML response into discovered iCloud calendars.
pub fn parse_calendar_list_xml(base: &Url, xml: &str) -> Vec<IcloudCalendarInfo> {
    let mut reader = Reader::from_str(xml);
    let mut raw_cols = Vec::new();
    let mut cur: Option<RawDavCol> = None;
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
                    cur = Some(RawDavCol::default());
                } else if name == "calendar"
                    && stack.iter().any(|s| s == "resourcetype")
                    && let Some(c) = cur.as_mut()
                {
                    c.is_calendar = true;
                } else if name == "comp"
                    && let Some(c) = cur.as_mut()
                {
                    apply_comp_tag(c, &e);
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
                    apply_comp_tag(c, &e);
                }
            }
            Ok(XmlEvent::Text(t)) => {
                if text_buf.len() < 4096
                    && let Ok(decoded) = t.unescape()
                {
                    text_buf.push_str(&decoded);
                }
            }
            Ok(XmlEvent::End(e)) => {
                let name = local_name_of(e.name().as_ref());
                let val = text_buf.trim().to_string();
                if let Some(c) = cur.as_mut() {
                    let parent = stack.len().checked_sub(2).and_then(|i| stack.get(i));
                    match name.as_str() {
                        "href" if parent.map(String::as_str) == Some("response") => c.href = val,
                        "displayname" => c.display_name = sanitize_display_text(&val, false),
                        "calendar-color" => c.color_rgb = parse_hex_rgb(&val),
                        "getctag" if !val.is_empty() => {
                            c.ctag = Some(sanitize_display_text(&val, false));
                        }
                        "sync-token" if !val.is_empty() => {
                            c.sync_token = Some(sanitize_display_text(&val, false));
                        }
                        _ => {}
                    }
                }
                if name == "response"
                    && let Some(c) = cur.take()
                {
                    if c.is_calendar {
                        raw_cols.push(c);
                    }
                    if raw_cols.len() >= MAX_COLLECTIONS {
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

    raw_cols
        .into_iter()
        .filter_map(|c| {
            let resolved = resolve_icloud_href(base, &c.href).ok()?;
            Some(IcloudCalendarInfo {
                href: sanitize_display_text(&c.href, false),
                url: resolved.to_string(),
                display_name: c.display_name,
                color_rgb: c.color_rgb,
                supports_vevent: c.supports_vevent || !c.supports_vtodo,
                supports_vtodo: c.supports_vtodo,
                ctag: c.ctag,
                sync_token: c.sync_token,
            })
        })
        .collect()
}

/// Parses a CalDAV `REPORT` `multistatus` response into `.ics` resources with ETags & hrefs.
pub fn parse_report_resources_xml(xml: &str) -> Vec<IcloudCalendarResource> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut cur: Option<IcloudCalendarResource> = None;
    let mut depth = 0usize;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    break;
                }
                if local_name_of(e.name().as_ref()) == "response" {
                    cur = Some(IcloudCalendarResource::default());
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
                            c.etag =
                                sanitize_display_text(text_buf.trim().trim_matches('"'), false);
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
                    if out.len() >= MAX_RESOURCES {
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

/// Builds a CalDAV `REPORT` XML query for `VEVENT`s, optionally bounded by a UTC `time-range`
/// (`YYYYMMDDTHHMMSSZ` start/end).
pub fn build_vevent_report_xml(start_utc: Option<&str>, end_utc: Option<&str>) -> String {
    let time_range = match (
        start_utc.filter(|s| is_valid_caldav_utc(s)),
        end_utc.filter(|s| is_valid_caldav_utc(s)),
    ) {
        (Some(s), Some(e)) => format!(r#"<c:time-range start="{s}" end="{e}"/>"#),
        (Some(s), None) => format!(r#"<c:time-range start="{s}"/>"#),
        (None, Some(e)) => format!(r#"<c:time-range end="{e}"/>"#),
        (None, None) => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">{time_range}</c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#
    )
}

fn is_valid_caldav_utc(raw: &str) -> bool {
    raw.len() == 16
        && raw.ends_with('Z')
        && raw.as_bytes()[8] == b'T'
        && raw[..8].bytes().all(|b| b.is_ascii_digit())
        && raw[9..15].bytes().all(|b| b.is_ascii_digit())
}

/// Builds a CalDAV `REPORT` XML query for `VTODO` items.
pub fn build_vtodo_report_xml() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
  <c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VTODO"/></c:comp-filter></c:filter>
</c:calendar-query>"#
}

/// Parses RFC 5545 `VEVENT`s from an `.ics` payload into clean [`IcloudEvent`] structs
/// (properly converting RFC 5545 exclusive all-day `DTEND` to inclusive `end_date`).
pub fn parse_vevents_from_ics(ics_text: &str, href: &str, etag: &str) -> Vec<IcloudEvent> {
    let parsed = parse_ics(ics_text, "", "");
    parsed
        .events
        .into_iter()
        .map(|ev| {
            let meeting_url =
                extract_meeting_url(ev.meeting_url.as_deref(), &ev.location, &ev.notes);
            IcloudEvent {
                uid: ev.uid,
                summary: ev.title,
                description: ev.notes,
                location: ev.location,
                start_date: ev.start_date,
                start_time: ev.start_time,
                end_date: ev.end_date,
                end_time: ev.end_time,
                all_day: ev.all_day,
                rrule: ev.rrule,
                etag: sanitize_display_text(etag, false),
                href: sanitize_display_text(href, false),
                tzid: ev.tzid,
                exdates: ev.exdates,
                attendees: ev.attendees,
                meeting_url,
                organizer: ev.organizer,
            }
        })
        .collect()
}

/// Converts an [`IcloudEvent`] into the shared [`CalendarEvent`] model.
pub fn icloud_event_to_shared(calendar_id: &str, ev: IcloudEvent) -> CalendarEvent {
    CalendarEvent {
        uid: ev.uid,
        calendar_id: calendar_id.to_string(),
        title: ev.summary,
        start_date: ev.start_date,
        start_time: ev.start_time,
        end_date: ev.end_date,
        end_time: ev.end_time,
        all_day: ev.all_day,
        location: ev.location,
        notes: ev.description,
        rrule: ev.rrule,
        alert_minutes: Some(15),
        linked_task_id: None,
        etag: ev.etag,
        remote_href: ev.href,
        modified_unix: now_unix_secs(),
        tzid: ev.tzid,
        exdates: ev.exdates,
        attendees: ev.attendees,
        meeting_url: ev.meeting_url,
        organizer: ev.organizer,
    }
}

/// Escapes text for safe inclusion inside an XML element body.
fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out
}

/// Builds an RFC 6578 `REPORT sync-collection` XML body for incremental CalDAV deltas.
pub fn build_sync_collection_xml(sync_token: &str) -> String {
    let tok = xml_escape(sync_token.trim());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<d:sync-collection xmlns:d="DAV:">
  <d:sync-token>{tok}</d:sync-token>
  <d:sync-level>1</d:sync-level>
  <d:prop><d:getetag/></d:prop>
</d:sync-collection>"#
    )
}

/// Builds an RFC 4791 `REPORT calendar-multiget` XML body to fetch only specific changed `.ics` hrefs.
pub fn build_calendar_multiget_xml(hrefs: &[String]) -> String {
    let mut items = String::new();
    for h in hrefs.iter().take(MAX_RESOURCES) {
        items.push_str("  <d:href>");
        items.push_str(&xml_escape(h));
        items.push_str("</d:href>\n");
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
{items}</c:calendar-multiget>"#
    )
}

/// Parses an RFC 6578 `sync-collection` `multistatus` XML response into changed hrefs,
/// deleted hrefs (`404`/`410`), and the next `sync-token`.
pub fn parse_sync_collection_xml(xml: &str) -> (Vec<String>, Vec<String>, Option<String>) {
    let mut reader = Reader::from_str(xml);
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    let mut next_token: Option<String> = None;
    let mut in_response = false;
    let mut propstat_depth = 0usize;
    let mut cur_href = String::new();
    let mut cur_deleted = false;
    let mut depth = 0usize;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    break;
                }
                let tag = local_name_of(e.name().as_ref());
                if tag == "response" {
                    in_response = true;
                    propstat_depth = 0;
                    cur_href.clear();
                    cur_deleted = false;
                } else if in_response && tag == "propstat" {
                    propstat_depth += 1;
                }
                text_buf.clear();
            }
            Ok(XmlEvent::Text(t)) => {
                if text_buf.len() < 4096
                    && let Ok(decoded) = t.unescape()
                {
                    text_buf.push_str(&decoded);
                }
            }
            Ok(XmlEvent::End(e)) => {
                depth = depth.saturating_sub(1);
                let name = local_name_of(e.name().as_ref());
                let val = text_buf.trim();
                if in_response {
                    if name == "propstat" {
                        propstat_depth = propstat_depth.saturating_sub(1);
                    } else if name == "href"
                        && propstat_depth == 0
                        && cur_href.is_empty()
                        && !val.is_empty()
                    {
                        cur_href = sanitize_display_text(val, false);
                    } else if name == "status"
                        && propstat_depth == 0
                        && (val.contains(" 404 ") || val.contains(" 410 "))
                    {
                        cur_deleted = true;
                    } else if name == "response" {
                        if !cur_href.is_empty() && (changed.len() + deleted.len()) < MAX_RESOURCES {
                            if cur_deleted {
                                deleted.push(cur_href.clone());
                            } else {
                                changed.push(cur_href.clone());
                            }
                        }
                        in_response = false;
                        propstat_depth = 0;
                    }
                } else if name == "sync-token" && !val.is_empty() {
                    next_token = Some(sanitize_display_text(val, false));
                }
                text_buf.clear();
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
    }
    (changed, deleted, next_token)
}

/// Builds the `<calendar_url>/<safe_uid>.ics` (or existing `remote_href`) URL for PUT/DELETE,
/// strictly confined within `calendar_url`'s collection directory.
pub fn resolve_event_resource_url(calendar_url: &Url, event: &CalendarEvent) -> Result<Url, String> {
    if !event.remote_href.trim().is_empty() {
        let resolved = resolve_icloud_href(calendar_url, &event.remote_href)?;
        verify_url_within_collection(calendar_url, &resolved)?;
        return Ok(resolved);
    }
    let mut base = calendar_url.clone();
    if !base.path().ends_with('/') {
        let with_slash = format!("{}/", base.path());
        base.set_path(&with_slash);
    }
    let safe_uid: String = event
        .uid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    let stem = if safe_uid.is_empty() {
        stable_hash_hex(&event.uid)
    } else {
        safe_uid
    };
    base.join(&format!("{stem}.ics"))
        .map_err(|e| format!("failed to construct iCloud event URL: {e}"))
}

fn dav_method(name: &[u8]) -> Result<Method, String> {
    Method::from_bytes(name).map_err(|e| format!("invalid DAV HTTP method: {e}"))
}

fn auth_401_error() -> String {
    "iCloud CalDAV authentication failed (401 Unauthorized): an iCloud App-Specific Password \
     (xxxx-xxxx-xxxx-xxxx) generated at https://account.apple.com \
     (Sign-In and Security -> App-Specific Passwords) is required, not your main Apple Account password."
        .to_string()
}

/// Async Apple iCloud CalDAV client powered by `reqwest` + pure-Rust `rustls`.
pub struct IcloudCalendarClient {
    http: Client,
    creds: IcloudCredentials,
    auth_header: Zeroizing<String>,
    config_path: Option<PathBuf>,
}

impl IcloudCalendarClient {
    /// Creates an iCloud CalDAV client from `IcloudCredentials` (optionally persisting discovered
    /// `calendar-home-set` back to `config_path`).
    pub fn new(creds: IcloudCredentials, config_path: Option<PathBuf>) -> Result<Self, String> {
        let server_url = if creds.server_url.trim().is_empty() {
            DEFAULT_ICLOUD_CALDAV_URL.to_string()
        } else {
            creds.server_url.clone()
        };
        validate_icloud_url(&server_url)?;
        let auth_header =
            build_basic_auth_header(&creds.apple_id, creds.app_specific_password.expose())?;
        Ok(Self {
            http: build_http_client()?,
            creds: IcloudCredentials {
                server_url,
                ..creds
            },
            auth_header,
            config_path,
        })
    }

    /// Loads `icloud.json` from `path` and constructs a ready [`IcloudCalendarClient`].
    pub fn from_config_file(path: PathBuf) -> Result<Self, String> {
        let creds = load_icloud_credentials(&path)?
            .ok_or_else(|| "iCloud Calendar is not configured (icloud.json missing)".to_string())?;
        Self::new(creds, Some(path))
    }

    pub fn credentials(&self) -> &IcloudCredentials {
        &self.creds
    }

    async fn send_dav(
        &self,
        method: Method,
        url: &Url,
        depth: Option<&str>,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<(StatusCode, Option<String>, Vec<u8>), String> {
        let mut current_url = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            let mut req = self
                .http
                .request(method.clone(), current_url.clone())
                .header(AUTHORIZATION, self.auth_header.as_str());
            if let Some(d) = depth {
                req = req.header(HeaderName::from_static("depth"), d);
            }
            if let Some(ct) = content_type {
                req = req.header(CONTENT_TYPE, ct);
            }
            if !body.is_empty() {
                req = req.body(body.to_vec());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| format!("iCloud CalDAV request failed: {}", e.without_url()))?;
            let status = resp.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
            {
                current_url = resolve_icloud_href(&current_url, loc)?;
                continue;
            }
            if status == StatusCode::UNAUTHORIZED {
                return Err(auth_401_error());
            }
            let etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| sanitize_display_text(s.trim_matches('"'), false));
            let bytes = read_reqwest_bytes_bounded(resp, 8 * 1024 * 1024).await?;
            return Ok((status, etag, bytes));
        }
        Err("iCloud CalDAV exceeded maximum redirects".to_string())
    }

    /// Step 1 of CalDAV discovery: `PROPFIND` root URL (Depth: 0) for `current-user-principal`.
    pub async fn discover_principal(&self) -> Result<Url, String> {
        let root = validate_icloud_url(&self.creds.server_url)?;
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#;
        let (status, _, bytes) = self
            .send_dav(
                dav_method(b"PROPFIND")?,
                &root,
                Some("0"),
                Some("application/xml; charset=utf-8"),
                xml.as_bytes(),
            )
            .await?;
        if !status.is_success() {
            return Err(format!("iCloud principal discovery failed (HTTP {status})"));
        }
        let body = String::from_utf8_lossy(&bytes);
        match extract_principal_href(&body) {
            Some(href) => resolve_icloud_href(&root, &href),
            None => Ok(root),
        }
    }

    /// Step 2 of CalDAV discovery: `PROPFIND` principal (Depth: 0) for `calendar-home-set`
    /// (caching the resolved `pNN-caldav.icloud.com` URL in `icloud.json` if configured).
    pub async fn discover_calendar_home(&mut self) -> Result<Url, String> {
        if let Some(ref cached) = self.creds.calendar_home_set
            && let Ok(u) = validate_icloud_url(cached)
        {
            return Ok(u);
        }
        let principal = self.discover_principal().await?;
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><c:calendar-home-set/></d:prop>
</d:propfind>"#;
        let (status, _, bytes) = self
            .send_dav(
                dav_method(b"PROPFIND")?,
                &principal,
                Some("0"),
                Some("application/xml; charset=utf-8"),
                xml.as_bytes(),
            )
            .await?;
        if !status.is_success() {
            return Err(format!(
                "iCloud calendar-home-set discovery failed (HTTP {status})"
            ));
        }
        let body = String::from_utf8_lossy(&bytes);
        let home = match extract_calendar_home_href(&body) {
            Some(href) => resolve_icloud_href(&principal, &href)?,
            None => principal,
        };
        self.creds.calendar_home_set = Some(home.to_string());
        if let Some(ref path) = self.config_path {
            let _ = save_icloud_credentials(path, &self.creds);
        }
        Ok(home)
    }

    /// Step 3 of CalDAV discovery: `PROPFIND` `calendar-home-set` (Depth: 1) to list calendars.
    pub async fn list_calendars(&mut self) -> Result<Vec<IcloudCalendarInfo>, String> {
        let home = self.discover_calendar_home().await?;
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/" xmlns:cs="http://calendarserver.org/ns/">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
    <a:calendar-color/>
    <c:supported-calendar-component-set/>
    <cs:getctag/>
    <d:sync-token/>
  </d:prop>
</d:propfind>"#;
        let (status, _, bytes) = self
            .send_dav(
                dav_method(b"PROPFIND")?,
                &home,
                Some("1"),
                Some("application/xml; charset=utf-8"),
                xml.as_bytes(),
            )
            .await?;
        if (status == StatusCode::NOT_FOUND || status == StatusCode::GONE)
            && self.creds.calendar_home_set.take().is_some()
        {
            let fresh_home = self.discover_calendar_home().await?;
            let (s2, _, b2) = self
                .send_dav(
                    dav_method(b"PROPFIND")?,
                    &fresh_home,
                    Some("1"),
                    Some("application/xml; charset=utf-8"),
                    xml.as_bytes(),
                )
                .await?;
            if !s2.is_success() {
                return Err(format!("iCloud calendar list failed (HTTP {s2})"));
            }
            return Ok(parse_calendar_list_xml(&fresh_home, &String::from_utf8_lossy(&b2)));
        }
        if !status.is_success() {
            return Err(format!("iCloud calendar list failed (HTTP {status})"));
        }
        Ok(parse_calendar_list_xml(&home, &String::from_utf8_lossy(&bytes)))
    }

    /// Runs an RFC 6578 `REPORT sync-collection` against `calendar_url` using a prior `sync_token`.
    /// Returns `SyncCollectionResult::UnsupportedOrExpired` on HTTP 400/403/405/410/501 so
    /// callers seamlessly fall back to a full `list_events` `REPORT`.
    pub async fn sync_collection(
        &self,
        calendar_url: &Url,
        sync_token: &str,
    ) -> Result<SyncCollectionResult, String> {
        let query = build_sync_collection_xml(sync_token);
        let (status, _, bytes) = self
            .send_dav(
                dav_method(b"REPORT")?,
                calendar_url,
                None,
                Some("application/xml; charset=utf-8"),
                query.as_bytes(),
            )
            .await?;
        if matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::FORBIDDEN
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::GONE
                | StatusCode::NOT_IMPLEMENTED
        ) {
            return Ok(SyncCollectionResult::UnsupportedOrExpired);
        }
        if !status.is_success() {
            return Err(format!("iCloud sync-collection failed (HTTP {status})"));
        }
        let body = String::from_utf8_lossy(&bytes);
        let (raw_changed, raw_deleted, next_sync_token) = parse_sync_collection_xml(&body);
        let filter_hrefs = |list: Vec<String>| -> Vec<String> {
            list.into_iter()
                .filter_map(|h| {
                    let resolved = resolve_icloud_href(calendar_url, &h).ok()?;
                    verify_url_within_collection(calendar_url, &resolved).ok()?;
                    Some(resolved.path().to_string())
                })
                .collect()
        };
        Ok(SyncCollectionResult::Delta {
            changed_hrefs: filter_hrefs(raw_changed),
            deleted_hrefs: filter_hrefs(raw_deleted),
            next_sync_token,
        })
    }

    /// Fetches only the specified `.ics` resource `hrefs` via RFC 4791 `REPORT calendar-multiget`.
    pub async fn multiget_events(
        &self,
        calendar_url: &Url,
        hrefs: &[String],
    ) -> Result<Vec<IcloudEvent>, String> {
        if hrefs.is_empty() {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        for chunk in hrefs.chunks(64) {
            let query = build_calendar_multiget_xml(chunk);
            let (status, _, bytes) = self
                .send_dav(
                    dav_method(b"REPORT")?,
                    calendar_url,
                    Some("1"),
                    Some("application/xml; charset=utf-8"),
                    query.as_bytes(),
                )
                .await?;
            if !status.is_success() {
                return Err(format!("iCloud calendar-multiget failed (HTTP {status})"));
            }
            let body = String::from_utf8_lossy(&bytes);
            for res in parse_report_resources_xml(&body) {
                events.extend(parse_vevents_from_ics(
                    &res.calendar_data,
                    &res.href,
                    &res.etag,
                ));
            }
        }
        Ok(events)
    }

    /// Queries `VEVENT`s from `calendar_url` using CalDAV `REPORT` (`Depth: 1`) with an optional
    /// UTC `time-range` (`YYYYMMDDTHHMMSSZ`).
    pub async fn list_events(
        &self,
        calendar_url: &Url,
        start_utc: Option<&str>,
        end_utc: Option<&str>,
    ) -> Result<Vec<IcloudEvent>, String> {
        let query = build_vevent_report_xml(start_utc, end_utc);
        let (status, _, bytes) = self
            .send_dav(
                dav_method(b"REPORT")?,
                calendar_url,
                Some("1"),
                Some("application/xml; charset=utf-8"),
                query.as_bytes(),
            )
            .await?;
        if !status.is_success() {
            return Err(format!("iCloud VEVENT REPORT failed (HTTP {status})"));
        }
        let body = String::from_utf8_lossy(&bytes);
        let mut events = Vec::new();
        for res in parse_report_resources_xml(&body) {
            events.extend(parse_vevents_from_ics(&res.calendar_data, &res.href, &res.etag));
        }
        Ok(events)
    }

    /// Queries `VTODO` reminders/tasks from `calendar_url` using CalDAV `REPORT` (`Depth: 1`).
    pub async fn list_tasks(
        &self,
        calendar_url: &Url,
        calendar_id: &str,
        list_id: &str,
    ) -> Result<Vec<TaskItem>, String> {
        let (status, _, bytes) = self
            .send_dav(
                dav_method(b"REPORT")?,
                calendar_url,
                Some("1"),
                Some("application/xml; charset=utf-8"),
                build_vtodo_report_xml().as_bytes(),
            )
            .await?;
        if !status.is_success() {
            return Err(format!("iCloud VTODO REPORT failed (HTTP {status})"));
        }
        let body = String::from_utf8_lossy(&bytes);
        let mut tasks = Vec::new();
        for res in parse_report_resources_xml(&body) {
            let parsed = parse_ics(&res.calendar_data, calendar_id, list_id);
            for mut t in parsed.tasks {
                t.etag = res.etag.clone();
                t.remote_href = res.href.clone();
                tasks.push(t);
            }
        }
        Ok(tasks)
    }

    /// Creates a new event on iCloud via `PUT <calendar_url>/<uid>.ics` (`text/calendar; charset=utf-8`).
    pub async fn create_event(
        &self,
        calendar_url: &Url,
        calendar_name: &str,
        event: &CalendarEvent,
    ) -> Result<(String, String), String> {
        let mut fresh = event.clone();
        fresh.remote_href.clear();
        self.put_event(calendar_url, calendar_name, &fresh).await
    }

    /// Creates or updates an event on iCloud via `PUT` to its existing `remote_href` or `<uid>.ics`.
    pub async fn update_event(
        &self,
        calendar_url: &Url,
        calendar_name: &str,
        event: &CalendarEvent,
    ) -> Result<(String, String), String> {
        self.put_event(calendar_url, calendar_name, event).await
    }

    async fn put_event(
        &self,
        calendar_url: &Url,
        calendar_name: &str,
        event: &CalendarEvent,
    ) -> Result<(String, String), String> {
        let target = resolve_event_resource_url(calendar_url, event)?;
        let ics = serialize_ics(calendar_name, &[event], &[]);
        let (status, etag, _) = self
            .send_dav(
                Method::PUT,
                &target,
                None,
                Some("text/calendar; charset=utf-8"),
                ics.as_bytes(),
            )
            .await?;
        if !status.is_success() {
            return Err(format!("iCloud CalDAV PUT failed (HTTP {status})"));
        }
        Ok((target.path().to_string(), etag.unwrap_or_default()))
    }

    /// Deletes an event from iCloud via `DELETE` (treating 2xx, 404, and 410 as success).
    pub async fn delete_event(
        &self,
        calendar_url: &Url,
        event: &CalendarEvent,
    ) -> Result<(), String> {
        let target = resolve_event_resource_url(calendar_url, event)?;
        let (status, _, _) = self.send_dav(Method::DELETE, &target, None, None, &[]).await?;
        if status.is_success() || status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
            return Ok(());
        }
        Err(format!("iCloud CalDAV DELETE failed (HTTP {status})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    #[test]
    fn icloud_credentials_persist_and_redact_password() {
        let dir = std::env::temp_dir().join(format!(
            "renku-icloud-cfg-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let path = icloud_config_path_in_dir(&dir);
        let creds = IcloudCredentials::new("alex@icloud.com", "abcd-efgh-ijkl-mnop")
            .with_cached_home_set(Some("https://p42-caldav.icloud.com/12345/calendars/".into()));
        assert!(!format!("{creds:?}").contains("abcd-efgh-ijkl-mnop"));

        save_icloud_credentials(&path, &creds).expect("save icloud.json");
        let loaded = load_icloud_credentials(&path).expect("load").expect("present");
        assert_eq!(loaded.apple_id, "alex@icloud.com");
        assert_eq!(loaded.app_specific_password.expose(), "abcd-efgh-ijkl-mnop");
        assert_eq!(
            loaded.calendar_home_set.as_deref(),
            Some("https://p42-caldav.icloud.com/12345/calendars/")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icloud_url_validation_allows_sharded_hosts_and_blocks_downgrades() {
        let base = validate_icloud_url("https://caldav.icloud.com/").unwrap();
        let shard = resolve_icloud_href(&base, "https://p55-caldav.icloud.com/123/calendars/")
            .expect("allow p55 iCloud shard");
        assert_eq!(shard.host_str(), Some("p55-caldav.icloud.com"));
        assert!(resolve_icloud_href(&base, "http://p55-caldav.icloud.com/123/").is_err());
        assert!(resolve_icloud_href(&base, "https://evil.example.com/dav/").is_err());
        assert!(validate_icloud_url("http://caldav.icloud.com/").is_err());
        assert!(validate_icloud_url("http://127.0.0.1:8080/icloud/").is_ok());
        assert!(is_icloud_caldav_host("p102-caldav.icloud.com"));
        assert!(!is_icloud_caldav_host("evil-caldav.icloud.com"));
    }

    #[test]
    fn xml_parsers_extract_principal_home_set_and_calendar_list() {
        let principal_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/</d:href>
    <d:propstat>
      <d:prop><d:current-user-principal><d:href>/123456789/principal/</d:href></d:current-user-principal></d:prop>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
        assert_eq!(
            extract_principal_href(principal_xml).as_deref(),
            Some("/123456789/principal/")
        );

        let home_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/123456789/principal/</d:href>
    <d:propstat>
      <d:prop><c:calendar-home-set><d:href>https://p42-caldav.icloud.com/123456789/calendars/</d:href></c:calendar-home-set></d:prop>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
        assert_eq!(
            extract_calendar_home_href(home_xml).as_deref(),
            Some("https://p42-caldav.icloud.com/123456789/calendars/")
        );

        let list_xml = r##"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/">
  <d:response>
    <d:href>/123456789/calendars/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/123456789/calendars/personal/</d:href>
    <d:propstat>
      <d:prop>
        <d:displayname>Personal iCloud</d:displayname>
        <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>
        <a:calendar-color>#34C759FF</a:calendar-color>
        <c:supported-calendar-component-set><c:comp name="VEVENT"/></c:supported-calendar-component-set>
      </d:prop>
    </d:propstat>
  </d:response>
</d:multistatus>"##;
        let base = Url::parse("https://p42-caldav.icloud.com/123456789/calendars/").unwrap();
        let cals = parse_calendar_list_xml(&base, list_xml);
        assert_eq!(cals.len(), 1);
        assert_eq!(cals[0].display_name, "Personal iCloud");
        assert_eq!(cals[0].color_rgb, Some(0x34C759));
        assert_eq!(
            cals[0].url,
            "https://p42-caldav.icloud.com/123456789/calendars/personal/"
        );
        assert!(cals[0].supports_vevent);
        assert!(!cals[0].supports_vtodo);
    }

    #[test]
    fn vevent_parser_extracts_timed_and_exclusive_allday_events() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:icloud-timed-1\r\n\
SUMMARY:Apple Design Sync\r\n\
LOCATION:Cupertino\r\n\
DESCRIPTION:Line 1\\nLine 2\r\n\
DTSTART:20261230T140000Z\r\n\
DTEND:20261230T153000Z\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:icloud-allday-1\r\n\
SUMMARY:New Year Holiday\r\n\
DTSTART;VALUE=DATE:20270101\r\n\
DTEND;VALUE=DATE:20270102\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let evs = parse_vevents_from_ics(ics, "/cal/ev1.ics", "etag-9");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].uid, "icloud-timed-1");
        assert_eq!(evs[0].summary, "Apple Design Sync");
        assert_eq!(evs[0].location, "Cupertino");
        assert_eq!(evs[0].description, "Line 1\nLine 2");
        assert!(!evs[0].all_day);
        assert_eq!(evs[0].start_time, CivilTime { hour: 14, minute: 0 });
        assert_eq!(evs[0].end_time, CivilTime { hour: 15, minute: 30 });

        // Exclusive DTEND=20270102 becomes inclusive 2027-01-01
        assert_eq!(evs[1].uid, "icloud-allday-1");
        assert!(evs[1].all_day);
        assert_eq!(evs[1].start_date, CivilDate::new(2027, 1, 1).unwrap());
        assert_eq!(evs[1].end_date, CivilDate::new(2027, 1, 1).unwrap());

        let report_xml = build_vevent_report_xml(Some("20261201T000000Z"), Some("20270131T235959Z"));
        assert!(report_xml.contains(r#"start="20261201T000000Z" end="20270131T235959Z""#));
    }

    #[tokio::test]
    async fn icloud_client_discovers_lists_creates_updates_deletes_and_handles_401_helpfully() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock icloud");
        let addr = listener.local_addr().unwrap();
        let expected_auth =
            build_basic_auth_header("alex@icloud.com", "abcd-efgh-ijkl-mnop").unwrap();
        let auth_expected = expected_auth.to_string();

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
                let mut depth = String::new();
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if br.read_line(&mut h).await.unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_string();
                        } else if k.eq_ignore_ascii_case("depth") {
                            depth = v.trim().to_string();
                        } else if k.eq_ignore_ascii_case("content-length") {
                            clen = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = br.read_exact(&mut body).await;
                }
                let body_s = String::from_utf8_lossy(&body);
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let (status, ctype, resp_body) = if auth != auth_expected {
                    ("401 Unauthorized", "text/plain", "Unauthorized".to_string())
                } else if method == "PROPFIND" && path == "/icloud/" && depth == "0" {
                    (
                        "207 Multi-Status",
                        "application/xml",
                        r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/icloud/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/123/principal/</d:href></d:current-user-principal></d:prop></d:propstat></d:response></d:multistatus>"#
                            .to_string(),
                    )
                } else if method == "PROPFIND" && path == "/123/principal/" && depth == "0" {
                    (
                        "207 Multi-Status",
                        "application/xml",
                        r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/123/principal/</d:href><d:propstat><d:prop><c:calendar-home-set><d:href>/123/calendars/</d:href></c:calendar-home-set></d:prop></d:propstat></d:response></d:multistatus>"#
                            .to_string(),
                    )
                } else if method == "PROPFIND" && path == "/123/calendars/" && depth == "1" {
                    (
                        "207 Multi-Status",
                        "application/xml",
                        r##"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/"><d:response><d:href>/123/calendars/work/</d:href><d:propstat><d:prop><d:displayname>iCloud Work</d:displayname><d:resourcetype><d:collection/><c:calendar/></d:resourcetype><a:calendar-color>#34C759FF</a:calendar-color><c:supported-calendar-component-set><c:comp name="VEVENT"/></c:supported-calendar-component-set></d:prop></d:propstat></d:response></d:multistatus>"##
                            .to_string(),
                    )
                } else if method == "REPORT" && path == "/123/calendars/work/" {
                    assert!(body_s.contains("time-range"));
                    (
                        "207 Multi-Status",
                        "application/xml",
                        r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:response><d:href>/123/calendars/work/ev1.ics</d:href><d:propstat><d:prop><d:getetag>"ic-etag-1"</d:getetag><c:calendar-data><![CDATA[BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:ic-ev-1
SUMMARY:iCloud Weekly Sync
DTSTART:20261230T100000Z
DTEND:20261230T110000Z
END:VEVENT
END:VCALENDAR]]></c:calendar-data></d:prop></d:propstat></d:response></d:multistatus>"#
                            .to_string(),
                    )
                } else if method == "PUT" && path.starts_with("/123/calendars/work/") {
                    assert!(body_s.contains("BEGIN:VEVENT"));
                    ("201 Created", "text/plain", String::new())
                } else if method == "DELETE" && path.starts_with("/123/calendars/work/") {
                    ("204 No Content", "text/plain", String::new())
                } else {
                    ("404 Not Found", "text/plain", "not found".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nETag: \"ic-put-etag\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = wr.write_all(resp.as_bytes()).await;
            }
        });

        let base_url = format!("http://{addr}/icloud/");
        // 1. Wrong password produces clear 401 App-Specific Password reminder
        let bad_client = IcloudCalendarClient::new(
            IcloudCredentials::new("alex@icloud.com", "main-apple-password")
                .with_server_url(&base_url),
            None,
        )
        .unwrap();
        let err = bad_client.discover_principal().await.unwrap_err();
        assert!(err.contains("401 Unauthorized"));
        assert!(err.contains("App-Specific Password"));

        // 2. Valid App-Specific Password discovers principal -> home-set (cached in icloud.json) -> calendars
        let dir = std::env::temp_dir().join(format!("renku-icloud-e2e-{}", std::process::id()));
        let cfg_path = icloud_config_path_in_dir(&dir);
        let creds = IcloudCredentials::new("alex@icloud.com", "abcd-efgh-ijkl-mnop")
            .with_server_url(&base_url);
        let mut client = IcloudCalendarClient::new(creds, Some(cfg_path.clone())).unwrap();
        let cals = client.list_calendars().await.expect("list_calendars");
        assert_eq!(cals.len(), 1);
        assert_eq!(cals[0].display_name, "iCloud Work");

        let saved_cfg = load_icloud_credentials(&cfg_path).unwrap().unwrap();
        assert!(
            saved_cfg
                .calendar_home_set
                .as_deref()
                .unwrap_or("")
                .ends_with("/123/calendars/")
        );

        // 3. REPORT with UTC time-range + PUT create + DELETE
        let cal_url = Url::parse(&cals[0].url).unwrap();
        let events = client
            .list_events(&cal_url, Some("20261201T000000Z"), Some("20270131T235959Z"))
            .await
            .expect("list_events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].summary, "iCloud Weekly Sync");

        let d = CivilDate::new(2026, 12, 31).unwrap();
        let ev = CalendarEvent::new(
            "cal-ic",
            "New iCloud Event",
            d,
            CivilTime { hour: 12, minute: 0 },
            d,
            CivilTime { hour: 13, minute: 0 },
        )
        .unwrap();
        let (href, etag) = client
            .create_event(&cal_url, "iCloud Work", &ev)
            .await
            .expect("create_event");
        assert!(href.starts_with("/123/calendars/work/"));
        assert_eq!(etag, "ic-put-etag");

        let mut created = ev;
        created.remote_href = href;
        client
            .delete_event(&cal_url, &created)
            .await
            .expect("delete_event");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_ctag_sync_token_and_rfc6578_sync_collection_deltas() {
        let base = Url::parse("https://p72-caldav.icloud.com/123/calendars/").unwrap();
        let prop_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/">
  <d:response>
    <d:href>/123/calendars/work/</d:href>
    <d:propstat>
      <d:prop>
        <d:displayname>Work</d:displayname>
        <d:resourcetype><d:collection/><c:calendar/></d:resourcetype>
        <cs:getctag>FT=-@RU=abc@S=42</cs:getctag>
        <d:sync-token>https://p72-caldav.icloud.com/sync/tok-1</d:sync-token>
      </d:prop>
    </d:propstat>
  </d:response>
</d:multistatus>"#;
        let cals = parse_calendar_list_xml(&base, prop_xml);
        assert_eq!(cals.len(), 1);
        assert_eq!(cals[0].ctag.as_deref(), Some("FT=-@RU=abc@S=42"));
        assert_eq!(
            cals[0].sync_token.as_deref(),
            Some("https://p72-caldav.icloud.com/sync/tok-1")
        );

        let sync_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/123/calendars/work/updated.ics</d:href>
    <d:propstat><d:prop><d:getetag>"e2"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
    <d:propstat><d:prop><d:missing-prop/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
  </d:response>
  <d:response>
    <d:href>/123/calendars/work/removed.ics</d:href>
    <d:status>HTTP/1.1 404 Not Found</d:status>
  </d:response>
  <d:sync-token>https://p72-caldav.icloud.com/sync/tok-2</d:sync-token>
</d:multistatus>"#;
        let (changed, deleted, next_tok) = parse_sync_collection_xml(sync_xml);
        assert_eq!(changed, vec!["/123/calendars/work/updated.ics"]);
        assert_eq!(deleted, vec!["/123/calendars/work/removed.ics"]);
        assert_eq!(
            next_tok.as_deref(),
            Some("https://p72-caldav.icloud.com/sync/tok-2")
        );

        // Security checks: reject embedded credentials & cross-collection escape
        assert!(validate_icloud_url("https://user:pass@caldav.icloud.com/").is_err());
        let cal_url = Url::parse("https://p72-caldav.icloud.com/123/calendars/work/").unwrap();
        let outside = Url::parse("https://p72-caldav.icloud.com/123/calendars/other/ev.ics").unwrap();
        assert!(verify_url_within_collection(&cal_url, &outside).is_err());
        assert!(verify_url_within_collection(&cal_url, &cal_url).is_err());
        let inside = Url::parse("https://p72-caldav.icloud.com/123/calendars/work/ev.ics").unwrap();
        assert!(verify_url_within_collection(&cal_url, &inside).is_ok());

        let q = build_sync_collection_xml("tok<&>1");
        assert!(q.contains("tok&lt;&amp;&gt;1"));
        let mg = build_calendar_multiget_xml(&["/123/calendars/work/updated.ics".into()]);
        assert!(mg.contains("<d:href>/123/calendars/work/updated.ics</d:href>"));
    }
}
