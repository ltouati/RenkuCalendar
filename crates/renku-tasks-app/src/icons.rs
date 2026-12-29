// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Crisp 4×4 supersampled anti-aliased icons for RenkuTasks (`renku_kit::AaCanvas`).

use gpui::ImageSource;
use renku_kit::{AaCanvas, aa_cache_key, cached_aa_image};

const ICON_TAG: u32 = 0x5254_534B;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskIcon {
    Search,
    Check,
    ChevronDown,
    Warning,
}

pub fn task_icon_image(icon: TaskIcon, size_px: u32, color_rgb: u32) -> ImageSource {
    let sz = size_px.clamp(10, 48);
    let key = aa_cache_key(ICON_TAG, &(icon, sz, color_rgb));
    ImageSource::Render(cached_aa_image(key, move || rasterize_icon(icon, sz, color_rgb)))
}

fn rasterize_icon(icon: TaskIcon, sz: u32, rgb: u32) -> AaCanvas {
    let mut c = AaCanvas::new(sz, sz, 0x000000, 0);
    let f = sz as f32;
    let sw = (f * 0.12).max(1.3);
    match icon {
        TaskIcon::Search => {
            c.stroke_circle_directional(
                f * 0.43,
                f * 0.43,
                (f * 0.25 - sw * 0.5).max(1.0),
                f * 0.25 + sw * 0.5,
                rgb,
                rgb,
            );
            c.stroke_line(f * 0.62, f * 0.62, f * 0.84, f * 0.84, sw * 1.1, rgb);
        }
        TaskIcon::Check => {
            c.stroke_line(f * 0.20, f * 0.52, f * 0.42, f * 0.75, sw * 1.35, rgb);
            c.stroke_line(f * 0.42, f * 0.75, f * 0.82, f * 0.26, sw * 1.35, rgb);
        }
        TaskIcon::ChevronDown => {
            c.stroke_line(f * 0.22, f * 0.36, f * 0.50, f * 0.66, sw * 1.2, rgb);
            c.stroke_line(f * 0.50, f * 0.66, f * 0.78, f * 0.36, sw * 1.2, rgb);
        }
        TaskIcon::Warning => {
            c.stroke_line(f * 0.50, f * 0.14, f * 0.88, f * 0.84, sw * 1.1, rgb);
            c.stroke_line(f * 0.88, f * 0.84, f * 0.12, f * 0.84, sw * 1.1, rgb);
            c.stroke_line(f * 0.12, f * 0.84, f * 0.50, f * 0.14, sw * 1.1, rgb);
            c.stroke_line(f * 0.50, f * 0.40, f * 0.50, f * 0.62, sw * 1.1, rgb);
            c.fill_circle(f * 0.50, f * 0.73, (sw * 0.65).max(1.0), rgb);
        }
    }
    c
}
