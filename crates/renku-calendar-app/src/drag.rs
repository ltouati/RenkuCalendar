// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure, unit-testable pointer-to-calendar-slot drag-and-drop geometry helpers
//! for moving and resizing events across Week, Day, Month, and Mini-Calendar surfaces.

use renku_calendar_core::datetime::{CivilDate, CivilTime};

/// Minimum pointer travel in logical pixels before a click turns into a drag.
pub const DRAG_THRESHOLD_PX: f32 = 5.0;

/// Grid snapping increment in minutes for timed drags and vertical resizes.
pub const SNAP_MINUTES: u16 = 15;

/// Minimum event duration in minutes when resizing.
pub const MIN_EVENT_DURATION_MINUTES: u16 = 15;

/// Default first hour shown in the Day / Week timed grid (`08:00`).
pub const GRID_START_HOUR: u16 = 8;

/// Default last labelled hour row in the Day / Week timed grid (`18:00`, bottom edge = `19:00`).
pub const GRID_END_HOUR: u16 = 18;

/// Number of hourly rows displayed in the Day / Week timed grid (`08:00..18:59` = 11 hours).
pub const GRID_VISIBLE_HOURS: u16 = 11;

/// Column assignment for side-by-side layout of overlapping timed events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventSlot {
    pub col: usize,
    pub total_cols: usize,
}

/// Assigns non-overlapping side-by-side columns to timed events on the same day.
/// Each `(start_min, end_min)` interval receives `(col, total_cols)` for its connected overlap cluster.
pub fn layout_overlapping_events(intervals: &[(u16, u16)]) -> Vec<EventSlot> {
    let n = intervals.len();
    if n == 0 {
        return Vec::new();
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| (intervals[i].0, intervals[i].1));

    let mut cols = vec![0usize; n];
    let mut total_cols = vec![1usize; n];

    let mut cluster: Vec<usize> = Vec::new();
    let mut col_ends: Vec<u16> = Vec::new();
    let mut cluster_max_end: u16 = 0;

    let flush_cluster = |cluster: &mut Vec<usize>,
                         col_ends: &mut Vec<u16>,
                         total_cols: &mut [usize]| {
        let width = col_ends.len().max(1);
        for &idx in cluster.iter() {
            total_cols[idx] = width;
        }
        cluster.clear();
        col_ends.clear();
    };

    for &idx in &order {
        let (s, raw_e) = intervals[idx];
        let e = raw_e.max(s.saturating_add(MIN_EVENT_DURATION_MINUTES));
        if !cluster.is_empty() && s >= cluster_max_end {
            flush_cluster(&mut cluster, &mut col_ends, &mut total_cols);
        }
        let assigned = if let Some(c) = col_ends.iter().position(|&end_m| end_m <= s) {
            col_ends[c] = e;
            c
        } else {
            col_ends.push(e);
            col_ends.len() - 1
        };
        cols[idx] = assigned;
        cluster.push(idx);
        cluster_max_end = cluster_max_end.max(e);
    }
    if !cluster.is_empty() {
        flush_cluster(&mut cluster, &mut col_ends, &mut total_cols);
    }

    (0..n)
        .map(|i| EventSlot {
            col: cols[i],
            total_cols: total_cols[i],
        })
        .collect()
}

/// Computes the top visible hour (`0..=24-visible_hours`) so `event_start_hour` is visible
/// without jarring jumps when it is already inside the viewport.
pub fn scroll_hour_for_time(cur_scroll_hour: u16, event_start_hour: u16, visible_hours: u16) -> u16 {
    let vis = visible_hours.clamp(1, 24);
    let max_scroll = 24u16.saturating_sub(vis);
    let cur = cur_scroll_hour.min(max_scroll);
    if event_start_hour < cur {
        event_start_hour.min(max_scroll)
    } else if event_start_hour >= cur.saturating_add(vis) {
        event_start_hour
            .saturating_sub(vis.saturating_sub(1))
            .min(max_scroll)
    } else {
        cur
    }
}

/// Window-relative logical rectangle captured during GPUI `canvas` prepaint.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LayoutRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl LayoutRect {
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        self.is_valid()
            && px.is_finite()
            && py.is_finite()
            && px >= self.x
            && px <= self.x + self.width
            && py >= self.y
            && py <= self.y + self.height
    }
}

/// Returns `true` when the pointer moved at least `DRAG_THRESHOLD_PX` away from the press point.
pub fn drag_exceeds_threshold(start_x: f32, start_y: f32, cur_x: f32, cur_y: f32) -> bool {
    if !(start_x.is_finite() && start_y.is_finite() && cur_x.is_finite() && cur_y.is_finite()) {
        return false;
    }
    let dx = cur_x - start_x;
    let dy = cur_y - start_y;
    (dx * dx + dy * dy) >= DRAG_THRESHOLD_PX * DRAG_THRESHOLD_PX
}

/// Rounds `raw_minutes` to the nearest `step`-minute increment and clamps to `0..=1439`.
pub fn snap_minutes(raw_minutes: f32, step: u16) -> u16 {
    if !raw_minutes.is_finite() {
        return 0;
    }
    let step_f = f32::from(step.max(1));
    let rounded = (raw_minutes / step_f).round() * step_f;
    let clamped = rounded.clamp(0.0, f32::from(23u16 * 60 + 59));
    clamped as u16
}

/// Maps `mouse_x` onto a column index `0..num_cols`, clamping smoothly to edge columns.
pub fn column_for_x(rect: LayoutRect, num_cols: usize, mouse_x: f32) -> Option<usize> {
    if !rect.is_valid() || num_cols == 0 || !mouse_x.is_finite() {
        return None;
    }
    let rel = ((mouse_x - rect.x) / rect.width).clamp(0.0, 0.999_999);
    Some(((rel * (num_cols as f32)).floor() as usize).min(num_cols - 1))
}

/// Maps a point inside a 6×7 calendar grid (Month view or Mini-Calendar) to cell index `0..42`.
pub fn grid_42_cell_for_point(rect: LayoutRect, mouse_x: f32, mouse_y: f32) -> Option<usize> {
    if !rect.contains(mouse_x, mouse_y) {
        return None;
    }
    let col = (((mouse_x - rect.x) / rect.width) * 7.0).floor().clamp(0.0, 6.0) as usize;
    let row = (((mouse_y - rect.y) / rect.height) * 6.0).floor().clamp(0.0, 5.0) as usize;
    Some(row * 7 + col)
}

/// Computes the snapped `(target_date, new_start_time, new_end_time)` while dragging a timed
/// event card across a `num_cols`-day time grid (`num_cols = 7` in Week view, `1` in Day view).
#[allow(clippy::too_many_arguments)]
pub fn compute_timed_move_target(
    grid: LayoutRect,
    num_cols: usize,
    first_date: CivilDate,
    start_hour: u16,
    end_hour: u16,
    grab_offset_y: f32,
    duration_minutes: u16,
    mouse_x: f32,
    mouse_y: f32,
) -> Option<(CivilDate, CivilTime, CivilTime)> {
    if !grid.is_valid()
        || end_hour < start_hour
        || !grab_offset_y.is_finite()
        || !mouse_y.is_finite()
    {
        return None;
    }
    let col = column_for_x(grid, num_cols, mouse_x)?;
    let target_date = first_date.add_days(col as i64);

    let total_hours = u32::from(end_hour - start_hour + 1);
    let hour_h = grid.height / (total_hours as f32);
    if !hour_h.is_finite() || hour_h <= 0.0 {
        return None;
    }

    let grid_min_start = start_hour * 60;
    let grid_max_end = ((end_hour + 1) * 60).min(23 * 60 + 59);
    let dur = duration_minutes.max(MIN_EVENT_DURATION_MINUTES);
    let visible_span = grid_max_end.saturating_sub(grid_min_start);
    let clamped_dur = dur.min(visible_span);
    let max_start = grid_max_end.saturating_sub(clamped_dur).max(grid_min_start);

    let rel_y = (mouse_y - grab_offset_y) - grid.y;
    let raw_min = f32::from(grid_min_start) + (rel_y / hour_h) * 60.0;
    let snapped_start = snap_minutes(raw_min, SNAP_MINUTES).clamp(grid_min_start, max_start);
    let end_min = snapped_start.saturating_add(dur).min(23 * 60 + 59);

    Some((
        target_date,
        CivilTime::from_minutes(snapped_start),
        CivilTime::from_minutes(end_min),
    ))
}

/// Computes the snapped `new_end_time` while dragging the bottom resize edge of a timed event.
pub fn compute_timed_resize_target(
    grid: LayoutRect,
    start_hour: u16,
    end_hour: u16,
    event_start: CivilTime,
    mouse_y: f32,
) -> Option<CivilTime> {
    if !grid.is_valid() || end_hour < start_hour || !mouse_y.is_finite() {
        return None;
    }
    let total_hours = u32::from(end_hour - start_hour + 1);
    let hour_h = grid.height / (total_hours as f32);
    if !hour_h.is_finite() || hour_h <= 0.0 {
        return None;
    }

    let grid_min_start = start_hour * 60;
    let grid_max_end = ((end_hour + 1) * 60).min(23 * 60 + 59);
    let min_end = event_start
        .minutes_since_midnight()
        .saturating_add(MIN_EVENT_DURATION_MINUTES)
        .min(23 * 60 + 59);
    let max_end = grid_max_end.max(min_end);

    let rel_y = mouse_y - grid.y;
    let raw_end = f32::from(grid_min_start) + (rel_y / hour_h) * 60.0;
    let snapped_end = snap_minutes(raw_end, SNAP_MINUTES).clamp(min_end, max_end);
    Some(CivilTime::from_minutes(snapped_end))
}

/// Converts a window-relative `mouse_y` inside a timed grid into a 15-minute-snapped `CivilTime`.
pub fn time_for_grid_y(
    grid: LayoutRect,
    start_hour: u16,
    end_hour: u16,
    mouse_y: f32,
) -> Option<CivilTime> {
    if !grid.is_valid() || end_hour < start_hour || !mouse_y.is_finite() {
        return None;
    }
    let total_hours = u32::from(end_hour - start_hour + 1);
    let hour_h = grid.height / (total_hours as f32);
    if !hour_h.is_finite() || hour_h <= 0.0 {
        return None;
    }
    let grid_min_start = start_hour * 60;
    let grid_max_end = ((end_hour + 1) * 60).min(23 * 60 + 59);
    let rel_y = mouse_y - grid.y;
    let raw_min = f32::from(grid_min_start) + (rel_y / hour_h) * 60.0;
    let snapped = snap_minutes(raw_min, SNAP_MINUTES).clamp(grid_min_start, grid_max_end);
    Some(CivilTime::from_minutes(snapped))
}

/// Computes the snapped `(start_time, end_time)` range while holding the mouse down and sliding
/// either downward or upward from `anchor_time` in a timed day column (enforcing a 15-min floor).
pub fn compute_timed_create_range(
    grid: LayoutRect,
    start_hour: u16,
    end_hour: u16,
    anchor_time: CivilTime,
    mouse_y: f32,
) -> Option<(CivilTime, CivilTime)> {
    let cur = time_for_grid_y(grid, start_hour, end_hour, mouse_y)?;
    let anchor_m = anchor_time.minutes_since_midnight();
    let cur_m = cur.minutes_since_midnight();
    let max_m = ((end_hour + 1) * 60).min(23 * 60 + 59);
    let (start_m, end_m) = if cur_m >= anchor_m {
        let e = cur_m
            .max(anchor_m.saturating_add(MIN_EVENT_DURATION_MINUTES))
            .min(max_m);
        let s = anchor_m.min(e.saturating_sub(MIN_EVENT_DURATION_MINUTES));
        (s, e)
    } else {
        let s = cur_m;
        let e = anchor_m
            .max(s.saturating_add(MIN_EVENT_DURATION_MINUTES))
            .min(max_m);
        (s, e)
    };
    Some((CivilTime::from_minutes(start_m), CivilTime::from_minutes(end_m)))
}

/// Computes the target start date while dragging an all-day event horizontally across the Week strip.
pub fn compute_allday_move_target(
    strip: LayoutRect,
    num_cols: usize,
    first_date: CivilDate,
    grab_col_offset: i64,
    mouse_x: f32,
) -> Option<CivilDate> {
    let col = column_for_x(strip, num_cols, mouse_x)?;
    Some(first_date.add_days((col as i64).saturating_sub(grab_col_offset)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_minutes_rounds_to_15_min_increments_and_handles_nan() {
        assert_eq!(snap_minutes(9.0 * 60.0 + 7.0, 15), 9 * 60);
        assert_eq!(snap_minutes(9.0 * 60.0 + 8.0, 15), 9 * 60 + 15);
        assert_eq!(snap_minutes(-30.0, 15), 0);
        assert_eq!(snap_minutes(25.0 * 60.0, 15), 23 * 60 + 59);
        assert_eq!(snap_minutes(f32::NAN, 15), 0);
    }

    #[test]
    fn drag_threshold_distinguishes_click_from_drag() {
        assert!(!drag_exceeds_threshold(100.0, 100.0, 103.0, 103.0));
        assert!(drag_exceeds_threshold(100.0, 100.0, 105.0, 100.0));
        assert!(!drag_exceeds_threshold(f32::NAN, 0.0, 20.0, 20.0));
    }

    #[test]
    fn compute_timed_move_target_maps_week_columns_and_preserves_grab_offset() {
        // 7 columns x 11 hours (08:00..19:00), 40px/hour -> height = 440px
        let grid = LayoutRect {
            x: 100.0,
            y: 200.0,
            width: 700.0,
            height: 440.0,
        };
        let mon = CivilDate::new(2026, 12, 28).unwrap();
        // Dragging a 90-min event grabbed 20px below its top edge into column 3 (Thu) at 10:30:
        // 10:30 is 2.5 hours after 08:00 -> top = 200 + 2.5 * 40 = 300; mouse_y = 300 + 20 = 320.
        let (date, st, et) = compute_timed_move_target(
            grid,
            7,
            mon,
            GRID_START_HOUR,
            GRID_END_HOUR,
            20.0,
            90,
            450.0, // col 3 (x in 400..500)
            320.0,
        )
        .expect("valid move target");
        assert_eq!(date, CivilDate::new(2026, 12, 31).unwrap());
        assert_eq!(st, CivilTime { hour: 10, minute: 30 });
        assert_eq!(et, CivilTime { hour: 12, minute: 0 });
    }

    #[test]
    fn compute_timed_create_range_handles_downward_upward_and_clamping() {
        let grid = LayoutRect {
            x: 100.0,
            y: 200.0,
            width: 700.0,
            height: 440.0, // 11 hours (08:00..19:00) -> 40px/hour
        };
        let anchor = CivilTime { hour: 11, minute: 0 };

        // Dragging downward to 12:30 (4.5h after 08:00 -> y = 200 + 180 = 380)
        let (s_down, e_down) =
            compute_timed_create_range(grid, GRID_START_HOUR, GRID_END_HOUR, anchor, 380.0)
                .unwrap();
        assert_eq!(s_down, CivilTime { hour: 11, minute: 0 });
        assert_eq!(e_down, CivilTime { hour: 12, minute: 30 });

        // Dragging upward to 09:45 (1.75h after 08:00 -> y = 200 + 70 = 270)
        let (s_up, e_up) =
            compute_timed_create_range(grid, GRID_START_HOUR, GRID_END_HOUR, anchor, 270.0)
                .unwrap();
        assert_eq!(s_up, CivilTime { hour: 9, minute: 45 });
        assert_eq!(e_up, CivilTime { hour: 11, minute: 0 });

        // Zero movement still yields minimum 15-min duration
        let (s_min, e_min) =
            compute_timed_create_range(grid, GRID_START_HOUR, GRID_END_HOUR, anchor, 320.0)
                .unwrap();
        assert_eq!(s_min, CivilTime { hour: 11, minute: 0 });
        assert_eq!(e_min, CivilTime { hour: 11, minute: 15 });
    }

    #[test]
    fn compute_timed_move_target_clamps_to_grid_bounds() {
        let grid = LayoutRect {
            x: 0.0,
            y: 100.0,
            width: 700.0,
            height: 440.0,
        };
        let mon = CivilDate::new(2026, 12, 28).unwrap();
        // Dragging far above top clamps to 08:00
        let (d_top, st_top, et_top) =
            compute_timed_move_target(grid, 7, mon, 8, 18, 0.0, 60, -50.0, 0.0).unwrap();
        assert_eq!(d_top, mon);
        assert_eq!(st_top, CivilTime { hour: 8, minute: 0 });
        assert_eq!(et_top, CivilTime { hour: 9, minute: 0 });

        // Dragging far below bottom clamps so 60-min event ends at 19:00 (18:00..19:00)
        let (d_bot, st_bot, et_bot) =
            compute_timed_move_target(grid, 7, mon, 8, 18, 0.0, 60, 900.0, 900.0).unwrap();
        assert_eq!(d_bot, mon.add_days(6));
        assert_eq!(st_bot, CivilTime { hour: 18, minute: 0 });
        assert_eq!(et_bot, CivilTime { hour: 19, minute: 0 });
    }

    #[test]
    fn compute_timed_resize_target_snaps_and_enforces_15_min_minimum() {
        let grid = LayoutRect {
            x: 100.0,
            y: 200.0,
            width: 700.0,
            height: 440.0, // 40px per hour from 08:00 to 19:00
        };
        let start = CivilTime { hour: 10, minute: 0 };
        // 11:45 = 3.75h after 08:00 -> y = 200 + 150 = 350
        let resized = compute_timed_resize_target(grid, 8, 18, start, 350.0).unwrap();
        assert_eq!(resized, CivilTime { hour: 11, minute: 45 });

        // Dragging above start clamps to 10:15
        let floor = compute_timed_resize_target(grid, 8, 18, start, 210.0).unwrap();
        assert_eq!(floor, CivilTime { hour: 10, minute: 15 });
    }

    #[test]
    fn compute_allday_and_month_grid_targets_work_accurately() {
        let strip = LayoutRect {
            x: 50.0,
            y: 80.0,
            width: 700.0,
            height: 26.0,
        };
        let mon = CivilDate::new(2026, 12, 28).unwrap();
        // Grabbed column 2 of a banner starting on col 1 (grab_col_offset = 1), dragged to col 5 -> starts on col 4 (Fri)
        let target = compute_allday_move_target(strip, 7, mon, 1, 50.0 + 550.0).unwrap();
        assert_eq!(target, mon.add_days(4));

        let month_rect = LayoutRect {
            x: 200.0,
            y: 100.0,
            width: 700.0,
            height: 600.0,
        };
        assert_eq!(grid_42_cell_for_point(month_rect, 250.0, 150.0), Some(0));
        assert_eq!(grid_42_cell_for_point(month_rect, 850.0, 650.0), Some(41));
        assert_eq!(grid_42_cell_for_point(month_rect, 199.0, 150.0), None);
    }

    #[test]
    fn layout_overlapping_events_assigns_side_by_side_columns() {
        // Event 0: 09:00..10:30, Event 1: 10:00..11:00 (overlaps 0), Event 2: 14:00..15:00 (solo)
        let slots = layout_overlapping_events(&[
            (9 * 60, 10 * 60 + 30),
            (10 * 60, 11 * 60),
            (14 * 60, 15 * 60),
        ]);
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0], EventSlot { col: 0, total_cols: 2 });
        assert_eq!(slots[1], EventSlot { col: 1, total_cols: 2 });
        assert_eq!(slots[2], EventSlot { col: 0, total_cols: 1 });
    }

    #[test]
    fn scroll_hour_for_time_keeps_visible_hours_and_scrolls_for_early_or_late_events() {
        // Visible 08:00..18:59 (11 hours)
        assert_eq!(scroll_hour_for_time(8, 10, 11), 8);
        assert_eq!(scroll_hour_for_time(8, 6, 11), 6);
        assert_eq!(scroll_hour_for_time(8, 21, 11), 11);
        assert_eq!(scroll_hour_for_time(8, 23, 11), 13);
    }
}
