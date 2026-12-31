// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! 5-locale `.catkeys` catalog loader (`en`, `fr`, `de`, `es`, `ja`) shared
//! between RenkuCalendar, RenkuTasks, and the SpotLight plugin.

use crate::datetime::CivilDate;
use crate::fs_util::{read_regular_text_bounded, sanitize_display_text};
use crate::model::CALENDAR_APP_SIGNATURE;
use std::collections::HashMap;
use std::path::PathBuf;

const MAX_CATALOG_BYTES: usize = 256 * 1024;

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
        let lower = raw.trim().to_ascii_lowercase();
        let prefix = lower
            .split(['_', '-', '.'])
            .next()
            .unwrap_or("en");
        match prefix {
            "fr" | "de" | "es" | "ja" => prefix.to_string(),
            _ => "en".to_string(),
        }
    }

    pub fn load_for_locale(override_locale: Option<&str>) -> Self {
        let detected = override_locale
            .map(str::to_string)
            .or_else(|| std::env::var("LC_ALL").ok().filter(|v| !v.trim().is_empty()))
            .or_else(|| {
                std::env::var("LC_MESSAGES")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .or_else(|| std::env::var("LANG").ok().filter(|v| !v.trim().is_empty()))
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

    pub fn tr_fmt(&self, key: &str, replacements: &[(&str, &str)]) -> String {
        let mut out = self.tr(key).to_string();
        for (pat, val) in replacements {
            out = out.replace(pat, val);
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
        assert_eq!(Catalog::normalize_locale("pt_BR"), "en");

        let fr = Catalog::load_for_locale(Some("fr"));
        assert_eq!(fr.locale(), "fr");
        assert_ne!(fr.tr("Calendar"), "Calendar");
        assert_ne!(fr.tr("Tasks"), "Tasks");
    }
}
