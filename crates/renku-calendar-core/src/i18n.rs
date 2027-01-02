// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! 5-locale `.catkeys` catalog loader (`en`, `fr`, `de`, `es`, `ja`) shared
//! between RenkuCalendar, RenkuTasks, and the SpotLight plugin.

use crate::datetime::CivilDate;
use crate::fs_util::{
    read_regular_bytes_bounded, read_regular_text_bounded, sanitize_display_text,
};
use crate::model::CALENDAR_APP_SIGNATURE;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

const MAX_CATALOG_BYTES: usize = 256 * 1024;
const MAX_LOCALE_SETTINGS_BYTES: usize = 16 * 1024;

/// Normalizes an untrusted locale string to a safe 2-to-3 char ASCII lowercase
/// language code, falling back to `"en"`.
fn safe_locale_code(raw: &str) -> String {
    let base = raw
        .split(['_', '-', '.', '@'])
        .next()
        .unwrap_or("en")
        .trim()
        .to_ascii_lowercase();
    if (2..=3).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_lowercase()) {
        base
    } else {
        "en".to_string()
    }
}

/// Parses Haiku's flattened `BMessage` (`HMF1`) locale settings file for the
/// `"language"` string entry (e.g. `fr_FR`, `fr-FR`, `ja_JP`) and returns the
/// sanitized lowercase language code.
pub fn parse_haiku_locale_settings(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 16 || &bytes[0..4] != b"HMF1" {
        return None;
    }
    let needle = b"language\0";
    let pos = bytes.windows(needle.len()).position(|w| w == needle)?;
    let tail = &bytes[pos + needle.len()..];
    for start in 0..tail.len().min(32) {
        let slice = &tail[start..];
        let end = slice
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(slice.len().min(32));
        if (2..=16).contains(&end)
            && slice[..end]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            && slice[0].is_ascii_lowercase()
            && slice[1].is_ascii_lowercase()
        {
            let tag = std::str::from_utf8(&slice[..end]).ok()?;
            return Some(safe_locale_code(tag));
        }
    }
    None
}

fn default_haiku_locale_settings_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        if home_path.is_absolute()
            && !home_path
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            paths.push(home_path.join("config/settings/Locale settings"));
        }
    }
    let boot_path = PathBuf::from("/boot/home/config/settings/Locale settings");
    if !paths.contains(&boot_path) {
        paths.push(boot_path);
    }
    paths
}

fn detect_locale_from_settings_files(paths: &[PathBuf]) -> Option<String> {
    for path in paths {
        if let Ok(raw) = read_regular_bytes_bounded(path, MAX_LOCALE_SETTINGS_BYTES)
            && let Some(lang) = parse_haiku_locale_settings(&raw)
        {
            return Some(lang);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct Catalog {
    locale: String,
    entries: HashMap<String, String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            locale: "en".to_string(),
            entries: HashMap::new(),
        }
    }
}

impl Catalog {
    pub fn locale(&self) -> &str {
        &self.locale
    }

    pub fn normalize_locale(raw: &str) -> String {
        let prefix = safe_locale_code(raw);
        match prefix.as_str() {
            "fr" | "de" | "es" | "ja" => prefix,
            _ => "en".to_string(),
        }
    }

    pub fn load_for_locale(override_locale: Option<&str>) -> Self {
        let settings_paths = default_haiku_locale_settings_paths();
        Self::load_for_locale_with_sources(
            override_locale,
            || {
                ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(|k| {
                    std::env::var(k)
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                })
            },
            &settings_paths,
        )
    }

    /// Loads the catalog using an explicit override, an environment lookup
    /// closure, and a list of Haiku `HMF1` `Locale settings` file paths.
    pub fn load_for_locale_with_sources<F>(
        override_locale: Option<&str>,
        env_lookup: F,
        haiku_settings_paths: &[PathBuf],
    ) -> Self
    where
        F: FnOnce() -> Option<String>,
    {
        let detected = override_locale
            .filter(|v| !v.trim().is_empty())
            .map(str::to_string)
            .or_else(env_lookup)
            .or_else(|| detect_locale_from_settings_files(haiku_settings_paths))
            .unwrap_or_else(|| "en".to_string());
        let locale = Self::normalize_locale(&detected);

        let mut candidates = Vec::new();
        candidates.push(PathBuf::from(format!(
            "/boot/system/data/locale/catalogs/{CALENDAR_APP_SIGNATURE}/{locale}.catkeys"
        )));
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join(format!(
                "../data/locale/catalogs/{CALENDAR_APP_SIGNATURE}/{locale}.catkeys"
            )));
        }

        for path in candidates {
            if let Ok(text) = read_regular_text_bounded(&path, MAX_CATALOG_BYTES) {
                return Self::parse_catkeys(&locale, &text);
            }
        }

        Self::parse_catkeys(&locale, embedded_catkeys(&locale))
    }

    /// Detects the active locale from a specific Haiku `Locale settings` file
    /// path when POSIX env vars are unset.
    pub fn detect_haiku_locale_file(path: &Path) -> Option<String> {
        let raw = read_regular_bytes_bounded(path, MAX_LOCALE_SETTINGS_BYTES).ok()?;
        parse_haiku_locale_settings(&raw).map(|l| Self::normalize_locale(&l))
    }

    pub fn parse_catkeys(locale: &str, raw: &str) -> Self {
        let mut entries = HashMap::new();
        for (idx, line) in raw.lines().enumerate() {
            if idx == 0 || line.trim().is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() == 4 && !parts[3].trim().is_empty() {
                entries.insert(
                    parts[0].to_string(),
                    sanitize_display_text(parts[3], false),
                );
            }
        }
        Self {
            locale: locale.to_string(),
            entries,
        }
    }

    pub fn tr<'a>(&'a self, key: &'a str) -> &'a str {
        self.entries.get(key).map_or(key, String::as_str)
    }

    /// Performs single-pass placeholder substitution so values substituted for
    /// earlier placeholders are never re-scanned for later placeholders.
    pub fn tr_fmt(&self, key: &str, replacements: &[(&str, &str)]) -> String {
        let template = self.tr(key);
        let mut out = String::with_capacity(template.len());
        let mut idx = 0usize;
        while idx < template.len() {
            let rest = &template[idx..];
            let mut matched = None;
            for &(pat, val) in replacements {
                if !pat.is_empty() && rest.starts_with(pat) {
                    matched = Some((pat.len(), val));
                    break;
                }
            }
            if let Some((plen, val)) = matched {
                out.push_str(val);
                idx += plen;
            } else if let Some(ch) = rest.chars().next() {
                out.push(ch);
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        out
    }

    pub fn format_month_year(&self, year: i32, month: u8) -> String {
        let m = self.tr(CivilDate::month_name_key(month));
        if self.locale == "ja" {
            format!("{year}年{month}月")
        } else {
            format!("{m} {year}")
        }
    }

    pub fn format_date_long(&self, date: CivilDate) -> String {
        let wd = self.tr(CivilDate::weekday_name_key(date.weekday_mon0()));
        let mon = self.tr(CivilDate::month_short_key(date.month));
        if self.locale == "ja" {
            format!("{}年{}月{}日 ({})", date.year, date.month, date.day, wd)
        } else {
            format!("{wd}, {} {mon} {}", date.day, date.year)
        }
    }

    pub fn format_today_subtitle(&self, date: CivilDate) -> String {
        let wd = self.tr(CivilDate::weekday_name_key(date.weekday_mon0()));
        let mon = self.tr(CivilDate::month_name_key(date.month));
        if self.locale == "ja" {
            format!("{}月{}日 ({})", date.month, date.day, wd)
        } else {
            format!("{wd}, {} {mon}", date.day)
        }
    }
}

fn embedded_catkeys(locale: &str) -> &'static str {
    match locale {
        "fr" => include_str!("../../../data/catalogs/fr.catkeys"),
        "de" => include_str!("../../../data/catalogs/de.catkeys"),
        "es" => include_str!("../../../data/catalogs/es.catkeys"),
        "ja" => include_str!("../../../data/catalogs/ja.catkeys"),
        _ => include_str!("../../../data/catalogs/en.catkeys"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_locales_and_loads_french_catalog() {
        assert_eq!(Catalog::normalize_locale("fr_FR.UTF-8"), "fr");
        assert_eq!(Catalog::normalize_locale("ja-JP"), "ja");
        assert_eq!(Catalog::normalize_locale("de_DE@euro"), "de");
        assert_eq!(Catalog::normalize_locale("pt_BR"), "en");
        assert_eq!(Catalog::normalize_locale("../../etc"), "en");

        let fr = Catalog::load_for_locale(Some("fr"));
        assert_eq!(fr.locale(), "fr");
        assert_ne!(fr.tr("Calendar"), "Calendar");
        assert_ne!(fr.tr("Tasks"), "Tasks");
    }

    #[test]
    fn parses_haiku_hmf1_locale_settings_and_loads_catalog_when_env_unset() {
        let mut hmf = b"HMF1\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec();
        hmf.extend_from_slice(b"language\0\x00\x00\x00fr_FR\0");
        assert_eq!(parse_haiku_locale_settings(&hmf), Some("fr".to_string()));

        let mut bcp47 = b"HMF1\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec();
        bcp47.extend_from_slice(b"language\0\x00\x00\x00ja-JP\0");
        assert_eq!(parse_haiku_locale_settings(&bcp47), Some("ja".to_string()));

        assert_eq!(parse_haiku_locale_settings(b"HMF1"), None);
        assert_eq!(
            parse_haiku_locale_settings(b"NOTHMF1\x00\x00\x00\x00\x00\x00\x00\x00\x00language\0fr_FR\0"),
            None
        );

        let dir = std::env::temp_dir().join("renku_cal_i18n_hmf1_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings_file = dir.join("Locale settings");
        std::fs::write(&settings_file, &hmf).unwrap();

        let cat = Catalog::load_for_locale_with_sources(
            None,
            || None,
            std::slice::from_ref(&settings_file),
        );
        assert_eq!(cat.locale(), "fr");
        assert_eq!(cat.tr("Calendar"), "Calendrier");
        assert_eq!(Catalog::detect_haiku_locale_file(&settings_file), Some("fr".to_string()));

        // Env takes precedence over Haiku Locale settings
        let env_cat = Catalog::load_for_locale_with_sources(
            None,
            || Some("de_DE.UTF-8".to_string()),
            std::slice::from_ref(&settings_file),
        );
        assert_eq!(env_cat.locale(), "de");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tr_fmt_substitutes_in_single_pass_without_reexpanding_values() {
        let en = Catalog::load_for_locale(Some("en"));
        let formatted = en.tr_fmt(
            "Synced {events} events, {tasks} tasks.",
            &[("{events}", "{tasks}"), ("{tasks}", "99")],
        );
        assert_eq!(
            formatted,
            "Synced {tasks} events, 99 tasks.",
            "values substituted for earlier placeholders must never be re-expanded"
        );

        // Verify UTF-8 text and multi-placeholder French template
        let fr = Catalog::load_for_locale(Some("fr"));
        let fr_fmt = fr.tr_fmt(
            "Imported {events} events and {tasks} tasks.",
            &[("{events}", "3"), ("{tasks}", "2")],
        );
        assert!(fr_fmt.contains('3') && fr_fmt.contains('2'));
        assert!(!fr_fmt.contains("{events}") && !fr_fmt.contains("{tasks}"));
    }
}
