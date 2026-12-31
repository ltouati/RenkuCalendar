// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Crisp 4×4 supersampled anti-aliased icons for RenkuCalendar (`renku_kit::AaCanvas`),
//! avoiding missing Noto Sans Unicode glyphs (tofu `▯`) on Haiku.

use gpui::ImageSource;
use renku_kit::{AaCanvas, aa_cache_key, cached_aa_image};

const ICON_TAG: u32 = 0x5243_414C;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CalIcon {
    Search,
    Check,
    Close,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    MoreDots,
    Calendar,
    Clock,
    Warning,
    GoogleBadge,
    AppleBadge,
    CalDavBadge,
    IcsBadge,
}

pub fn cal_icon_image(icon: CalIcon, size_px: u32, color_rgb: u32) -> ImageSource {
    let sz = size_px.clamp(10, 48);
    let key = aa_cache_key(ICON_TAG, &(icon, sz, color_rgb));
    ImageSource::Render(cached_aa_image(key, move || rasterize_icon(icon, sz, color_rgb)))
}

fn rasterize_icon(icon: CalIcon, sz: u32, rgb: u32) -> AaCanvas {
    let mut c = AaCanvas::new(sz, sz, 0x000000, 0);
    let f = sz as f32;
    let sw = (f * 0.12).max(1.3);

    match icon {
        CalIcon::Search => {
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
        CalIcon::Check => {
            c.stroke_line(f * 0.20, f * 0.52, f * 0.42, f * 0.75, sw * 1.35, rgb);
            c.stroke_line(f * 0.42, f * 0.75, f * 0.82, f * 0.26, sw * 1.35, rgb);
        }
        CalIcon::Close => {
            c.stroke_line(f * 0.24, f * 0.24, f * 0.76, f * 0.76, sw * 1.35, rgb);
            c.stroke_line(f * 0.76, f * 0.24, f * 0.24, f * 0.76, sw * 1.35, rgb);
        }
        CalIcon::ChevronLeft => {
            c.stroke_line(f * 0.64, f * 0.20, f * 0.34, f * 0.50, sw * 1.2, rgb);
            c.stroke_line(f * 0.34, f * 0.50, f * 0.64, f * 0.80, sw * 1.2, rgb);
        }
        CalIcon::ChevronRight => {
            c.stroke_line(f * 0.36, f * 0.20, f * 0.66, f * 0.50, sw * 1.2, rgb);
            c.stroke_line(f * 0.66, f * 0.50, f * 0.36, f * 0.80, sw * 1.2, rgb);
        }
        CalIcon::ChevronDown => {
            c.stroke_line(f * 0.20, f * 0.36, f * 0.50, f * 0.66, sw * 1.2, rgb);
            c.stroke_line(f * 0.50, f * 0.66, f * 0.80, f * 0.36, sw * 1.2, rgb);
        }
        CalIcon::MoreDots => {
            let dr = (f * 0.095).max(1.2);
            c.fill_circle(f * 0.22, f * 0.50, dr, rgb);
            c.fill_circle(f * 0.50, f * 0.50, dr, rgb);
            c.fill_circle(f * 0.78, f * 0.50, dr, rgb);
        }
        CalIcon::Calendar => {
            let l = f * 0.16;
            let r = f * 0.84;
            let t = f * 0.24;
            let b = f * 0.84;
            // Frame
            c.stroke_line(l, t, r, t, sw, rgb);
            c.stroke_line(r, t, r, b, sw, rgb);
            c.stroke_line(r, b, l, b, sw, rgb);
            c.stroke_line(l, b, l, t, sw, rgb);
            // Header divider & top binding rings
            c.stroke_line(l, f * 0.42, r, f * 0.42, sw * 0.9, rgb);
            c.stroke_line(f * 0.34, f * 0.14, f * 0.34, f * 0.30, sw * 1.1, rgb);
            c.stroke_line(f * 0.66, f * 0.14, f * 0.66, f * 0.30, sw * 1.1, rgb);
            // Date dots
            let dr = (f * 0.055).max(0.9);
            c.fill_circle(f * 0.35, f * 0.58, dr, rgb);
            c.fill_circle(f * 0.50, f * 0.58, dr, rgb);
            c.fill_circle(f * 0.65, f * 0.58, dr, rgb);
            c.fill_circle(f * 0.35, f * 0.72, dr, rgb);
            c.fill_circle(f * 0.50, f * 0.72, dr, rgb);
        }
        CalIcon::Clock => {
            c.stroke_circle_directional(
                f * 0.50,
                f * 0.50,
                (f * 0.36 - sw * 0.5).max(1.0),
                f * 0.36 + sw * 0.5,
                rgb,
                rgb,
            );
            c.stroke_line(f * 0.50, f * 0.50, f * 0.50, f * 0.28, sw, rgb);
            c.stroke_line(f * 0.50, f * 0.50, f * 0.68, f * 0.56, sw, rgb);
        }
        CalIcon::Warning => {
            c.stroke_line(f * 0.50, f * 0.14, f * 0.88, f * 0.84, sw * 1.1, rgb);
            c.stroke_line(f * 0.88, f * 0.84, f * 0.12, f * 0.84, sw * 1.1, rgb);
            c.stroke_line(f * 0.12, f * 0.84, f * 0.50, f * 0.14, sw * 1.1, rgb);
            c.stroke_line(f * 0.50, f * 0.40, f * 0.50, f * 0.62, sw * 1.1, rgb);
            c.fill_circle(f * 0.50, f * 0.73, (f * 0.065).max(1.1), rgb);
        }
        CalIcon::GoogleBadge => {
            c.fill_circle(f * 0.50, f * 0.50, f * 0.45, 0x2B73E6);
            c.stroke_circle_directional(f * 0.50, f * 0.50, f * 0.16, f * 0.28, 0xFFFFFF, 0xFFFFFF);
            c.stroke_line(f * 0.50, f * 0.50, f * 0.72, f * 0.50, sw * 1.1, 0xFFFFFF);
        }
        CalIcon::AppleBadge => {
            c.fill_circle(f * 0.50, f * 0.50, f * 0.45, 0x2EA056);
            c.fill_circle(f * 0.43, f * 0.56, f * 0.16, 0xFFFFFF);
            c.fill_circle(f * 0.58, f * 0.56, f * 0.15, 0xFFFFFF);
            c.fill_circle(f * 0.51, f * 0.44, f * 0.13, 0xFFFFFF);
        }
        CalIcon::CalDavBadge => {
            c.fill_circle(f * 0.50, f * 0.50, f * 0.45, 0x1D9A9A);
            c.stroke_line(f * 0.28, f * 0.36, f * 0.72, f * 0.36, sw, 0xFFFFFF);
            c.stroke_line(f * 0.28, f * 0.52, f * 0.72, f * 0.52, sw, 0xFFFFFF);
            c.stroke_line(f * 0.28, f * 0.68, f * 0.60, f * 0.68, sw, 0xFFFFFF);
        }
        CalIcon::IcsBadge => {
            c.fill_circle(f * 0.50, f * 0.50, f * 0.45, 0x8F5FD3);
            c.stroke_line(f * 0.32, f * 0.34, f * 0.68, f * 0.34, sw, 0xFFFFFF);
            c.stroke_line(f * 0.32, f * 0.50, f * 0.68, f * 0.50, sw, 0xFFFFFF);
            c.stroke_line(f * 0.32, f * 0.66, f * 0.56, f * 0.66, sw, 0xFFFFFF);
        }
    }

    c
}
