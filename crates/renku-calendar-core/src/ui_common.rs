// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Shared UI helpers & deterministic E2E action parser reused by both
//! `renku-calendar-app` and `renku-tasks-app` (DRY single source of truth).

use crate::fs_util::atomic_write_file;
use std::path::PathBuf;

/// Linearly interpolates two `0xRRGGBB` colors (`t = 0.0` -> `a`, `t = 1.0` -> `b`).
pub fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let r = ((((a >> 16) & 0xff) as f32) * (1.0 - t) + (((b >> 16) & 0xff) as f32) * t).round()
        as u32;
    let g =
        ((((a >> 8) & 0xff) as f32) * (1.0 - t) + (((b >> 8) & 0xff) as f32) * t).round() as u32;
    let bl = (((a & 0xff) as f32) * (1.0 - t) + ((b & 0xff) as f32) * t).round() as u32;
    (r.min(255) << 16) | (g.min(255) << 8) | bl.min(255)
}

/// Computes a soft pastel card fill from a calendar/list accent color and theme surface.
pub fn soft_tint_rgb(accent: u32, surface_bg: u32, dark: bool) -> u32 {
    lerp_rgb(surface_bg, accent, if dark { 0.24 } else { 0.14 })
}

/// Parses a strictly opt-in E2E action script (`--e2e-actions <PATH>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum E2eAction {
    SleepMs(u64),
    ClearField,
    TypeText(String),
    Key(String),
    Cmd(String),
    Marker(String),
}

pub fn parse_e2e_actions(script: &str) -> Vec<E2eAction> {
    let mut out = Vec::new();
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (trimmed, ""),
        };
        match verb {
            "sleep" => {
                if let Ok(ms) = rest.parse::<u64>() {
                    out.push(E2eAction::SleepMs(ms.clamp(10, 10_000)));
                }
            }
            "clear" => out.push(E2eAction::ClearField),
            "type" if !rest.is_empty() => out.push(E2eAction::TypeText(rest.to_string())),
            "key" if !rest.is_empty() => out.push(E2eAction::Key(rest.to_ascii_lowercase())),
            "cmd" if !rest.is_empty() => out.push(E2eAction::Cmd(rest.to_ascii_lowercase())),
            "marker" if !rest.is_empty() => out.push(E2eAction::Marker(rest.to_string())),
            _ => {}
        }
    }
    out
}

/// Writes an E2E marker file strictly inside a canonicalized `/tmp` or `/boot/system/cache/tmp`
/// directory without altering parent directory permissions.
pub fn write_e2e_marker(path: &str, content: &str) {
    let p = PathBuf::from(path);
    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return;
    }
    let Some(parent) = p.parent() else {
        return;
    };
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return;
    };
    let allowed_roots: Vec<PathBuf> = ["/tmp", "/boot/system/cache/tmp"]
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    if allowed_roots.iter().any(|r| canon_parent.starts_with(r)) {
        let _ = atomic_write_file(&p, content.as_bytes(), 0o600, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_e2e_actions_and_interpolates_colors() {
        let steps = parse_e2e_actions("# test\nsleep 300\ncmd new\ntype Hello\nkey enter\nmarker /tmp/m.txt");
        assert_eq!(steps.len(), 5);
        assert_eq!(lerp_rgb(0x000000, 0xFFFFFF, 0.5), 0x808080);
    }
}
