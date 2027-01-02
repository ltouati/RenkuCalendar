// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native BeOS-style GPUI UI for **Calendar** (`apps/Calendar`):
//! 3-pane layout (mini-calendar + Google/iCloud/CalDAV/Local sidebar,
//! Day/Week/Month/Year views, right event inspector with linked task),
//! native Haiku menu bar, right-click context menu, Add Account modal,
//! and New/Edit Event modal.

use crate::drag::{
    EventSlot, GRID_START_HOUR, GRID_VISIBLE_HOURS, LayoutRect, compute_allday_move_target,
    compute_timed_create_range, compute_timed_move_target, compute_timed_resize_target,
    drag_exceeds_threshold, grid_42_cell_for_point, layout_overlapping_events,
    scroll_hour_for_time, time_for_grid_y,
};
use crate::history::{HistoryEntry, UndoStack};
use crate::icons::{CalIcon, cal_icon_image};
use crate::picker::{
    apply_picked_end_time, apply_picked_start_time, format_duration_compact_dates,
    step_picker_month, step_time_minutes,
};
use gpui::prelude::FluentBuilder;
use gpui::{
    ClipboardItem, Context, CursorStyle, FocusHandle, Focusable, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, ParentElement, Render,
    ScrollDelta, ScrollEvent, ScrollHandle, StatefulInteractiveElement, Styled, Window, canvas,
    deferred, div, img, px, relative, rgb, rgba,
};
use renku_calendar_core::datetime::{CivilDate, CivilDateTime, CivilTime, now_unix_secs};
use renku_calendar_core::fs_util::{read_regular_text_bounded, sanitize_display_text};
use renku_calendar_core::google_calendar::{
    self, GoogleOAuthConfig, run_async, tokens_path_in_dir,
};
use renku_calendar_core::icloud_calendar::{
    IcloudCredentials, icloud_config_path_in_dir, load_icloud_credentials, save_icloud_credentials,
};
use renku_calendar_core::i18n::Catalog;
use renku_calendar_core::ics::parse_ics;
use renku_calendar_core::model::{
    AccountCredential, AccountProvider, AttendeeStatus, COLOR_BLUE, CalendarAccount, CalendarEvent,
    CalendarWorkspace, EventAttendee, EventEditError, PALETTE_COLORS, TaskItem,
    deduplicate_attendees, default_data_dir, validate_attendee_email,
};
use renku_calendar_core::offline_queue::{
    OfflineOpKind, OfflineQueue, enqueue_offline_op, flush_offline_queue,
};
use renku_calendar_core::rrule::{Frequency, RecurrenceRule};
use renku_calendar_core::secret::{SecretString, random_uuid_v4};
use renku_calendar_core::store::CalendarStore;
use renku_calendar_core::sync::{
    ParsedUrl, apply_remote_outcome, merge_synced_workspace_preserving, sync_account_with_store,
    sync_event_delete, sync_event_move, sync_event_rsvp, sync_event_upsert,
};
use renku_calendar_core::tz::{
    COMMON_TIMEZONES, convert_tz, now_civil_local, system_tzid, today_local,
};
use renku_calendar_core::ui_common::{
    E2eAction, lerp_rgb, parse_e2e_actions, soft_tint_rgb, write_e2e_marker,
};
use renku_kit::{
    CaretBlinkState, HaikuTheme, MenuBarState, MenuItem, TopMenu, drain_evicted_aa_images,
    renku_menu_bar_backdrop, renku_menu_bar_interactive, renku_popup_menu_items,
};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

fn caret_bar(height_px: f32, color: u32, visible: bool) -> gpui::Div {
    div()
        .w(px(1.5))
        .h(px(height_px))
        .flex_shrink_0()
        .when(visible, |el| el.bg(rgb(color)))
}

#[allow(clippy::too_many_arguments)]
fn render_text_with_caret(
    val: String,
    placeholder: Option<String>,
    focused: bool,
    caret_visible: bool,
    font_sz: f32,
    fg: u32,
    muted: u32,
    caret_color: u32,
) -> gpui::Div {
    let caret_h = (font_sz * 1.15).round().max(11.0);
    let mut row = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .flex()
        .items_center()
        .text_size(px(font_sz));
    if val.is_empty() {
        if focused {
            row = row.child(caret_bar(caret_h, caret_color, caret_visible));
        }
        if let Some(ph) = placeholder {
            row = row.child(div().text_color(rgb(muted)).child(ph));
        }
    } else {
        row = row.child(div().text_color(rgb(fg)).child(val));
        if focused {
            row = row.child(caret_bar(caret_h, caret_color, caret_visible));
        }
    }
    row
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalendarViewMode {
    Day,
    #[default]
    Week,
    Month,
    Year,
}

pub type OpenPathsPoller = Rc<dyn Fn() -> Vec<PathBuf>>;

#[derive(Default)]
pub struct CalendarLaunchConfig {
    pub data_dir: Option<PathBuf>,
    pub e2e_actions_path: Option<PathBuf>,
    pub initial_date: Option<CivilDate>,
    pub initial_view: CalendarViewMode,
    pub demo_mode: bool,
    pub initial_ics_files: Vec<PathBuf>,
    pub open_paths_poller: Option<OpenPathsPoller>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalCmd {
    NewEvent,
    EditSelected,
    DeleteSelected,
    Undo,
    Redo,
    CopyTitle,
    CopyDetails,
    ViewDay,
    ViewWeek,
    ViewMonth,
    ViewYear,
    ToggleShowTasks,
    GoToday,
    GoPrev,
    GoNext,
    FocusSearch,
    NewLocalCalendar,
    OpenAddAccount,
    OpenManageAccounts,
    SyncAll,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    Search,
    EvTitle,
    EvDate,
    EvEndDate,
    EvStart,
    EvEnd,
    EvLocation,
    EvNotes,
    EvAttendee,
    AccName,
    AccUrl,
    AccUser,
    AccSecret,
    AccOAuthClientId,
    AccOAuthClientSecret,
    CalName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveModal {
    None,
    EditEvent {
        editing_uid: Option<String>,
        single_occurrence: Option<CivilDate>,
    },
    RecurringEditChoice {
        uid: String,
        title: String,
        occurrence_date: CivilDate,
    },
    ConfirmDelete {
        uid: String,
        title: String,
        occurrence_date: Option<CivilDate>,
        is_recurring: bool,
    },
    AddAccount,
    ManageAccounts,
    ConfirmRemoveAccount {
        account_id: String,
        name: String,
    },
    EditLocalCalendar {
        editing_id: Option<String>,
    },
    ConfirmDeleteCalendar {
        calendar_id: String,
        name: String,
    },
    ImportIcs {
        file_name: String,
        events: Vec<CalendarEvent>,
        tasks: Vec<TaskItem>,
        target_calendar_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventPicker {
    None,
    Date,
    EndDate,
    StartTime,
    EndTime,
    Timezone,
}

#[derive(Debug, Clone, Default)]
struct EventDraft {
    title: String,
    date_str: String,
    end_date_str: String,
    start_str: String,
    end_str: String,
    all_day: bool,
    calendar_id: String,
    location: String,
    notes: String,
    repeat: Option<Frequency>,
    alert_minutes: Option<u32>,
    tzid: Option<String>,
    attendees: Vec<EventAttendee>,
    attendee_input: String,
    attendee_error: Option<String>,
}

const RSVP_GREEN: u32 = 0x2EA056;
const RSVP_AMBER_BTN: u32 = 0xB87300;
const RSVP_AMBER_TEXT_LIGHT: u32 = 0xA86400;
const RSVP_AMBER_TEXT_DARK: u32 = 0xF2B84B;
const RSVP_AMBER_BAR: u32 = 0xE6A117;
const RSVP_RED: u32 = 0xDC4C46;

struct RsvpGridStyle {
    fill: u32,
    bar_color: u32,
    border_color: u32,
    strong_border: bool,
    title_color: u32,
    strike: bool,
    badge: Option<AttendeeStatus>,
}

fn rsvp_grid_style(
    rsvp: Option<AttendeeStatus>,
    cal_color: u32,
    bg_canvas: u32,
    fg: u32,
    muted: u32,
    dark: bool,
    is_dragging: bool,
) -> RsvpGridStyle {
    match rsvp {
        Some(AttendeeStatus::Tentative) => RsvpGridStyle {
            fill: if is_dragging {
                lerp_rgb(bg_canvas, RSVP_AMBER_BAR, if dark { 0.10 } else { 0.06 })
            } else {
                lerp_rgb(bg_canvas, RSVP_AMBER_BAR, if dark { 0.22 } else { 0.14 })
            },
            bar_color: if is_dragging {
                lerp_rgb(RSVP_AMBER_BAR, bg_canvas, 0.55)
            } else {
                RSVP_AMBER_BAR
            },
            border_color: lerp_rgb(RSVP_AMBER_BAR, bg_canvas, if dark { 0.35 } else { 0.42 }),
            strong_border: false,
            title_color: if is_dragging { muted } else { fg },
            strike: false,
            badge: Some(AttendeeStatus::Tentative),
        },
        Some(AttendeeStatus::Declined) => RsvpGridStyle {
            fill: bg_canvas,
            bar_color: lerp_rgb(muted, bg_canvas, if dark { 0.35 } else { 0.45 }),
            border_color: lerp_rgb(muted, bg_canvas, if dark { 0.45 } else { 0.55 }),
            strong_border: false,
            title_color: muted,
            strike: true,
            badge: Some(AttendeeStatus::Declined),
        },
        Some(AttendeeStatus::NeedsAction) => RsvpGridStyle {
            fill: bg_canvas,
            bar_color: if is_dragging {
                lerp_rgb(cal_color, bg_canvas, 0.55)
            } else {
                cal_color
            },
            border_color: cal_color,
            strong_border: true,
            title_color: if is_dragging { muted } else { fg },
            strike: false,
            badge: Some(AttendeeStatus::NeedsAction),
        },
        None | Some(AttendeeStatus::Accepted) => RsvpGridStyle {
            fill: if is_dragging {
                lerp_rgb(bg_canvas, cal_color, if dark { 0.09 } else { 0.06 })
            } else {
                soft_tint_rgb(cal_color, bg_canvas, dark)
            },
            bar_color: if is_dragging {
                lerp_rgb(cal_color, bg_canvas, 0.55)
            } else {
                cal_color
            },
            border_color: lerp_rgb(cal_color, bg_canvas, 0.55),
            strong_border: false,
            title_color: if is_dragging { muted } else { fg },
            strike: false,
            badge: None,
        },
    }
}

fn rsvp_grid_badge(
    badge: Option<AttendeeStatus>,
    cal_color: u32,
    bg_canvas: u32,
    dark: bool,
    xs_sz: f32,
    top_align: bool,
    s: &impl Fn(f32) -> f32,
) -> Option<gpui::Div> {
    let status = badge?;
    let sz = s(13.0);
    let top_nudge = if top_align { px(1.5) } else { px(0.0) };
    match status {
        AttendeeStatus::Tentative => Some(
            div()
                .mt(top_nudge)
                .w(px(sz))
                .h(px(sz))
                .flex_shrink_0()
                .rounded(px(3.5))
                .bg(rgb(RSVP_AMBER_BAR))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px((xs_sz * 0.84).round()))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(0xFFFFFF))
                .child("?"),
        ),
        AttendeeStatus::Declined => Some(
            div()
                .mt(top_nudge)
                .w(px(sz))
                .h(px(sz))
                .flex_shrink_0()
                .rounded(px(3.5))
                .bg(rgb(soft_tint_rgb(RSVP_RED, bg_canvas, dark)))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(cal_icon_image(CalIcon::Close, s(8.0) as u32, RSVP_RED))
                        .w(px(s(8.0)))
                        .h(px(s(8.0))),
                ),
        ),
        AttendeeStatus::NeedsAction => Some(
            div()
                .mt(top_nudge)
                .w(px(sz))
                .h(px(sz))
                .flex_shrink_0()
                .rounded(px(3.5))
                .bg(rgb(soft_tint_rgb(cal_color, bg_canvas, dark)))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px((xs_sz * 0.84).round()))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(cal_color))
                .child("?"),
        ),
        AttendeeStatus::Accepted => None,
    }
}

#[derive(Debug, Clone)]
struct AccountDraft {
    reconnecting_account_id: Option<String>,
    provider: AccountProvider,
    display_name: String,
    server_url: String,
    username: String,
    secret: SecretString,
    show_advanced_oauth: bool,
    oauth_client_id: String,
    oauth_client_secret: SecretString,
    sync_tasks: bool,
}

impl Default for AccountDraft {
    fn default() -> Self {
        Self {
            reconnecting_account_id: None,
            provider: AccountProvider::CalDav,
            display_name: String::new(),
            server_url: "https://".to_string(),
            username: String::new(),
            secret: SecretString::default(),
            show_advanced_oauth: false,
            oauth_client_id: String::new(),
            oauth_client_secret: SecretString::default(),
            sync_tasks: true,
        }
    }
}

struct ContextMenuPopup {
    x: f32,
    y: f32,
    event_uid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    MoveTimed,
    ResizeEnd,
    CreateTimed,
    MoveAllDay,
    MoveMonthDay,
}

#[derive(Debug, Clone)]
struct EventDragState {
    event_uid: String,
    kind: DragKind,
    origin_date: CivilDate,
    orig_start_time: CivilTime,
    orig_end_time: CivilTime,
    duration_minutes: u16,
    span_days: u32,
    start_mouse_x: f32,
    start_mouse_y: f32,
    grab_offset_y: f32,
    grab_col_offset: i64,
    activated: bool,
    target_date: CivilDate,
    target_start_time: CivilTime,
    target_end_time: CivilTime,
    over_mini_cal: bool,
}

fn bounds_tracker(slot: Rc<Cell<LayoutRect>>) -> impl IntoElement {
    canvas(
        move |bounds, _w, _cx| {
            let x: f32 = bounds.origin.x.into();
            let y: f32 = bounds.origin.y.into();
            let width: f32 = bounds.size.width.into();
            let height: f32 = bounds.size.height.into();
            slot.set(LayoutRect {
                x,
                y,
                width,
                height,
            });
        },
        |_bounds, (), _w, _cx| {},
    )
    .absolute()
    .inset_0()
}

pub struct CalendarView {
    theme: HaikuTheme,
    catalog: Catalog,
    focus_handle: FocusHandle,
    menu_state: MenuBarState,
    menu_commands: Vec<Vec<Option<CalCmd>>>,
    demo_mode: bool,
    store: CalendarStore,
    workspace: CalendarWorkspace,
    today: CivilDate,
    focus_date: CivilDate,
    mini_month_year: i32,
    mini_month: u8,
    view_mode: CalendarViewMode,
    search_query: String,
    search_dropdown_open: bool,
    grid_scroll_hour: u16,
    selected_event_uid: Option<String>,
    selected_occurrence_date: Option<CivilDate>,
    show_tasks_on_grid: bool,
    undo_stack: UndoStack,
    pending_offline_ops: usize,
    last_disk_stamp: u64,
    last_focus_sync: Option<Instant>,
    active_field: ActiveField,
    caret_blink: CaretBlinkState,
    modal: ActiveModal,
    event_picker: EventPicker,
    picker_year: i32,
    picker_month: u8,
    event_draft: EventDraft,
    account_draft: AccountDraft,
    cal_draft_name: String,
    cal_draft_color: u32,
    context_menu: Option<ContextMenuPopup>,
    cal_context_menu: Option<(f32, f32, String)>,
    event_drag: Option<EventDragState>,
    week_grid_rect: Rc<Cell<LayoutRect>>,
    week_allday_rect: Rc<Cell<LayoutRect>>,
    day_grid_rect: Rc<Cell<LayoutRect>>,
    month_grid_rect: Rc<Cell<LayoutRect>>,
    mini_grid_rect: Rc<Cell<LayoutRect>>,
    sidebar_cal_scroll: ScrollHandle,
    inspector_scroll: ScrollHandle,
    modal_scroll: ScrollHandle,
    pending_ics_queue: Vec<PathBuf>,
    modified_uids_since_sync: std::collections::HashSet<String>,
    syncing: bool,
    google_auth_in_progress: bool,
    toast_msg: Option<(String, Instant)>,
    toast_expiry_scheduled: Option<Instant>,
}

impl CalendarView {
    pub fn new(
        theme: HaikuTheme,
        catalog: Catalog,
        config: CalendarLaunchConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let today = config.initial_date.unwrap_or_else(today_local);
        let data_dir = config.data_dir.unwrap_or_else(default_data_dir);
        let store = CalendarStore::new(data_dir);
        let workspace = if config.demo_mode {
            CalendarWorkspace::build_demo_workspace(today)
        } else {
            store
                .load_workspace()
                .unwrap_or_else(|_| CalendarWorkspace::new_default())
        };

        let selected_event_uid = if config.demo_mode {
            Some("demo-ev-kickoff".to_string())
        } else {
            workspace.events.first().map(|e| e.uid.clone())
        };

        let pending_offline_ops = if config.demo_mode {
            0
        } else {
            OfflineQueue::load_from_dir(store.root()).pending_count()
        };
        let last_disk_stamp = if config.demo_mode {
            0
        } else {
            store.workspace_stamp()
        };
        let selected_occurrence_date = selected_event_uid
            .as_deref()
            .and_then(|u| workspace.event_by_uid(u))
            .map(|e| e.start_date);

        let mut view = Self {
            theme,
            catalog,
            focus_handle,
            menu_state: MenuBarState::new(Vec::new()),
            menu_commands: Vec::new(),
            demo_mode: config.demo_mode,
            store,
            workspace,
            today,
            focus_date: today,
            mini_month_year: today.year,
            mini_month: today.month,
            view_mode: config.initial_view,
            search_query: String::new(),
            search_dropdown_open: false,
            grid_scroll_hour: GRID_START_HOUR,
            selected_event_uid,
            selected_occurrence_date,
            show_tasks_on_grid: true,
            undo_stack: UndoStack::default(),
            pending_offline_ops,
            last_disk_stamp,
            last_focus_sync: None,
            active_field: ActiveField::None,
            caret_blink: CaretBlinkState::new(),
            modal: ActiveModal::None,
            event_picker: EventPicker::None,
            picker_year: today.year,
            picker_month: today.month,
            event_draft: EventDraft::default(),
            account_draft: AccountDraft::default(),
            cal_draft_name: String::new(),
            cal_draft_color: COLOR_BLUE,
            context_menu: None,
            cal_context_menu: None,
            event_drag: None,
            week_grid_rect: Rc::new(Cell::new(LayoutRect::default())),
            week_allday_rect: Rc::new(Cell::new(LayoutRect::default())),
            day_grid_rect: Rc::new(Cell::new(LayoutRect::default())),
            month_grid_rect: Rc::new(Cell::new(LayoutRect::default())),
            mini_grid_rect: Rc::new(Cell::new(LayoutRect::default())),
            sidebar_cal_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
            modal_scroll: ScrollHandle::new(),
            pending_ics_queue: Vec::new(),
            modified_uids_since_sync: std::collections::HashSet::new(),
            syncing: false,
            google_auth_in_progress: false,
            toast_msg: None,
            toast_expiry_scheduled: None,
        };
        view.rebuild_menus();

        if !config.initial_ics_files.is_empty() {
            let mut it = config.initial_ics_files.into_iter();
            if let Some(first_ics) = it.next() {
                view.pending_ics_queue.extend(it);
                view.open_ics_import_preview(&first_ics, cx);
            }
        }

        if let Some(poller) = config.open_paths_poller {
            cx.spawn(async move |this, cx| {
                // Fallback poller with adaptive exponential backoff (500ms -> 5s)
                // when event-driven `on_open_urls` is not wired.
                let mut delay_ms = 500u64;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(delay_ms))
                        .await;
                    let paths = poller();
                    let found_ics = paths.iter().any(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("ics"))
                    });
                    if found_ics {
                        delay_ms = 500;
                        if this
                            .update(cx, |v, cx| v.handle_open_ics_paths(paths, cx))
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        delay_ms = (delay_ms * 2).min(5_000);
                    }
                }
            })
            .detach();
        }

        let has_e2e = config.e2e_actions_path.is_some();
        // Strictly opt-in E2E action runner
        if let Some(script_path) = config.e2e_actions_path
            && let Ok(script) = read_regular_text_bounded(&script_path, 16 * 1024)
        {
            let steps = parse_e2e_actions(&script);
            cx.spawn(async move |this, cx| {
                for step in steps {
                    match step {
                        E2eAction::SleepMs(ms) => {
                            cx.background_executor()
                                .timer(Duration::from_millis(ms))
                                .await;
                        }
                        other => {
                            if this
                                .update(cx, |v, cx| v.run_e2e_action(other, cx))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            })
            .detach();
        }

        // Background reminder checker (fires Haiku `notify` alerts & in-app toast every 30s)
        if !config.demo_mode && !has_e2e && !cfg!(test) {
            let rem_dir = view.store.root().to_path_buf();
            cx.spawn(async move |this, cx| {
                loop {
                    let fired = renku_calendar_core::reminders::check_and_fire_reminders(
                        &rem_dir,
                        now_civil_local(),
                        false,
                    )
                    .unwrap_or_default();
                    if let Some(first) = fired.first() {
                        let banner = format!("{} — {}", first.title, first.body);
                        let keep = this
                            .update(cx, |v, cx| {
                                v.show_toast(banner);
                                cx.notify();
                            })
                            .is_ok();
                        if !keep {
                            break;
                        }
                    }
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                }
            })
            .detach();

            // Automatic background incremental sync: quiet refresh 2s after launch, then every
            // 30s (incremental syncToken / getctag makes unchanged polls <1 KB / ~150 ms).
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                loop {
                    let keep = this
                        .update(cx, |v, cx| v.trigger_sync_all_inner(true, cx))
                        .is_ok();
                    if !keep {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                }
            })
            .detach();

            // Sync on window focus (10s debounce) so edits from another device show up right away
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    let now = Instant::now();
                    let due = this
                        .last_focus_sync
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10));
                    if due {
                        this.last_focus_sync = Some(now);
                        this.trigger_sync_all_inner(true, cx);
                    }
                }
            })
            .detach();

            // External disk hot-reload: pick up updates written by renku-remindersd or Tasks
            let watch_dir = view.store.root().to_path_buf();
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(10))
                        .await;
                    let stamp = CalendarStore::new(watch_dir.clone()).workspace_stamp();
                    let keep = this
                        .update(cx, |v, cx| {
                            if stamp != 0
                                && stamp != v.last_disk_stamp
                                && !v.syncing
                                && v.modal == ActiveModal::None
                                && let Ok(reloaded) = v.store.load_workspace()
                            {
                                v.workspace = reloaded;
                                v.undo_stack.clear();
                                v.last_disk_stamp = stamp;
                                v.pending_offline_ops =
                                    OfflineQueue::load_from_dir(v.store.root()).pending_count();
                                if v.selected_event_uid
                                    .as_deref()
                                    .is_none_or(|u| v.workspace.event_by_uid(u).is_none())
                                {
                                    v.selected_event_uid =
                                        v.workspace.first_visible_event_uid();
                                }
                                v.rebuild_menus();
                                cx.notify();
                            }
                        })
                        .is_ok();
                    if !keep {
                        break;
                    }
                }
            })
            .detach();
        }

        view
    }

    fn tr<'a>(&'a self, key: &'a str) -> &'a str {
        self.catalog.tr(key)
    }

    fn tr_fmt(&self, key: &str, reps: &[(&str, &str)]) -> String {
        self.catalog.tr_fmt(key, reps)
    }

    fn is_dark(&self) -> bool {
        let bg = self.theme.panel_bg;
        let lum =
            (((bg >> 16) & 0xff) * 299 + ((bg >> 8) & 0xff) * 587 + (bg & 0xff) * 114) / 1000;
        lum < 128
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast_msg = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn persist_if_writable(&mut self) {
        if self.demo_mode {
            return;
        }
        if let Err(e) = self.store.save_calendar_domain(&self.workspace) {
            self.show_toast(e);
        } else {
            self.last_disk_stamp = self.store.workspace_stamp();
        }
    }

    fn persist_tasks_if_writable(&mut self) {
        if self.demo_mode {
            return;
        }
        if let Err(e) = self.store.save_tasks_domain(&self.workspace) {
            self.show_toast(e);
        } else {
            self.last_disk_stamp = self.store.workspace_stamp();
        }
    }

    fn selected_event(&self) -> Option<&CalendarEvent> {
        let uid = self.selected_event_uid.as_deref()?;
        self.workspace.event_by_uid(uid)
    }

    fn rebuild_menus(&mut self) {
        let has_sel = self.selected_event().is_some();
        let can_edit = self
            .selected_event_uid
            .as_deref()
            .is_some_and(|uid| has_sel && !self.workspace.is_event_read_only(uid));
        type MenuGroup = (String, Vec<(MenuItem, Option<CalCmd>)>);
        let groups: Vec<MenuGroup> = vec![
            (
                self.tr("File").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("New Event")).with_shortcut("Alt+N"),
                        Some(CalCmd::NewEvent),
                    ),
                    (
                        MenuItem::action(self.tr("New Local Calendar…")),
                        Some(CalCmd::NewLocalCalendar),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Quit")).with_shortcut("Alt+Q"),
                        Some(CalCmd::Quit),
                    ),
                ],
            ),
            (
                self.tr("Edit").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("Undo"))
                            .with_shortcut("Alt+Z")
                            .with_enabled(self.undo_stack.can_undo()),
                        Some(CalCmd::Undo),
                    ),
                    (
                        MenuItem::action(self.tr("Redo"))
                            .with_shortcut("Alt+Shift+Z")
                            .with_enabled(self.undo_stack.can_redo()),
                        Some(CalCmd::Redo),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Edit Event"))
                            .with_shortcut("Alt+E")
                            .with_enabled(can_edit),
                        Some(CalCmd::EditSelected),
                    ),
                    (
                        MenuItem::action(self.tr("Copy Title"))
                            .with_shortcut("Alt+C")
                            .with_enabled(has_sel),
                        Some(CalCmd::CopyTitle),
                    ),
                    (
                        MenuItem::action(self.tr("Copy Details")).with_enabled(has_sel),
                        Some(CalCmd::CopyDetails),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Delete"))
                            .with_shortcut("Del")
                            .with_enabled(can_edit),
                        Some(CalCmd::DeleteSelected),
                    ),
                ],
            ),
            (
                self.tr("View").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("Day")).with_shortcut("Alt+1"),
                        Some(CalCmd::ViewDay),
                    ),
                    (
                        MenuItem::action(self.tr("Week")).with_shortcut("Alt+2"),
                        Some(CalCmd::ViewWeek),
                    ),
                    (
                        MenuItem::action(self.tr("Month")).with_shortcut("Alt+3"),
                        Some(CalCmd::ViewMonth),
                    ),
                    (
                        MenuItem::action(self.tr("Year")).with_shortcut("Alt+4"),
                        Some(CalCmd::ViewYear),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Today")).with_shortcut("Alt+T"),
                        Some(CalCmd::GoToday),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(if self.show_tasks_on_grid {
                            self.tr("Hide Tasks on Grid")
                        } else {
                            self.tr("Show Tasks on Grid")
                        }),
                        Some(CalCmd::ToggleShowTasks),
                    ),
                ],
            ),
            (
                self.tr("Calendar").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("Previous")).with_shortcut("Left"),
                        Some(CalCmd::GoPrev),
                    ),
                    (
                        MenuItem::action(self.tr("Next")).with_shortcut("Right"),
                        Some(CalCmd::GoNext),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Search events…")).with_shortcut("Alt+F"),
                        Some(CalCmd::FocusSearch),
                    ),
                ],
            ),
            (
                self.tr("Accounts").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("Add Account…")).with_shortcut("Alt+A"),
                        Some(CalCmd::OpenAddAccount),
                    ),
                    (
                        MenuItem::action(self.tr("Manage Accounts…")),
                        Some(CalCmd::OpenManageAccounts),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Sync All Now")).with_shortcut("Alt+R"),
                        Some(CalCmd::SyncAll),
                    ),
                ],
            ),
        ];

        let mut menus = Vec::with_capacity(groups.len());
        let mut cmds = Vec::with_capacity(groups.len());
        for (title, pairs) in groups {
            let (items, c): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
            menus.push(TopMenu::new(title, items));
            cmds.push(c);
        }
        let prev_open = self.menu_state.open_menu;
        self.menu_state = MenuBarState::new(menus);
        self.menu_state.open_menu = prev_open;
        self.menu_commands = cmds;
    }

    pub fn handle_open_ics_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let ics_paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("ics"))
            })
            .collect();
        for p in ics_paths {
            if self.modal == ActiveModal::None {
                self.open_ics_import_preview(&p, cx);
            } else if !self.pending_ics_queue.contains(&p) && self.pending_ics_queue.len() < 16 {
                self.pending_ics_queue.push(p);
            }
        }
    }

    fn set_active_field(&mut self, field: ActiveField) {
        self.active_field = field;
        if field == ActiveField::None {
            self.caret_blink.disarm();
        } else {
            self.caret_blink.reset();
        }
    }

    fn has_active_text_caret(&self) -> bool {
        match self.active_field {
            ActiveField::None => false,
            ActiveField::EvDate => self.event_picker != EventPicker::Date,
            ActiveField::EvEndDate => self.event_picker != EventPicker::EndDate,
            ActiveField::EvStart => self.event_picker != EventPicker::StartTime,
            ActiveField::EvEnd => self.event_picker != EventPicker::EndTime,
            _ => true,
        }
    }

    fn close_modal(&mut self) {
        self.account_draft.secret.clear();
        self.account_draft.oauth_client_id.clear();
        self.account_draft.oauth_client_secret.clear();
        self.account_draft.show_advanced_oauth = false;
        self.account_draft.reconnecting_account_id = None;
        self.modal = ActiveModal::None;
        self.event_picker = EventPicker::None;
        self.set_active_field(ActiveField::None);
    }

    fn drain_pending_ics_if_idle(&mut self, cx: &mut Context<Self>) {
        if self.modal == ActiveModal::None
            && let Some(next_ics) = self.pending_ics_queue.first().cloned()
        {
            self.pending_ics_queue.remove(0);
            self.open_ics_import_preview(&next_ics, cx);
        }
    }

    fn friendly_sync_error(&self, raw: &str) -> String {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("401")
            || lower.contains("403")
            || lower.contains("unauthorized")
            || lower.contains("refresh_token")
            || lower.contains("csrf")
            || lower.contains("oauth denied")
        {
            return self.tr("Sign-in expired — click Reconnect.").to_string();
        }
        if lower.contains("locked") || lower.contains("vault") {
            return self
                .tr("Passwords vault is locked. Unlock Passwords to remove credentials.")
                .to_string();
        }
        if lower.contains("dns")
            || lower.contains("connect")
            || lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("network")
            || lower.contains("unreachable")
        {
            return self
                .tr("Could not reach the server. Check your internet connection.")
                .to_string();
        }
        if lower.contains("url") || lower.contains("scheme") || lower.contains("authority") {
            return self.tr("Enter a valid server address (https://…).").to_string();
        }
        self.tr("Sync failed — click Reconnect or try again later.")
            .to_string()
    }

    fn open_new_event_modal(&mut self, cx: &mut Context<Self>) {
        self.open_new_event_modal_at(self.focus_date, 14, cx);
    }

    fn open_new_event_modal_at(
        &mut self,
        date: CivilDate,
        start_hour: u8,
        cx: &mut Context<Self>,
    ) {
        let sh = start_hour.min(22);
        let eh = (sh + 1).min(23);
        self.open_new_event_modal_range(
            date,
            CivilTime { hour: sh, minute: 0 },
            CivilTime { hour: eh, minute: 0 },
            cx,
        );
    }

    fn open_new_event_modal_range(
        &mut self,
        date: CivilDate,
        start: CivilTime,
        end: CivilTime,
        cx: &mut Context<Self>,
    ) {
        let cal_id = self
            .workspace
            .calendars
            .iter()
            .find(|c| !c.read_only && c.visible)
            .or_else(|| self.workspace.calendars.iter().find(|c| !c.read_only))
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "cal-personal".to_string());
        let (s_t, e_t) = if end > start {
            (start, end)
        } else {
            let em = start.minutes_since_midnight().saturating_add(15).min(23 * 60 + 59);
            (start, CivilTime::from_minutes(em))
        };
        self.event_draft = EventDraft {
            title: String::new(),
            date_str: date.to_iso(),
            end_date_str: date.to_iso(),
            start_str: s_t.to_hhmm(),
            end_str: e_t.to_hhmm(),
            all_day: false,
            calendar_id: cal_id,
            location: String::new(),
            notes: String::new(),
            repeat: None,
            alert_minutes: Some(15),
            tzid: None,
            attendees: Vec::new(),
            attendee_input: String::new(),
            attendee_error: None,
        };
        self.picker_year = date.year;
        self.picker_month = date.month;
        self.event_picker = EventPicker::None;
        self.search_dropdown_open = false;
        self.modal = ActiveModal::EditEvent {
            editing_uid: None,
            single_occurrence: None,
        };
        self.set_active_field(ActiveField::EvTitle);
        self.context_menu = None;
        self.cal_context_menu = None;
        cx.notify();
    }

    fn grid_start_hour(&self) -> u16 {
        self.grid_scroll_hour.min(24 - GRID_VISIBLE_HOURS)
    }

    fn grid_end_hour(&self) -> u16 {
        self.grid_start_hour() + GRID_VISIBLE_HOURS - 1
    }

    fn scroll_grid_by(&mut self, delta_hours: i32, cx: &mut Context<Self>) {
        let max_h = i32::from(24 - GRID_VISIBLE_HOURS);
        let next = (i32::from(self.grid_scroll_hour) + delta_hours).clamp(0, max_h) as u16;
        if next != self.grid_scroll_hour {
            self.grid_scroll_hour = next;
            cx.notify();
        }
    }

    fn jump_to_event(&mut self, uid: &str, cx: &mut Context<Self>) {
        let Some(ev) = self.workspace.event_by_uid(uid).cloned() else {
            return;
        };
        self.focus_date = ev.start_date;
        self.mini_month_year = ev.start_date.year;
        self.mini_month = ev.start_date.month;
        if !ev.all_day {
            self.grid_scroll_hour = scroll_hour_for_time(
                self.grid_scroll_hour,
                u16::from(ev.start_time.hour),
                GRID_VISIBLE_HOURS,
            );
        }
        self.selected_event_uid = Some(ev.uid);
        self.search_dropdown_open = false;
        self.set_active_field(ActiveField::None);
        self.context_menu = None;
        self.rebuild_menus();
        cx.notify();
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search_query.clear();
        self.search_dropdown_open = false;
        if self.active_field == ActiveField::Search {
            self.set_active_field(ActiveField::None);
        }
        cx.notify();
    }

    fn sync_search_selection(&mut self) {
        if self.search_query.trim().is_empty() {
            self.search_dropdown_open = false;
            return;
        }
        self.search_dropdown_open = true;
        let hits = self.workspace.search_events(&self.search_query);
        let current_matches = self
            .selected_event_uid
            .as_deref()
            .is_some_and(|uid| hits.iter().any(|e| e.uid == uid));
        if !current_matches {
            self.selected_event_uid = hits.first().map(|e| e.uid.clone());
            self.rebuild_menus();
        }
    }

    fn open_context_menu_for_event(
        &mut self,
        uid: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if !(x.is_finite() && y.is_finite()) {
            return;
        }
        self.selected_event_uid = Some(uid.clone());
        self.menu_state.close();
        self.event_drag = None;
        self.context_menu = Some(ContextMenuPopup {
            x: x.max(8.0),
            y: y.max(8.0),
            event_uid: uid,
        });
        self.rebuild_menus();
        cx.notify();
    }

    fn open_edit_event_modal(&mut self, cx: &mut Context<Self>) {
        let Some(ev) = self.selected_event().cloned() else {
            return;
        };
        if self.workspace.is_event_read_only(&ev.uid) {
            let msg = self.tr("This calendar is read-only.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        if ev.rrule.is_some() {
            let occ_date = self.selected_occurrence_date.unwrap_or(ev.start_date);
            self.context_menu = None;
            self.cal_context_menu = None;
            self.menu_state.close();
            self.event_picker = EventPicker::None;
            self.set_active_field(ActiveField::None);
            self.modal = ActiveModal::RecurringEditChoice {
                uid: ev.uid,
                title: ev.title,
                occurrence_date: occ_date,
            };
            cx.notify();
            return;
        }
        self.open_edit_event_modal_direct(ev, None, cx);
    }

    fn open_edit_event_modal_direct(
        &mut self,
        ev: CalendarEvent,
        single_occurrence: Option<CivilDate>,
        cx: &mut Context<Self>,
    ) {
        let span = ev
            .end_date
            .days_since_epoch()
            .saturating_sub(ev.start_date.days_since_epoch())
            .max(0);
        let eff_start = single_occurrence.unwrap_or(ev.start_date);
        let eff_end = eff_start.add_days(span);
        self.picker_year = eff_start.year;
        self.picker_month = eff_start.month;
        self.event_picker = EventPicker::None;
        self.event_draft = EventDraft {
            title: ev.title,
            date_str: eff_start.to_iso(),
            end_date_str: eff_end.to_iso(),
            start_str: ev.start_time.to_hhmm(),
            end_str: ev.end_time.to_hhmm(),
            all_day: ev.all_day,
            calendar_id: ev.calendar_id,
            location: ev.location,
            notes: ev.notes,
            repeat: if single_occurrence.is_some() {
                None
            } else {
                ev.rrule.map(|r| r.freq)
            },
            alert_minutes: ev.alert_minutes,
            tzid: ev.tzid,
            attendees: deduplicate_attendees(ev.attendees),
            attendee_input: String::new(),
            attendee_error: None,
        };
        self.modal = ActiveModal::EditEvent {
            editing_uid: Some(ev.uid),
            single_occurrence,
        };
        self.set_active_field(ActiveField::EvTitle);
        self.context_menu = None;
        self.cal_context_menu = None;
        cx.notify();
    }

    fn scroll_modal_to_bottom(&self) {
        self.modal_scroll
            .set_offset(gpui::point(px(0.0), px(-10_000.0)));
    }

    fn open_edit_attendees_modal(&mut self, cx: &mut Context<Self>) {
        self.open_edit_event_modal(cx);
        if matches!(self.modal, ActiveModal::EditEvent { .. }) {
            self.set_active_field(ActiveField::EvAttendee);
            self.scroll_modal_to_bottom();
            cx.notify();
        }
    }

    fn add_draft_attendees_from_input(&mut self, cx: &mut Context<Self>) -> bool {
        self.event_draft.attendee_error = None;
        let raw = self.event_draft.attendee_input.trim().to_string();
        if raw.is_empty() {
            return true;
        }
        let tokens: Vec<&str> = raw
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        if tokens.is_empty() {
            self.event_draft.attendee_input.clear();
            cx.notify();
            return true;
        }
        let self_email = self
            .workspace
            .calendar_by_id(&self.event_draft.calendar_id)
            .and_then(|c| self.workspace.account_by_id(&c.account_id))
            .map(|a| a.username.clone())
            .filter(|s| !s.is_empty());

        let mut valid_emails = Vec::new();
        for tok in &tokens {
            let Some(clean) = validate_attendee_email(tok) else {
                let msg = self.tr("Enter a valid email address.").to_string();
                self.set_active_field(ActiveField::EvAttendee);
                self.event_draft.attendee_error = Some(msg);
                self.scroll_modal_to_bottom();
                cx.notify();
                return false;
            };
            valid_emails.push(clean);
        }

        let mut added_any = false;
        let mut saw_dup = false;
        for email in valid_emails {
            if self
                .event_draft
                .attendees
                .iter()
                .any(|a| a.email.eq_ignore_ascii_case(&email))
            {
                saw_dup = true;
                continue;
            }
            if self.event_draft.attendees.len() >= 128 {
                break;
            }
            let is_self = self_email
                .as_deref()
                .is_some_and(|me| email.eq_ignore_ascii_case(me));
            let known_name = self
                .workspace
                .known_name_for_email(&email)
                .unwrap_or_default();
            self.event_draft.attendees.push(EventAttendee {
                email,
                name: known_name,
                status: if is_self {
                    AttendeeStatus::Accepted
                } else {
                    AttendeeStatus::NeedsAction
                },
                is_self,
            });
            added_any = true;
        }
        self.event_draft.attendee_input.clear();
        if !added_any && saw_dup {
            let msg = self.tr("Participant already added.").to_string();
            self.set_active_field(ActiveField::EvAttendee);
            self.event_draft.attendee_error = Some(msg);
        }
        self.scroll_modal_to_bottom();
        cx.notify();
        true
    }

    fn remove_draft_attendee(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.event_draft.attendees.len() {
            self.event_draft.attendees.remove(idx);
            cx.notify();
        }
    }

    fn request_delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(ev) = self.selected_event().cloned() else {
            return;
        };
        if self.workspace.is_event_read_only(&ev.uid) {
            let msg = self.tr("This calendar is read-only.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        self.context_menu = None;
        self.cal_context_menu = None;
        self.menu_state.close();
        self.event_picker = EventPicker::None;
        self.set_active_field(ActiveField::None);
        let is_recurring = ev.rrule.is_some();
        let occ_date = self.selected_occurrence_date.or(Some(ev.start_date));
        self.modal = ActiveModal::ConfirmDelete {
            uid: ev.uid,
            title: ev.title,
            occurrence_date: occ_date,
            is_recurring,
        };
        cx.notify();
    }

    fn confirm_delete_event(&mut self, cx: &mut Context<Self>) {
        self.confirm_delete_event_scoped(false, cx);
    }

    fn confirm_delete_event_scoped(&mut self, this_occurrence_only: bool, cx: &mut Context<Self>) {
        let ActiveModal::ConfirmDelete {
            uid,
            occurrence_date,
            is_recurring,
            ..
        } = self.modal.clone()
        else {
            return;
        };
        if self.workspace.is_event_read_only(&uid) {
            self.close_modal();
            let msg = self.tr("This calendar is read-only.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        if this_occurrence_only && is_recurring {
            let occ_d = occurrence_date.unwrap_or(self.focus_date);
            let prev = self.workspace.event_by_uid(&uid).cloned();
            if let Ok(updated) = self.workspace.exclude_occurrence(&uid, occ_d) {
                if let Some(before) = prev.clone() {
                    self.undo_stack
                        .push(HistoryEntry::update(before, updated.clone()));
                }
                self.close_modal();
                self.persist_if_writable();
                self.spawn_remote_event_sync(prev, updated, cx);
                let msg = self.tr("Occurrence removed.").to_string();
                self.show_toast(msg);
                self.rebuild_menus();
                cx.notify();
                return;
            }
        }
        let deleted_ev = self.workspace.event_by_uid(&uid).cloned();
        let before = self.workspace.events.len();
        self.workspace.events.retain(|e| e.uid != uid);
        self.close_modal();
        if self.workspace.events.len() != before {
            if self.selected_event_uid.as_deref() == Some(uid.as_str()) {
                self.selected_event_uid = self.workspace.events.first().map(|e| e.uid.clone());
            }
            self.persist_if_writable();
            if let Some(ev) = deleted_ev {
                self.undo_stack.push(HistoryEntry::delete(ev.clone()));
                self.spawn_remote_event_delete(ev, cx);
            }
            let msg = self.tr("Event deleted.").to_string();
            self.show_toast(msg);
            self.rebuild_menus();
        }
        cx.notify();
    }

    fn toggle_event_picker(&mut self, picker: EventPicker, cx: &mut Context<Self>) {
        if self.event_picker == picker {
            self.event_picker = EventPicker::None;
        } else {
            if picker == EventPicker::Date {
                let d = CivilDate::parse(&self.event_draft.date_str).unwrap_or(self.focus_date);
                self.picker_year = d.year;
                self.picker_month = d.month;
            } else if picker == EventPicker::EndDate {
                let d = CivilDate::parse(&self.event_draft.end_date_str)
                    .or_else(|| CivilDate::parse(&self.event_draft.date_str))
                    .unwrap_or(self.focus_date);
                self.picker_year = d.year;
                self.picker_month = d.month;
            }
            self.event_picker = picker;
            let next_field = match picker {
                EventPicker::Date => ActiveField::EvDate,
                EventPicker::EndDate => ActiveField::EvEndDate,
                EventPicker::StartTime => ActiveField::EvStart,
                EventPicker::EndTime => ActiveField::EvEnd,
                EventPicker::Timezone | EventPicker::None => self.active_field,
            };
            self.set_active_field(next_field);
        }
        cx.notify();
    }

    fn is_draft_multi_day(&self) -> bool {
        matches!(
            (
                CivilDate::parse(&self.event_draft.date_str),
                CivilDate::parse(&self.event_draft.end_date_str)
            ),
            (Some(s), Some(e)) if e > s
        )
    }

    fn pick_event_date(&mut self, date: CivilDate, cx: &mut Context<Self>) {
        if self.event_picker == EventPicker::EndDate {
            let start_d = CivilDate::parse(&self.event_draft.date_str).unwrap_or(date);
            let clamped = date.max(start_d);
            self.event_draft.end_date_str = clamped.to_iso();
            self.picker_year = clamped.year;
            self.picker_month = clamped.month;
        } else {
            let prev_start = CivilDate::parse(&self.event_draft.date_str);
            let prev_end = CivilDate::parse(&self.event_draft.end_date_str);
            let span = match (prev_start, prev_end) {
                (Some(s), Some(e)) if e >= s => e.days_since_epoch() - s.days_since_epoch(),
                _ => 0,
            };
            self.event_draft.date_str = date.to_iso();
            self.event_draft.end_date_str = date.add_days(span).to_iso();
            self.picker_year = date.year;
            self.picker_month = date.month;
        }
        self.event_picker = EventPicker::None;
        cx.notify();
    }

    fn pick_event_time(&mut self, is_end: bool, new_time: CivilTime, cx: &mut Context<Self>) {
        let cur_start =
            CivilTime::parse(&self.event_draft.start_str).unwrap_or(CivilTime { hour: 14, minute: 0 });
        let cur_end =
            CivilTime::parse(&self.event_draft.end_str).unwrap_or(CivilTime { hour: 15, minute: 0 });
        let multi_day = self.is_draft_multi_day();
        if is_end {
            let chosen = if multi_day {
                new_time
            } else {
                apply_picked_end_time(cur_start, new_time)
            };
            self.event_draft.end_str = chosen.to_hhmm();
        } else if multi_day {
            self.event_draft.start_str = new_time.to_hhmm();
        } else {
            let (ns, ne) = apply_picked_start_time(cur_start, cur_end, new_time);
            self.event_draft.start_str = ns.to_hhmm();
            self.event_draft.end_str = ne.to_hhmm();
        }
        cx.notify();
    }

    fn step_event_time(&mut self, is_end: bool, delta_minutes: i32, cx: &mut Context<Self>) {
        let cur = if is_end {
            CivilTime::parse(&self.event_draft.end_str).unwrap_or(CivilTime { hour: 15, minute: 0 })
        } else {
            CivilTime::parse(&self.event_draft.start_str).unwrap_or(CivilTime { hour: 14, minute: 0 })
        };
        let next = step_time_minutes(cur, delta_minutes);
        self.pick_event_time(is_end, next, cx);
    }

    fn open_add_account_modal(&mut self, cx: &mut Context<Self>) {
        self.account_draft = AccountDraft {
            reconnecting_account_id: None,
            provider: AccountProvider::CalDav,
            display_name: "Nextcloud".to_string(),
            server_url: "https://cloud.example.org/remote.php/dav/".to_string(),
            username: String::new(),
            secret: SecretString::default(),
            show_advanced_oauth: false,
            oauth_client_id: String::new(),
            oauth_client_secret: SecretString::default(),
            sync_tasks: true,
        };
        self.modal = ActiveModal::AddAccount;
        self.set_active_field(ActiveField::AccUrl);
        self.context_menu = None;
        cx.notify();
    }

    fn select_account_provider(&mut self, provider: AccountProvider, cx: &mut Context<Self>) {
        self.account_draft.secret.clear();
        self.account_draft.oauth_client_id.clear();
        self.account_draft.oauth_client_secret.clear();
        self.account_draft.show_advanced_oauth = false;
        self.account_draft.provider = provider;
        self.account_draft.server_url = provider.default_server_url().to_string();
        self.account_draft.display_name = match provider {
            AccountProvider::GoogleCalendar => "Google Calendar".to_string(),
            AccountProvider::AppleIcloud => "iCloud".to_string(),
            AccountProvider::CalDav => "CalDAV".to_string(),
            AccountProvider::IcsSubscription => "Subscribed Calendar".to_string(),
            AccountProvider::Local => "On This Computer".to_string(),
        };
        if provider == AccountProvider::GoogleCalendar {
            self.set_active_field(ActiveField::AccName);
        } else if provider == AccountProvider::AppleIcloud {
            if let Ok(Some(ic)) = load_icloud_credentials(&icloud_config_path_in_dir(self.store.root())) {
                self.account_draft.username = ic.apple_id;
                self.account_draft.secret = ic.app_specific_password;
                if !ic.server_url.trim().is_empty() {
                    self.account_draft.server_url = ic.server_url;
                }
            }
            self.set_active_field(ActiveField::AccUser);
        } else {
            self.set_active_field(ActiveField::AccUrl);
        }
        cx.notify();
    }

    fn start_google_oauth_sign_in(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.google_auth_in_progress {
            return;
        }
        let custom_cid = self.account_draft.oauth_client_id.trim();
        let cfg = if !custom_cid.is_empty() {
            Some(GoogleOAuthConfig::new(
                custom_cid,
                self.account_draft.oauth_client_secret.expose().trim(),
            ))
        } else {
            GoogleOAuthConfig::load_from_env_or_dir(self.store.root())
        };
        let Some(cfg) = cfg else {
            let msg = self
                .tr("Google sign-in is not configured for this build.")
                .to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        };
        let server_url = AccountProvider::GoogleCalendar
            .default_server_url()
            .to_string();
        let cfg = cfg.with_api_base(server_url.clone());

        self.google_auth_in_progress = true;
        let waiting_msg = self.tr("Signing in with Google…").to_string();
        self.show_toast(waiting_msg);
        cx.notify();

        let root = self.store.root().to_path_buf();
        let reconnecting_id = self.account_draft.reconnecting_account_id.clone();
        let display_name = if self.account_draft.display_name.trim().is_empty() {
            "Google Calendar".to_string()
        } else {
            self.account_draft.display_name.trim().to_string()
        };
        let client_id = cfg.client_id.clone();

        cx.spawn(async move |this, cx| {
            let tok_path = tokens_path_in_dir(&root);
            let root_for_cfg = root.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    let _ = cfg.save_to_dir(&root_for_cfg);
                    run_async(async move {
                        let http = google_calendar::build_http_client()?;
                        let tokens =
                            google_calendar::authenticate_loopback(&http, &cfg, &tok_path).await?;
                        // Auto-detect primary Gmail address from calendarList when available.
                        let detected_email =
                            if let Ok(mut client) = google_calendar::GoogleCalendarClient::new(
                                cfg.clone(),
                                tokens.clone(),
                                Some(tok_path),
                            ) && let Ok(cals) = client.list_calendars().await
                            {
                                cals.into_iter()
                                    .find(|c| c.primary && c.id.contains('@'))
                                    .map(|c| sanitize_display_text(&c.id, false))
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                        Ok((tokens, detected_email))
                    })
                })
                .await;

            let _ = this.update(cx, |v, cx| {
                v.google_auth_in_progress = false;
                match res {
                    Ok((tokens, detected_email)) => {
                        let is_reconnect = reconnecting_id.is_some();
                        let acc_id = if let Some(existing_id) = reconnecting_id {
                            existing_id
                        } else {
                            let Ok(uuid) = random_uuid_v4() else {
                                return;
                            };
                            format!("acc-{}", &uuid[..8])
                        };
                        let cred = AccountCredential {
                            account_id: acc_id.clone(),
                            secret: tokens.access_token,
                            refresh_token: tokens.refresh_token,
                            token_expires_at: tokens.expires_at_unix,
                        };
                        if let Err(err) = v.store.save_credential(cred) {
                            let clean = v.friendly_sync_error(&err);
                            v.show_toast(clean);
                            cx.notify();
                            return;
                        }
                        if let Some(existing) =
                            v.workspace.accounts.iter_mut().find(|a| a.id == acc_id)
                        {
                            existing.display_name = display_name;
                            if !detected_email.is_empty() {
                                existing.username = detected_email;
                            }
                            existing.oauth_client_id = client_id;
                            existing.last_sync_error = None;
                        } else {
                            v.workspace.accounts.push(CalendarAccount {
                                id: acc_id,
                                provider: AccountProvider::GoogleCalendar,
                                display_name,
                                username: detected_email,
                                server_url,
                                oauth_client_id: client_id,
                                sync_tasks: false,
                                last_sync_unix: 0,
                                last_sync_error: None,
                            });
                        }
                        v.persist_if_writable();
                        v.close_modal();
                        let msg = if is_reconnect {
                            v.tr("Account reconnected.").to_string()
                        } else {
                            v.tr("Account connected.").to_string()
                        };
                        v.show_toast(msg);
                        v.trigger_sync_all(cx);
                    }
                    Err(err) => {
                        let clean = v.friendly_sync_error(&err);
                        v.show_toast(clean);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn calendar_is_remote(&self, calendar_id: &str) -> bool {
        self.workspace
            .calendar_by_id(calendar_id)
            .and_then(|c| self.workspace.account_by_id(&c.account_id))
            .is_some_and(|a| a.provider != AccountProvider::Local)
    }

    fn spawn_remote_event_sync(
        &mut self,
        previous: Option<CalendarEvent>,
        updated: CalendarEvent,
        cx: &mut Context<Self>,
    ) {
        self.modified_uids_since_sync.insert(updated.uid.clone());
        if self.demo_mode {
            return;
        }
        let needs_remote = self.calendar_is_remote(&updated.calendar_id)
            || previous
                .as_ref()
                .is_some_and(|p| self.calendar_is_remote(&p.calendar_id));
        if !needs_remote {
            return;
        }
        let root = self.store.root().to_path_buf();
        let ws_clone = self.workspace.clone();
        let uid = updated.uid.clone();
        let acc_id = self
            .workspace
            .calendar_by_id(&updated.calendar_id)
            .map(|c| c.account_id.clone())
            .unwrap_or_default();
        let prev_for_q = previous.clone();
        let upd_for_q = updated.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let st = CalendarStore::new(root);
                    if let Some(prev) = previous {
                        sync_event_move(&ws_clone, &st, &prev, &updated)
                    } else {
                        sync_event_upsert(&ws_clone, &st, &updated)
                    }
                })
                .await;

            let _ = this.update(cx, |v, cx| {
                match res {
                    Ok(Some(outcome)) => {
                        apply_remote_outcome(&mut v.workspace, &uid, &outcome);
                        v.undo_stack.update_remote_metadata(
                            &uid,
                            &outcome.remote_href,
                            &outcome.etag,
                        );
                        v.persist_if_writable();
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let op = if let Some(prev) = prev_for_q {
                            OfflineOpKind::MoveEvent {
                                previous: Box::new(prev),
                                updated: Box::new(upd_for_q),
                            }
                        } else {
                            OfflineOpKind::UpsertEvent {
                                event: Box::new(upd_for_q),
                            }
                        };
                        if let Ok(cnt) =
                            enqueue_offline_op(v.store.root(), acc_id, op, Some(err))
                        {
                            v.pending_offline_ops = cnt;
                        }
                        let msg = v.tr("Saved locally — will sync when online.").to_string();
                        v.show_toast(msg);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_remote_event_rsvp(&mut self, updated: CalendarEvent, cx: &mut Context<Self>) {
        self.modified_uids_since_sync.insert(updated.uid.clone());
        if self.demo_mode || !self.calendar_is_remote(&updated.calendar_id) {
            return;
        }
        let root = self.store.root().to_path_buf();
        let ws_clone = self.workspace.clone();
        let uid = updated.uid.clone();
        let acc_id = self
            .workspace
            .calendar_by_id(&updated.calendar_id)
            .map(|c| c.account_id.clone())
            .unwrap_or_default();
        let upd_for_q = updated.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let st = CalendarStore::new(root);
                    sync_event_rsvp(&ws_clone, &st, &updated)
                })
                .await;

            let _ = this.update(cx, |v, cx| {
                match res {
                    Ok(Some(outcome)) => {
                        apply_remote_outcome(&mut v.workspace, &uid, &outcome);
                        v.undo_stack.update_remote_metadata(
                            &uid,
                            &outcome.remote_href,
                            &outcome.etag,
                        );
                        v.persist_if_writable();
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if let Ok(cnt) = enqueue_offline_op(
                            v.store.root(),
                            acc_id,
                            OfflineOpKind::RsvpEvent {
                                event: Box::new(upd_for_q),
                            },
                            Some(err),
                        ) {
                            v.pending_offline_ops = cnt;
                        }
                        let msg = v.tr("Saved locally — will sync when online.").to_string();
                        v.show_toast(msg);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_remote_event_delete(&mut self, deleted: CalendarEvent, cx: &mut Context<Self>) {
        self.modified_uids_since_sync.insert(deleted.uid.clone());
        if self.demo_mode || !self.calendar_is_remote(&deleted.calendar_id) {
            return;
        }
        let root = self.store.root().to_path_buf();
        let ws_clone = self.workspace.clone();
        let acc_id = self
            .workspace
            .calendar_by_id(&deleted.calendar_id)
            .map(|c| c.account_id.clone())
            .unwrap_or_default();
        let del_for_q = deleted.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let st = CalendarStore::new(root);
                    sync_event_delete(&ws_clone, &st, &deleted)
                })
                .await;

            let _ = this.update(cx, |v, cx| {
                if let Err(err) = res {
                    if let Ok(cnt) = enqueue_offline_op(
                        v.store.root(),
                        acc_id,
                        OfflineOpKind::DeleteEvent {
                            event: Box::new(del_for_q),
                        },
                        Some(err),
                    ) {
                        v.pending_offline_ops = cnt;
                    }
                    let msg = v.tr("Saved locally — will sync when online.").to_string();
                    v.show_toast(msg);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn commit_event_draft(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::EditEvent {
            editing_uid,
            single_occurrence,
        } = self.modal.clone()
        else {
            return;
        };
        let title = self.event_draft.title.trim().to_string();
        if title.is_empty() {
            let msg = self.tr("Title is required.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let Some(date) = CivilDate::parse(&self.event_draft.date_str) else {
            let msg = self.tr("Invalid date (use YYYY-MM-DD)").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        };
        let end_date = if self.event_draft.end_date_str.trim().is_empty() {
            date
        } else {
            let Some(ed) = CivilDate::parse(&self.event_draft.end_date_str) else {
                let msg = self.tr("Invalid end date (use YYYY-MM-DD)").to_string();
                self.show_toast(msg);
                cx.notify();
                return;
            };
            ed
        };
        if end_date < date {
            let msg = self.tr("End date must be on or after start date.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let Some(start_t) = CivilTime::parse(&self.event_draft.start_str) else {
            let msg = self.tr("Invalid start time (use HH:MM)").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        };
        let Some(end_t) = CivilTime::parse(&self.event_draft.end_str) else {
            let msg = self.tr("Invalid end time (use HH:MM)").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        };
        if !self.event_draft.all_day && end_date == date && end_t < start_t {
            let msg = self.tr("End time must be after start time.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        if self.workspace.is_calendar_read_only(&self.event_draft.calendar_id) {
            let msg = self.tr("This calendar is read-only.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        if !self.event_draft.attendee_input.trim().is_empty()
            && !self.add_draft_attendees_from_input(cx)
        {
            return;
        }
        let clean_title = sanitize_display_text(&title, false);
        let clean_loc = sanitize_display_text(self.event_draft.location.trim(), false);
        let clean_notes = sanitize_display_text(&self.event_draft.notes, true);
        let draft_attendees = deduplicate_attendees(self.event_draft.attendees.clone());
        let rrule = self.event_draft.repeat.map(|f| match f {
            Frequency::Daily => RecurrenceRule::daily(),
            Frequency::Weekly => RecurrenceRule::weekly_on(date.weekday_mon0()),
            Frequency::Monthly => RecurrenceRule::monthly(),
            Frequency::Yearly => RecurrenceRule::yearly(),
        });
        let draft_tz = self
            .event_draft
            .tzid
            .as_deref()
            .filter(|t| !t.eq_ignore_ascii_case("Local"))
            .and_then(renku_calendar_core::tz::normalize_tzid);

        let mut remote_sync_pairs: Vec<(Option<CalendarEvent>, CalendarEvent)> = Vec::new();
        if let Some(uid) = editing_uid {
            let prev_ev = self.workspace.event_by_uid(&uid).cloned();
            if let Some(occ_date) = single_occurrence
                && let Some(orig_parent) = prev_ev.clone()
            {
                let mut detached = orig_parent.clone();
                detached.title = clean_title;
                detached.start_date = date;
                detached.end_date = end_date;
                detached.start_time = start_t;
                detached.end_time = end_t;
                detached.all_day = self.event_draft.all_day;
                detached.calendar_id = self.event_draft.calendar_id.clone();
                detached.location = clean_loc;
                detached.notes = clean_notes;
                detached.alert_minutes = self.event_draft.alert_minutes;
                detached.tzid = draft_tz;
                detached.attendees = draft_attendees;
                if let Ok((parent_after, override_ev)) =
                    self.workspace
                        .detach_occurrence_override(&uid, occ_date, detached)
                {
                    self.undo_stack.push(HistoryEntry::detach(
                        orig_parent.clone(),
                        parent_after.clone(),
                        override_ev.clone(),
                    ));
                    self.selected_event_uid = Some(override_ev.uid.clone());
                    self.selected_occurrence_date = Some(override_ev.start_date);
                    remote_sync_pairs.push((Some(orig_parent), parent_after));
                    remote_sync_pairs.push((None, override_ev));
                }
            } else if let Some(ev) = self.workspace.event_by_uid_mut(&uid) {
                let preserved_rrule = match (&ev.rrule, self.event_draft.repeat) {
                    (Some(existing), Some(freq)) if existing.freq == freq => {
                        let mut updated = existing.clone();
                        if freq == Frequency::Weekly
                            && updated.by_day.len() == 1
                            && updated.by_day[0] == ev.start_date.weekday_mon0()
                        {
                            updated.by_day[0] = date.weekday_mon0();
                        }
                        Some(updated)
                    }
                    _ => rrule,
                };
                ev.title = clean_title;
                ev.start_date = date;
                ev.end_date = end_date;
                ev.start_time = start_t;
                ev.end_time = end_t;
                ev.all_day = self.event_draft.all_day;
                ev.calendar_id = self.event_draft.calendar_id.clone();
                ev.location = clean_loc;
                ev.notes = clean_notes;
                ev.rrule = preserved_rrule;
                ev.alert_minutes = self.event_draft.alert_minutes;
                ev.tzid = draft_tz;
                ev.attendees = draft_attendees;
                ev.modified_unix = now_unix_secs();
                let after = ev.clone();
                if let Some(before) = prev_ev.clone() {
                    self.undo_stack
                        .push(HistoryEntry::update(before, after.clone()));
                }
                remote_sync_pairs.push((prev_ev, after));
                self.selected_event_uid = Some(uid);
                self.selected_occurrence_date = Some(date);
            }
        } else if let Ok(mut ev) = CalendarEvent::new(
            &self.event_draft.calendar_id,
            clean_title,
            date,
            start_t,
            end_date,
            end_t,
        ) {
            ev.all_day = self.event_draft.all_day;
            ev.location = clean_loc;
            ev.notes = clean_notes;
            ev.rrule = rrule;
            ev.alert_minutes = self.event_draft.alert_minutes;
            ev.tzid = draft_tz;
            ev.attendees = draft_attendees;
            let uid = ev.uid.clone();
            self.undo_stack.push(HistoryEntry::create(ev.clone()));
            remote_sync_pairs.push((None, ev.clone()));
            self.workspace.events.push(ev);
            self.selected_event_uid = Some(uid);
            self.selected_occurrence_date = Some(date);
        }
        self.focus_date = date;
        self.mini_month_year = date.year;
        self.mini_month = date.month;
        if !self.event_draft.all_day {
            self.grid_scroll_hour = scroll_hour_for_time(
                self.grid_scroll_hour,
                u16::from(start_t.hour),
                GRID_VISIBLE_HOURS,
            );
        }
        self.close_modal();
        self.persist_if_writable();
        for (prev, upd) in remote_sync_pairs {
            self.spawn_remote_event_sync(prev, upd, cx);
        }
        let saved = self.tr("Saved.").to_string();
        self.show_toast(saved);
        self.rebuild_menus();
        cx.notify();
    }

    fn commit_add_account(&mut self, cx: &mut Context<Self>) {
        let url_raw = self.account_draft.server_url.trim().to_string();
        if ParsedUrl::parse(&url_raw).is_err() {
            let msg = self.tr("Enter a valid server address (https://…).").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let reconnecting_id = self.account_draft.reconnecting_account_id.clone();
        let is_reconnect = reconnecting_id.is_some();
        let acc_id = if let Some(existing_id) = reconnecting_id {
            existing_id
        } else {
            let Ok(uuid) = random_uuid_v4() else {
                return;
            };
            format!("acc-{}", &uuid[..8])
        };
        let display_name = if self.account_draft.display_name.trim().is_empty() {
            self.tr(self.account_draft.provider.label_key()).to_string()
        } else {
            sanitize_display_text(self.account_draft.display_name.trim(), false)
        };
        let username = sanitize_display_text(self.account_draft.username.trim(), false);
        let acc = CalendarAccount {
            id: acc_id.clone(),
            provider: self.account_draft.provider,
            display_name: display_name.clone(),
            username: username.clone(),
            server_url: url_raw.clone(),
            oauth_client_id: String::new(),
            sync_tasks: self.account_draft.sync_tasks,
            last_sync_unix: 0,
            last_sync_error: None,
        };
        let cred = AccountCredential {
            account_id: acc_id.clone(),
            secret: self.account_draft.secret.clone(),
            refresh_token: SecretString::default(),
            token_expires_at: 0,
        };
        if !self.demo_mode {
            if acc.provider == AccountProvider::AppleIcloud
                && !acc.username.is_empty()
                && !cred.secret.is_empty()
            {
                let ic_path = icloud_config_path_in_dir(self.store.root());
                let ic_creds = IcloudCredentials::new(&acc.username, cred.secret.expose())
                    .with_server_url(&acc.server_url);
                let _ = save_icloud_credentials(&ic_path, &ic_creds);
            }
            if let Err(err) = self.store.save_credential(cred) {
                let clean = self.friendly_sync_error(&err);
                self.show_toast(clean);
                cx.notify();
                return;
            }
        }
        if let Some(existing) = self.workspace.accounts.iter_mut().find(|a| a.id == acc_id) {
            existing.provider = acc.provider;
            existing.display_name = display_name;
            existing.username = username;
            existing.server_url = url_raw;
            existing.sync_tasks = acc.sync_tasks;
            existing.last_sync_error = None;
        } else {
            self.workspace.accounts.push(acc);
        }
        if !self.demo_mode {
            self.persist_if_writable();
        }
        self.close_modal();
        let msg = if is_reconnect {
            self.tr("Account reconnected.").to_string()
        } else {
            self.tr("Account connected.").to_string()
        };
        self.show_toast(msg);
        self.trigger_sync_all(cx);
        cx.notify();
    }

    fn trigger_sync_all(&mut self, cx: &mut Context<Self>) {
        self.trigger_sync_all_inner(false, cx);
    }

    fn trigger_sync_all_inner(&mut self, quiet: bool, cx: &mut Context<Self>) {
        if self.demo_mode || self.syncing {
            return;
        }
        let remote_ids: Vec<String> = self
            .workspace
            .accounts
            .iter()
            .filter(|a| a.provider != AccountProvider::Local)
            .map(|a| a.id.clone())
            .collect();
        if remote_ids.is_empty() {
            if !quiet {
                let msg = self.tr("No remote accounts configured.").to_string();
                self.show_toast(msg);
                cx.notify();
            }
            return;
        }
        if quiet
            && matches!(
                renku_calendar_core::keychain::probe_keychain_quiet(Some(self.store.root())),
                renku_calendar_core::keychain::KeychainState::Locked(_)
            )
        {
            return;
        }
        self.syncing = true;
        self.modified_uids_since_sync.clear();
        let root = self.store.root().to_path_buf();
        let mut ws_clone = self.workspace.clone();
        let any_sync_tasks = ws_clone.accounts.iter().any(|a| a.sync_tasks);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let st = CalendarStore::new(root);
                    let (_flush_rep, flushed_outcomes) =
                        flush_offline_queue(&mut ws_clone, &st, !quiet).unwrap_or_default();
                    let mut total_ev = 0usize;
                    let mut total_tasks = 0usize;
                    let mut last_err: Option<String> = None;
                    let mut succeeded_ids: Vec<String> = Vec::new();
                    for aid in &remote_ids {
                        match sync_account_with_store(&mut ws_clone, &st, aid) {
                            Ok(rep) => {
                                total_ev += rep.events_synced;
                                total_tasks += rep.tasks_synced;
                                succeeded_ids.push(aid.clone());
                            }
                            Err(e) => {
                                let clean = sanitize_display_text(&e, false);
                                if let Some(acc) =
                                    ws_clone.accounts.iter_mut().find(|a| a.id == *aid)
                                {
                                    acc.last_sync_error = Some(clean.clone());
                                }
                                last_err = Some(clean);
                            }
                        }
                    }
                    let remaining_offline = OfflineQueue::load_from_dir(st.root()).pending_count();
                    (
                        ws_clone,
                        flushed_outcomes,
                        succeeded_ids,
                        total_ev,
                        total_tasks,
                        last_err,
                        remaining_offline,
                    )
                })
                .await;

            let _ = this.update(cx, |v, cx| {
                v.syncing = false;
                let (
                    synced_ws,
                    flushed_outcomes,
                    succeeded_ids,
                    total_ev,
                    total_tasks,
                    last_err,
                    remaining_offline,
                ) = result;
                v.pending_offline_ops = remaining_offline;
                // Apply flushed offline-queue metadata even if pull sync failed
                for (uid, outcome) in &flushed_outcomes {
                    apply_remote_outcome(&mut v.workspace, uid, outcome);
                    v.undo_stack.update_remote_metadata(
                        uid,
                        &outcome.remote_href,
                        &outcome.etag,
                    );
                }
                let protected = std::mem::take(&mut v.modified_uids_since_sync);
                merge_synced_workspace_preserving(
                    &mut v.workspace,
                    synced_ws,
                    &succeeded_ids,
                    &protected,
                );
                let save_res = if any_sync_tasks {
                    v.store.save_workspace(&v.workspace)
                } else {
                    v.store.save_calendar_domain(&v.workspace)
                };
                if let Err(save_err) = save_res {
                    let clean = v.friendly_sync_error(&save_err);
                    v.show_toast(clean);
                } else {
                    v.last_disk_stamp = v.store.workspace_stamp();
                    if !quiet {
                        if let Some(err) = last_err {
                            let clean = v.friendly_sync_error(&err);
                            v.show_toast(clean);
                        } else {
                            let msg = v.tr_fmt(
                                "Synced {events} events, {tasks} tasks.",
                                &[
                                    ("{events}", &total_ev.to_string()),
                                    ("{tasks}", &total_tasks.to_string()),
                                ],
                            );
                            v.show_toast(msg);
                        }
                    }
                }
                if v.selected_event_uid
                    .as_deref()
                    .is_none_or(|uid| v.workspace.event_by_uid(uid).is_none())
                {
                    v.selected_event_uid = v.workspace.events.first().map(|e| e.uid.clone());
                }
                v.rebuild_menus();
                cx.notify();
            });
        })
        .detach();
    }

    fn perform_undo(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop_undo() else {
            return;
        };
        match entry {
            HistoryEntry::CreateEvent { event } => {
                let mut event = *event;
                if let Some(live) = self.workspace.event_by_uid(&event.uid)
                    && !live.remote_href.is_empty()
                {
                    event.remote_href = live.remote_href.clone();
                    event.etag = live.etag.clone();
                }
                self.workspace.events.retain(|e| e.uid != event.uid);
                if self.selected_event_uid.as_deref() == Some(event.uid.as_str()) {
                    self.selected_event_uid = self.workspace.first_visible_event_uid();
                }
                self.persist_if_writable();
                self.spawn_remote_event_delete(event, cx);
            }
            HistoryEntry::UpdateEvent { before, after } => {
                let (mut before, mut after) = (*before, *after);
                if let Some(slot) = self.workspace.event_by_uid_mut(&before.uid) {
                    if before.remote_href.is_empty() && !slot.remote_href.is_empty() {
                        before.remote_href = slot.remote_href.clone();
                        before.etag = slot.etag.clone();
                        after.remote_href = slot.remote_href.clone();
                        after.etag = slot.etag.clone();
                    }
                    *slot = before.clone();
                } else {
                    self.workspace.events.push(before.clone());
                }
                self.selected_event_uid = Some(before.uid.clone());
                self.persist_if_writable();
                self.spawn_remote_event_sync(Some(after), before, cx);
            }
            HistoryEntry::DeleteEvent { event } => {
                let event = *event;
                if self.workspace.event_by_uid(&event.uid).is_none() {
                    self.workspace.events.push(event.clone());
                }
                self.selected_event_uid = Some(event.uid.clone());
                self.persist_if_writable();
                self.spawn_remote_event_sync(None, event, cx);
            }
            HistoryEntry::DetachOccurrence {
                parent_before,
                parent_after,
                override_event,
            } => {
                let (mut parent_before, mut parent_after, mut override_event) =
                    (*parent_before, *parent_after, *override_event);
                if let Some(live_ov) = self.workspace.event_by_uid(&override_event.uid)
                    && !live_ov.remote_href.is_empty()
                {
                    override_event.remote_href = live_ov.remote_href.clone();
                    override_event.etag = live_ov.etag.clone();
                }
                self.workspace
                    .events
                    .retain(|e| e.uid != override_event.uid);
                if let Some(slot) = self.workspace.event_by_uid_mut(&parent_before.uid) {
                    if parent_before.remote_href.is_empty() && !slot.remote_href.is_empty() {
                        parent_before.remote_href = slot.remote_href.clone();
                        parent_before.etag = slot.etag.clone();
                        parent_after.remote_href = slot.remote_href.clone();
                        parent_after.etag = slot.etag.clone();
                    }
                    *slot = parent_before.clone();
                }
                self.selected_event_uid = Some(parent_before.uid.clone());
                self.persist_if_writable();
                self.spawn_remote_event_delete(override_event, cx);
                self.spawn_remote_event_sync(Some(parent_after), parent_before, cx);
            }
        }
        let msg = self.tr("Undone.").to_string();
        self.show_toast(msg);
        self.rebuild_menus();
        cx.notify();
    }

    fn perform_redo(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop_redo() else {
            return;
        };
        match entry {
            HistoryEntry::CreateEvent { event } => {
                let event = *event;
                if self.workspace.event_by_uid(&event.uid).is_none() {
                    self.workspace.events.push(event.clone());
                }
                self.selected_event_uid = Some(event.uid.clone());
                self.persist_if_writable();
                self.spawn_remote_event_sync(None, event, cx);
            }
            HistoryEntry::UpdateEvent { before, after } => {
                let (mut before, mut after) = (*before, *after);
                if let Some(slot) = self.workspace.event_by_uid_mut(&after.uid) {
                    if after.remote_href.is_empty() && !slot.remote_href.is_empty() {
                        after.remote_href = slot.remote_href.clone();
                        after.etag = slot.etag.clone();
                        before.remote_href = slot.remote_href.clone();
                        before.etag = slot.etag.clone();
                    }
                    *slot = after.clone();
                } else {
                    self.workspace.events.push(after.clone());
                }
                self.selected_event_uid = Some(after.uid.clone());
                self.persist_if_writable();
                self.spawn_remote_event_sync(Some(before), after, cx);
            }
            HistoryEntry::DeleteEvent { event } => {
                let mut event = *event;
                if let Some(live) = self.workspace.event_by_uid(&event.uid)
                    && !live.remote_href.is_empty()
                {
                    event.remote_href = live.remote_href.clone();
                    event.etag = live.etag.clone();
                }
                self.workspace.events.retain(|e| e.uid != event.uid);
                if self.selected_event_uid.as_deref() == Some(event.uid.as_str()) {
                    self.selected_event_uid = self.workspace.first_visible_event_uid();
                }
                self.persist_if_writable();
                self.spawn_remote_event_delete(event, cx);
            }
            HistoryEntry::DetachOccurrence {
                parent_before,
                parent_after,
                override_event,
            } => {
                let (mut parent_before, mut parent_after, override_event) =
                    (*parent_before, *parent_after, *override_event);
                if let Some(slot) = self.workspace.event_by_uid_mut(&parent_after.uid) {
                    if parent_after.remote_href.is_empty() && !slot.remote_href.is_empty() {
                        parent_after.remote_href = slot.remote_href.clone();
                        parent_after.etag = slot.etag.clone();
                        parent_before.remote_href = slot.remote_href.clone();
                        parent_before.etag = slot.etag.clone();
                    }
                    *slot = parent_after.clone();
                }
                if self.workspace.event_by_uid(&override_event.uid).is_none() {
                    self.workspace.events.push(override_event.clone());
                }
                self.selected_event_uid = Some(override_event.uid.clone());
                self.persist_if_writable();
                self.spawn_remote_event_sync(Some(parent_before), parent_after, cx);
                self.spawn_remote_event_sync(None, override_event, cx);
            }
        }
        let msg = self.tr("Redone.").to_string();
        self.show_toast(msg);
        self.rebuild_menus();
        cx.notify();
    }

    fn open_manage_accounts_modal(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.cal_context_menu = None;
        self.menu_state.close();
        self.event_picker = EventPicker::None;
        self.set_active_field(ActiveField::None);
        self.modal = ActiveModal::ManageAccounts;
        cx.notify();
    }

    fn confirm_remove_account(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::ConfirmRemoveAccount { account_id, .. } = self.modal.clone() else {
            return;
        };
        let Some(acc) = self.workspace.account_by_id(&account_id).cloned() else {
            self.modal = ActiveModal::ManageAccounts;
            cx.notify();
            return;
        };
        if acc.provider == AccountProvider::Local {
            self.modal = ActiveModal::ManageAccounts;
            cx.notify();
            return;
        }
        let has_remaining_same_provider = self
            .workspace
            .accounts
            .iter()
            .any(|a| a.id != account_id && a.provider == acc.provider);
        // Fail-closed: purge stored credentials BEFORE removing account from workspace
        // so locked Passwords vaults never leave orphaned live OAuth tokens / iCloud passwords.
        if !self.demo_mode
            && let Err(err) = self.store.purge_account_credentials(
                &account_id,
                acc.provider,
                has_remaining_same_provider,
            )
        {
            let clean = self.friendly_sync_error(&err);
            self.show_toast(clean);
            self.modal = ActiveModal::ManageAccounts;
            cx.notify();
            return;
        }
        if let Err(err) = self.workspace.remove_account(&account_id) {
            self.show_toast(err);
            self.modal = ActiveModal::ManageAccounts;
            cx.notify();
            return;
        }
        self.undo_stack.clear();
        if !self.demo_mode {
            let mut q = OfflineQueue::load_from_dir(self.store.root());
            q.remove_account(&account_id);
            let _ = q.save_to_dir(self.store.root());
            self.pending_offline_ops = q.pending_count();
            let _ = self.store.save_workspace(&self.workspace);
            self.last_disk_stamp = self.store.workspace_stamp();
        }
        if self
            .selected_event_uid
            .as_deref()
            .is_none_or(|u| self.workspace.event_by_uid(u).is_none())
        {
            self.selected_event_uid = self.workspace.first_visible_event_uid();
        }
        self.modal = ActiveModal::ManageAccounts;
        let msg = self.tr("Account removed.").to_string();
        self.show_toast(msg);
        self.rebuild_menus();
        cx.notify();
    }

    fn reconnect_account(&mut self, account_id: &str, cx: &mut Context<Self>) {
        let Some(acc) = self.workspace.account_by_id(account_id).cloned() else {
            return;
        };
        self.account_draft = AccountDraft {
            reconnecting_account_id: Some(acc.id),
            provider: acc.provider,
            display_name: acc.display_name,
            server_url: acc.server_url,
            username: acc.username,
            secret: SecretString::default(),
            show_advanced_oauth: false,
            oauth_client_id: String::new(),
            oauth_client_secret: SecretString::default(),
            sync_tasks: acc.sync_tasks,
        };
        if acc.provider == AccountProvider::GoogleCalendar {
            self.modal = ActiveModal::AddAccount;
            self.start_google_oauth_sign_in(cx);
        } else {
            self.modal = ActiveModal::AddAccount;
            self.set_active_field(ActiveField::AccSecret);
            cx.notify();
        }
    }

    fn open_local_calendar_modal(&mut self, editing_id: Option<String>, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.cal_context_menu = None;
        self.menu_state.close();
        if let Some(ref cid) = editing_id
            && let Some(cal) = self.workspace.calendar_by_id(cid)
        {
            self.cal_draft_name = cal.name.clone();
            self.cal_draft_color = cal.color_rgb;
        } else {
            self.cal_draft_name.clear();
            let idx = self.workspace.calendars.len() % PALETTE_COLORS.len();
            self.cal_draft_color = PALETTE_COLORS[idx];
        }
        self.modal = ActiveModal::EditLocalCalendar { editing_id };
        self.set_active_field(ActiveField::CalName);
        cx.notify();
    }

    fn commit_local_calendar_draft(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::EditLocalCalendar { editing_id } = self.modal.clone() else {
            return;
        };
        if self.cal_draft_name.trim().is_empty() {
            let msg = self.tr("Calendar name is required.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let res = if let Some(cid) = editing_id {
            self.workspace
                .rename_local_calendar(&cid, &self.cal_draft_name)
                .and_then(|()| {
                    self.workspace
                        .recolor_local_calendar(&cid, self.cal_draft_color)
                })
        } else {
            self.workspace
                .create_local_calendar(&self.cal_draft_name, self.cal_draft_color)
                .map(|_| ())
        };
        match res {
            Ok(()) => {
                self.close_modal();
                self.persist_if_writable();
                let msg = self.tr("Calendar saved.").to_string();
                self.show_toast(msg);
                self.rebuild_menus();
            }
            Err(_) => {
                let msg = self.tr("Calendar name is required.").to_string();
                self.show_toast(msg);
            }
        }
        cx.notify();
    }

    fn confirm_delete_local_calendar(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::ConfirmDeleteCalendar { calendar_id, .. } = self.modal.clone() else {
            return;
        };
        match self.workspace.delete_local_calendar(&calendar_id) {
            Ok(()) => {
                self.undo_stack.clear();
                if self
                    .selected_event_uid
                    .as_deref()
                    .is_none_or(|u| self.workspace.event_by_uid(u).is_none())
                {
                    self.selected_event_uid = self.workspace.first_visible_event_uid();
                }
                self.close_modal();
                self.persist_if_writable();
                let msg = self.tr("Calendar deleted.").to_string();
                self.show_toast(msg);
                self.rebuild_menus();
            }
            Err(_) => {
                self.close_modal();
                let msg = self
                    .tr("You must keep at least one local calendar.")
                    .to_string();
                self.show_toast(msg);
            }
        }
        cx.notify();
    }

    fn open_ics_import_preview(&mut self, path: &Path, cx: &mut Context<Self>) {
        let text = match read_regular_text_bounded(path, 8 * 1024 * 1024) {
            Ok(t) => t,
            Err(err) => {
                self.show_toast(err);
                cx.notify();
                return;
            }
        };
        let target_cal = self
            .workspace
            .calendars
            .iter()
            .find(|c| !c.read_only && c.visible)
            .or_else(|| self.workspace.calendars.iter().find(|c| !c.read_only))
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "cal-personal".to_string());
        let target_list = self
            .workspace
            .task_lists
            .first()
            .map(|l| l.id.clone())
            .unwrap_or_else(|| "list-inbox".to_string());
        let parsed = parse_ics(&text, &target_cal, &target_list);
        if parsed.events.is_empty() && parsed.tasks.is_empty() {
            let msg = self.tr("No events found in file.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| sanitize_display_text(s, false))
            .unwrap_or_else(|| "invite.ics".to_string());
        self.context_menu = None;
        self.cal_context_menu = None;
        self.menu_state.close();
        self.modal = ActiveModal::ImportIcs {
            file_name,
            events: parsed.events,
            tasks: parsed.tasks,
            target_calendar_id: target_cal,
        };
        self.set_active_field(ActiveField::None);
        cx.notify();
    }

    fn confirm_import_ics(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::ImportIcs {
            events,
            tasks,
            target_calendar_id,
            ..
        } = self.modal.clone()
        else {
            return;
        };
        if self.workspace.is_calendar_read_only(&target_calendar_id) {
            let msg = self.tr("This calendar is read-only.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let mut imported = 0usize;
        let mut first_date = None;
        let mut first_uid = None;
        let mut remote_adds = Vec::new();
        for mut ev in events {
            ev.calendar_id = target_calendar_id.clone();
            // Never trust remote hrefs, etags, or internal links from external .ics files.
            ev.remote_href.clear();
            ev.etag.clear();
            ev.linked_task_id = None;
            // Avoid silently overwriting an unrelated existing event on UID collision.
            if self
                .workspace
                .events
                .iter()
                .any(|e| e.calendar_id == ev.calendar_id && e.uid == ev.uid)
                && let Ok(uuid) = random_uuid_v4()
            {
                ev.uid = format!("imp-{}", &uuid[..12]);
            }
            if first_date.is_none() {
                first_date = Some(ev.start_date);
                first_uid = Some(ev.uid.clone());
            }
            self.modified_uids_since_sync.insert(ev.uid.clone());
            self.workspace.events.push(ev.clone());
            remote_adds.push(ev);
            imported += 1;
        }
        let mut tasks_imported = 0usize;
        for mut t in tasks {
            t.remote_href.clear();
            t.etag.clear();
            t.linked_event_id = None;
            if self.workspace.task_by_uid(&t.uid).is_some()
                && let Ok(uuid) = random_uuid_v4()
            {
                t.uid = format!("impt-{}", &uuid[..12]);
            }
            self.workspace.tasks.push(t);
            tasks_imported += 1;
        }
        if let Some(d) = first_date {
            self.focus_date = d;
            self.mini_month_year = d.year;
            self.mini_month = d.month;
        }
        if let Some(u) = first_uid {
            self.selected_event_uid = Some(u);
        }
        self.close_modal();
        self.persist_if_writable();
        if tasks_imported > 0 {
            self.persist_tasks_if_writable();
        }
        // Sync imported events sequentially in a single background task (prevents N-way fan-out DoS).
        if !self.demo_mode && !remote_adds.is_empty() && self.calendar_is_remote(&target_calendar_id)
        {
            let root = self.store.root().to_path_buf();
            let ws_clone = self.workspace.clone();
            let acc_id = self
                .workspace
                .calendar_by_id(&target_calendar_id)
                .map(|c| c.account_id.clone())
                .unwrap_or_default();
            cx.spawn(async move |this, cx| {
                let outcomes = cx
                    .background_executor()
                    .spawn(async move {
                        let st = CalendarStore::new(root);
                        let mut ok_list = Vec::new();
                        let mut failed_any = false;
                        for ev in remote_adds {
                            match sync_event_upsert(&ws_clone, &st, &ev) {
                                Ok(Some(o)) => ok_list.push((ev.uid, o)),
                                Ok(None) => {}
                                Err(err) => {
                                    failed_any = true;
                                    let _ = enqueue_offline_op(
                                        st.root(),
                                        acc_id.clone(),
                                        OfflineOpKind::UpsertEvent { event: Box::new(ev) },
                                        Some(err),
                                    );
                                }
                            }
                        }
                        let pending = OfflineQueue::load_from_dir(st.root()).pending_count();
                        (ok_list, failed_any, pending)
                    })
                    .await;
                let _ = this.update(cx, |v, cx| {
                    let (ok_list, failed_any, pending) = outcomes;
                    v.pending_offline_ops = pending;
                    for (uid, o) in ok_list {
                        apply_remote_outcome(&mut v.workspace, &uid, &o);
                    }
                    v.persist_if_writable();
                    if failed_any {
                        let msg = v.tr("Saved locally — will sync when online.").to_string();
                        v.show_toast(msg);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        let msg = match (imported, tasks_imported) {
            (1, 0) => self.tr("Imported 1 event.").to_string(),
            (n, 0) => self.tr_fmt("Imported {count} events.", &[("{count}", &n.to_string())]),
            (0, 1) => self.tr("Imported 1 task.").to_string(),
            (0, m) => self.tr_fmt("Imported {count} tasks.", &[("{count}", &m.to_string())]),
            (n, m) => self.tr_fmt(
                "Imported {events} events and {tasks} tasks.",
                &[("{events}", &n.to_string()), ("{tasks}", &m.to_string())],
            ),
        };
        self.show_toast(msg);
        self.rebuild_menus();
        self.drain_pending_ics_if_idle(cx);
        cx.notify();
    }

    fn set_selected_rsvp(&mut self, status: AttendeeStatus, cx: &mut Context<Self>) {
        let Some(ev) = self.selected_event().cloned() else {
            return;
        };
        let self_email = self
            .workspace
            .calendar_by_id(&ev.calendar_id)
            .and_then(|c| self.workspace.account_by_id(&c.account_id))
            .map(|a| a.username.clone())
            .filter(|s| !s.is_empty());
        match self
            .workspace
            .set_self_rsvp(&ev.uid, self_email.as_deref(), status)
        {
            Ok(updated) => {
                self.undo_stack
                    .push(HistoryEntry::update(ev, updated.clone()));
                self.persist_if_writable();
                self.spawn_remote_event_rsvp(updated, cx);
                let label = self.tr(status.label_key()).to_string();
                let msg = self.tr_fmt("RSVP: {status}", &[("{status}", &label)]);
                self.show_toast(msg);
                cx.notify();
            }
            Err(EventEditError::ReadOnlyCalendar) => {
                let msg = self.tr("This calendar is read-only.").to_string();
                self.show_toast(msg);
                cx.notify();
            }
            Err(EventEditError::NotFound | EventEditError::InvalidRange) => {
                let msg = self
                    .tr("No matching attendee email found for this calendar.")
                    .to_string();
                self.show_toast(msg);
                cx.notify();
            }
        }
    }

    fn open_meeting_url(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(valid) = renku_calendar_core::model::extract_meeting_url(Some(url), "", "") else {
            return;
        };
        #[cfg(target_os = "haiku")]
        {
            let open_bin = Path::new("/boot/system/bin/open");
            if renku_calendar_core::keychain::verify_trusted_executable(open_bin) {
                let _ = std::process::Command::new(open_bin)
                    .arg(&valid)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
        #[cfg(not(target_os = "haiku"))]
        {
            cx.write_to_clipboard(ClipboardItem::new_string(valid));
        }
        let msg = self.tr("Opening meeting link…").to_string();
        self.show_toast(msg);
        cx.notify();
    }

    fn toggle_task_completion(&mut self, task_uid: &str, cx: &mut Context<Self>) {
        if let Some(t) = self.workspace.task_by_uid_mut(task_uid) {
            t.completed = !t.completed;
            t.completed_at_unix = t.completed.then_some(now_unix_secs());
            t.modified_unix = now_unix_secs();
            let done = t.completed;
            self.persist_tasks_if_writable();
            let msg = if done {
                self.tr("Task completed.").to_string()
            } else {
                self.tr("Task reopened.").to_string()
            };
            self.show_toast(msg);
            cx.notify();
        }
    }

    fn dispatch_cmd(&mut self, cmd: CalCmd, cx: &mut Context<Self>) {
        self.menu_state.close();
        self.context_menu = None;
        self.cal_context_menu = None;
        match cmd {
            CalCmd::NewEvent => self.open_new_event_modal(cx),
            CalCmd::EditSelected => self.open_edit_event_modal(cx),
            CalCmd::DeleteSelected => self.request_delete_selected(cx),
            CalCmd::Undo => self.perform_undo(cx),
            CalCmd::Redo => self.perform_redo(cx),
            CalCmd::CopyTitle => {
                if let Some(ev) = self.selected_event() {
                    cx.write_to_clipboard(ClipboardItem::new_string(ev.title.clone()));
                    let msg = self.tr("Copied!").to_string();
                    self.show_toast(msg);
                    cx.notify();
                }
            }
            CalCmd::CopyDetails => {
                if let Some(ev) = self.selected_event() {
                    let txt = format!(
                        "{} — {} {}-{}",
                        ev.title, ev.start_date, ev.start_time, ev.end_time
                    );
                    cx.write_to_clipboard(ClipboardItem::new_string(txt));
                    let msg = self.tr("Copied!").to_string();
                    self.show_toast(msg);
                    cx.notify();
                }
            }
            CalCmd::ViewDay => {
                self.view_mode = CalendarViewMode::Day;
                cx.notify();
            }
            CalCmd::ViewWeek => {
                self.view_mode = CalendarViewMode::Week;
                cx.notify();
            }
            CalCmd::ViewMonth => {
                self.view_mode = CalendarViewMode::Month;
                cx.notify();
            }
            CalCmd::ViewYear => {
                self.view_mode = CalendarViewMode::Year;
                cx.notify();
            }
            CalCmd::ToggleShowTasks => {
                self.show_tasks_on_grid = !self.show_tasks_on_grid;
                self.rebuild_menus();
                cx.notify();
            }
            CalCmd::GoToday => {
                self.focus_date = self.today;
                self.mini_month_year = self.today.year;
                self.mini_month = self.today.month;
                cx.notify();
            }
            CalCmd::GoPrev => {
                self.step_period(-1);
                cx.notify();
            }
            CalCmd::GoNext => {
                self.step_period(1);
                cx.notify();
            }
            CalCmd::NewLocalCalendar => self.open_local_calendar_modal(None, cx),
            CalCmd::OpenManageAccounts => self.open_manage_accounts_modal(cx),
            CalCmd::FocusSearch => {
                self.set_active_field(ActiveField::Search);
                if !self.search_query.trim().is_empty() {
                    self.search_dropdown_open = true;
                }
                cx.notify();
            }
            CalCmd::OpenAddAccount => self.open_add_account_modal(cx),
            CalCmd::SyncAll => self.trigger_sync_all(cx),
            CalCmd::Quit => cx.quit(),
        }
    }

    fn step_period(&mut self, dir: i32) {
        self.event_drag = None;
        self.focus_date = match self.view_mode {
            CalendarViewMode::Day => self.focus_date.add_days(i64::from(dir)),
            CalendarViewMode::Week => self.focus_date.add_days(i64::from(dir) * 7),
            CalendarViewMode::Month => self.focus_date.add_months(dir),
            CalendarViewMode::Year => self.focus_date.add_months(dir * 12),
        };
        self.mini_month_year = self.focus_date.year;
        self.mini_month = self.focus_date.month;
    }

    fn active_drag(&self) -> Option<&EventDragState> {
        self.event_drag.as_ref().filter(|d| d.activated)
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_event_drag(
        &mut self,
        uid: String,
        kind: DragKind,
        occurrence_date: CivilDate,
        mouse_x: f32,
        mouse_y: f32,
        grab_offset_y: f32,
        grab_col_offset: i64,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.selected_event_uid = Some(uid.clone());
        self.selected_occurrence_date = Some(occurrence_date);
        self.set_active_field(ActiveField::None);
        self.search_dropdown_open = false;
        self.context_menu = None;
        self.cal_context_menu = None;
        self.rebuild_menus();

        if click_count >= 2 && kind != DragKind::ResizeEnd {
            self.event_drag = None;
            self.open_edit_event_modal(cx);
            return;
        }

        if let Some(ev) = self.workspace.event_by_uid(&uid) {
            let span_days = (ev
                .end_date
                .days_since_epoch()
                .saturating_sub(ev.start_date.days_since_epoch())
                + 1)
            .clamp(1, 31) as u32;
            self.event_drag = Some(EventDragState {
                event_uid: uid,
                kind,
                origin_date: occurrence_date,
                orig_start_time: ev.start_time,
                orig_end_time: ev.end_time,
                duration_minutes: ev.duration_minutes(),
                span_days,
                start_mouse_x: mouse_x,
                start_mouse_y: mouse_y,
                grab_offset_y: if grab_offset_y.is_finite() {
                    grab_offset_y.max(0.0)
                } else {
                    0.0
                },
                grab_col_offset,
                activated: false,
                target_date: occurrence_date,
                target_start_time: ev.start_time,
                target_end_time: ev.end_time,
                over_mini_cal: false,
            });
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_create_timed_drag(
        &mut self,
        date: CivilDate,
        grid: LayoutRect,
        mouse_x: f32,
        mouse_y: f32,
        click_count: usize,
        slot_hour: u8,
        cx: &mut Context<Self>,
    ) {
        self.set_active_field(ActiveField::None);
        self.search_dropdown_open = false;
        self.context_menu = None;
        if click_count >= 2 {
            self.event_drag = None;
            self.open_new_event_modal_at(date, slot_hour, cx);
            return;
        }
        let anchor = time_for_grid_y(grid, self.grid_start_hour(), self.grid_end_hour(), mouse_y)
            .unwrap_or(CivilTime {
                hour: slot_hour.min(23),
                minute: 0,
            });
        let end = CivilTime::from_minutes(
            anchor
                .minutes_since_midnight()
                .saturating_add(15)
                .min(23 * 60 + 59),
        );
        self.event_drag = Some(EventDragState {
            event_uid: String::new(),
            kind: DragKind::CreateTimed,
            origin_date: date,
            orig_start_time: anchor,
            orig_end_time: end,
            duration_minutes: 15,
            span_days: 1,
            start_mouse_x: mouse_x,
            start_mouse_y: mouse_y,
            grab_offset_y: 0.0,
            grab_col_offset: 0,
            activated: false,
            target_date: date,
            target_start_time: anchor,
            target_end_time: end,
            over_mini_cal: false,
        });
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.event_drag.is_none() {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_event_drag(cx);
            return;
        }
        let mx: f32 = event.position.x.into();
        let my: f32 = event.position.y.into();
        if !(mx.is_finite() && my.is_finite()) {
            return;
        }

        let Some(drag) = self.event_drag.as_ref() else {
            return;
        };
        if !drag.activated {
            if !drag_exceeds_threshold(drag.start_mouse_x, drag.start_mouse_y, mx, my) {
                return;
            }
            if drag.kind != DragKind::CreateTimed
                && self.workspace.is_event_read_only(&drag.event_uid)
            {
                self.event_drag = None;
                let msg = self.tr("This calendar is read-only.").to_string();
                self.show_toast(msg);
                cx.notify();
                return;
            }
        }

        let view_mode = self.view_mode;
        let focus_date = self.focus_date;
        let mini_year = self.mini_month_year;
        let mini_month = self.mini_month;
        let mini_rect = self.mini_grid_rect.get();
        let week_grid = self.week_grid_rect.get();
        let week_allday = self.week_allday_rect.get();
        let day_grid = self.day_grid_rect.get();
        let month_grid = self.month_grid_rect.get();

        let grid_start = self.grid_start_hour();
        let grid_end = self.grid_end_hour();

        let Some(drag) = self.event_drag.as_mut() else {
            return;
        };
        let prev_activated = drag.activated;
        let prev_state = (
            drag.target_date,
            drag.target_start_time,
            drag.target_end_time,
            drag.over_mini_cal,
        );
        drag.activated = true;

        if !matches!(drag.kind, DragKind::ResizeEnd | DragKind::CreateTimed)
            && let Some(cell_idx) = grid_42_cell_for_point(mini_rect, mx, my)
        {
            let grid_dates = CivilDate::month_grid_42(mini_year, mini_month);
            drag.target_date = grid_dates[cell_idx];
            drag.target_start_time = drag.orig_start_time;
            drag.target_end_time = drag.orig_end_time;
            drag.over_mini_cal = true;
        } else {
            drag.over_mini_cal = false;
            match drag.kind {
                DragKind::MoveTimed => {
                    let (grid, cols, first_d) = match view_mode {
                        CalendarViewMode::Week => (week_grid, 7, focus_date.week_start_monday()),
                        CalendarViewMode::Day => (day_grid, 1, focus_date),
                        _ => (LayoutRect::default(), 0, focus_date),
                    };
                    if let Some((d, st, et)) = compute_timed_move_target(
                        grid,
                        cols,
                        first_d,
                        grid_start,
                        grid_end,
                        drag.grab_offset_y,
                        drag.duration_minutes,
                        mx,
                        my,
                    ) {
                        drag.target_date = d;
                        drag.target_start_time = st;
                        drag.target_end_time = et;
                    }
                }
                DragKind::ResizeEnd => {
                    let grid = match view_mode {
                        CalendarViewMode::Week => week_grid,
                        CalendarViewMode::Day => day_grid,
                        _ => LayoutRect::default(),
                    };
                    if let Some(et) = compute_timed_resize_target(
                        grid,
                        grid_start,
                        grid_end,
                        drag.orig_start_time,
                        my,
                    ) {
                        drag.target_end_time = et;
                    }
                }
                DragKind::CreateTimed => {
                    let grid = match view_mode {
                        CalendarViewMode::Week => week_grid,
                        CalendarViewMode::Day => day_grid,
                        _ => LayoutRect::default(),
                    };
                    if let Some((st, et)) = compute_timed_create_range(
                        grid,
                        grid_start,
                        grid_end,
                        drag.orig_start_time,
                        my,
                    ) {
                        drag.target_start_time = st;
                        drag.target_end_time = et;
                    }
                }
                DragKind::MoveAllDay => {
                    if view_mode == CalendarViewMode::Week {
                        if let Some(d) = compute_allday_move_target(
                            week_allday,
                            7,
                            focus_date.week_start_monday(),
                            drag.grab_col_offset,
                            mx,
                        ) {
                            drag.target_date = d;
                        }
                    } else {
                        drag.target_date = drag.origin_date;
                    }
                }
                DragKind::MoveMonthDay => {
                    if let Some(cell_idx) = grid_42_cell_for_point(month_grid, mx, my) {
                        let grid_dates = CivilDate::month_grid_42(focus_date.year, focus_date.month);
                        drag.target_date = grid_dates[cell_idx];
                    }
                }
            }
        }

        let next_state = (
            drag.target_date,
            drag.target_start_time,
            drag.target_end_time,
            drag.over_mini_cal,
        );
        if !prev_activated || prev_state != next_state {
            cx.notify();
        }
    }

    fn handle_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.event_drag.is_some() {
            self.finish_event_drag(cx);
        }
    }

    fn finish_event_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.event_drag.take() else {
            return;
        };
        if !drag.activated {
            return;
        }
        match drag.kind {
            DragKind::MoveTimed => {
                let new_start = (!drag.over_mini_cal).then_some(drag.target_start_time);
                self.apply_drag_reschedule(&drag.event_uid, drag.origin_date, drag.target_date, new_start, cx);
            }
            DragKind::MoveAllDay | DragKind::MoveMonthDay => {
                self.apply_drag_reschedule(&drag.event_uid, drag.origin_date, drag.target_date, None, cx);
            }
            DragKind::ResizeEnd => {
                self.apply_drag_resize(&drag.event_uid, drag.target_end_time, cx);
            }
            DragKind::CreateTimed => {
                self.open_new_event_modal_range(
                    drag.target_date,
                    drag.target_start_time,
                    drag.target_end_time,
                    cx,
                );
            }
        }
    }

    fn apply_drag_reschedule(
        &mut self,
        uid: &str,
        from_date: CivilDate,
        target_date: CivilDate,
        new_start_time: Option<CivilTime>,
        cx: &mut Context<Self>,
    ) {
        let prev_ev = self.workspace.event_by_uid(uid).cloned();
        let (adj_target_date, adj_start_time) = if let Some(ref ev) = prev_ev
            && !ev.all_day
            && let Some(ref tz) = ev.tzid
            && let Some(local_st) = new_start_time
        {
            let sys = system_tzid();
            let converted = convert_tz(CivilDateTime::new(target_date, local_st), &sys, tz);
            (converted.date, Some(converted.time))
        } else {
            (target_date, new_start_time)
        };
        match self
            .workspace
            .reschedule_event(uid, from_date, adj_target_date, adj_start_time)
        {
            Ok(true) => {
                self.selected_event_uid = Some(uid.to_string());
                self.selected_occurrence_date = Some(target_date);
                self.persist_if_writable();
                if let Some(upd) = self.workspace.event_by_uid(uid).cloned() {
                    if let Some(before) = prev_ev.clone() {
                        self.undo_stack
                            .push(HistoryEntry::update(before, upd.clone()));
                    }
                    self.spawn_remote_event_sync(prev_ev, upd, cx);
                }
                let msg = self.tr("Event moved.").to_string();
                self.show_toast(msg);
                self.rebuild_menus();
            }
            Ok(false) => {}
            Err(EventEditError::ReadOnlyCalendar) => {
                let msg = self.tr("This calendar is read-only.").to_string();
                self.show_toast(msg);
            }
            Err(EventEditError::NotFound | EventEditError::InvalidRange) => {}
        }
        cx.notify();
    }

    fn apply_drag_resize(&mut self, uid: &str, new_end_time: CivilTime, cx: &mut Context<Self>) {
        let prev_ev = self.workspace.event_by_uid(uid).cloned();
        let adj_end = if let Some(ref ev) = prev_ev
            && !ev.all_day
            && let Some(ref tz) = ev.tzid
        {
            let sys = system_tzid();
            let (_, _, local_end_d, _) = ev.display_local_bounds();
            convert_tz(CivilDateTime::new(local_end_d, new_end_time), &sys, tz).time
        } else {
            new_end_time
        };
        match self.workspace.resize_event_end(uid, adj_end) {
            Ok(true) => {
                self.selected_event_uid = Some(uid.to_string());
                self.persist_if_writable();
                if let Some(upd) = self.workspace.event_by_uid(uid).cloned() {
                    if let Some(before) = prev_ev.clone() {
                        self.undo_stack
                            .push(HistoryEntry::update(before, upd.clone()));
                    }
                    self.spawn_remote_event_sync(prev_ev, upd, cx);
                }
                let msg = self.tr("Event resized.").to_string();
                self.show_toast(msg);
                self.rebuild_menus();
            }
            Ok(false) => {}
            Err(EventEditError::ReadOnlyCalendar) => {
                let msg = self.tr("This calendar is read-only.").to_string();
                self.show_toast(msg);
            }
            Err(EventEditError::NotFound | EventEditError::InvalidRange) => {}
        }
        cx.notify();
    }

    fn run_e2e_action(&mut self, action: E2eAction, cx: &mut Context<Self>) {
        match action {
            E2eAction::SleepMs(_) => {}
            E2eAction::ClearField => {
                self.clear_active_field();
                cx.notify();
            }
            E2eAction::TypeText(t) => {
                self.insert_into_active_field(&t);
                cx.notify();
            }
            E2eAction::Key(k) => self.handle_named_key(&k, false, cx),
            E2eAction::Cmd(c) => match c.as_str() {
                "new" => self.dispatch_cmd(CalCmd::NewEvent, cx),
                "edit" => self.dispatch_cmd(CalCmd::EditSelected, cx),
                "edit-this-only" => {
                    if let ActiveModal::RecurringEditChoice {
                        uid,
                        occurrence_date,
                        ..
                    } = self.modal.clone()
                        && let Some(ev) = self.workspace.event_by_uid(&uid).cloned()
                    {
                        self.open_edit_event_modal_direct(ev, Some(occurrence_date), cx);
                    }
                }
                "edit-all-events" => {
                    if let ActiveModal::RecurringEditChoice { uid, .. } = self.modal.clone()
                        && let Some(ev) = self.workspace.event_by_uid(&uid).cloned()
                    {
                        self.open_edit_event_modal_direct(ev, None, cx);
                    }
                }
                "delete" => self.dispatch_cmd(CalCmd::DeleteSelected, cx),
                "confirm-delete" => self.confirm_delete_event(cx),
                "confirm-delete-this-only" => self.confirm_delete_event_scoped(true, cx),
                "cancel-delete" => {
                    if matches!(self.modal, ActiveModal::ConfirmDelete { .. }) {
                        self.close_modal();
                        cx.notify();
                    }
                }
                "undo" => self.dispatch_cmd(CalCmd::Undo, cx),
                "redo" => self.dispatch_cmd(CalCmd::Redo, cx),
                "manage-accounts" => self.dispatch_cmd(CalCmd::OpenManageAccounts, cx),
                "new-local-calendar" => self.dispatch_cmd(CalCmd::NewLocalCalendar, cx),
                "save-local-calendar" => self.commit_local_calendar_draft(cx),
                "toggle-tasks" => self.dispatch_cmd(CalCmd::ToggleShowTasks, cx),
                "confirm-import" => self.confirm_import_ics(cx),
                "rsvp-accept" => self.set_selected_rsvp(AttendeeStatus::Accepted, cx),
                "rsvp-maybe" => self.set_selected_rsvp(AttendeeStatus::Tentative, cx),
                "rsvp-decline" => self.set_selected_rsvp(AttendeeStatus::Declined, cx),
                "accounts" => self.dispatch_cmd(CalCmd::OpenAddAccount, cx),
                "provider-google" => self.select_account_provider(AccountProvider::GoogleCalendar, cx),
                "provider-icloud" => self.select_account_provider(AccountProvider::AppleIcloud, cx),
                "provider-caldav" => self.select_account_provider(AccountProvider::CalDav, cx),
                "provider-ics" => self.select_account_provider(AccountProvider::IcsSubscription, cx),
                "connect-account" => self.commit_add_account(cx),
                "day" => self.dispatch_cmd(CalCmd::ViewDay, cx),
                "week" => self.dispatch_cmd(CalCmd::ViewWeek, cx),
                "month" => self.dispatch_cmd(CalCmd::ViewMonth, cx),
                "year" => self.dispatch_cmd(CalCmd::ViewYear, cx),
                "today" => self.dispatch_cmd(CalCmd::GoToday, cx),
                "sync" => self.dispatch_cmd(CalCmd::SyncAll, cx),
                "close-modal" => {
                    self.close_modal();
                    cx.notify();
                }
                "sync-now" => self.trigger_sync_all(cx),
                "quit" => self.dispatch_cmd(CalCmd::Quit, cx),
                other => {
                    if let Some(rest) = other.strip_prefix("drag-move-selected ") {
                        let mut parts = rest.split_whitespace();
                        if let Some(d_str) = parts.next()
                            && let Some(target_date) = CivilDate::parse(d_str)
                            && let Some(ev) = self.selected_event().cloned()
                        {
                            let new_start = parts.next().and_then(CivilTime::parse);
                            self.apply_drag_reschedule(
                                &ev.uid,
                                ev.start_date,
                                target_date,
                                new_start,
                                cx,
                            );
                        }
                    } else if let Some(rest) = other.strip_prefix("drag-resize-selected ")
                        && let Some(new_end) = CivilTime::parse(rest.trim())
                        && let Some(uid) = self.selected_event_uid.clone()
                    {
                        self.apply_drag_resize(&uid, new_end, cx);
                    } else if let Some(rest) = other.strip_prefix("drag-create ") {
                        let mut parts = rest.split_whitespace();
                        if let (Some(d_s), Some(st_s), Some(et_s)) =
                            (parts.next(), parts.next(), parts.next())
                            && let (Some(d), Some(st), Some(et)) = (
                                CivilDate::parse(d_s),
                                CivilTime::parse(st_s),
                                CivilTime::parse(et_s),
                            )
                        {
                            self.open_new_event_modal_range(d, st, et, cx);
                        }
                    } else if other == "open-date-picker" {
                        self.toggle_event_picker(EventPicker::Date, cx);
                    } else if other == "open-end-date-picker" {
                        self.toggle_event_picker(EventPicker::EndDate, cx);
                    } else if other == "open-start-picker" {
                        self.toggle_event_picker(EventPicker::StartTime, cx);
                    } else if other == "open-end-picker" {
                        self.toggle_event_picker(EventPicker::EndTime, cx);
                    } else if let Some(rest) = other.strip_prefix("pick-date ")
                        && let Some(d) = CivilDate::parse(rest.trim())
                    {
                        self.pick_event_date(d, cx);
                    } else if let Some(rest) = other.strip_prefix("set-end-date ")
                        && let Some(d) = CivilDate::parse(rest.trim())
                    {
                        self.event_draft.end_date_str = d.to_iso();
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("set-tz ") {
                        let t = rest.trim();
                        self.event_draft.tzid = if t.is_empty() || t.eq_ignore_ascii_case("local") {
                            None
                        } else {
                            Some(t.to_string())
                        };
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("open-ics ") {
                        let p = PathBuf::from(rest.trim());
                        self.open_ics_import_preview(&p, cx);
                    } else if let Some(rest) = other.strip_prefix("toggle-task ") {
                        self.toggle_task_completion(rest.trim(), cx);
                    } else if let Some(rest) = other.strip_prefix("pick-start ")
                        && let Some(t) = CivilTime::parse(rest.trim())
                    {
                        self.pick_event_time(false, t, cx);
                    } else if let Some(rest) = other.strip_prefix("pick-end ")
                        && let Some(t) = CivilTime::parse(rest.trim())
                    {
                        self.pick_event_time(true, t, cx);
                    } else if let Some(rest) = other.strip_prefix("search ") {
                        self.set_active_field(ActiveField::Search);
                        self.search_query = rest.trim().to_string();
                        self.sync_search_selection();
                        cx.notify();
                    } else if other == "search-jump" {
                        if let Some(first_uid) = self
                            .workspace
                            .search_events(&self.search_query)
                            .first()
                            .map(|e| e.uid.clone())
                        {
                            self.jump_to_event(&first_uid, cx);
                        }
                    } else if other == "clear-search" {
                        self.clear_search(cx);
                    } else if let Some(rest) = other.strip_prefix("set-repeat ") {
                        self.event_draft.repeat = match rest.trim() {
                            "daily" => Some(Frequency::Daily),
                            "weekly" => Some(Frequency::Weekly),
                            "monthly" => Some(Frequency::Monthly),
                            "yearly" => Some(Frequency::Yearly),
                            _ => None,
                        };
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("set-alert ") {
                        self.event_draft.alert_minutes = rest.trim().parse::<u32>().ok();
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("toggle-calendar ") {
                        let cid = rest.trim();
                        if let Some(c) = self.workspace.calendars.iter_mut().find(|c| c.id == cid) {
                            c.visible = !c.visible;
                        }
                        if let Some(sel) = self.selected_event()
                            && self
                                .workspace
                                .calendar_by_id(&sel.calendar_id)
                                .is_some_and(|c| !c.visible)
                        {
                            self.selected_event_uid = self.workspace.first_visible_event_uid();
                        }
                        self.persist_if_writable();
                        self.rebuild_menus();
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("add-attendee ") {
                        self.event_draft.attendee_input = rest.trim().to_string();
                        self.add_draft_attendees_from_input(cx);
                    } else if let Some(rest) = other.strip_prefix("remove-attendee ") {
                        let target = rest.trim();
                        if let Some(idx) = self
                            .event_draft
                            .attendees
                            .iter()
                            .position(|a| a.email.eq_ignore_ascii_case(target))
                        {
                            self.remove_draft_attendee(idx, cx);
                        }
                    } else if let Some(rest) = other.strip_prefix("scroll-grid ")
                        && let Ok(h) = rest.trim().parse::<u16>()
                    {
                        self.grid_scroll_hour = h.min(24 - GRID_VISIBLE_HOURS);
                        cx.notify();
                    }
                }
            },
            E2eAction::Marker(path) => {
                let modal = match &self.modal {
                    ActiveModal::None => "none",
                    ActiveModal::EditEvent { .. } => "edit_event",
                    ActiveModal::RecurringEditChoice { .. } => "recurring_choice",
                    ActiveModal::ConfirmDelete { .. } => "confirm_delete",
                    ActiveModal::AddAccount => "add_account",
                    ActiveModal::ManageAccounts => "manage_accounts",
                    ActiveModal::ConfirmRemoveAccount { .. } => "confirm_remove_account",
                    ActiveModal::EditLocalCalendar { .. } => "edit_local_calendar",
                    ActiveModal::ConfirmDeleteCalendar { .. } => "confirm_delete_calendar",
                    ActiveModal::ImportIcs { .. } => "import_ics",
                };
                let picker = match self.event_picker {
                    EventPicker::None => "none",
                    EventPicker::Date => "date",
                    EventPicker::EndDate => "end_date",
                    EventPicker::StartTime => "start_time",
                    EventPicker::EndTime => "end_time",
                    EventPicker::Timezone => "timezone",
                };
                let view = match self.view_mode {
                    CalendarViewMode::Day => "day",
                    CalendarViewMode::Week => "week",
                    CalendarViewMode::Month => "month",
                    CalendarViewMode::Year => "year",
                };
                let sel_info = self
                    .selected_event()
                    .map(|e| {
                        let rsvp_str = match self.workspace.event_self_rsvp(e) {
                            Some(AttendeeStatus::Accepted) => "accepted",
                            Some(AttendeeStatus::Tentative) => "maybe",
                            Some(AttendeeStatus::Declined) => "declined",
                            Some(AttendeeStatus::NeedsAction) => "pending",
                            None => "none",
                        };
                        format!(
                            "{} {}..{} end_date={} tz={} exdates={} attendees={} rsvp={}",
                            e.start_date,
                            e.start_time,
                            e.end_time,
                            e.end_date,
                            e.tzid.as_deref().unwrap_or("local"),
                            e.exdates.len(),
                            e.attendees.len(),
                            rsvp_str
                        )
                    })
                    .unwrap_or_else(|| "none".to_string());
                let search_hits = self.workspace.search_events(&self.search_query).len();
                let content = format!(
                    "events={} accounts={} calendars={} tasks_grid={} offline={} view={} focus={} modal={} picker={} search_hits={} draft={} {}..{} draft_end={} selected={}\n",
                    self.workspace.events.len(),
                    self.workspace.accounts.len(),
                    self.workspace.calendars.len(),
                    self.show_tasks_on_grid,
                    self.pending_offline_ops,
                    view,
                    self.focus_date,
                    modal,
                    picker,
                    search_hits,
                    self.event_draft.date_str,
                    self.event_draft.start_str,
                    self.event_draft.end_str,
                    self.event_draft.end_date_str,
                    sel_info
                );
                write_e2e_marker(&path, &content);
            }
        }
    }

    fn handle_named_key(&mut self, key: &str, shift: bool, cx: &mut Context<Self>) {
        match key {
            "escape" => {
                if self.event_drag.take().is_some() {
                    // Cancel active event drag without modifying the event.
                } else if self.event_picker != EventPicker::None {
                    self.event_picker = EventPicker::None;
                } else if self.menu_state.open_menu.is_some() {
                    self.menu_state.close();
                } else if self.context_menu.is_some() || self.cal_context_menu.is_some() {
                    self.context_menu = None;
                    self.cal_context_menu = None;
                } else if matches!(self.modal, ActiveModal::ConfirmRemoveAccount { .. }) {
                    self.modal = ActiveModal::ManageAccounts;
                } else if self.modal != ActiveModal::None {
                    self.close_modal();
                    self.drain_pending_ics_if_idle(cx);
                } else if self.search_dropdown_open || !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.search_dropdown_open = false;
                    if self.active_field == ActiveField::Search {
                        self.set_active_field(ActiveField::None);
                    }
                } else if self.active_field != ActiveField::None {
                    self.set_active_field(ActiveField::None);
                }
                cx.notify();
            }
            "tab" if matches!(self.modal, ActiveModal::EditEvent { .. }) => {
                let fields: &[ActiveField] = if self.event_draft.all_day {
                    &[
                        ActiveField::EvTitle,
                        ActiveField::EvDate,
                        ActiveField::EvEndDate,
                        ActiveField::EvLocation,
                        ActiveField::EvNotes,
                        ActiveField::EvAttendee,
                    ]
                } else {
                    &[
                        ActiveField::EvTitle,
                        ActiveField::EvDate,
                        ActiveField::EvEndDate,
                        ActiveField::EvStart,
                        ActiveField::EvEnd,
                        ActiveField::EvLocation,
                        ActiveField::EvNotes,
                        ActiveField::EvAttendee,
                    ]
                };
                let cur = fields.iter().position(|&f| f == self.active_field).unwrap_or(0);
                let next = if shift {
                    (cur + fields.len() - 1) % fields.len()
                } else {
                    (cur + 1) % fields.len()
                };
                self.set_active_field(fields[next]);
                // Keep inline pickers closed during keyboard Tab navigation so typing works seamlessly.
                self.event_picker = EventPicker::None;
                cx.notify();
            }
            "tab" if self.modal == ActiveModal::AddAccount => {
                let fields: &[ActiveField] = match self.account_draft.provider {
                    AccountProvider::GoogleCalendar if self.account_draft.show_advanced_oauth => &[
                        ActiveField::AccName,
                        ActiveField::AccOAuthClientId,
                        ActiveField::AccOAuthClientSecret,
                    ],
                    AccountProvider::GoogleCalendar => &[ActiveField::AccName],
                    AccountProvider::AppleIcloud => &[
                        ActiveField::AccName,
                        ActiveField::AccUser,
                        ActiveField::AccSecret,
                    ],
                    AccountProvider::IcsSubscription => &[ActiveField::AccUrl, ActiveField::AccName],
                    _ => &[
                        ActiveField::AccUrl,
                        ActiveField::AccName,
                        ActiveField::AccUser,
                        ActiveField::AccSecret,
                    ],
                };
                let cur = fields.iter().position(|&f| f == self.active_field).unwrap_or(0);
                let next = if shift {
                    (cur + fields.len() - 1) % fields.len()
                } else {
                    (cur + 1) % fields.len()
                };
                self.set_active_field(fields[next]);
                cx.notify();
            }
            "enter" | "return" => match self.modal.clone() {
                ActiveModal::EditEvent { .. } => {
                    if self.active_field == ActiveField::EvAttendee
                        && !self.event_draft.attendee_input.trim().is_empty()
                    {
                        self.add_draft_attendees_from_input(cx);
                    } else {
                        self.commit_event_draft(cx);
                    }
                }
                ActiveModal::RecurringEditChoice {
                    uid,
                    occurrence_date,
                    ..
                } => {
                    if let Some(ev) = self.workspace.event_by_uid(&uid).cloned() {
                        self.open_edit_event_modal_direct(ev, Some(occurrence_date), cx);
                    }
                }
                ActiveModal::ConfirmDelete { is_recurring, .. } => {
                    self.confirm_delete_event_scoped(is_recurring, cx);
                }
                ActiveModal::ConfirmRemoveAccount { .. } => self.confirm_remove_account(cx),
                ActiveModal::EditLocalCalendar { .. } => self.commit_local_calendar_draft(cx),
                ActiveModal::ConfirmDeleteCalendar { .. } => self.confirm_delete_local_calendar(cx),
                ActiveModal::ImportIcs { .. } => self.confirm_import_ics(cx),
                ActiveModal::ManageAccounts => {
                    self.close_modal();
                    cx.notify();
                }
                ActiveModal::AddAccount => {
                    if self.account_draft.provider == AccountProvider::GoogleCalendar {
                        self.start_google_oauth_sign_in(cx);
                    } else {
                        self.commit_add_account(cx);
                    }
                }
                ActiveModal::None if self.active_field == ActiveField::Search => {
                    if let Some(first_uid) = self
                        .workspace
                        .search_events(&self.search_query)
                        .first()
                        .map(|e| e.uid.clone())
                    {
                        self.jump_to_event(&first_uid, cx);
                    }
                }
                ActiveModal::None => {}
            },
            "delete" if self.modal == ActiveModal::None && self.active_field == ActiveField::None => {
                self.dispatch_cmd(CalCmd::DeleteSelected, cx);
            }
            "backspace" => {
                self.backspace_active_field();
                cx.notify();
            }
            "left" if self.active_field == ActiveField::None && self.modal == ActiveModal::None => {
                self.dispatch_cmd(CalCmd::GoPrev, cx);
            }
            "right" if self.active_field == ActiveField::None && self.modal == ActiveModal::None => {
                self.dispatch_cmd(CalCmd::GoNext, cx);
            }
            _ => {}
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let mods = &event.keystroke.modifiers;
        #[cfg(target_os = "haiku")]
        let cmd_mod = mods.platform || mods.control;
        #[cfg(not(target_os = "haiku"))]
        let cmd_mod = mods.alt || mods.control || mods.platform;

        let key = event.keystroke.key.as_str();
        if key == "escape" {
            self.handle_named_key("escape", false, cx);
            return;
        }
        if cmd_mod {
            let in_modal = self.modal != ActiveModal::None;
            let typing = self.active_field != ActiveField::None;
            match key {
                "q" => self.dispatch_cmd(CalCmd::Quit, cx),
                "z" if !in_modal && !typing && mods.shift => self.dispatch_cmd(CalCmd::Redo, cx),
                "z" if !in_modal && !typing => self.dispatch_cmd(CalCmd::Undo, cx),
                "n" if !in_modal && !typing => self.dispatch_cmd(CalCmd::NewEvent, cx),
                "e" if !in_modal && !typing => self.dispatch_cmd(CalCmd::EditSelected, cx),
                "c" if !in_modal && !typing => {
                    self.dispatch_cmd(CalCmd::CopyTitle, cx);
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(txt) = item.text()
                    {
                        let zero_txt = zeroize::Zeroizing::new(txt);
                        self.insert_into_active_field(&zero_txt);
                        cx.notify();
                    }
                }
                "a" if !in_modal && !typing => self.dispatch_cmd(CalCmd::OpenAddAccount, cx),
                "r" if !in_modal && !typing => self.dispatch_cmd(CalCmd::SyncAll, cx),
                "t" if !in_modal && !typing => self.dispatch_cmd(CalCmd::GoToday, cx),
                "f" if !in_modal => self.dispatch_cmd(CalCmd::FocusSearch, cx),
                "1" if !in_modal && !typing => self.dispatch_cmd(CalCmd::ViewDay, cx),
                "2" if !in_modal && !typing => self.dispatch_cmd(CalCmd::ViewWeek, cx),
                "3" if !in_modal && !typing => self.dispatch_cmd(CalCmd::ViewMonth, cx),
                "4" if !in_modal && !typing => self.dispatch_cmd(CalCmd::ViewYear, cx),
                _ => {}
            }
            return;
        }
        if matches!(
            key,
            "tab" | "enter" | "return" | "backspace" | "delete" | "left" | "right"
        ) {
            self.handle_named_key(key, mods.shift, cx);
            return;
        }
        if !mods.control
            && !mods.platform
            && let Some(ch) = event.keystroke.key_char.as_deref()
            && !ch.is_empty()
            && !ch.chars().any(char::is_control)
        {
            self.insert_into_active_field(ch);
            cx.notify();
        }
    }

    fn clear_active_field(&mut self) {
        if self.active_field != ActiveField::None {
            self.caret_blink.reset();
        }
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => {
                self.search_query.clear();
                self.search_dropdown_open = false;
            }
            ActiveField::EvTitle => self.event_draft.title.clear(),
            ActiveField::EvDate => self.event_draft.date_str.clear(),
            ActiveField::EvEndDate => self.event_draft.end_date_str.clear(),
            ActiveField::EvStart => self.event_draft.start_str.clear(),
            ActiveField::EvEnd => self.event_draft.end_str.clear(),
            ActiveField::EvLocation => self.event_draft.location.clear(),
            ActiveField::EvNotes => self.event_draft.notes.clear(),
            ActiveField::EvAttendee => {
                self.event_draft.attendee_input.clear();
                self.event_draft.attendee_error = None;
            }
            ActiveField::AccName => self.account_draft.display_name.clear(),
            ActiveField::AccUrl => self.account_draft.server_url.clear(),
            ActiveField::AccUser => self.account_draft.username.clear(),
            ActiveField::AccSecret => self.account_draft.secret.clear(),
            ActiveField::AccOAuthClientId => self.account_draft.oauth_client_id.clear(),
            ActiveField::AccOAuthClientSecret => self.account_draft.oauth_client_secret.clear(),
            ActiveField::CalName => self.cal_draft_name.clear(),
        }
    }

    fn insert_into_active_field(&mut self, text: &str) {
        if self.active_field != ActiveField::None {
            self.caret_blink.reset();
        }
        let clean = zeroize::Zeroizing::new(
            sanitize_display_text(text, false)
                .chars()
                .take(512)
                .collect::<String>(),
        );
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => {
                self.search_query.push_str(&clean);
                self.sync_search_selection();
            }
            ActiveField::EvTitle => self.event_draft.title.push_str(&clean),
            ActiveField::EvDate => self.event_draft.date_str.push_str(&clean),
            ActiveField::EvEndDate => self.event_draft.end_date_str.push_str(&clean),
            ActiveField::EvStart => self.event_draft.start_str.push_str(&clean),
            ActiveField::EvEnd => self.event_draft.end_str.push_str(&clean),
            ActiveField::EvLocation => self.event_draft.location.push_str(&clean),
            ActiveField::EvNotes => self.event_draft.notes.push_str(&clean),
            ActiveField::EvAttendee => {
                self.event_draft.attendee_input.push_str(&clean);
                self.event_draft.attendee_error = None;
            }
            ActiveField::AccName => self.account_draft.display_name.push_str(&clean),
            ActiveField::AccUrl => self.account_draft.server_url.push_str(&clean),
            ActiveField::AccUser => self.account_draft.username.push_str(&clean),
            ActiveField::AccSecret => self.account_draft.secret.push_str(&clean),
            ActiveField::AccOAuthClientId => self.account_draft.oauth_client_id.push_str(&clean),
            ActiveField::AccOAuthClientSecret => {
                self.account_draft.oauth_client_secret.push_str(&clean);
            }
            ActiveField::CalName => self.cal_draft_name.push_str(&clean),
        }
    }

    fn backspace_active_field(&mut self) {
        if self.active_field != ActiveField::None {
            self.caret_blink.reset();
        }
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => {
                self.search_query.pop();
                self.sync_search_selection();
            }
            ActiveField::EvTitle => {
                self.event_draft.title.pop();
            }
            ActiveField::EvDate => {
                self.event_draft.date_str.pop();
            }
            ActiveField::EvEndDate => {
                self.event_draft.end_date_str.pop();
            }
            ActiveField::EvStart => {
                self.event_draft.start_str.pop();
            }
            ActiveField::EvEnd => {
                self.event_draft.end_str.pop();
            }
            ActiveField::EvLocation => {
                self.event_draft.location.pop();
            }
            ActiveField::EvNotes => {
                self.event_draft.notes.pop();
            }
            ActiveField::EvAttendee => {
                self.event_draft.attendee_input.pop();
                self.event_draft.attendee_error = None;
            }
            ActiveField::AccName => {
                self.account_draft.display_name.pop();
            }
            ActiveField::AccUrl => {
                self.account_draft.server_url.pop();
            }
            ActiveField::AccUser => {
                self.account_draft.username.pop();
            }
            ActiveField::AccSecret => {
                self.account_draft.secret.pop();
            }
            ActiveField::AccOAuthClientId => {
                self.account_draft.oauth_client_id.pop();
            }
            ActiveField::AccOAuthClientSecret => {
                self.account_draft.oauth_client_secret.pop();
            }
            ActiveField::CalName => {
                self.cal_draft_name.pop();
            }
        }
    }
}

impl Focusable for CalendarView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for CalendarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for evicted in drain_evicted_aa_images() {
            let _ = window.drop_image(evicted);
        }

        let dark = self.is_dark();
        let bg_chrome = self.theme.panel_bg;
        let bg_toolbar = lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, 0.35);
        let bg_sidebar = lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, 0.25);
        let bg_canvas = self.theme.doc_bg;
        let bg_inspector = lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, if dark { 0.14 } else { 0.60 });
        let bg_card = if dark {
            lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, 0.35)
        } else {
            self.theme.doc_bg
        };
        let border = self.theme.control_border;
        let hairline = lerp_rgb(border, bg_canvas, 0.55);
        let fg = self.theme.panel_text;
        let muted = lerp_rgb(fg, bg_card, 0.45);
        let accent = COLOR_BLUE;
        let danger = 0xD93838;

        let font_sz = self.theme.plain_font_size.clamp(12.0, 22.0);
        let ui_scale = (font_sz / 12.0).clamp(1.0, 1.8);
        let s = |v: f32| (v * ui_scale).round();
        let small_sz = (font_sz * 0.86).round();
        let xs_sz = (font_sz * 0.78).round();

        // 1. Native Haiku Menu Bar
        let entity = cx.entity().clone();
        let entity_h = entity.clone();
        let entity_s = entity.clone();
        let menu_bar = renku_menu_bar_interactive(
            &self.theme,
            &self.menu_state,
            move |idx, _ev, _w, cx| {
                entity.update(cx, |v, cx| {
                    v.search_dropdown_open = false;
                    v.context_menu = None;
                    v.menu_state.toggle(idx);
                    cx.notify();
                });
            },
            move |idx, _w, cx| {
                entity_h.update(cx, |v, cx| {
                    if v.menu_state.open_menu.is_some() && v.menu_state.open_menu != Some(idx) {
                        v.menu_state.open_menu = Some(idx);
                        cx.notify();
                    }
                });
            },
            move |m_idx, i_idx, _ev, _w, cx| {
                entity_s.update(cx, |v, cx| {
                    if let Some(Some(cmd)) = v
                        .menu_commands
                        .get(m_idx)
                        .and_then(|m| m.get(i_idx))
                        .copied()
                    {
                        v.dispatch_cmd(cmd, cx);
                    }
                });
            },
        );

        // 2. Icon-free BeOS Top Toolbar (Day|Week|Month|Year  < Today >   December 2026   Search  + New Event)
        let seg_btn = |id: &'static str, label: String, active: bool, cmd: CalCmd, cx: &mut Context<Self>| {
            div()
                .id(id)
                .h(px(s(24.0)))
                .px(px(s(10.0)))
                .rounded(px(5.0))
                .bg(rgb(if active { bg_card } else { bg_chrome }))
                .when_else(
                    active,
                    |d| d.border_1().border_color(rgb(border)).font_weight(FontWeight::SEMIBOLD),
                    |d| d,
                )
                .flex()
                .items_center()
                .text_size(px(small_sz))
                .text_color(rgb(if active { fg } else { muted }))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _ev, _w, cx| this.dispatch_cmd(cmd, cx)))
                .child(label)
        };

        let view_switcher = div()
            .p(px(2.0))
            .rounded(px(6.0))
            .bg(rgb(bg_chrome))
            .border_1()
            .border_color(rgb(border))
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(seg_btn(
                "cal-v-day",
                self.tr("Day").to_string(),
                self.view_mode == CalendarViewMode::Day,
                CalCmd::ViewDay,
                cx,
            ))
            .child(seg_btn(
                "cal-v-week",
                self.tr("Week").to_string(),
                self.view_mode == CalendarViewMode::Week,
                CalCmd::ViewWeek,
                cx,
            ))
            .child(seg_btn(
                "cal-v-month",
                self.tr("Month").to_string(),
                self.view_mode == CalendarViewMode::Month,
                CalCmd::ViewMonth,
                cx,
            ))
            .child(seg_btn(
                "cal-v-year",
                self.tr("Year").to_string(),
                self.view_mode == CalendarViewMode::Year,
                CalCmd::ViewYear,
                cx,
            ));

        let nav_group = div()
            .h(px(s(28.0)))
            .rounded(px(6.0))
            .bg(rgb(bg_card))
            .border_1()
            .border_color(rgb(border))
            .flex()
            .items_center()
            .child(
                div()
                    .id("cal-nav-prev")
                    .w(px(s(26.0)))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::GoPrev, cx)))
                    .child(
                        img(cal_icon_image(CalIcon::ChevronLeft, s(12.0) as u32, fg))
                            .w(px(s(12.0)))
                            .h(px(s(12.0))),
                    ),
            )
            .child(div().w(px(1.0)).h(px(s(16.0))).bg(rgb(hairline)))
            .child(
                div()
                    .id("cal-nav-today")
                    .px(px(s(10.0)))
                    .h_full()
                    .flex()
                    .items_center()
                    .text_size(px(small_sz))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::GoToday, cx)))
                    .child(self.tr("Today").to_string()),
            )
            .child(div().w(px(1.0)).h(px(s(16.0))).bg(rgb(hairline)))
            .child(
                div()
                    .id("cal-nav-next")
                    .w(px(s(26.0)))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::GoNext, cx)))
                    .child(
                        img(cal_icon_image(CalIcon::ChevronRight, s(12.0) as u32, fg))
                            .w(px(s(12.0)))
                            .h(px(s(12.0))),
                    ),
            );

        let header_title = if self.view_mode == CalendarViewMode::Year {
            format!("{}", self.focus_date.year)
        } else {
            self.catalog
                .format_month_year(self.focus_date.year, self.focus_date.month)
        };

        let caret_active = self.has_active_text_caret();
        self.caret_blink.ensure(caret_active, cx);
        let caret_visible = caret_active && self.caret_blink.is_visible();

        let search_focused = self.active_field == ActiveField::Search;
        let has_query = !self.search_query.is_empty();
        let mut search_wrap = div().relative().child(
            div()
                .id("cal-search")
                .w(px(s(192.0)))
                .h(px(s(28.0)))
                .px(px(s(8.0)))
                .rounded(px(6.0))
                .bg(rgb(bg_card))
                .border_1()
                .border_color(rgb(if search_focused { accent } else { border }))
                .flex()
                .items_center()
                .gap(px(5.0))
                .cursor_text()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.set_active_field(ActiveField::Search);
                        if !this.search_query.trim().is_empty() {
                            this.search_dropdown_open = true;
                        }
                        cx.notify();
                    }),
                )
                .child(
                    img(cal_icon_image(CalIcon::Search, s(13.0) as u32, muted))
                        .w(px(s(13.0)))
                        .h(px(s(13.0))),
                )
                .child(render_text_with_caret(
                    self.search_query.clone(),
                    Some(self.tr("Search events…").to_string()),
                    search_focused,
                    caret_visible,
                    small_sz,
                    fg,
                    muted,
                    fg,
                ))
                .when(has_query, |el| {
                    el.child(
                        div()
                            .id("cal-search-clear")
                            .w(px(s(16.0)))
                            .h(px(s(16.0)))
                            .rounded(px(8.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                cx.stop_propagation();
                                this.clear_search(cx);
                            }))
                            .child("×"),
                    )
                }),
        );

        if self.search_dropdown_open
            && !self.search_query.trim().is_empty()
            && self.modal == ActiveModal::None
        {
            let hits = self.workspace.search_events(&self.search_query);
            let mut list = div()
                .w(px(s(280.0)))
                .p(px(s(6.0)))
                .rounded(px(7.0))
                .bg(rgb(bg_card))
                .border_1()
                .border_color(rgb(border))
                .shadow_md()
                .flex()
                .flex_col()
                .gap(px(2.0));
            if hits.is_empty() {
                list = list.child(
                    div()
                        .px(px(s(8.0)))
                        .py(px(s(8.0)))
                        .text_size(px(xs_sz))
                        .text_color(rgb(muted))
                        .child(self.tr("No matching events.").to_string()),
                );
            } else {
                for (idx, ev) in hits.iter().take(8).enumerate() {
                    let uid = ev.uid.clone();
                    let col_rgb = self
                        .workspace
                        .calendar_by_id(&ev.calendar_id)
                        .map_or(accent, |c| c.color_rgb);
                    let when = if ev.all_day {
                        format!("{} · {}", ev.start_date, self.tr("All-day"))
                    } else {
                        format!("{} · {}–{}", ev.start_date, ev.start_time, ev.end_time)
                    };
                    list = list.child(
                        div()
                            .id(("cal-search-hit", idx))
                            .px(px(s(8.0)))
                            .py(px(s(5.0)))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .gap(px(s(7.0)))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    this.jump_to_event(&uid, cx);
                                }),
                            )
                            .child(
                                div()
                                    .w(px(s(8.0)))
                                    .h(px(s(8.0)))
                                    .flex_shrink_0()
                                    .rounded(px(4.0))
                                    .bg(rgb(col_rgb)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .text_size(px(small_sz))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(fg))
                                            .child(ev.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px((xs_sz * 0.92).round()))
                                            .text_color(rgb(muted))
                                            .child(when),
                                    ),
                            ),
                    );
                }
            }
            search_wrap = search_wrap.child(
                deferred(
                    div()
                        .absolute()
                        .top(px(s(32.0)))
                        .right_0()
                        .occlude()
                        .child(list),
                )
                .with_priority(24),
            );
        }
        let search_box = search_wrap;

        let toolbar = div()
            .h(px(s(44.0)))
            .px(px(s(12.0)))
            .bg(rgb(bg_toolbar))
            .border_b_1()
            .border_color(rgb(border))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(view_switcher)
                    .child(nav_group),
            )
            .child(
                div()
                    .text_size(px((font_sz * 1.32).round()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child(header_title),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(search_box)
                    .child(
                        div()
                            .id("cal-btn-new")
                            .h(px(s(28.0)))
                            .px(px(s(12.0)))
                            .rounded(px(6.0))
                            .bg(rgb(accent))
                            .flex()
                            .items_center()
                            .text_size(px(small_sz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFFFF))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.dispatch_cmd(CalCmd::NewEvent, cx);
                            }))
                            .child(self.tr("+ New Event").to_string()),
                    ),
            );

        // 3. Left Sidebar: Mini Month Calendar + Account Sections + Footer (+ Add Account... / Synced)
        let sidebar = self.render_sidebar(bg_sidebar, bg_card, border, hairline, fg, muted, accent, font_sz, small_sz, xs_sz, s, cx);

        // 4. Center Main Canvas (Week / Day / Month / Year)
        let center = match self.view_mode {
            CalendarViewMode::Week => self.render_week_view(bg_canvas, bg_toolbar, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx),
            CalendarViewMode::Day => self.render_day_view(bg_canvas, bg_toolbar, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx),
            CalendarViewMode::Month => self.render_month_view(bg_canvas, bg_toolbar, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx),
            CalendarViewMode::Year => self.render_year_view(bg_canvas, bg_card, border, fg, muted, accent, font_sz, small_sz, xs_sz, s, cx),
        };

        // 5. Right Inspector Panel
        let inspector = self.render_inspector(bg_inspector, bg_card, border, hairline, fg, muted, accent, danger, dark, font_sz, small_sz, xs_sz, s, cx);

        let active_drag_cursor = self.active_drag().map(|d| match d.kind {
            DragKind::ResizeEnd => CursorStyle::ResizeUpDown,
            _ => CursorStyle::ClosedHand,
        });

        let mut root = div()
            .id("cal-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(bg_chrome))
            .text_color(rgb(fg))
            .when_some(active_drag_cursor, |el, c| el.cursor(c))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .child(menu_bar)
            .child(toolbar)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .child(sidebar)
                    .child(center)
                    .child(inspector),
            );

        if let Some((cx_x, cx_y, ref cal_id_ref)) = self.cal_context_menu {
            let cid = cal_id_ref.clone();
            let cal_name = self
                .workspace
                .calendar_by_id(&cid)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            let local_cnt = self
                .workspace
                .calendars
                .iter()
                .filter(|c| self.workspace.is_local_calendar(&c.id))
                .count();
            let can_del = local_cnt > 1;
            let items = vec![
                MenuItem::action(self.tr("Rename / Change Color…")),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete Calendar…")).with_enabled(can_del),
            ];
            let vp = window.viewport_size();
            let vp_w: f32 = vp.width.into();
            let vp_h: f32 = vp.height.into();
            let menu_w = s(248.0);
            let menu_h = s(92.0);
            let x = if vp_w.is_finite() && vp_w > menu_w + 16.0 {
                cx_x.clamp(8.0, vp_w - menu_w - 8.0)
            } else {
                cx_x.max(8.0)
            };
            let y = if vp_h.is_finite() && vp_h > menu_h + 16.0 {
                cx_y.clamp(8.0, vp_h - menu_h - 8.0)
            } else {
                cx_y.max(8.0)
            };
            let entity_ctx = cx.entity().clone();
            root = root
                .child(
                    div()
                        .id("cal-src-ctx-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _w, cx| {
                                this.cal_context_menu = None;
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _ev, _w, cx| {
                                this.cal_context_menu = None;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    deferred(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(y))
                            .occlude()
                            .child(renku_popup_menu_items(
                                &self.theme,
                                &items,
                                None,
                                menu_w,
                                move |idx, _ev, _w, cx| {
                                    entity_ctx.update(cx, |v, cx| {
                                        v.cal_context_menu = None;
                                        match idx {
                                            0 => v.open_local_calendar_modal(Some(cid.clone()), cx),
                                            2 if can_del => {
                                                v.modal = ActiveModal::ConfirmDeleteCalendar {
                                                    calendar_id: cid.clone(),
                                                    name: cal_name.clone(),
                                                };
                                                cx.notify();
                                            }
                                            _ => cx.notify(),
                                        }
                                    });
                                },
                            )),
                    )
                    .with_priority(25),
                );
        }

        // Context menu backdrop & viewport-clamped, occluded popup
        if let Some(ref popup) = self.context_menu {
            let uid = popup.event_uid.clone();
            let can_edit = !self.workspace.is_event_read_only(&uid);
            let items = vec![
                MenuItem::action(self.tr("Edit Event"))
                    .with_shortcut("Alt+E")
                    .with_enabled(can_edit),
                MenuItem::action(self.tr("Copy Title")).with_shortcut("Alt+C"),
                MenuItem::action(self.tr("Copy Details")),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete"))
                    .with_shortcut("Del")
                    .with_enabled(can_edit),
            ];
            let vp = window.viewport_size();
            let vp_w: f32 = vp.width.into();
            let vp_h: f32 = vp.height.into();
            let menu_w = s(204.0);
            let item_h = (self.theme.plain_font_size + 10.0).ceil();
            let menu_h = item_h * 4.0 + 18.0;
            let x = if vp_w.is_finite() && vp_w > menu_w + 16.0 {
                popup.x.clamp(8.0, vp_w - menu_w - 8.0)
            } else {
                popup.x.max(8.0)
            };
            let y = if vp_h.is_finite() && vp_h > menu_h + 16.0 {
                popup.y.clamp(8.0, vp_h - menu_h - 8.0)
            } else {
                popup.y.max(8.0)
            };
            let entity_ctx = cx.entity().clone();
            root = root
                .child(
                    div()
                        .id("cal-ctx-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _w, cx| {
                                this.context_menu = None;
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _ev, _w, cx| {
                                this.context_menu = None;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    deferred(
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(y))
                            .occlude()
                            .child(renku_popup_menu_items(
                                &self.theme,
                                &items,
                                None,
                                menu_w,
                                move |idx, _ev, _w, cx| {
                                    entity_ctx.update(cx, |v, cx| {
                                        v.selected_event_uid = Some(uid.clone());
                                        let cmd = match idx {
                                            0 => Some(CalCmd::EditSelected),
                                            1 => Some(CalCmd::CopyTitle),
                                            2 => Some(CalCmd::CopyDetails),
                                            4 => Some(CalCmd::DeleteSelected),
                                            _ => None,
                                        };
                                        if let Some(c) = cmd {
                                            v.dispatch_cmd(c, cx);
                                        }
                                    });
                                },
                            )),
                    )
                    .with_priority(25),
                );
        }

        // Native menu bar backdrop
        let entity_b = cx.entity().clone();
        if let Some(backdrop) = renku_menu_bar_backdrop(
            &self.theme,
            self.menu_state.open_menu.is_some(),
            move |_ev, _w, cx| {
                entity_b.update(cx, |v, cx| {
                    v.menu_state.close();
                    cx.notify();
                });
            },
        ) {
            root = root.child(backdrop);
        }

        // Active modal overlay (Add Account / New or Edit Event / Confirm Delete)
        if self.modal != ActiveModal::None {
            let vp_h: f32 = window.viewport_size().height.into();
            let max_modal_h = if vp_h.is_finite() && vp_h > 200.0 {
                (vp_h * 0.92).max(300.0)
            } else {
                600.0
            };
            root = root.child(self.render_modal(bg_card, bg_inspector, border, hairline, fg, muted, accent, danger, dark, caret_visible, font_sz, small_sz, xs_sz, max_modal_h, s, cx));
        }

        // Toast notification pill (rendered after modals so validation feedback appears above backdrop;
        // uses a one-shot expiry timer for zero idle wakeups)
        if let Some((ref msg, until)) = self.toast_msg {
            let now = Instant::now();
            if now >= until {
                self.toast_msg = None;
                self.toast_expiry_scheduled = None;
            } else {
                if self.toast_expiry_scheduled != Some(until) {
                    self.toast_expiry_scheduled = Some(until);
                    let delay = until.saturating_duration_since(now);
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = this.update(cx, |v, cx| {
                            if let Some((_, u)) = v.toast_msg
                                && Instant::now() >= u
                            {
                                v.toast_msg = None;
                                v.toast_expiry_scheduled = None;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
                let toast_pill = div()
                    .id("cal-toast")
                    .px(px(s(12.0)))
                    .py(px(s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(if dark { 0x262930 } else { 0x1F242D }))
                    .text_size(px(small_sz))
                    .text_color(rgb(0xFFFFFF))
                    .child(msg.clone());
                if self.modal != ActiveModal::None {
                    root = root.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom(px(s(14.0)))
                            .flex()
                            .justify_center()
                            .child(toast_pill),
                    );
                } else {
                    root = root.child(
                        div()
                            .absolute()
                            .bottom(px(s(14.0)))
                            .right(px(s(290.0)))
                            .child(toast_pill),
                    );
                }
            }
        }

        root
    }
}

impl CalendarView {
    #[allow(clippy::too_many_arguments)]
    fn render_sidebar(
        &self,
        bg_sidebar: u32,
        bg_card: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mini_title = self
            .catalog
            .format_month_year(self.mini_month_year, self.mini_month);
        let grid = CivilDate::month_grid_42(self.mini_month_year, self.mini_month);
        let wd_keys = ["M", "T", "W", "Th", "F", "S", "Su"];

        let mut mini_cal = div()
            .p(px(s(12.0)))
            .border_b_1()
            .border_color(rgb(hairline))
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(font_sz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(mini_title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id("mini-prev")
                                    .w(px(s(20.0)))
                                    .h(px(s(20.0)))
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            let d = CivilDate::new(this.mini_month_year, this.mini_month, 1)
                                                .unwrap_or(this.today)
                                                .add_months(-1);
                                            this.mini_month_year = d.year;
                                            this.mini_month = d.month;
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        img(cal_icon_image(CalIcon::ChevronLeft, s(10.0) as u32, muted))
                                            .w(px(s(10.0)))
                                            .h(px(s(10.0))),
                                    ),
                            )
                            .child(
                                div()
                                    .id("mini-next")
                                    .w(px(s(20.0)))
                                    .h(px(s(20.0)))
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            let d = CivilDate::new(this.mini_month_year, this.mini_month, 1)
                                                .unwrap_or(this.today)
                                                .add_months(1);
                                            this.mini_month_year = d.year;
                                            this.mini_month = d.month;
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        img(cal_icon_image(CalIcon::ChevronRight, s(10.0) as u32, muted))
                                            .w(px(s(10.0)))
                                            .h(px(s(10.0))),
                                    ),
                            ),
                    ),
            )
            .child({
                let mut hdr = div().flex().justify_between();
                for key in wd_keys {
                    hdr = hdr.child(
                        div()
                            .w(px(s(24.0)))
                            .text_center()
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(muted))
                            .child(self.tr(key).to_string()),
                    );
                }
                hdr
            });

        let mini_drop_date = self
            .active_drag()
            .filter(|d| d.over_mini_cal)
            .map(|d| d.target_date);
        let mut mini_rows = div()
            .relative()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(bounds_tracker(self.mini_grid_rect.clone()));
        for row in 0..6 {
            let mut week_row = div().flex().justify_between();
            for col in 0..7 {
                let d = grid[row * 7 + col];
                let in_month = d.month == self.mini_month;
                let is_today = d == self.today;
                let is_focus = d == self.focus_date;
                let is_drop = mini_drop_date == Some(d);
                week_row = week_row.child(
                    div()
                        .id(("mini-day", row * 7 + col))
                        .w(px(s(24.0)))
                        .h(px(s(22.0)))
                        .rounded(px(s(11.0)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(xs_sz))
                        .cursor_pointer()
                        .when(is_drop, |el| {
                            el.bg(rgb(accent))
                                .border_2()
                                .border_color(rgb(0xFFFFFF))
                                .text_color(rgb(0xFFFFFF))
                                .font_weight(FontWeight::BOLD)
                        })
                        .when(!is_drop && is_today, |el| {
                            el.bg(rgb(accent))
                                .text_color(rgb(0xFFFFFF))
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!is_drop && !is_today && is_focus, |el| {
                            el.bg(rgb(bg_card))
                                .border_1()
                                .border_color(rgb(accent))
                                .text_color(rgb(fg))
                        })
                        .when(!is_drop && !is_today && !is_focus, |el| {
                            el.text_color(rgb(if in_month { fg } else { muted }))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.focus_date = d;
                                this.mini_month_year = d.year;
                                this.mini_month = d.month;
                                cx.notify();
                            }),
                        )
                        .child(format!("{}", d.day)),
                );
            }
            mini_rows = mini_rows.child(week_row);
        }
        mini_cal = mini_cal.child(mini_rows);

        // Grouped Account Calendars
        let providers = [
            AccountProvider::Local,
            AccountProvider::GoogleCalendar,
            AccountProvider::AppleIcloud,
            AccountProvider::CalDav,
            AccountProvider::IcsSubscription,
        ];
        let mut cal_list = div()
            .id("cal-sidebar-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_cal_scroll)
            .p(px(s(12.0)))
            .flex()
            .flex_col()
            .gap(px(s(10.0)));

        for provider in providers {
            let matching_cals: Vec<_> = self
                .workspace
                .calendars
                .iter()
                .filter(|c| {
                    self.workspace
                        .account_by_id(&c.account_id)
                        .is_some_and(|a| a.provider == provider)
                })
                .collect();
            if matching_cals.is_empty() {
                continue;
            }
            let is_local_section = provider == AccountProvider::Local;
            let mut section = div()
                .flex()
                .flex_col()
                .gap(px(s(5.0)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(xs_sz))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(muted))
                                .child(self.tr(provider.section_title_key()).to_string()),
                        )
                        .when(is_local_section, |el| {
                            el.child(
                                div()
                                    .id("cal-new-local-btn")
                                    .w(px(s(20.0)))
                                    .h(px(s(18.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(bg_card))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(accent))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.open_local_calendar_modal(None, cx);
                                        }),
                                    )
                                    .child("+"),
                            )
                        }),
                );

            for (idx, cal) in matching_cals.iter().enumerate() {
                let cal_id = cal.id.clone();
                let cal_id_r = cal.id.clone();
                let cal_id_more = cal.id.clone();
                let color = cal.color_rgb;
                let visible = cal.visible;
                section = section.child(
                    div()
                        .id(("cal-src", (provider as usize) * 100 + idx))
                        .py(px(2.0))
                        .flex()
                        .items_center()
                        .gap(px(s(7.0)))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                if let Some(c) =
                                    this.workspace.calendars.iter_mut().find(|c| c.id == cal_id)
                                {
                                    c.visible = !c.visible;
                                }
                                if let Some(sel) = this.selected_event()
                                    && this
                                        .workspace
                                        .calendar_by_id(&sel.calendar_id)
                                        .is_some_and(|c| !c.visible)
                                {
                                    this.selected_event_uid =
                                        this.workspace.first_visible_event_uid();
                                }
                                this.persist_if_writable();
                                this.rebuild_menus();
                                cx.notify();
                            }),
                        )
                        .when(is_local_section, |el| {
                            el.on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                    cx.stop_propagation();
                                    let mx: f32 = ev_mouse.position.x.into();
                                    let my: f32 = ev_mouse.position.y.into();
                                    this.context_menu = None;
                                    this.menu_state.close();
                                    this.cal_context_menu = Some((mx, my, cal_id_r.clone()));
                                    cx.notify();
                                }),
                            )
                        })
                        .child(
                            div()
                                .w(px(s(14.0)))
                                .h(px(s(14.0)))
                                .rounded(px(3.5))
                                .bg(rgb(if visible { color } else { bg_card }))
                                .border_1()
                                .border_color(rgb(color))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(visible, |el| {
                                    el.child(
                                        img(cal_icon_image(CalIcon::Check, s(10.0) as u32, 0xFFFFFF))
                                            .w(px(s(10.0)))
                                            .h(px(s(10.0))),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .text_size(px(small_sz))
                                .text_color(rgb(if visible { fg } else { muted }))
                                .child(cal.name.clone()),
                        )
                        .when(is_local_section, |el| {
                            el.child(
                                div()
                                    .id(("cal-src-more", idx))
                                    .w(px(s(18.0)))
                                    .h(px(s(18.0)))
                                    .rounded(px(3.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                            cx.stop_propagation();
                                            let mx: f32 = ev_mouse.position.x.into();
                                            let my: f32 = ev_mouse.position.y.into();
                                            this.context_menu = None;
                                            this.menu_state.close();
                                            this.cal_context_menu =
                                                Some((mx, my, cal_id_more.clone()));
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        img(cal_icon_image(CalIcon::MoreDots, s(12.0) as u32, muted))
                                            .w(px(s(12.0)))
                                            .h(px(s(12.0))),
                                    ),
                            )
                        }),
                );
            }
            cal_list = cal_list.child(section);
        }

        // Toggle dated Tasks overlay on Day/Week/Month views
        let tasks_on = self.show_tasks_on_grid;
        cal_list = cal_list.child(
            div()
                .pt(px(s(4.0)))
                .border_t_1()
                .border_color(rgb(hairline))
                .child(
                    div()
                        .id("cal-show-tasks-toggle")
                        .py(px(2.0))
                        .flex()
                        .items_center()
                        .gap(px(s(7.0)))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _w, cx| {
                                this.dispatch_cmd(CalCmd::ToggleShowTasks, cx);
                            }),
                        )
                        .child(
                            div()
                                .w(px(s(14.0)))
                                .h(px(s(14.0)))
                                .rounded(px(3.5))
                                .bg(rgb(if tasks_on { 0x1D9A9A } else { bg_card }))
                                .border_1()
                                .border_color(rgb(0x1D9A9A))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(tasks_on, |el| {
                                    el.child(
                                        img(cal_icon_image(CalIcon::Check, s(10.0) as u32, 0xFFFFFF))
                                            .w(px(s(10.0)))
                                            .h(px(s(10.0))),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(small_sz))
                                .text_color(rgb(if tasks_on { fg } else { muted }))
                                .child(self.tr("Show Tasks").to_string()),
                        ),
                ),
        );

        let has_remote = self
            .workspace
            .accounts
            .iter()
            .any(|a| a.provider != AccountProvider::Local);
        let pending_n = self.pending_offline_ops;
        let sync_label: String = if self.syncing {
            self.tr("Syncing…").to_string()
        } else if pending_n > 0 {
            self.tr_fmt("{count} pending", &[("{count}", &pending_n.to_string())])
        } else if has_remote {
            self.tr("Synced").to_string()
        } else {
            self.tr("Local Only").to_string()
        };

        let footer = div()
            .px(px(s(10.0)))
            .py(px(s(7.0)))
            .border_t_1()
            .border_color(rgb(hairline))
            .flex()
            .flex_col()
            .gap(px(s(5.0)))
            .child(
                div()
                    .id("cal-sync-pill")
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.dispatch_cmd(CalCmd::SyncAll, cx);
                    }))
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .flex_shrink_0()
                            .rounded(px(4.0))
                            .bg(rgb(if pending_n > 0 {
                                0xE6A117
                            } else if has_remote {
                                0x2EA056
                            } else {
                                muted
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .child(sync_label),
                    ),
            )
            .child(
                div()
                    .id("cal-add-acc-btn")
                    .h(px(s(24.0)))
                    .px(px(s(8.0)))
                    .rounded(px(5.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        if has_remote {
                            this.dispatch_cmd(CalCmd::OpenManageAccounts, cx);
                        } else {
                            this.dispatch_cmd(CalCmd::OpenAddAccount, cx);
                        }
                    }))
                    .child(if has_remote {
                        self.tr("Accounts…").to_string()
                    } else {
                        self.tr("+ Add Account…").to_string()
                    }),
            );

        div()
            .w(px(s(216.0)))
            .h_full()
            .bg(rgb(bg_sidebar))
            .border_r_1()
            .border_color(rgb(border))
            .flex()
            .flex_col()
            .child(mini_cal)
            .child(cal_list)
            .child(footer)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_timed_event_card(
        &self,
        id_prefix: &'static str,
        id_num: usize,
        ev: &CalendarEvent,
        occ_date: CivilDate,
        slot: EventSlot,
        grid_slot: Rc<Cell<LayoutRect>>,
        start_hour: u16,
        end_hour: u16,
        hour_h: f32,
        bg_canvas: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        dark: bool,
        xs_sz: f32,
        s: &impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let (_, disp_start, _, disp_end) = ev.display_local_bounds();
        let start_m = disp_start
            .minutes_since_midnight()
            .clamp(start_hour * 60, end_hour * 60);
        let dur_m = ev.duration_minutes().clamp(15, GRID_VISIBLE_HOURS * 60);
        let top_px = (f32::from(start_m - start_hour * 60) / 60.0) * hour_h + 1.0;
        let h_px = ((f32::from(dur_m) / 60.0) * hour_h - 3.0).max(s(22.0));
        let color = self
            .workspace
            .calendar_by_id(&ev.calendar_id)
            .map_or(accent, |c| c.color_rgb);
        let read_only = self.workspace.is_event_read_only(&ev.uid);
        let is_dragging = self
            .active_drag()
            .is_some_and(|d| d.event_uid == ev.uid && d.origin_date == occ_date);
        let rsvp = self.workspace.event_self_rsvp(ev);
        let rstyle = rsvp_grid_style(rsvp, color, bg_canvas, fg, muted, dark, is_dragging);
        let selected = self.selected_event_uid.as_deref() == Some(ev.uid.as_str());
        let uid_l = ev.uid.clone();
        let uid_r = ev.uid.clone();
        let uid_resize = ev.uid.clone();

        let sub_line = if !ev.location.is_empty() && dur_m >= 90 {
            ev.location.clone()
        } else {
            format!("{disp_start} – {disp_end}")
        };

        let mut card = div()
            .id((id_prefix, id_num))
            .absolute()
            .top(px(top_px))
            .h(px(h_px));
        if slot.total_cols > 1 {
            let frac_l = (slot.col as f32) / (slot.total_cols as f32);
            let frac_w = 1.0 / (slot.total_cols as f32);
            card = card.left(relative(frac_l)).w(relative(frac_w)).px(px(1.5));
        } else {
            card = card.left(px(2.0)).right(px(2.0));
        }

        let badge = rsvp_grid_badge(rstyle.badge, color, bg_canvas, dark, xs_sz, true, s);

        card.rounded(px(5.0))
            .bg(rgb(rstyle.fill))
            .when_else(
                selected && !is_dragging,
                |el| el.border_2().border_color(rgb(accent)),
                |el| {
                    if rstyle.strong_border {
                        el.border_2().border_color(rgb(rstyle.border_color))
                    } else {
                        el.border_1().border_color(rgb(rstyle.border_color))
                    }
                },
            )
            .overflow_hidden()
            .flex()
            .cursor(if read_only {
                CursorStyle::PointingHand
            } else {
                CursorStyle::OpenHand
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                    cx.stop_propagation();
                    let mx: f32 = ev_mouse.position.x.into();
                    let my: f32 = ev_mouse.position.y.into();
                    let grid = grid_slot.get();
                    let grab_y = if grid.is_valid() && my.is_finite() {
                        (my - (grid.y + top_px)).clamp(0.0, h_px)
                    } else {
                        0.0
                    };
                    this.begin_event_drag(
                        uid_l.clone(),
                        DragKind::MoveTimed,
                        occ_date,
                        mx,
                        my,
                        grab_y,
                        0,
                        ev_mouse.click_count,
                        cx,
                    );
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                    cx.stop_propagation();
                    let x: f32 = ev_mouse.position.x.into();
                    let y: f32 = ev_mouse.position.y.into();
                    this.open_context_menu_for_event(uid_r.clone(), x, y, cx);
                }),
            )
            .child(div().w(px(3.0)).h_full().bg(rgb(rstyle.bar_color)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .px(px(s(5.0)))
                    .py(px(2.0))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(3.0))
                            .overflow_hidden()
                            .when_some(badge, |el, b| el.child(b))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .text_size(px(xs_sz))
                                    .line_height(px((xs_sz * 1.15).round()))
                                    .font_weight(if rstyle.strike {
                                        FontWeight::NORMAL
                                    } else {
                                        FontWeight::SEMIBOLD
                                    })
                                    .text_color(rgb(rstyle.title_color))
                                    .when(rstyle.strike, Styled::line_through)
                                    .child(ev.title.clone()),
                            ),
                    )
                    .when(h_px >= s(34.0), |el| {
                        el.child(
                            div()
                                .text_size(px((xs_sz * 0.90).round()))
                                .line_height(px((xs_sz * 1.08).round()))
                                .text_color(rgb(muted))
                                .child(sub_line),
                        )
                    }),
            )
            .when(!read_only, |el| {
                el.child(
                    div()
                        .id((id_prefix, 50_000 + id_num))
                        .absolute()
                        .left(px(4.0))
                        .right(px(4.0))
                        .bottom_0()
                        .h(px(7.0))
                        .flex()
                        .items_end()
                        .justify_center()
                        .pb(px(1.5))
                        .cursor(CursorStyle::ResizeUpDown)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                cx.stop_propagation();
                                let mx: f32 = ev_mouse.position.x.into();
                                let my: f32 = ev_mouse.position.y.into();
                                this.begin_event_drag(
                                    uid_resize.clone(),
                                    DragKind::ResizeEnd,
                                    occ_date,
                                    mx,
                                    my,
                                    0.0,
                                    0,
                                    ev_mouse.click_count,
                                    cx,
                                );
                            }),
                        )
                        .when(selected && !is_dragging, |h| {
                            h.child(
                                div()
                                    .w(px(s(18.0)))
                                    .h(px(2.0))
                                    .rounded(px(1.0))
                                    .bg(rgb(lerp_rgb(color, accent, 0.5))),
                            )
                        }),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_timed_drag_ghost(
        &self,
        drag: &EventDragState,
        start_hour: u16,
        end_hour: u16,
        hour_h: f32,
        bg_canvas: u32,
        fg: u32,
        accent: u32,
        dark: bool,
        xs_sz: f32,
        s: &impl Fn(f32) -> f32,
    ) -> Option<gpui::Div> {
        let (title, color) = if drag.kind == DragKind::CreateTimed {
            let def_color = self
                .workspace
                .calendars
                .iter()
                .find(|c| !c.read_only && c.visible)
                .or_else(|| self.workspace.calendars.iter().find(|c| !c.read_only))
                .map_or(accent, |c| c.color_rgb);
            (self.tr("New Event").to_string(), def_color)
        } else {
            let ev = self.workspace.event_by_uid(&drag.event_uid)?;
            let c = self
                .workspace
                .calendar_by_id(&ev.calendar_id)
                .map_or(accent, |cal| cal.color_rgb);
            (ev.title.clone(), c)
        };
        let start_m = drag
            .target_start_time
            .minutes_since_midnight()
            .clamp(start_hour * 60, end_hour * 60);
        let end_m = drag.target_end_time.minutes_since_midnight();
        let dur_m = end_m.saturating_sub(start_m).clamp(15, GRID_VISIBLE_HOURS * 60);
        let top_px = (f32::from(start_m - start_hour * 60) / 60.0) * hour_h + 1.0;
        let h_px = ((f32::from(dur_m) / 60.0) * hour_h - 3.0).max(s(22.0));
        let fill = lerp_rgb(bg_canvas, color, if dark { 0.36 } else { 0.24 });

        Some(
            div()
                .absolute()
                .left(px(2.0))
                .right(px(2.0))
                .top(px(top_px))
                .h(px(h_px))
                .rounded(px(5.0))
                .bg(rgb(fill))
                .border_2()
                .border_color(rgb(accent))
                .overflow_hidden()
                .flex()
                .child(div().w(px(3.0)).h_full().bg(rgb(color)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .px(px(s(5.0)))
                        .py(px(2.0))
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(
                            div()
                                .text_size(px(xs_sz))
                                .line_height(px((xs_sz * 1.15).round()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(fg))
                                .child(title),
                        )
                        .when(h_px >= s(32.0), |el| {
                            el.child(
                                div()
                                    .text_size(px((xs_sz * 0.90).round()))
                                    .line_height(px((xs_sz * 1.08).round()))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(accent))
                                    .child(format!(
                                        "{} – {}",
                                        drag.target_start_time, drag.target_end_time
                                    )),
                            )
                        }),
                ),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_week_view(
        &self,
        bg_canvas: u32,
        bg_toolbar: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        dark: bool,
        font_sz: f32,
        _small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mon = self.focus_date.week_start_monday();
        let sun = mon.add_days(6);
        let occs = self.workspace.occurrences_in_range(mon, sun, &self.search_query);
        let today_wash = lerp_rgb(bg_canvas, accent, if dark { 0.10 } else { 0.05 });
        let drop_wash = lerp_rgb(bg_canvas, accent, if dark { 0.18 } else { 0.10 });
        let active_drag = self.active_drag();

        let axis_w = s(46.0);
        let hour_h = s(40.0);
        let start_hour: u16 = self.grid_start_hour();
        let end_hour: u16 = self.grid_end_hour();
        let total_hours = (end_hour - start_hour + 1) as usize;

        // Day headers row
        let mut day_hdr = div()
            .h(px(s(48.0)))
            .border_b_1()
            .border_color(rgb(border))
            .flex()
            .child(div().w(px(axis_w)));
        for i in 0..7 {
            let d = mon.add_days(i);
            let is_today = d == self.today;
            let is_drop_col = active_drag.is_some_and(|dr| !dr.over_mini_cal && dr.target_date == d);
            let wd = self.tr(CivilDate::weekday_short_key(d.weekday_mon0()));
            day_hdr = day_hdr.child(
                div()
                    .flex_1()
                    .h_full()
                    .when(is_drop_col, |el| el.bg(rgb(drop_wash)))
                    .when(!is_drop_col && is_today, |el| el.bg(rgb(today_wash)))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .text_color(rgb(if is_today || is_drop_col { accent } else { muted }))
                            .child(wd.to_string()),
                    )
                    .child(
                        div()
                            .px(px(s(8.0)))
                            .py(px(1.0))
                            .rounded(px(s(6.0)))
                            .when(is_today, |el| el.bg(rgb(accent)))
                            .text_size(px((font_sz * 1.12).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(if is_today { 0xFFFFFF } else { fg }))
                            .child(format!("{}", d.day)),
                    ),
            );
        }

        // All-day strip
        let all_day_events: Vec<_> = occs
            .iter()
            .filter_map(|o| {
                let ev = self.workspace.event_by_uid(&o.event_uid)?;
                ev.all_day.then_some((o, ev))
            })
            .collect();
        let mut all_day_cells = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .relative()
            .flex()
            .child(bounds_tracker(self.week_allday_rect.clone()));
        for i in 0..7 {
            let d = mon.add_days(i);
            let mut cell = div()
                .flex_1()
                .min_w_0()
                .px(px(s(3.0)))
                .border_l_1()
                .border_color(rgb(hairline))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .overflow_hidden();
            let ghost_allday = active_drag.filter(|dr| {
                dr.kind == DragKind::MoveAllDay
                    && !dr.over_mini_cal
                    && d >= dr.target_date
                    && d <= dr.target_date.add_days(i64::from(dr.span_days) - 1)
            });
            if let Some(dr) = ghost_allday
                && let Some(ev) = self.workspace.event_by_uid(&dr.event_uid)
            {
                let color = self
                    .workspace
                    .calendar_by_id(&ev.calendar_id)
                    .map_or(accent, |c| c.color_rgb);
                let fill = lerp_rgb(bg_canvas, color, if dark { 0.36 } else { 0.24 });
                let is_start = d == dr.target_date || i == 0;
                cell = cell.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .h(px(s(19.0)))
                        .px(px(s(5.0)))
                        .rounded(px(4.0))
                        .bg(rgb(fill))
                        .border_1()
                        .border_color(rgb(accent))
                        .border_l_2()
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(xs_sz))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(fg))
                                .child(if is_start { ev.title.clone() } else { String::new() }),
                        ),
                );
            } else if let Some((occ, ev)) = all_day_events.iter().find(|(o, _)| {
                let end_d = o.occurrence_date.add_days(i64::from(o.span_days) - 1);
                d >= o.occurrence_date && d <= end_d
            }) {
                let color = self
                    .workspace
                    .calendar_by_id(&ev.calendar_id)
                    .map_or(accent, |c| c.color_rgb);
                let read_only = self.workspace.is_event_read_only(&ev.uid);
                let is_dragging_this = active_drag.is_some_and(|dr| dr.event_uid == ev.uid);
                let rstyle = rsvp_grid_style(
                    self.workspace.event_self_rsvp(ev),
                    color,
                    bg_canvas,
                    fg,
                    muted,
                    dark,
                    is_dragging_this,
                );
                let uid = ev.uid.clone();
                let uid_r = ev.uid.clone();
                let occ_date = occ.occurrence_date;
                let grab_col_offset = (d.days_since_epoch() - occ.occurrence_date.days_since_epoch()).max(0);
                let is_start = d == occ.occurrence_date || i == 0;
                let badge = if is_start {
                    rsvp_grid_badge(rstyle.badge, color, bg_canvas, dark, xs_sz, false, &s)
                } else {
                    None
                };
                cell = cell.child(
                    div()
                        .id(("allday", (i as usize) * 100))
                        .w_full()
                        .min_w_0()
                        .h(px(s(19.0)))
                        .rounded(px(4.0))
                        .bg(rgb(rstyle.fill))
                        .border_1()
                        .border_color(rgb(rstyle.border_color))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .cursor(if read_only {
                            CursorStyle::PointingHand
                        } else {
                            CursorStyle::OpenHand
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                let mx: f32 = ev_mouse.position.x.into();
                                let my: f32 = ev_mouse.position.y.into();
                                this.begin_event_drag(
                                    uid.clone(),
                                    DragKind::MoveAllDay,
                                    occ_date,
                                    mx,
                                    my,
                                    0.0,
                                    grab_col_offset,
                                    ev_mouse.click_count,
                                    cx,
                                );
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                cx.stop_propagation();
                                let mx: f32 = ev_mouse.position.x.into();
                                let my: f32 = ev_mouse.position.y.into();
                                this.open_context_menu_for_event(uid_r.clone(), mx, my, cx);
                            }),
                        )
                        .child(div().w(px(3.0)).h_full().flex_shrink_0().bg(rgb(rstyle.bar_color)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(s(5.0)))
                                .flex()
                                .items_center()
                                .gap(px(3.0))
                                .overflow_hidden()
                                .when_some(badge, |el, b| el.child(b))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(xs_sz))
                                        .font_weight(if rstyle.strike {
                                            FontWeight::NORMAL
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(rgb(rstyle.title_color))
                                        .when(rstyle.strike, Styled::line_through)
                                        .child(if is_start {
                                            ev.title.clone()
                                        } else {
                                            String::new()
                                        }),
                                ),
                        ),
                );
            }
            if self.show_tasks_on_grid {
                let day_tasks = self.workspace.dated_tasks_in_range(d, d);
                let total_tasks = day_tasks.len();
                for (t_idx, task) in day_tasks.into_iter().take(2).enumerate() {
                    let t_uid = task.uid.clone();
                    let t_done = task.completed;
                    let t_title = task.title.clone();
                    let t_fill = soft_tint_rgb(0x1D9A9A, bg_canvas, dark);
                    cell = cell.child(
                        div()
                            .id(("wk-task", (i as usize) * 8 + t_idx))
                            .w_full()
                            .min_w_0()
                            .h(px(s(19.0)))
                            .px(px(s(5.0)))
                            .rounded(px(4.0))
                            .bg(rgb(t_fill))
                            .border_l_2()
                            .border_color(rgb(0x1D9A9A))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .overflow_hidden()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    this.toggle_task_completion(&t_uid, cx);
                                }),
                            )
                            .child(
                                div()
                                    .w(px(s(11.0)))
                                    .h(px(s(11.0)))
                                    .flex_shrink_0()
                                    .rounded(px(2.5))
                                    .bg(rgb(if t_done { 0x1D9A9A } else { bg_canvas }))
                                    .border_1()
                                    .border_color(rgb(0x1D9A9A))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(t_done, |el| {
                                        el.child(
                                            img(cal_icon_image(
                                                CalIcon::Check,
                                                s(8.0) as u32,
                                                0xFFFFFF,
                                            ))
                                            .w(px(s(8.0)))
                                            .h(px(s(8.0))),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(if t_done { muted } else { fg }))
                                    .child(t_title),
                            ),
                    );
                }
                if total_tasks > 2 {
                    cell = cell.child(
                        div()
                            .text_size(px((xs_sz * 0.86).round()))
                            .text_color(rgb(muted))
                            .child(self.tr_fmt(
                                "+{count} more",
                                &[("{count}", &(total_tasks - 2).to_string())],
                            )),
                    );
                }
            }
            all_day_cells = all_day_cells.child(cell);
        }

        let all_day_row = div()
            .min_h(px(s(26.0)))
            .py(px(2.0))
            .bg(rgb(bg_toolbar))
            .border_b_1()
            .border_color(rgb(border))
            .flex()
            .items_start()
            .child(
                div()
                    .w(px(axis_w))
                    .pt(px(s(4.0)))
                    .pr(px(s(6.0)))
                    .text_right()
                    .text_size(px(xs_sz))
                    .text_color(rgb(muted))
                    .child(self.tr("All-day").to_string()),
            )
            .child(all_day_cells);

        // Timed grid body
        let grid_h = hour_h * (total_hours as f32);
        let mut time_axis = div().w(px(axis_w)).h(px(grid_h)).flex().flex_col();
        for h in start_hour..=end_hour {
            time_axis = time_axis.child(
                div()
                    .h(px(hour_h))
                    .pr(px(s(6.0)))
                    .pt(px(2.0))
                    .text_right()
                    .text_size(px(xs_sz))
                    .text_color(rgb(muted))
                    .child(format!("{h:02}:00")),
            );
        }

        let now_dt = now_civil_local();
        let cur_min = if self.demo_mode {
            13 * 60 + 20
        } else {
            now_dt.time.minutes_since_midnight()
        };
        let today_in_week = self.today >= mon && self.today <= sun;
        let now_y = if today_in_week && cur_min >= start_hour * 60 && cur_min <= (end_hour + 1) * 60
        {
            Some(((f32::from(cur_min - start_hour * 60)) / 60.0) * hour_h)
        } else {
            None
        };

        let mut cols = div()
            .flex_1()
            .h(px(grid_h))
            .relative()
            .flex()
            .child(bounds_tracker(self.week_grid_rect.clone()));
        for i in 0..7 {
            let d = mon.add_days(i);
            let is_today = d == self.today;
            let is_drop_col = active_drag.is_some_and(|dr| {
                matches!(
                    dr.kind,
                    DragKind::MoveTimed | DragKind::ResizeEnd | DragKind::CreateTimed
                ) && !dr.over_mini_cal
                    && dr.target_date == d
            });
            let mut col = div()
                .flex_1()
                .h_full()
                .relative()
                .border_l_1()
                .border_color(rgb(hairline))
                .when(is_drop_col, |el| el.bg(rgb(drop_wash)))
                .when(!is_drop_col && is_today, |el| el.bg(rgb(today_wash)));

            // Hour lines: double-click or press-and-drag up/down on an empty slot to create an event
            for h_idx in 0..total_hours {
                let slot_hour = (start_hour as usize + h_idx) as u8;
                let wk_rect = self.week_grid_rect.clone();
                col = col.child(
                    div()
                        .id(("wk-slot", (i as usize) * 24 + h_idx))
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px((h_idx as f32) * hour_h))
                        .h(px(hour_h))
                        .border_t_1()
                        .border_color(rgb(hairline))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                let mx: f32 = ev_mouse.position.x.into();
                                let my: f32 = ev_mouse.position.y.into();
                                this.begin_create_timed_drag(
                                    d,
                                    wk_rect.get(),
                                    mx,
                                    my,
                                    ev_mouse.click_count,
                                    slot_hour,
                                    cx,
                                );
                            }),
                        ),
                );
            }

            // Events on day `d` with side-by-side overlap packing
            let day_events: Vec<_> = occs
                .iter()
                .filter(|o| o.occurrence_date == d)
                .filter_map(|o| {
                    let ev = self.workspace.event_by_uid(&o.event_uid)?;
                    (!ev.all_day).then_some(ev)
                })
                .collect();
            let intervals: Vec<(u16, u16)> = day_events
                .iter()
                .map(|ev| {
                    let (_, disp_start, _, _) = ev.display_local_bounds();
                    let sm = disp_start.minutes_since_midnight();
                    (sm, sm.saturating_add(ev.duration_minutes()))
                })
                .collect();
            let slots = layout_overlapping_events(&intervals);

            for (ev_idx, ev) in day_events.iter().enumerate() {
                col = col.child(self.render_timed_event_card(
                    "wk-ev",
                    (i as usize) * 100 + ev_idx,
                    ev,
                    d,
                    slots[ev_idx],
                    self.week_grid_rect.clone(),
                    start_hour,
                    end_hour,
                    hour_h,
                    bg_canvas,
                    fg,
                    muted,
                    accent,
                    dark,
                    xs_sz,
                    &s,
                    cx,
                ));
            }

            // Live drop / drag-to-create preview ghost in target column
            if let Some(dr) = active_drag
                && matches!(
                    dr.kind,
                    DragKind::MoveTimed | DragKind::ResizeEnd | DragKind::CreateTimed
                )
                && !dr.over_mini_cal
                && dr.target_date == d
                && let Some(ghost) = self.render_timed_drag_ghost(
                    dr, start_hour, end_hour, hour_h, bg_canvas, fg, accent, dark, xs_sz, &s,
                )
            {
                col = col.child(ghost);
            }

            cols = cols.child(col);
        }

        // Crisp red current-time indicator line across the week grid
        if let Some(y) = now_y {
            cols = cols.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(y))
                    .h(px(1.5))
                    .bg(rgb(0xE04842)),
            );
            cols = cols.child(
                div()
                    .absolute()
                    .left(px(-3.5))
                    .top(px(y - 3.0))
                    .w(px(7.0))
                    .h(px(7.0))
                    .rounded(px(4.0))
                    .bg(rgb(0xE04842)),
            );
        }

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(bg_canvas))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(day_hdr)
            .child(all_day_row)
            .child(
                div()
                    .id("wk-grid-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .on_scroll(cx.listener(|this, ev: &ScrollEvent, _w, cx| {
                        let dy = match ev.delta {
                            ScrollDelta::Lines(p) => p.y,
                            ScrollDelta::Pixels(p) => f32::from(p.y) / 36.0,
                        };
                        if dy > 0.05 {
                            this.scroll_grid_by(-1, cx);
                        } else if dy < -0.05 {
                            this.scroll_grid_by(1, cx);
                        }
                    }))
                    .child(time_axis)
                    .child(cols),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_day_view(
        &self,
        bg_canvas: u32,
        bg_toolbar: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        dark: bool,
        font_sz: f32,
        _small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let d = self.focus_date;
        let occs = self.workspace.occurrences_in_range(d, d, &self.search_query);
        let active_drag = self.active_drag();

        let axis_w = s(52.0);
        let hour_h = s(40.0);
        let start_hour: u16 = self.grid_start_hour();
        let end_hour: u16 = self.grid_end_hour();
        let total_hours = (end_hour - start_hour + 1) as usize;
        let grid_h = hour_h * (total_hours as f32);

        let header = div()
            .h(px(s(44.0)))
            .px(px(s(14.0)))
            .border_b_1()
            .border_color(rgb(border))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px((font_sz * 1.25).round()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child(self.catalog.format_date_long(d)),
            );

        // All-day strip for the focused day
        let all_day_events: Vec<_> = occs
            .iter()
            .filter_map(|o| {
                let ev = self.workspace.event_by_uid(&o.event_uid)?;
                ev.all_day.then_some((o, ev))
            })
            .collect();
        let mut all_day_content = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .px(px(s(6.0)))
            .border_l_1()
            .border_color(rgb(hairline))
            .flex()
            .items_center()
            .gap(px(s(6.0)))
            .overflow_hidden();
        for (idx, (occ, ev)) in all_day_events.iter().enumerate() {
            let color = self
                .workspace
                .calendar_by_id(&ev.calendar_id)
                .map_or(accent, |c| c.color_rgb);
            let read_only = self.workspace.is_event_read_only(&ev.uid);
            let rstyle = rsvp_grid_style(
                self.workspace.event_self_rsvp(ev),
                color,
                bg_canvas,
                fg,
                muted,
                dark,
                false,
            );
            let badge = rsvp_grid_badge(rstyle.badge, color, bg_canvas, dark, xs_sz, false, &s);
            let uid = ev.uid.clone();
            let uid_r = ev.uid.clone();
            let occ_date = occ.occurrence_date;
            all_day_content = all_day_content.child(
                div()
                    .id(("day-allday", idx))
                    .min_w_0()
                    .max_w_full()
                    .h(px(s(19.0)))
                    .rounded(px(4.0))
                    .bg(rgb(rstyle.fill))
                    .border_1()
                    .border_color(rgb(rstyle.border_color))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .cursor(if read_only {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::OpenHand
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                            let mx: f32 = ev_mouse.position.x.into();
                            let my: f32 = ev_mouse.position.y.into();
                            this.begin_event_drag(
                                uid.clone(),
                                DragKind::MoveAllDay,
                                occ_date,
                                mx,
                                my,
                                0.0,
                                0,
                                ev_mouse.click_count,
                                cx,
                            );
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                            let mx: f32 = ev_mouse.position.x.into();
                            let my: f32 = ev_mouse.position.y.into();
                            this.open_context_menu_for_event(uid_r.clone(), mx, my, cx);
                        }),
                    )
                    .child(div().w(px(3.0)).h_full().flex_shrink_0().bg(rgb(rstyle.bar_color)))
                    .child(
                        div()
                            .min_w_0()
                            .px(px(s(6.0)))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .overflow_hidden()
                            .when_some(badge, |el, b| el.child(b))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(xs_sz))
                                    .font_weight(if rstyle.strike {
                                        FontWeight::NORMAL
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(rgb(rstyle.title_color))
                                    .when(rstyle.strike, Styled::line_through)
                                    .child(ev.title.clone()),
                            ),
                    ),
            );
        }
        if self.show_tasks_on_grid {
            let day = self.focus_date;
            let day_tasks: Vec<(String, String, bool)> = self
                .workspace
                .dated_tasks_in_range(day, day)
                .into_iter()
                .take(3)
                .map(|t| (t.uid.clone(), t.title.clone(), t.completed))
                .collect();
            for (tidx, (t_uid, t_title, t_done)) in day_tasks.into_iter().enumerate() {
                let t_fill = soft_tint_rgb(0x1D9A9A, bg_canvas, dark);
                all_day_content = all_day_content.child(
                    div()
                        .id(("day-task", tidx))
                        .min_w_0()
                        .max_w_full()
                        .h(px(s(19.0)))
                        .px(px(s(6.0)))
                        .rounded(px(4.0))
                        .bg(rgb(t_fill))
                        .border_l_2()
                        .border_color(rgb(0x1D9A9A))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .overflow_hidden()
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                cx.stop_propagation();
                                this.toggle_task_completion(&t_uid, cx);
                            }),
                        )
                        .child(
                            div()
                                .w(px(s(11.0)))
                                .h(px(s(11.0)))
                                .flex_shrink_0()
                                .rounded(px(2.5))
                                .bg(rgb(if t_done { 0x1D9A9A } else { bg_canvas }))
                                .border_1()
                                .border_color(rgb(0x1D9A9A))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(t_done, |el| {
                                    el.child(
                                        img(cal_icon_image(
                                            CalIcon::Check,
                                            s(8.0) as u32,
                                            0xFFFFFF,
                                        ))
                                        .w(px(s(8.0)))
                                        .h(px(s(8.0))),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(xs_sz))
                                .text_color(rgb(if t_done { muted } else { fg }))
                                .child(t_title),
                        ),
                );
            }
        }
        let all_day_row = div()
            .h(px(s(26.0)))
            .bg(rgb(bg_toolbar))
            .border_b_1()
            .border_color(rgb(border))
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(axis_w))
                    .pr(px(s(6.0)))
                    .text_right()
                    .text_size(px(xs_sz))
                    .text_color(rgb(muted))
                    .child(self.tr("All-day").to_string()),
            )
            .child(all_day_content);

        let mut time_axis = div().w(px(axis_w)).h(px(grid_h)).flex().flex_col();
        for h in start_hour..=end_hour {
            time_axis = time_axis.child(
                div()
                    .h(px(hour_h))
                    .pr(px(s(6.0)))
                    .pt(px(2.0))
                    .text_right()
                    .text_size(px(xs_sz))
                    .text_color(rgb(muted))
                    .child(format!("{h:02}:00")),
            );
        }

        let mut col = div()
            .flex_1()
            .h(px(grid_h))
            .relative()
            .border_l_1()
            .border_color(rgb(hairline))
            .child(bounds_tracker(self.day_grid_rect.clone()));

        for h_idx in 0..total_hours {
            let slot_hour = (start_hour as usize + h_idx) as u8;
            let day_rect = self.day_grid_rect.clone();
            col = col.child(
                div()
                    .id(("day-slot", h_idx))
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px((h_idx as f32) * hour_h))
                    .h(px(hour_h))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                            let mx: f32 = ev_mouse.position.x.into();
                            let my: f32 = ev_mouse.position.y.into();
                            this.begin_create_timed_drag(
                                d,
                                day_rect.get(),
                                mx,
                                my,
                                ev_mouse.click_count,
                                slot_hour,
                                cx,
                            );
                        }),
                    ),
            );
        }

        let day_events: Vec<_> = occs
            .iter()
            .filter_map(|o| {
                let ev = self.workspace.event_by_uid(&o.event_uid)?;
                (!ev.all_day).then_some(ev)
            })
            .collect();
        let intervals: Vec<(u16, u16)> = day_events
            .iter()
            .map(|ev| {
                let (_, disp_start, _, _) = ev.display_local_bounds();
                let sm = disp_start.minutes_since_midnight();
                (sm, sm.saturating_add(ev.duration_minutes()))
            })
            .collect();
        let slots = layout_overlapping_events(&intervals);
        for (idx, ev) in day_events.iter().enumerate() {
            col = col.child(self.render_timed_event_card(
                "day-ev",
                idx,
                ev,
                d,
                slots[idx],
                self.day_grid_rect.clone(),
                start_hour,
                end_hour,
                hour_h,
                bg_canvas,
                fg,
                muted,
                accent,
                dark,
                xs_sz,
                &s,
                cx,
            ));
        }

        if let Some(dr) = active_drag
            && matches!(
                dr.kind,
                DragKind::MoveTimed | DragKind::ResizeEnd | DragKind::CreateTimed
            )
            && !dr.over_mini_cal
            && dr.target_date == d
            && let Some(ghost) = self.render_timed_drag_ghost(
                dr, start_hour, end_hour, hour_h, bg_canvas, fg, accent, dark, xs_sz, &s,
            )
        {
            col = col.child(ghost);
        }

        if d == self.today {
            let now_dt = now_civil_local();
            let cur_min = if self.demo_mode {
                13 * 60 + 20
            } else {
                now_dt.time.minutes_since_midnight()
            };
            if cur_min >= start_hour * 60 && cur_min <= (end_hour + 1) * 60 {
                let y = ((f32::from(cur_min - start_hour * 60)) / 60.0) * hour_h;
                col = col
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(y))
                            .h(px(1.5))
                            .bg(rgb(0xE04842)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(-3.5))
                            .top(px(y - 3.0))
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded(px(4.0))
                            .bg(rgb(0xE04842)),
                    );
            }
        }

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(bg_canvas))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(header)
            .child(all_day_row)
            .child(
                div()
                    .id("day-grid-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .on_scroll(cx.listener(|this, ev: &ScrollEvent, _w, cx| {
                        let dy = match ev.delta {
                            ScrollDelta::Lines(p) => p.y,
                            ScrollDelta::Pixels(p) => f32::from(p.y) / 36.0,
                        };
                        if dy > 0.05 {
                            this.scroll_grid_by(-1, cx);
                        } else if dy < -0.05 {
                            this.scroll_grid_by(1, cx);
                        }
                    }))
                    .child(time_axis)
                    .child(col),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_month_view(
        &self,
        bg_canvas: u32,
        bg_toolbar: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        dark: bool,
        _font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let grid = CivilDate::month_grid_42(self.focus_date.year, self.focus_date.month);
        let occs = self
            .workspace
            .occurrences_in_range(grid[0], grid[41], &self.search_query);
        let active_drag = self.active_drag();
        let drop_wash = lerp_rgb(bg_canvas, accent, if dark { 0.22 } else { 0.12 });

        let mut hdr = div()
            .h(px(s(28.0)))
            .bg(rgb(bg_toolbar))
            .border_b_1()
            .border_color(rgb(border))
            .flex();
        for wd in 0..7u8 {
            hdr = hdr.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(muted))
                    .child(self.tr(CivilDate::weekday_short_key(wd)).to_string()),
            );
        }

        let mut rows = div()
            .flex_1()
            .min_h(px(0.0))
            .relative()
            .flex()
            .flex_col()
            .child(bounds_tracker(self.month_grid_rect.clone()));
        for r in 0..6 {
            let mut row = div().flex_1().min_h(px(0.0)).flex();
            for c in 0..7 {
                let d = grid[r * 7 + c];
                let in_month = d.month == self.focus_date.month;
                let is_today = d == self.today;
                let is_drop_cell = active_drag.is_some_and(|dr| {
                    dr.kind == DragKind::MoveMonthDay
                        && !dr.over_mini_cal
                        && dr.target_date == d
                });
                let mut cell = div()
                    .id(("mo-cell", r * 7 + c))
                    .flex_1()
                    .min_w(px(0.0))
                    .p(px(s(4.0)))
                    .when_else(
                        is_drop_cell,
                        |el| el.bg(rgb(drop_wash)).border_2().border_color(rgb(accent)),
                        |el| el.border_b_1().border_r_1().border_color(rgb(hairline)),
                    )
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .overflow_hidden()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                            this.focus_date = d;
                            this.set_active_field(ActiveField::None);
                            this.search_dropdown_open = false;
                            if ev_mouse.click_count >= 2 {
                                this.open_new_event_modal_at(d, 14, cx);
                            } else {
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .w(px(s(22.0)))
                            .h(px(s(20.0)))
                            .rounded(px(s(10.0)))
                            .when(is_today, |el| el.bg(rgb(accent)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(xs_sz))
                            .font_weight(if is_today {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(rgb(if is_today {
                                0xFFFFFF
                            } else if in_month {
                                fg
                            } else {
                                muted
                            }))
                            .child(format!("{}", d.day)),
                    );

                for (ei, o) in occs
                    .iter()
                    .filter(|o| o.occurrence_date == d)
                    .take(3)
                    .enumerate()
                {
                    if let Some(ev) = self.workspace.event_by_uid(&o.event_uid) {
                        let color = self
                            .workspace
                            .calendar_by_id(&ev.calendar_id)
                            .map_or(accent, |cal| cal.color_rgb);
                        let read_only = self.workspace.is_event_read_only(&ev.uid);
                        let is_dragging_this = active_drag
                            .is_some_and(|dr| dr.event_uid == ev.uid && dr.origin_date == d);
                        let rstyle = rsvp_grid_style(
                            self.workspace.event_self_rsvp(ev),
                            color,
                            bg_canvas,
                            fg,
                            muted,
                            dark,
                            is_dragging_this,
                        );
                        let badge = rsvp_grid_badge(rstyle.badge, color, bg_canvas, dark, xs_sz, false, &s);
                        let uid = ev.uid.clone();
                        let uid_r = ev.uid.clone();
                        cell = cell.child(
                            div()
                                .id(("mo-ev", (r * 7 + c) * 10 + ei))
                                .w_full()
                                .min_w_0()
                                .rounded(px(3.0))
                                .bg(rgb(rstyle.fill))
                                .border_1()
                                .border_color(rgb(rstyle.border_color))
                                .flex()
                                .items_center()
                                .overflow_hidden()
                                .cursor(if read_only {
                                    CursorStyle::PointingHand
                                } else {
                                    CursorStyle::OpenHand
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                        cx.stop_propagation();
                                        let mx: f32 = ev_mouse.position.x.into();
                                        let my: f32 = ev_mouse.position.y.into();
                                        this.begin_event_drag(
                                            uid.clone(),
                                            DragKind::MoveMonthDay,
                                            d,
                                            mx,
                                            my,
                                            0.0,
                                            0,
                                            ev_mouse.click_count,
                                            cx,
                                        );
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                        cx.stop_propagation();
                                        let mx: f32 = ev_mouse.position.x.into();
                                        let my: f32 = ev_mouse.position.y.into();
                                        this.open_context_menu_for_event(uid_r.clone(), mx, my, cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .w(px(2.5))
                                        .h_full()
                                        .flex_shrink_0()
                                        .bg(rgb(rstyle.bar_color)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .px(px(4.0))
                                        .py(px(1.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(3.0))
                                        .overflow_hidden()
                                        .when_some(badge, |el, b| el.child(b))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px((small_sz * 0.88).round()))
                                                .text_color(rgb(rstyle.title_color))
                                                .when(rstyle.strike, Styled::line_through)
                                                .child(ev.title.clone()),
                                        ),
                                ),
                        );
                    }
                }

                if self.show_tasks_on_grid {
                    let cell_tasks: Vec<(String, String, bool)> = self
                        .workspace
                        .dated_tasks_in_range(d, d)
                        .into_iter()
                        .take(2)
                        .map(|t| (t.uid.clone(), t.title.clone(), t.completed))
                        .collect();
                    for (ti, (t_uid, t_title, t_done)) in cell_tasks.into_iter().enumerate() {
                        let t_fill = soft_tint_rgb(0x1D9A9A, bg_canvas, dark);
                        cell = cell.child(
                            div()
                                .id(("mo-task", (r * 7 + c) * 10 + ti))
                                .w_full()
                                .min_w_0()
                                .px(px(4.0))
                                .py(px(1.0))
                                .rounded(px(3.0))
                                .bg(rgb(t_fill))
                                .border_l_2()
                                .border_color(rgb(0x1D9A9A))
                                .flex()
                                .items_center()
                                .gap(px(3.0))
                                .overflow_hidden()
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _ev, _w, cx| {
                                        cx.stop_propagation();
                                        this.toggle_task_completion(&t_uid, cx);
                                    }),
                                )
                                .child(
                                    div()
                                        .w(px(s(10.0)))
                                        .h(px(s(10.0)))
                                        .flex_shrink_0()
                                        .rounded(px(2.0))
                                        .bg(rgb(if t_done { 0x1D9A9A } else { bg_canvas }))
                                        .border_1()
                                        .border_color(rgb(0x1D9A9A))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(t_done, |el| {
                                            el.child(
                                                img(cal_icon_image(
                                                    CalIcon::Check,
                                                    s(7.0) as u32,
                                                    0xFFFFFF,
                                                ))
                                                .w(px(s(7.0)))
                                                .h(px(s(7.0))),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px((small_sz * 0.85).round()))
                                        .text_color(rgb(if t_done { muted } else { fg }))
                                        .child(t_title),
                                ),
                        );
                    }
                }

                // Live drop preview pill when hovering a different cell
                if is_drop_cell
                    && let Some(dr) = active_drag
                    && dr.target_date != dr.origin_date
                    && let Some(ev) = self.workspace.event_by_uid(&dr.event_uid)
                {
                    let color = self
                        .workspace
                        .calendar_by_id(&ev.calendar_id)
                        .map_or(accent, |cal| cal.color_rgb);
                    let fill = lerp_rgb(bg_canvas, color, if dark { 0.36 } else { 0.24 });
                    cell = cell.child(
                        div()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(3.0))
                            .bg(rgb(fill))
                            .border_1()
                            .border_color(rgb(accent))
                            .border_l_2()
                            .text_size(px((small_sz * 0.88).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .overflow_hidden()
                            .child(ev.title.clone()),
                    );
                }

                row = row.child(cell);
            }
            rows = rows.child(row);
        }

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(bg_canvas))
            .flex()
            .flex_col()
            .child(hdr)
            .child(rows)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_year_view(
        &self,
        bg_canvas: u32,
        bg_card: u32,
        border: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        _font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let year = self.focus_date.year;
        let mut container = div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(bg_canvas))
            .p(px(s(14.0)))
            .flex()
            .flex_col()
            .gap(px(s(10.0)));

        for row_idx in 0..3 {
            let mut row = div().flex_1().flex().gap(px(s(10.0)));
            for col_idx in 0..4 {
                let month = (row_idx * 4 + col_idx + 1) as u8;
                let first = CivilDate::new(year, month, 1).unwrap_or(self.today);
                let last = first.add_months(1).add_days(-1);
                let count = self
                    .workspace
                    .occurrences_in_range(first, last, &self.search_query)
                    .len();
                let is_cur = year == self.today.year && month == self.today.month;
                row = row.child(
                    div()
                        .id(("yr-m", month as usize))
                        .flex_1()
                        .p(px(s(10.0)))
                        .rounded(px(7.0))
                        .bg(rgb(bg_card))
                        .border_1()
                        .border_color(rgb(if is_cur { accent } else { border }))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.focus_date = first;
                                this.mini_month_year = year;
                                this.mini_month = month;
                                this.view_mode = CalendarViewMode::Month;
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .text_size(px(small_sz))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(if is_cur { accent } else { fg }))
                                .child(self.tr(CivilDate::month_name_key(month)).to_string()),
                        )
                        .child(
                            div()
                                .text_size(px(xs_sz))
                                .text_color(rgb(muted))
                                .child(format!("{count}")),
                        ),
                );
            }
            container = container.child(row);
        }
        container
    }

    #[allow(clippy::too_many_arguments)]
    fn render_inspector(
        &self,
        bg_inspector: u32,
        bg_card: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        danger: u32,
        dark: bool,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut panel = div()
            .w(px(s(274.0)))
            .h_full()
            .bg(rgb(bg_inspector))
            .border_l_1()
            .border_color(rgb(border))
            .p(px(s(14.0)))
            .flex()
            .flex_col()
            .gap(px(s(12.0)));

        let Some(ev) = self.selected_event() else {
            return panel.child(
                div()
                    .py(px(s(24.0)))
                    .text_size(px(small_sz))
                    .text_color(rgb(muted))
                    .child(self.tr("Select an event to view details.").to_string()),
            );
        };

        let cal = self.workspace.calendar_by_id(&ev.calendar_id);
        let cal_name = cal.map_or_else(
            || self.tr("Personal").to_string(),
            |c| c.name.clone(),
        );
        let cal_color = cal.map_or(accent, |c| c.color_rgb);
        let acc_name = cal
            .and_then(|c| self.workspace.account_by_id(&c.account_id))
            .map_or_else(
                || self.tr("On This Computer").to_string(),
                |a| {
                    if a.provider == AccountProvider::Local {
                        self.tr("On This Computer").to_string()
                    } else {
                        a.display_name.clone()
                    }
                },
            );
        let badge_bg = soft_tint_rgb(cal_color, bg_card, dark);

        let time_str = if ev.all_day {
            self.tr("All-day").to_string()
        } else {
            let (_, disp_start, _, disp_end) = ev.display_local_bounds();
            if let Some(ref tz) = ev.tzid
                && disp_start != ev.start_time
            {
                format!("{disp_start} – {disp_end} ({} {tz})", ev.start_time)
            } else {
                format!("{disp_start} – {disp_end}")
            }
        };
        let repeat_str = match &ev.rrule {
            None => self.tr("No Repeat").to_string(),
            Some(r) => match r.freq {
                Frequency::Daily => self.tr("Daily").to_string(),
                Frequency::Weekly => {
                    let day_name =
                        self.tr(CivilDate::weekday_name_key(ev.start_date.weekday_mon0()));
                    self.tr_fmt("Weekly on {day}", &[("{day}", day_name)])
                }
                Frequency::Monthly => self.tr("Monthly").to_string(),
                Frequency::Yearly => self.tr("Yearly").to_string(),
            },
        };
        let alert_str = match ev.alert_minutes {
            Some(0) => self.tr("At time").to_string(),
            Some(m) => self.tr_fmt("{mins} min before", &[("{mins}", &m.to_string())]),
            None => self.tr("None").to_string(),
        };

        let meta_row = |label: String, value: String, with_top: bool| {
            div()
                .px(px(s(10.0)))
                .py(px(s(7.0)))
                .when(with_top, |el| el.border_t_1().border_color(rgb(hairline)))
                .flex()
                .items_start()
                .justify_between()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(xs_sz))
                        .text_color(rgb(muted))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_right()
                        .overflow_hidden()
                        .text_size(px(xs_sz))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(fg))
                        .child(value),
                )
        };

        let is_read_only = self.workspace.is_event_read_only(&ev.uid);
        let self_status = self.workspace.event_self_rsvp(ev);
        let rsvp_amber_text = if dark {
            RSVP_AMBER_TEXT_DARK
        } else {
            RSVP_AMBER_TEXT_LIGHT
        };
        let rsvp_pill = self_status.map(|st| {
            let (pill_fg, pill_bg) = match st {
                AttendeeStatus::Accepted => (RSVP_GREEN, soft_tint_rgb(RSVP_GREEN, bg_card, dark)),
                AttendeeStatus::Tentative => {
                    (rsvp_amber_text, soft_tint_rgb(RSVP_AMBER_BAR, bg_card, dark))
                }
                AttendeeStatus::Declined => (danger, soft_tint_rgb(danger, bg_card, dark)),
                AttendeeStatus::NeedsAction => (muted, lerp_rgb(bg_card, border, 0.45)),
            };
            let mut pill = div()
                .px(px(s(7.0)))
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(rgb(pill_bg))
                .flex()
                .items_center()
                .gap(px(4.0));
            match st {
                AttendeeStatus::Accepted => {
                    pill = pill.child(
                        img(cal_icon_image(CalIcon::Check, s(9.0) as u32, pill_fg))
                            .w(px(s(9.0)))
                            .h(px(s(9.0))),
                    );
                }
                AttendeeStatus::Declined => {
                    pill = pill.child(
                        img(cal_icon_image(CalIcon::Close, s(9.0) as u32, pill_fg))
                            .w(px(s(9.0)))
                            .h(px(s(9.0))),
                    );
                }
                AttendeeStatus::Tentative | AttendeeStatus::NeedsAction => {
                    pill = pill.child(
                        div()
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(pill_fg))
                            .child("?"),
                    );
                }
            }
            pill.child(
                div()
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(pill_fg))
                    .child(self.tr(st.label_key()).to_string()),
            )
        });
        let mut details = div()
            .id("cal-insp-details")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.inspector_scroll)
            .flex()
            .flex_col()
            .gap(px(s(12.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .text_size(px((font_sz * 1.18).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(if self_status == Some(AttendeeStatus::Declined) {
                                muted
                            } else {
                                fg
                            }))
                            .when(
                                self_status == Some(AttendeeStatus::Declined),
                                Styled::line_through,
                            )
                            .child(ev.title.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(s(5.0)))
                            .child(
                                div()
                                    .px(px(s(8.0)))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(badge_bg))
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(cal_color))
                                    .child(cal_name),
                            )
                            .when_some(rsvp_pill, |el, p| el.child(p)),
                    ),
            )
            .child(
                div()
                    .rounded(px(7.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .child(meta_row(
                        self.tr("Date").to_string(),
                        if ev.end_date > ev.start_date {
                            format!(
                                "{} – {}",
                                self.catalog.format_date_long(ev.start_date),
                                self.catalog.format_date_long(ev.end_date)
                            )
                        } else {
                            self.catalog.format_date_long(ev.start_date)
                        },
                        false,
                    ))
                    .child(meta_row(self.tr("Time").to_string(), time_str, true))
                    .when_some(ev.tzid.clone(), |el, tz| {
                        el.child(meta_row(self.tr("Timezone").to_string(), tz, true))
                    })
                    .child(meta_row(self.tr("Repeat").to_string(), repeat_str, true))
                    .child(meta_row(self.tr("Alert").to_string(), alert_str, true))
                    .when(!ev.location.is_empty(), |el| {
                        el.child(meta_row(
                            self.tr("Location").to_string(),
                            ev.location.clone(),
                            true,
                        ))
                    })
                    .child(meta_row(self.tr("Account").to_string(), acc_name, true)),
            );

        if self_status != Some(AttendeeStatus::Declined)
            && let Some(meeting_url) = ev.resolved_meeting_url()
        {
            let m_url = meeting_url.clone();
            details = details.child(
                div()
                    .id("cal-insp-join-meeting")
                    .h(px(s(30.0)))
                    .px(px(s(12.0)))
                    .rounded(px(6.0))
                    .bg(rgb(RSVP_GREEN))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(small_sz))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xFFFFFF))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _w, cx| {
                            cx.stop_propagation();
                            this.open_meeting_url(&m_url, cx);
                        }),
                    )
                    .child(self.tr("Join Meeting").to_string()),
            );
        }

        if !ev.attendees.is_empty() {
            let mut att_box = div()
                .p(px(s(10.0)))
                .rounded(px(7.0))
                .bg(rgb(bg_card))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(xs_sz))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(fg))
                                .child(self.tr("Participants").to_string()),
                        )
                        .when(!is_read_only, |el| {
                            el.child(
                                div()
                                    .id("cal-insp-edit-attendees")
                                    .text_size(px((xs_sz * 0.90).round()))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(accent))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            cx.stop_propagation();
                                            this.open_edit_attendees_modal(cx);
                                        }),
                                    )
                                    .child(self.tr("Edit…").to_string()),
                            )
                        }),
                );
            for att in ev.attendees.iter().take(6) {
                let (dot_color, status_col) = match att.status {
                    AttendeeStatus::Accepted => (RSVP_GREEN, RSVP_GREEN),
                    AttendeeStatus::Tentative => (RSVP_AMBER_BAR, rsvp_amber_text),
                    AttendeeStatus::Declined => (danger, danger),
                    AttendeeStatus::NeedsAction => (muted, muted),
                };
                let label = self.workspace.attendee_display_label(att);
                let is_declined = att.status == AttendeeStatus::Declined;
                att_box = att_box.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .w(px(7.0))
                                .h(px(7.0))
                                .flex_shrink_0()
                                .rounded(px(4.0))
                                .bg(rgb(dot_color)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .text_size(px(xs_sz))
                                .text_color(rgb(if is_declined { muted } else { fg }))
                                .when(is_declined, Styled::line_through)
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px((xs_sz * 0.86).round()))
                                .font_weight(if att.status == AttendeeStatus::NeedsAction {
                                    FontWeight::NORMAL
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(rgb(status_col))
                                .child(self.tr(att.status.label_key()).to_string()),
                        ),
                );
            }
            if ev.attendees.len() > 6 {
                att_box = att_box.child(
                    div()
                        .text_size(px((xs_sz * 0.90).round()))
                        .text_color(rgb(muted))
                        .child(self.tr_fmt(
                            "+{count} more",
                            &[("{count}", &(ev.attendees.len() - 6).to_string())],
                        )),
                );
            }
            if !is_read_only {
                let rsvp_btns = [
                    (
                        "cal-rsvp-yes",
                        AttendeeStatus::Accepted,
                        "Accept",
                        RSVP_GREEN,
                        RSVP_GREEN,
                    ),
                    (
                        "cal-rsvp-maybe",
                        AttendeeStatus::Tentative,
                        "Maybe",
                        RSVP_AMBER_BTN,
                        rsvp_amber_text,
                    ),
                    (
                        "cal-rsvp-no",
                        AttendeeStatus::Declined,
                        "Decline",
                        RSVP_RED,
                        RSVP_RED,
                    ),
                ];
                let mut rsvp_row = div().flex().gap(px(4.0));
                for (bid, st, k, fill_tone, icon_tone) in rsvp_btns {
                    let active = self_status == Some(st);
                    let icon_col = if active { 0xFFFFFF } else { icon_tone };
                    let mut btn = div()
                        .id(bid)
                        .flex_1()
                        .min_w(px(0.0))
                        .h(px(s(24.0)))
                        .px(px(s(3.0)))
                        .rounded(px(4.0))
                        .bg(rgb(if active { fill_tone } else { bg_card }))
                        .border_1()
                        .border_color(rgb(if active { fill_tone } else { border }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(2.5))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px((xs_sz * 0.84).round()))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(rgb(if active { 0xFFFFFF } else { fg }))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                cx.stop_propagation();
                                this.set_selected_rsvp(st, cx);
                            }),
                        );
                    match st {
                        AttendeeStatus::Accepted => {
                            btn = btn.child(
                                img(cal_icon_image(CalIcon::Check, s(9.0) as u32, icon_col))
                                    .w(px(s(9.0)))
                                    .h(px(s(9.0)))
                                    .flex_shrink_0(),
                            );
                        }
                        AttendeeStatus::Tentative => {
                            btn = btn.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px((xs_sz * 0.86).round()))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(icon_col))
                                    .child("?"),
                            );
                        }
                        AttendeeStatus::Declined => {
                            btn = btn.child(
                                img(cal_icon_image(CalIcon::Close, s(8.0) as u32, icon_col))
                                    .w(px(s(8.0)))
                                    .h(px(s(8.0)))
                                    .flex_shrink_0(),
                            );
                        }
                        AttendeeStatus::NeedsAction => {}
                    }
                    rsvp_row = rsvp_row.child(btn.child(self.tr(k).to_string()));
                }
                att_box = att_box
                    .child(
                        div()
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(rgb(hairline))
                            .text_size(px((xs_sz * 0.86).round()))
                            .text_color(rgb(muted))
                            .child(self.tr("Your response").to_string()),
                    )
                    .child(rsvp_row);
            }
            details = details.child(att_box);
        } else if !is_read_only {
            details = details.child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(8.0)))
                    .rounded(px(7.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(self.tr("Participants").to_string()),
                    )
                    .child(
                        div()
                            .id("cal-insp-add-attendees")
                            .text_size(px((xs_sz * 0.92).round()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(accent))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    this.open_edit_attendees_modal(cx);
                                }),
                            )
                            .child(self.tr("Add…").to_string()),
                    ),
            );
        }

        if !ev.notes.is_empty() {
            details = details.child(
                div()
                    .p(px(s(10.0)))
                    .rounded(px(7.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(self.tr("Notes").to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .child(ev.notes.clone()),
                    ),
            );
        }

        // Bidirectional Linked Task chip (shared workspace with RenkuTasks)
        if let Some(ref tid) = ev.linked_task_id
            && let Some(task) = self.workspace.task_by_uid(tid)
        {
            let chip_bg = soft_tint_rgb(accent, bg_card, dark);
            details = details.child(
                div()
                    .p(px(s(10.0)))
                    .rounded(px(7.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(self.tr("Linked Task").to_string()),
                    )
                    .child(
                        div()
                            .px(px(s(8.0)))
                            .py(px(s(4.0)))
                            .rounded(px(5.0))
                            .bg(rgb(chip_bg))
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(accent))
                            .child(task.title.clone()),
                    ),
            );
        }

        let del_border = lerp_rgb(danger, border, 0.45);
        panel = panel.child(details);
        panel.child(
            div()
                .flex_shrink_0()
                .pt(px(s(6.0)))
                .border_t_1()
                .border_color(rgb(hairline))
                .flex()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .id("cal-insp-edit")
                        .h(px(s(28.0)))
                        .px(px(s(14.0)))
                        .rounded(px(6.0))
                        .bg(rgb(if is_read_only { border } else { accent }))
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .text_size(px(small_sz))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if is_read_only { muted } else { 0xFFFFFF }))
                        .when(!is_read_only, |el| el.cursor_pointer())
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            cx.stop_propagation();
                            this.dispatch_cmd(CalCmd::EditSelected, cx);
                        }))
                        .child(self.tr("Edit…").to_string()),
                )
                .child(
                    div()
                        .id("cal-insp-del")
                        .h(px(s(28.0)))
                        .px(px(s(12.0)))
                        .rounded(px(6.0))
                        .bg(rgb(bg_card))
                        .border_1()
                        .border_color(rgb(if is_read_only { border } else { del_border }))
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .text_size(px(small_sz))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(if is_read_only { muted } else { danger }))
                        .when(!is_read_only, |el| el.cursor_pointer())
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            cx.stop_propagation();
                            this.dispatch_cmd(CalCmd::DeleteSelected, cx);
                        }))
                        .child(self.tr("Delete").to_string()),
                )
                .when(is_read_only, |el| {
                    el.child(
                        div()
                            .flex_1()
                            .text_right()
                            .text_size(px((xs_sz * 0.90).round()))
                            .text_color(rgb(muted))
                            .child(self.tr("Read-only").to_string()),
                    )
                }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modal(
        &self,
        bg_card: u32,
        bg_inset: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        danger: u32,
        dark: bool,
        caret_visible: bool,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        max_modal_h: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let input_row = |id: &'static str,
                         label: String,
                         val: String,
                         field: ActiveField,
                         cx: &mut Context<Self>| {
            let focused = self.active_field == field;
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(px(xs_sz))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(muted))
                        .child(label),
                )
                .child(
                    div()
                        .id(id)
                        .h(px(s(28.0)))
                        .px(px(s(8.0)))
                        .rounded(px(5.0))
                        .bg(rgb(bg_card))
                        .border_1()
                        .border_color(rgb(if focused { accent } else { border }))
                        .flex()
                        .items_center()
                        .cursor_text()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.set_active_field(field);
                                this.event_picker = EventPicker::None;
                                cx.notify();
                            }),
                        )
                        .child(render_text_with_caret(
                            val,
                            None,
                            focused,
                            caret_visible,
                            small_sz,
                            fg,
                            muted,
                            fg,
                        )),
                )
        };

        let content = match &self.modal {
            ActiveModal::AddAccount => {
                let providers = [
                    (
                        AccountProvider::GoogleCalendar,
                        CalIcon::GoogleBadge,
                        "Google Calendar",
                        "Sign in with Google for your calendars and events",
                    ),
                    (
                        AccountProvider::AppleIcloud,
                        CalIcon::AppleBadge,
                        "Apple iCloud Calendar",
                        "Connect with your Apple Account and an app-specific password",
                    ),
                    (
                        AccountProvider::CalDav,
                        CalIcon::CalDavBadge,
                        "CalDAV Server",
                        "Nextcloud, Fastmail, Radicale, Baïkal, or any CalDAV URL",
                    ),
                    (
                        AccountProvider::IcsSubscription,
                        CalIcon::IcsBadge,
                        "ICS Subscription",
                        "Subscribe to a public calendar link (.ics)",
                    ),
                ];

                let mut list = div().flex().flex_col().gap(px(s(6.0)));
                for (idx, (prov, icon, title_k, desc_k)) in providers.into_iter().enumerate() {
                    let selected = self.account_draft.provider == prov;
                    let sel_bg = soft_tint_rgb(accent, bg_card, dark);
                    list = list.child(
                        div()
                            .id(("acc-prov", idx))
                            .px(px(s(10.0)))
                            .py(px(s(8.0)))
                            .rounded(px(7.0))
                            .bg(rgb(if selected { sel_bg } else { bg_card }))
                            .border_1()
                            .border_color(rgb(if selected { accent } else { border }))
                            .flex()
                            .items_center()
                            .gap(px(s(10.0)))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    this.select_account_provider(prov, cx);
                                }),
                            )
                            .child(
                                img(cal_icon_image(icon, s(22.0) as u32, accent))
                                    .w(px(s(22.0)))
                                    .h(px(s(22.0))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(small_sz))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(fg))
                                            .child(self.tr(title_k).to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .text_color(rgb(muted))
                                            .child(self.tr(desc_k).to_string()),
                                    ),
                            ),
                    );
                }

                let masked_secret = "•".repeat(self.account_draft.secret.len().min(20));
                let masked_oauth_secret =
                    "•".repeat(self.account_draft.oauth_client_secret.len().min(20));
                let show_advanced_oauth = self.account_draft.show_advanced_oauth;
                let prov = self.account_draft.provider;
                let is_google = prov == AccountProvider::GoogleCalendar;
                let is_icloud = prov == AccountProvider::AppleIcloud;
                let is_ics = prov == AccountProvider::IcsSubscription;
                let google_busy = self.google_auth_in_progress;
                let sync_checked = self.account_draft.sync_tasks;
                let show_url = !is_google && !is_icloud;
                let show_user_pass = !is_google && !is_ics;
                let show_sync_tasks = !is_google && !is_ics;
                let secret_label = if is_icloud {
                    self.tr("App-Specific Password").to_string()
                } else {
                    self.tr("Password / Access Token").to_string()
                };
                let footer_hint = if is_google {
                    self.tr("Opens your browser to sign in securely with Google.")
                        .to_string()
                } else if is_icloud {
                    self.tr("Generate an app-specific password at account.apple.com.")
                        .to_string()
                } else {
                    self.tr("Credentials are stored privately on this computer.")
                        .to_string()
                };

                div()
                    .w(px(s(490.0)))
                    .max_h(px(max_modal_h))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .id("cal-modal-add-acc-scroll")
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_y_scroll()
                            .track_scroll(&self.modal_scroll)
                            .flex()
                            .flex_col()
                            .gap(px(s(12.0)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px((font_sz * 1.25).round()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(fg))
                                            .child(self.tr("Add Calendar Account").to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .text_color(rgb(muted))
                                            .child(
                                                self.tr("Connect Google Calendar, Apple iCloud, or any CalDAV server.")
                                                    .to_string(),
                                            ),
                                    ),
                            )
                            .child(list)
                            .child(
                                div()
                                    .p(px(s(10.0)))
                                    .rounded(px(7.0))
                                    .bg(rgb(bg_inset))
                            .border_1()
                            .border_color(rgb(hairline))
                            .flex()
                            .flex_col()
                            .gap(px(s(8.0)))
                            .when(show_url, |el| {
                                el.child(input_row(
                                    "acc-in-url",
                                    self.tr("Server URL").to_string(),
                                    self.account_draft.server_url.clone(),
                                    ActiveField::AccUrl,
                                    cx,
                                ))
                            })
                            .when(is_google, |el| {
                                el.child(input_row(
                                    "acc-in-name",
                                    self.tr("Display Name").to_string(),
                                    self.account_draft.display_name.clone(),
                                    ActiveField::AccName,
                                    cx,
                                ))
                                .child(
                                    div()
                                        .id("acc-google-advanced")
                                        .pt(px(2.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _ev, _w, cx| {
                                            this.account_draft.show_advanced_oauth =
                                                !this.account_draft.show_advanced_oauth;
                                            if !this.account_draft.show_advanced_oauth
                                                && matches!(
                                                    this.active_field,
                                                    ActiveField::AccOAuthClientId
                                                        | ActiveField::AccOAuthClientSecret
                                                )
                                            {
                                                this.set_active_field(ActiveField::AccName);
                                            }
                                            cx.notify();
                                        }))
                                        .child(
                                            img(cal_icon_image(
                                                if show_advanced_oauth {
                                                    CalIcon::ChevronDown
                                                } else {
                                                    CalIcon::ChevronRight
                                                },
                                                s(11.0) as u32,
                                                muted,
                                            ))
                                            .w(px(s(11.0)))
                                            .h(px(s(11.0))),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(xs_sz))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(muted))
                                                .child(self.tr("Advanced").to_string()),
                                        ),
                                )
                                .when(show_advanced_oauth, |el| {
                                    el.child(input_row(
                                        "acc-in-oauth-cid",
                                        self.tr("Custom Client ID (optional)").to_string(),
                                        self.account_draft.oauth_client_id.clone(),
                                        ActiveField::AccOAuthClientId,
                                        cx,
                                    ))
                                    .child(input_row(
                                        "acc-in-oauth-csec",
                                        self.tr("Custom Client Secret (optional)").to_string(),
                                        masked_oauth_secret,
                                        ActiveField::AccOAuthClientSecret,
                                        cx,
                                    ))
                                })
                            })
                            .when(is_ics, |el| {
                                el.child(input_row(
                                    "acc-in-name",
                                    self.tr("Display Name").to_string(),
                                    self.account_draft.display_name.clone(),
                                    ActiveField::AccName,
                                    cx,
                                ))
                            })
                            .when(show_user_pass, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .gap(px(s(8.0)))
                                        .child(div().flex_1().child(input_row(
                                            "acc-in-name",
                                            self.tr("Display Name").to_string(),
                                            self.account_draft.display_name.clone(),
                                            ActiveField::AccName,
                                            cx,
                                        )))
                                        .child(div().flex_1().child(input_row(
                                            "acc-in-user",
                                            self.tr("Username / Email").to_string(),
                                            self.account_draft.username.clone(),
                                            ActiveField::AccUser,
                                            cx,
                                        ))),
                                )
                                .child(input_row(
                                    "acc-in-secret",
                                    secret_label,
                                    masked_secret,
                                    ActiveField::AccSecret,
                                    cx,
                                ))
                            })
                            .when(show_sync_tasks, |el| {
                                el.child(
                                    div()
                                        .id("acc-sync-tasks")
                                        .flex()
                                        .items_center()
                                        .gap(px(s(7.0)))
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _ev, _w, cx| {
                                                this.account_draft.sync_tasks =
                                                    !this.account_draft.sync_tasks;
                                                cx.notify();
                                            }),
                                        )
                                        .child(
                                            div()
                                                .w(px(s(14.0)))
                                                .h(px(s(14.0)))
                                                .rounded(px(3.5))
                                                .bg(rgb(if sync_checked { accent } else { bg_card }))
                                                .border_1()
                                                .border_color(rgb(accent))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .when(sync_checked, |el| {
                                                    el.child(
                                                        img(cal_icon_image(
                                                            CalIcon::Check,
                                                            s(10.0) as u32,
                                                            0xFFFFFF,
                                                        ))
                                                        .w(px(s(10.0)))
                                                        .h(px(s(10.0))),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(xs_sz))
                                                .text_color(rgb(fg))
                                                .child(
                                                    self.tr("Also sync tasks with the Tasks app")
                                                        .to_string(),
                                                ),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px((xs_sz * 0.92).round()))
                                    .text_color(rgb(muted))
                                    .child(footer_hint),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(s(4.0)))
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("acc-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .when(is_google, |el| {
                                el.child(
                                    div()
                                        .id("acc-google-oauth")
                                        .h(px(s(28.0)))
                                        .px(px(s(14.0)))
                                        .rounded(px(6.0))
                                        .bg(rgb(accent))
                                        .flex()
                                        .items_center()
                                        .text_size(px(small_sz))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _ev, _w, cx| {
                                            this.start_google_oauth_sign_in(cx);
                                        }))
                                        .child(
                                            self.tr(if google_busy {
                                                "Signing in with Google…"
                                            } else {
                                                "Sign in with Google"
                                            })
                                            .to_string(),
                                        ),
                                )
                            })
                            .when(!is_google, |el| {
                                el.child(
                                    div()
                                        .id("acc-connect")
                                        .h(px(s(28.0)))
                                        .px(px(s(14.0)))
                                        .rounded(px(6.0))
                                        .bg(rgb(accent))
                                        .flex()
                                        .items_center()
                                        .text_size(px(small_sz))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _ev, _w, cx| {
                                            this.commit_add_account(cx);
                                        }))
                                        .child(self.tr("Connect Account").to_string()),
                                )
                            }),
                    ))
            }
            ActiveModal::EditEvent {
                editing_uid,
                single_occurrence,
            } => {
                let is_single_occ = single_occurrence.is_some();
                let heading = if is_single_occ {
                    self.tr("Edit This Occurrence")
                } else if editing_uid.is_some() {
                    self.tr("Edit Event")
                } else {
                    self.tr("New Event")
                };
                let all_day = self.event_draft.all_day;
                let date_open = self.event_picker == EventPicker::Date;
                let end_date_open = self.event_picker == EventPicker::EndDate;
                let start_open = self.event_picker == EventPicker::StartTime;
                let end_open = self.event_picker == EventPicker::EndTime;
                let tz_open = self.event_picker == EventPicker::Timezone;
                let picker_tint = soft_tint_rgb(accent, bg_card, dark);

                let date_typing = self.active_field == ActiveField::EvDate && !date_open;
                let date_display = if date_typing {
                    self.event_draft.date_str.clone()
                } else if let Some(d) = CivilDate::parse(&self.event_draft.date_str) {
                    self.catalog.format_date_long(d)
                } else {
                    self.event_draft.date_str.clone()
                };
                let end_date_typing =
                    self.active_field == ActiveField::EvEndDate && !end_date_open;
                let end_date_display = if end_date_typing {
                    self.event_draft.end_date_str.clone()
                } else if let Some(d) = CivilDate::parse(&self.event_draft.end_date_str) {
                    self.catalog.format_date_long(d)
                } else {
                    self.event_draft.end_date_str.clone()
                };
                let start_typing = self.active_field == ActiveField::EvStart && !start_open;
                let start_display = self.event_draft.start_str.clone();
                let end_typing = self.active_field == ActiveField::EvEnd && !end_open;
                let end_display = self.event_draft.end_str.clone();
                let active_tz_label = match self.event_draft.tzid.as_deref() {
                    None | Some("Local") => self.tr("Local").to_string(),
                    Some(tz) => tz.to_string(),
                };

                let header_bar = div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px((font_sz * 1.25).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(heading.to_string()),
                    )
                    .child(
                        div()
                            .id("ev-toggle-allday")
                            .flex()
                            .items_center()
                            .gap(px(s(6.0)))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    this.event_draft.all_day = !this.event_draft.all_day;
                                    if this.event_draft.all_day
                                        && matches!(
                                            this.event_picker,
                                            EventPicker::StartTime
                                                | EventPicker::EndTime
                                                | EventPicker::Timezone
                                        )
                                    {
                                        this.event_picker = EventPicker::None;
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .w(px(s(14.0)))
                                    .h(px(s(14.0)))
                                    .rounded(px(3.5))
                                    .bg(rgb(if all_day { accent } else { bg_card }))
                                    .border_1()
                                    .border_color(rgb(if all_day { accent } else { border }))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(all_day, |el| {
                                        el.child(
                                            img(cal_icon_image(
                                                CalIcon::Check,
                                                s(10.0) as u32,
                                                0xFFFFFF,
                                            ))
                                            .w(px(s(10.0)))
                                            .h(px(s(10.0))),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(fg))
                                    .child(self.tr("All-day").to_string()),
                            ),
                    );

                let mut body_col = div()
                    .id("cal-modal-edit-ev-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.modal_scroll)
                    .pb(px(s(4.0)))
                    .flex()
                    .flex_col()
                    .gap(px(s(7.0)))
                    .child(input_row(
                        "ev-in-title",
                        self.tr("Title").to_string(),
                        self.event_draft.title.clone(),
                        ActiveField::EvTitle,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(muted))
                                            .child(self.tr("Date").to_string()),
                                    )
                                    .child(
                                        div()
                                            .id("ev-in-date")
                                            .h(px(s(28.0)))
                                            .px(px(s(8.0)))
                                            .rounded(px(5.0))
                                            .bg(rgb(if date_open { picker_tint } else { bg_card }))
                                            .border_1()
                                            .border_color(rgb(if date_open
                                                || self.active_field == ActiveField::EvDate
                                            {
                                                accent
                                            } else {
                                                border
                                            }))
                                            .flex()
                                            .items_center()
                                            .gap(px(s(6.0)))
                                            .cursor_pointer()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _ev, _w, cx| {
                                                    this.toggle_event_picker(EventPicker::Date, cx);
                                                }),
                                            )
                                            .child(
                                                img(cal_icon_image(
                                                    CalIcon::Calendar,
                                                    s(13.0) as u32,
                                                    if date_open { accent } else { muted },
                                                ))
                                                .w(px(s(13.0)))
                                                .h(px(s(13.0))),
                                            )
                                            .child(render_text_with_caret(
                                                date_display,
                                                None,
                                                date_typing,
                                                caret_visible,
                                                small_sz,
                                                fg,
                                                muted,
                                                fg,
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(muted))
                                            .child(self.tr("End Date").to_string()),
                                    )
                                    .child(
                                        div()
                                            .id("ev-in-end-date")
                                            .h(px(s(28.0)))
                                            .px(px(s(8.0)))
                                            .rounded(px(5.0))
                                            .bg(rgb(if end_date_open {
                                                picker_tint
                                            } else {
                                                bg_card
                                            }))
                                            .border_1()
                                            .border_color(rgb(if end_date_open
                                                || self.active_field == ActiveField::EvEndDate
                                            {
                                                accent
                                            } else {
                                                border
                                            }))
                                            .flex()
                                            .items_center()
                                            .gap(px(s(6.0)))
                                            .cursor_pointer()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _ev, _w, cx| {
                                                    this.toggle_event_picker(
                                                        EventPicker::EndDate,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(
                                                img(cal_icon_image(
                                                    CalIcon::Calendar,
                                                    s(13.0) as u32,
                                                    if end_date_open { accent } else { muted },
                                                ))
                                                .w(px(s(13.0)))
                                                .h(px(s(13.0))),
                                            )
                                            .child(render_text_with_caret(
                                                end_date_display,
                                                None,
                                                end_date_typing,
                                                caret_visible,
                                                small_sz,
                                                fg,
                                                muted,
                                                fg,
                                            )),
                                    ),
                            ),
                    )
                    .when(!all_day, |el| {
                        el.child(
                            div()
                                .flex()
                                .gap(px(s(8.0)))
                                .child(
                                    div()
                                        .w(px(s(106.0)))
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(
                                            div()
                                                .text_size(px(xs_sz))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(muted))
                                                .child(self.tr("Start").to_string()),
                                        )
                                        .child(
                                            div()
                                                .id("ev-in-start")
                                                .h(px(s(28.0)))
                                                .px(px(s(8.0)))
                                                .rounded(px(5.0))
                                                .bg(rgb(if start_open {
                                                    picker_tint
                                                } else {
                                                    bg_card
                                                }))
                                                .border_1()
                                                .border_color(rgb(if start_open
                                                    || self.active_field == ActiveField::EvStart
                                                {
                                                    accent
                                                } else {
                                                    border
                                                }))
                                                .flex()
                                                .items_center()
                                                .gap(px(s(5.0)))
                                                .cursor_pointer()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _ev, _w, cx| {
                                                        this.toggle_event_picker(
                                                            EventPicker::StartTime,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(
                                                    img(cal_icon_image(
                                                        CalIcon::Clock,
                                                        s(13.0) as u32,
                                                        if start_open { accent } else { muted },
                                                    ))
                                                    .w(px(s(13.0)))
                                                    .h(px(s(13.0))),
                                                )
                                                .child(render_text_with_caret(
                                                    start_display,
                                                    None,
                                                    start_typing,
                                                    caret_visible,
                                                    small_sz,
                                                    fg,
                                                    muted,
                                                    fg,
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .w(px(s(106.0)))
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(
                                            div()
                                                .text_size(px(xs_sz))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(muted))
                                                .child(self.tr("End").to_string()),
                                        )
                                        .child(
                                            div()
                                                .id("ev-in-end")
                                                .h(px(s(28.0)))
                                                .px(px(s(8.0)))
                                                .rounded(px(5.0))
                                                .bg(rgb(if end_open {
                                                    picker_tint
                                                } else {
                                                    bg_card
                                                }))
                                                .border_1()
                                                .border_color(rgb(if end_open
                                                    || self.active_field == ActiveField::EvEnd
                                                {
                                                    accent
                                                } else {
                                                    border
                                                }))
                                                .flex()
                                                .items_center()
                                                .gap(px(s(5.0)))
                                                .cursor_pointer()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _ev, _w, cx| {
                                                        this.toggle_event_picker(
                                                            EventPicker::EndTime,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(
                                                    img(cal_icon_image(
                                                        CalIcon::Clock,
                                                        s(13.0) as u32,
                                                        if end_open { accent } else { muted },
                                                    ))
                                                    .w(px(s(13.0)))
                                                    .h(px(s(13.0))),
                                                )
                                                .child(render_text_with_caret(
                                                    end_display,
                                                    None,
                                                    end_typing,
                                                    caret_visible,
                                                    small_sz,
                                                    fg,
                                                    muted,
                                                    fg,
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(
                                            div()
                                                .text_size(px(xs_sz))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(muted))
                                                .child(self.tr("Timezone").to_string()),
                                        )
                                        .child(
                                            div()
                                                .id("ev-in-tz")
                                                .h(px(s(28.0)))
                                                .px(px(s(8.0)))
                                                .rounded(px(5.0))
                                                .bg(rgb(if tz_open {
                                                    picker_tint
                                                } else {
                                                    bg_card
                                                }))
                                                .border_1()
                                                .border_color(rgb(if tz_open {
                                                    accent
                                                } else {
                                                    border
                                                }))
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(4.0))
                                                .cursor_pointer()
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _ev, _w, cx| {
                                                        this.toggle_event_picker(
                                                            EventPicker::Timezone,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.0))
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_size(px(small_sz))
                                                        .text_color(rgb(fg))
                                                        .child(active_tz_label),
                                                )
                                                .child(
                                                    img(cal_icon_image(
                                                        CalIcon::ChevronDown,
                                                        s(11.0) as u32,
                                                        muted,
                                                    ))
                                                    .w(px(s(11.0)))
                                                    .h(px(s(11.0))),
                                                ),
                                        ),
                                ),
                        )
                    });

                match self.event_picker {
                    EventPicker::Date | EventPicker::EndDate => {
                        body_col = body_col.child(self.render_event_date_picker(
                            bg_card, bg_inset, border, fg, muted, accent, small_sz, xs_sz, &s, cx,
                        ));
                    }
                    EventPicker::StartTime if !all_day => {
                        body_col = body_col.child(self.render_event_time_picker(
                            false, bg_card, bg_inset, border, fg, muted, accent, small_sz, xs_sz,
                            &s, cx,
                        ));
                    }
                    EventPicker::EndTime if !all_day => {
                        body_col = body_col.child(self.render_event_time_picker(
                            true, bg_card, bg_inset, border, fg, muted, accent, small_sz, xs_sz,
                            &s, cx,
                        ));
                    }
                    EventPicker::Timezone if !all_day => {
                        let cur_tz = self.event_draft.tzid.as_deref().unwrap_or("Local");
                        let mut tz_list: Vec<String> =
                            COMMON_TIMEZONES.iter().map(|t| (*t).to_string()).collect();
                        if !tz_list.iter().any(|t| t == cur_tz) {
                            tz_list.push(cur_tz.to_string());
                        }
                        let mut tz_grid = div()
                            .p(px(s(8.0)))
                            .rounded(px(7.0))
                            .bg(rgb(bg_inset))
                            .border_1()
                            .border_color(rgb(border))
                            .flex()
                            .flex_wrap()
                            .gap(px(4.0));
                        for (idx, tz) in tz_list.into_iter().enumerate() {
                            let active = cur_tz == tz;
                            let tz_val = if tz == "Local" {
                                None
                            } else {
                                Some(tz.clone())
                            };
                            let lbl = if tz == "Local" {
                                self.tr("Local").to_string()
                            } else {
                                tz
                            };
                            tz_grid = tz_grid.child(
                                div()
                                    .id(("ev-tz-pick", idx))
                                    .h(px(s(22.0)))
                                    .px(px(s(7.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(if active { accent } else { bg_card }))
                                    .border_1()
                                    .border_color(rgb(if active { accent } else { border }))
                                    .flex()
                                    .items_center()
                                    .text_size(px((xs_sz * 0.92).round()))
                                    .text_color(rgb(if active { 0xFFFFFF } else { fg }))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev, _w, cx| {
                                            this.event_draft.tzid = tz_val.clone();
                                            this.event_picker = EventPicker::None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(lbl),
                            );
                        }
                        body_col = body_col.child(tz_grid);
                    }
                    _ => {}
                }

                // Calendar Source, Repeat, and Alert chip selectors
                let writable_cals: Vec<(String, String, u32)> = self
                    .workspace
                    .calendars
                    .iter()
                    .filter(|c| !c.read_only)
                    .map(|c| (c.id.clone(), c.name.clone(), c.color_rgb))
                    .collect();
                let mut cal_row = div().flex().flex_wrap().gap(px(4.0));
                for (idx, (cid, cname, ccol)) in writable_cals.into_iter().enumerate() {
                    let active = self.event_draft.calendar_id == cid;
                    let pill_bg = if active {
                        soft_tint_rgb(ccol, bg_card, dark)
                    } else {
                        bg_card
                    };
                    cal_row = cal_row.child(
                        div()
                            .id(("ev-cal-pick", idx))
                            .h(px(s(24.0)))
                            .px(px(s(8.0)))
                            .rounded(px(5.0))
                            .bg(rgb(pill_bg))
                            .border_1()
                            .border_color(rgb(if active { ccol } else { border }))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    this.event_draft.calendar_id = cid.clone();
                                    cx.notify();
                                }),
                            )
                            .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(ccol)))
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(fg))
                                    .child(cname),
                            ),
                    );
                }

                let repeat_opts: [(Option<Frequency>, &str); 5] = [
                    (None, "No Repeat"),
                    (Some(Frequency::Daily), "Daily"),
                    (Some(Frequency::Weekly), "Weekly"),
                    (Some(Frequency::Monthly), "Monthly"),
                    (Some(Frequency::Yearly), "Yearly"),
                ];
                let mut rep_row = div().flex().flex_wrap().gap(px(4.0));
                for (idx, (freq, key)) in repeat_opts.into_iter().enumerate() {
                    let active = self.event_draft.repeat == freq;
                    rep_row = rep_row.child(
                        div()
                            .id(("ev-rep-pick", idx))
                            .h(px(s(22.0)))
                            .px(px(s(7.0)))
                            .rounded(px(4.0))
                            .bg(rgb(if active { accent } else { bg_card }))
                            .border_1()
                            .border_color(rgb(if active { accent } else { border }))
                            .flex()
                            .items_center()
                            .text_size(px((xs_sz * 0.94).round()))
                            .text_color(rgb(if active { 0xFFFFFF } else { fg }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    this.event_draft.repeat = freq;
                                    cx.notify();
                                }),
                            )
                            .child(self.tr(key).to_string()),
                    );
                }

                let alert_opts: [(Option<u32>, String); 6] = [
                    (None, self.tr("None").to_string()),
                    (Some(0), self.tr("At time").to_string()),
                    (Some(5), "5m".to_string()),
                    (Some(15), "15m".to_string()),
                    (Some(30), "30m".to_string()),
                    (Some(60), "1h".to_string()),
                ];
                let mut alert_row = div().flex().flex_wrap().gap(px(4.0));
                for (idx, (mins, lbl)) in alert_opts.into_iter().enumerate() {
                    let active = self.event_draft.alert_minutes == mins;
                    alert_row = alert_row.child(
                        div()
                            .id(("ev-alert-pick", idx))
                            .h(px(s(22.0)))
                            .px(px(s(7.0)))
                            .rounded(px(4.0))
                            .bg(rgb(if active { accent } else { bg_card }))
                            .border_1()
                            .border_color(rgb(if active { accent } else { border }))
                            .flex()
                            .items_center()
                            .text_size(px((xs_sz * 0.94).round()))
                            .text_color(rgb(if active { 0xFFFFFF } else { fg }))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    this.event_draft.alert_minutes = mins;
                                    cx.notify();
                                }),
                            )
                            .child(lbl),
                    );
                }

                let body_col = body_col
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(muted))
                                    .child(self.tr("Calendar Source").to_string()),
                            )
                            .child(cal_row),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(s(10.0)))
                            .when(!is_single_occ, |el| {
                                el.child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(
                                            div()
                                                .text_size(px(xs_sz))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(muted))
                                                .child(self.tr("Repeat").to_string()),
                                        )
                                        .child(rep_row),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(muted))
                                            .child(self.tr("Alert").to_string()),
                                    )
                                    .child(alert_row),
                            ),
                    )
                    .child(input_row(
                        "ev-in-loc",
                        self.tr("Location").to_string(),
                        self.event_draft.location.clone(),
                        ActiveField::EvLocation,
                        cx,
                    ))
                    .child(input_row(
                        "ev-in-notes",
                        self.tr("Notes").to_string(),
                        self.event_draft.notes.clone(),
                        ActiveField::EvNotes,
                        cx,
                    ))
                    .child({
                        let att_focused = self.active_field == ActiveField::EvAttendee;
                        let mut chips_wrap = div().flex().flex_wrap().gap(px(4.0));
                        for (idx, att) in self.event_draft.attendees.iter().enumerate() {
                            let dot_color = match att.status {
                                AttendeeStatus::Accepted => RSVP_GREEN,
                                AttendeeStatus::Tentative => RSVP_AMBER_BAR,
                                AttendeeStatus::Declined => danger,
                                AttendeeStatus::NeedsAction => muted,
                            };
                            let resolved_name = self.workspace.attendee_display_label(att);
                            let name_ambiguous = self
                                .event_draft
                                .attendees
                                .iter()
                                .filter(|other| {
                                    self.workspace
                                        .attendee_display_label(other)
                                        .eq_ignore_ascii_case(&resolved_name)
                                })
                                .count()
                                > 1;
                            let chip_lbl = if name_ambiguous
                                && !resolved_name.eq_ignore_ascii_case(&att.email)
                            {
                                format!("{resolved_name} ({})", att.email)
                            } else {
                                resolved_name
                            };
                            chips_wrap = chips_wrap.child(
                                div()
                                    .h(px(s(22.0)))
                                    .px(px(s(7.0)))
                                    .rounded(px(11.0))
                                    .bg(rgb(bg_inset))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .flex_shrink_0()
                                            .rounded(px(3.0))
                                            .bg(rgb(dot_color)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px((xs_sz * 0.94).round()))
                                            .text_color(rgb(
                                                if att.status == AttendeeStatus::Declined {
                                                    muted
                                                } else {
                                                    fg
                                                },
                                            ))
                                            .when(
                                                att.status == AttendeeStatus::Declined,
                                                Styled::line_through,
                                            )
                                            .child(chip_lbl),
                                    )
                                    .child(
                                        div()
                                            .id(("ev-att-rm", idx))
                                            .w(px(s(14.0)))
                                            .h(px(s(14.0)))
                                            .flex_shrink_0()
                                            .rounded(px(7.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _ev, _w, cx| {
                                                    cx.stop_propagation();
                                                    this.remove_draft_attendee(idx, cx);
                                                }),
                                            )
                                            .child(
                                                img(cal_icon_image(
                                                    CalIcon::Close,
                                                    s(8.0) as u32,
                                                    muted,
                                                ))
                                                .w(px(s(8.0)))
                                                .h(px(s(8.0))),
                                            ),
                                    ),
                            );
                        }
                        let att_err = self.event_draft.attendee_error.clone();
                        let att_has_err = att_err.is_some();
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(muted))
                                    .child(self.tr("Participants").to_string()),
                            )
                            .when(!self.event_draft.attendees.is_empty(), |el| {
                                el.child(chips_wrap)
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(s(6.0)))
                                    .child(
                                        div()
                                            .id("ev-in-attendee")
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .h(px(s(28.0)))
                                            .px(px(s(8.0)))
                                            .rounded(px(5.0))
                                            .bg(rgb(bg_card))
                                            .border_1()
                                            .border_color(rgb(if att_has_err {
                                                danger
                                            } else if att_focused {
                                                accent
                                            } else {
                                                border
                                            }))
                                            .flex()
                                            .items_center()
                                            .cursor_text()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _ev, _w, cx| {
                                                    this.set_active_field(ActiveField::EvAttendee);
                                                    this.event_picker = EventPicker::None;
                                                    this.scroll_modal_to_bottom();
                                                    cx.notify();
                                                }),
                                            )
                                            .child(render_text_with_caret(
                                                self.event_draft.attendee_input.clone(),
                                                Some(self.tr("Add participant email…").to_string()),
                                                att_focused,
                                                caret_visible,
                                                small_sz,
                                                fg,
                                                muted,
                                                fg,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("ev-att-add")
                                            .h(px(s(28.0)))
                                            .px(px(s(10.0)))
                                            .rounded(px(5.0))
                                            .bg(rgb(bg_inset))
                                            .border_1()
                                            .border_color(rgb(border))
                                            .flex()
                                            .items_center()
                                            .whitespace_nowrap()
                                            .text_size(px(small_sz))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(fg))
                                            .cursor_pointer()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _ev, _w, cx| {
                                                    cx.stop_propagation();
                                                    this.add_draft_attendees_from_input(cx);
                                                }),
                                            )
                                            .child(self.tr("Add").to_string()),
                                    ),
                            )
                            .when_some(att_err, |el, err_msg| {
                                el.child(
                                    div()
                                        .text_size(px((xs_sz * 0.92).round()))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(danger))
                                        .child(err_msg),
                                )
                            })
                    });

                let max_scroll_y: f32 = self.modal_scroll.max_offset().y.into();
                let scroll_body = if max_scroll_y > 1.0 {
                    let vp_h: f32 = self.modal_scroll.bounds().size.height.into();
                    let track_h = vp_h.max(60.0);
                    let total_h = track_h + max_scroll_y;
                    let thumb_h = ((track_h / total_h) * track_h).clamp(24.0, track_h);
                    let cur_y: f32 = (-self.modal_scroll.offset().y).into();
                    let frac = (cur_y / max_scroll_y).clamp(0.0, 1.0);
                    let thumb_top = frac * (track_h - thumb_h);
                    let thumb_col = lerp_rgb(muted, border, if dark { 0.35 } else { 0.25 });
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .relative()
                        .flex()
                        .child(body_col.pr(px(s(8.0))))
                        .child(
                            div()
                                .absolute()
                                .top(px(thumb_top))
                                .right(px(0.0))
                                .w(px(4.0))
                                .h(px(thumb_h))
                                .rounded(px(2.0))
                                .bg(rgb(thumb_col)),
                        )
                } else {
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .flex()
                        .child(body_col)
                };

                div()
                    .w(px(s(476.0)))
                    .max_h(px(max_modal_h))
                    .p(px(s(16.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .child(header_bar)
                    .child(scroll_body)
                    .child(
                        div()
                            .flex_shrink_0()
                            .pt(px(s(6.0)))
                            .border_t_1()
                            .border_color(rgb(hairline))
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("ev-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .child(
                                div()
                                    .id("ev-save")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.commit_event_draft(cx);
                                    }))
                                    .child(self.tr("Save").to_string()),
                            ),
                    )
            }
            ActiveModal::RecurringEditChoice {
                uid,
                title,
                occurrence_date,
            } => {
                let uid_one = uid.clone();
                let uid_all = uid.clone();
                let occ_d = *occurrence_date;
                let body = self.tr_fmt(
                    "\"{title}\" is a recurring event. Do you want to edit only this occurrence or all events in the series?",
                    &[("{title}", title.as_str())],
                );
                div()
                    .w(px(s(484.0)))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .text_size(px((font_sz * 1.18).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(self.tr("Edit Recurring Event").to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(small_sz))
                            .text_color(rgb(muted))
                            .child(body),
                    )
                    .child(
                        div()
                            .pt(px(s(4.0)))
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("rec-edit-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .child(
                                div()
                                    .id("rec-edit-all")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                                        if let Some(ev) =
                                            this.workspace.event_by_uid(&uid_all).cloned()
                                        {
                                            this.open_edit_event_modal_direct(ev, None, cx);
                                        }
                                    }))
                                    .child(self.tr("All Events").to_string()),
                            )
                            .child(
                                div()
                                    .id("rec-edit-one")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                                        if let Some(ev) =
                                            this.workspace.event_by_uid(&uid_one).cloned()
                                        {
                                            this.open_edit_event_modal_direct(
                                                ev,
                                                Some(occ_d),
                                                cx,
                                            );
                                        }
                                    }))
                                    .child(self.tr("This Event Only").to_string()),
                            ),
                    )
            }
            ActiveModal::ConfirmDelete {
                title,
                is_recurring,
                ..
            } => {
                let is_rec = *is_recurring;
                let warn_bg = soft_tint_rgb(danger, bg_card, dark);
                let body = if is_rec {
                    self.tr_fmt(
                        "\"{title}\" is a recurring event. Delete only this occurrence or all events in the series?",
                        &[("{title}", title.as_str())],
                    )
                } else {
                    self.tr_fmt(
                        "Are you sure you want to delete \"{title}\"?",
                        &[("{title}", title.as_str())],
                    )
                };
                div()
                    .w(px(s(if is_rec { 484.0 } else { 420.0 })))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(s(12.0)))
                            .child(
                                div()
                                    .w(px(s(34.0)))
                                    .h(px(s(34.0)))
                                    .flex_shrink_0()
                                    .rounded(px(8.0))
                                    .bg(rgb(warn_bg))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(cal_icon_image(
                                            CalIcon::Warning,
                                            s(20.0) as u32,
                                            danger,
                                        ))
                                        .w(px(s(20.0)))
                                        .h(px(s(20.0))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(s(4.0)))
                                    .child(
                                        div()
                                            .text_size(px((font_sz * 1.18).round()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(fg))
                                            .child(self.tr("Delete Event?").to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(small_sz))
                                            .text_color(rgb(muted))
                                            .child(body),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(s(4.0)))
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("ev-del-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .when(is_rec, |el| {
                                el.child(
                                    div()
                                        .id("ev-del-confirm")
                                        .h(px(s(28.0)))
                                        .px(px(s(12.0)))
                                        .rounded(px(6.0))
                                        .border_1()
                                        .border_color(rgb(danger))
                                        .flex()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .text_size(px(small_sz))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(danger))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _ev, _w, cx| {
                                            this.confirm_delete_event(cx);
                                        }))
                                        .child(self.tr("All Events").to_string()),
                                )
                                .child(
                                    div()
                                        .id("ev-del-one")
                                        .h(px(s(28.0)))
                                        .px(px(s(14.0)))
                                        .rounded(px(6.0))
                                        .bg(rgb(danger))
                                        .flex()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .text_size(px(small_sz))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _ev, _w, cx| {
                                            this.confirm_delete_event_scoped(true, cx);
                                        }))
                                        .child(self.tr("This Event Only").to_string()),
                                )
                            })
                            .when(!is_rec, |el| {
                                el.child(
                                    div()
                                        .id("ev-del-confirm")
                                        .h(px(s(28.0)))
                                        .px(px(s(14.0)))
                                        .rounded(px(6.0))
                                        .bg(rgb(danger))
                                        .flex()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .text_size(px(small_sz))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xFFFFFF))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _ev, _w, cx| {
                                            this.confirm_delete_event(cx);
                                        }))
                                        .child(self.tr("Delete").to_string()),
                                )
                            }),
                    )
            }
            ActiveModal::ManageAccounts => {
                let remote_accs: Vec<CalendarAccount> = self
                    .workspace
                    .accounts
                    .iter()
                    .filter(|a| a.provider != AccountProvider::Local)
                    .cloned()
                    .collect();
                let mut rows = div()
                    .id("cal-modal-manage-acc-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.modal_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)));
                if remote_accs.is_empty() {
                    rows = rows.child(
                        div()
                            .p(px(s(14.0)))
                            .rounded(px(7.0))
                            .bg(rgb(bg_inset))
                            .text_size(px(small_sz))
                            .text_color(rgb(muted))
                            .child(self.tr("No remote accounts configured.").to_string()),
                    );
                } else {
                    for (idx, acc) in remote_accs.into_iter().enumerate() {
                        let aid_re = acc.id.clone();
                        let aid_rm = acc.id.clone();
                        let aname = acc.display_name.clone();
                        let sub = if !acc.username.is_empty() {
                            acc.username.clone()
                        } else {
                            acc.server_url.clone()
                        };
                        let status_line = if let Some(ref err) = acc.last_sync_error {
                            self.friendly_sync_error(err)
                        } else if acc.last_sync_unix > 0 {
                            self.tr("Synced").to_string()
                        } else {
                            self.tr("Not synced yet").to_string()
                        };
                        let has_err = acc.last_sync_error.is_some();
                        rows = rows.child(
                            div()
                                .id(("macc-row", idx))
                                .p(px(s(10.0)))
                                .rounded(px(7.0))
                                .bg(rgb(bg_inset))
                                .border_1()
                                .border_color(rgb(hairline))
                                .flex()
                                .items_center()
                                .gap(px(s(10.0)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .overflow_hidden()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .text_size(px(small_sz))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(fg))
                                                .child(acc.display_name.clone()),
                                        )
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .text_size(px(xs_sz))
                                                .text_color(rgb(muted))
                                                .child(sub),
                                        )
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .text_size(px((xs_sz * 0.92).round()))
                                                .text_color(rgb(if has_err { danger } else { 0x2EA056 }))
                                                .child(status_line),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(("macc-reauth", idx))
                                        .flex_shrink_0()
                                        .h(px(s(24.0)))
                                        .px(px(s(9.0)))
                                        .rounded(px(5.0))
                                        .bg(rgb(bg_card))
                                        .border_1()
                                        .border_color(rgb(border))
                                        .flex()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .text_size(px(xs_sz))
                                        .text_color(rgb(fg))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                                            this.reconnect_account(&aid_re, cx);
                                        }))
                                        .child(self.tr("Reconnect").to_string()),
                                )
                                .child(
                                    div()
                                        .id(("macc-remove", idx))
                                        .flex_shrink_0()
                                        .h(px(s(24.0)))
                                        .px(px(s(9.0)))
                                        .rounded(px(5.0))
                                        .bg(rgb(bg_card))
                                        .border_1()
                                        .border_color(rgb(danger))
                                        .flex()
                                        .items_center()
                                        .whitespace_nowrap()
                                        .text_size(px(xs_sz))
                                        .text_color(rgb(danger))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                                            this.modal = ActiveModal::ConfirmRemoveAccount {
                                                account_id: aid_rm.clone(),
                                                name: aname.clone(),
                                            };
                                            cx.notify();
                                        }))
                                        .child(self.tr("Remove").to_string()),
                                ),
                        );
                    }
                }
                div()
                    .w(px(s(520.0)))
                    .max_h(px(max_modal_h))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px((font_sz * 1.25).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(self.tr("Manage Accounts").to_string()),
                    )
                    .child(rows)
                    .child(
                        div()
                            .flex_shrink_0()
                            .pt(px(s(6.0)))
                            .border_t_1()
                            .border_color(rgb(hairline))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .id("macc-add-new")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.dispatch_cmd(CalCmd::OpenAddAccount, cx);
                                    }))
                                    .child(self.tr("+ Add Account…").to_string()),
                            )
                            .child(
                                div()
                                    .id("macc-close")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Done").to_string()),
                            ),
                    )
            }
            ActiveModal::ConfirmRemoveAccount { name, .. } => {
                let warn_bg = soft_tint_rgb(danger, bg_card, dark);
                let body = self.tr_fmt(
                    "Remove \"{name}\" and delete its stored credentials from this computer?",
                    &[("{name}", name.as_str())],
                );
                div()
                    .w(px(s(420.0)))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(s(12.0)))
                            .child(
                                div()
                                    .w(px(s(34.0)))
                                    .h(px(s(34.0)))
                                    .flex_shrink_0()
                                    .rounded(px(8.0))
                                    .bg(rgb(warn_bg))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(cal_icon_image(
                                            CalIcon::Warning,
                                            s(20.0) as u32,
                                            danger,
                                        ))
                                        .w(px(s(20.0)))
                                        .h(px(s(20.0))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(s(4.0)))
                                    .child(
                                        div()
                                            .text_size(px((font_sz * 1.18).round()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(fg))
                                            .child(self.tr("Remove Account?").to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(small_sz))
                                            .text_color(rgb(muted))
                                            .child(body),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("rmacc-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.modal = ActiveModal::ManageAccounts;
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .child(
                                div()
                                    .id("rmacc-confirm")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(danger))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.confirm_remove_account(cx);
                                    }))
                                    .child(self.tr("Remove").to_string()),
                            ),
                    )
            }
            ActiveModal::EditLocalCalendar { editing_id } => {
                let title_str = if editing_id.is_some() {
                    self.tr("Edit Local Calendar").to_string()
                } else {
                    self.tr("New Local Calendar").to_string()
                };
                let mut swatch_row = div().flex().gap(px(s(8.0)));
                for (idx, &col) in PALETTE_COLORS.iter().enumerate() {
                    let active = self.cal_draft_color == col;
                    swatch_row = swatch_row.child(
                        div()
                            .id(("cal-col-swatch", idx))
                            .w(px(s(24.0)))
                            .h(px(s(24.0)))
                            .rounded(px(12.0))
                            .bg(rgb(col))
                            .border_2()
                            .border_color(rgb(if active { fg } else { col }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    this.cal_draft_color = col;
                                    cx.notify();
                                }),
                            )
                            .when(active, |el| {
                                el.child(
                                    img(cal_icon_image(CalIcon::Check, s(12.0) as u32, 0xFFFFFF))
                                        .w(px(s(12.0)))
                                        .h(px(s(12.0))),
                                )
                            }),
                    );
                }
                div()
                    .w(px(s(380.0)))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .text_size(px((font_sz * 1.18).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(title_str),
                    )
                    .child(input_row(
                        "cal-in-name",
                        self.tr("Calendar Name").to_string(),
                        self.cal_draft_name.clone(),
                        ActiveField::CalName,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(muted))
                                    .child(self.tr("Color").to_string()),
                            )
                            .child(swatch_row),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("cal-edit-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .child(
                                div()
                                    .id("cal-edit-save")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.commit_local_calendar_draft(cx);
                                    }))
                                    .child(self.tr("Save").to_string()),
                            ),
                    )
            }
            ActiveModal::ConfirmDeleteCalendar { name, .. } => {
                let warn_bg = soft_tint_rgb(danger, bg_card, dark);
                let body = self.tr_fmt(
                    "Delete local calendar \"{name}\" and all of its events?",
                    &[("{name}", name.as_str())],
                );
                div()
                    .w(px(s(420.0)))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(s(12.0)))
                            .child(
                                div()
                                    .w(px(s(34.0)))
                                    .h(px(s(34.0)))
                                    .flex_shrink_0()
                                    .rounded(px(8.0))
                                    .bg(rgb(warn_bg))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(cal_icon_image(
                                            CalIcon::Warning,
                                            s(20.0) as u32,
                                            danger,
                                        ))
                                        .w(px(s(20.0)))
                                        .h(px(s(20.0))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(s(4.0)))
                                    .child(
                                        div()
                                            .text_size(px((font_sz * 1.18).round()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(fg))
                                            .child(self.tr("Delete Calendar?").to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(small_sz))
                                            .text_color(rgb(muted))
                                            .child(body),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("delcal-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .child(
                                div()
                                    .id("delcal-confirm")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(danger))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.confirm_delete_local_calendar(cx);
                                    }))
                                    .child(self.tr("Delete").to_string()),
                            ),
                    )
            }
            ActiveModal::ImportIcs {
                file_name,
                events,
                tasks,
                target_calendar_id,
            } => {
                let total_items = events.len() + tasks.len();
                let mut preview = div()
                    .id("cal-modal-import-ics-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.modal_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(4.0));
                let mut shown = 0usize;
                for ev in events.iter().take(5) {
                    let when = if ev.all_day {
                        self.catalog.format_date_long(ev.start_date)
                    } else {
                        format!(
                            "{} {}–{}",
                            self.catalog.format_date_long(ev.start_date),
                            ev.start_time.to_hhmm(),
                            ev.end_time.to_hhmm()
                        )
                    };
                    preview = preview.child(
                        div()
                            .px(px(s(8.0)))
                            .py(px(s(5.0)))
                            .rounded(px(5.0))
                            .bg(rgb(bg_inset))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(fg))
                                    .child(ev.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(muted))
                                    .child(when),
                            ),
                    );
                    shown += 1;
                }
                for t in tasks.iter().take(5usize.saturating_sub(shown)) {
                    let when = t
                        .due_date
                        .map(|d| self.catalog.format_date_long(d))
                        .unwrap_or_default();
                    preview = preview.child(
                        div()
                            .px(px(s(8.0)))
                            .py(px(s(5.0)))
                            .rounded(px(5.0))
                            .bg(rgb(bg_inset))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(fg))
                                    .child(t.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(muted))
                                    .child(when),
                            ),
                    );
                    shown += 1;
                }
                if total_items > shown {
                    preview = preview.child(
                        div()
                            .px(px(s(8.0)))
                            .py(px(s(2.0)))
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .child(self.tr_fmt(
                                "+{count} more",
                                &[("{count}", &(total_items - shown).to_string())],
                            )),
                    );
                }
                let writable_cals: Vec<(String, String, u32)> = self
                    .workspace
                    .calendars
                    .iter()
                    .filter(|c| !c.read_only)
                    .map(|c| (c.id.clone(), c.name.clone(), c.color_rgb))
                    .collect();
                let mut target_row = div().flex().flex_wrap().gap(px(4.0));
                for (idx, (cid, cname, ccol)) in writable_cals.into_iter().enumerate() {
                    let active = *target_calendar_id == cid;
                    let pill_bg = if active {
                        soft_tint_rgb(ccol, bg_card, dark)
                    } else {
                        bg_card
                    };
                    target_row = target_row.child(
                        div()
                            .id(("ics-cal-pick", idx))
                            .h(px(s(24.0)))
                            .px(px(s(8.0)))
                            .rounded(px(5.0))
                            .bg(rgb(pill_bg))
                            .border_1()
                            .border_color(rgb(if active { ccol } else { border }))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    if let ActiveModal::ImportIcs {
                                        ref mut target_calendar_id,
                                        ..
                                    } = this.modal
                                    {
                                        *target_calendar_id = cid.clone();
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(rgb(ccol)))
                            .child(div().text_size(px(xs_sz)).text_color(rgb(fg)).child(cname)),
                    );
                }
                div()
                    .w(px(s(468.0)))
                    .max_h(px(max_modal_h))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px((font_sz * 1.2).round()))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(fg))
                                    .child(self.tr("Import Calendar File").to_string()),
                            )
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(muted))
                                    .child(format!("{file_name} ({total_items})")),
                            ),
                    )
                    .child(preview)
                    .when(!events.is_empty(), |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_size(px(xs_sz))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(muted))
                                        .child(self.tr("Import Into Calendar").to_string()),
                                )
                                .child(target_row),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .pt(px(s(6.0)))
                            .border_t_1()
                            .border_color(rgb(hairline))
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("ics-import-cancel")
                                    .h(px(s(28.0)))
                                    .px(px(s(12.0)))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        this.drain_pending_ics_if_idle(cx);
                                        cx.notify();
                                    }))
                                    .child(self.tr("Cancel").to_string()),
                            )
                            .child(
                                div()
                                    .id("ics-import-confirm")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(accent))
                                    .flex()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.confirm_import_ics(cx);
                                    }))
                                    .child(self.tr("Import").to_string()),
                            ),
                    )
            }
            ActiveModal::None => div(),
        };

        div()
            .id("cal-modal-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x0000_0055))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, _w, cx| {
                    this.close_modal();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .max_h(px(max_modal_h))
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .child(content),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_event_date_picker(
        &self,
        bg_card: u32,
        bg_inset: u32,
        border: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        small_sz: f32,
        xs_sz: f32,
        s: &impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let selected_date = if self.event_picker == EventPicker::EndDate {
            CivilDate::parse(&self.event_draft.end_date_str)
                .or_else(|| CivilDate::parse(&self.event_draft.date_str))
        } else {
            CivilDate::parse(&self.event_draft.date_str)
        };
        let grid = CivilDate::month_grid_42(self.picker_year, self.picker_month);
        let title = self
            .catalog
            .format_month_year(self.picker_year, self.picker_month);
        let wd_keys = ["M", "T", "W", "Th", "F", "S", "Su"];
        let today = self.today;

        let mut panel = div()
            .p(px(s(10.0)))
            .rounded(px(7.0))
            .bg(rgb(bg_inset))
            .border_1()
            .border_color(rgb(border))
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("ev-cal-prev")
                            .w(px(s(24.0)))
                            .h(px(s(22.0)))
                            .rounded(px(4.0))
                            .bg(rgb(bg_card))
                            .border_1()
                            .border_color(rgb(border))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    let (y, m) =
                                        step_picker_month(this.picker_year, this.picker_month, -1);
                                    this.picker_year = y;
                                    this.picker_month = m;
                                    cx.notify();
                                }),
                            )
                            .child(
                                img(cal_icon_image(CalIcon::ChevronLeft, s(11.0) as u32, fg))
                                    .w(px(s(11.0)))
                                    .h(px(s(11.0))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(fg))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .id("ev-cal-today")
                                    .px(px(s(7.0)))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(bg_card))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_size(px((xs_sz * 0.92).round()))
                                    .text_color(rgb(accent))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev, _w, cx| {
                                            this.pick_event_date(today, cx);
                                        }),
                                    )
                                    .child(self.tr("Today").to_string()),
                            ),
                    )
                    .child(
                        div()
                            .id("ev-cal-next")
                            .w(px(s(24.0)))
                            .h(px(s(22.0)))
                            .rounded(px(4.0))
                            .bg(rgb(bg_card))
                            .border_1()
                            .border_color(rgb(border))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    let (y, m) =
                                        step_picker_month(this.picker_year, this.picker_month, 1);
                                    this.picker_year = y;
                                    this.picker_month = m;
                                    cx.notify();
                                }),
                            )
                            .child(
                                img(cal_icon_image(CalIcon::ChevronRight, s(11.0) as u32, fg))
                                    .w(px(s(11.0)))
                                    .h(px(s(11.0))),
                            ),
                    ),
            )
            .child({
                let mut hdr = div().flex();
                for key in wd_keys {
                    hdr = hdr.child(
                        div()
                            .flex_1()
                            .text_center()
                            .text_size(px(xs_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(muted))
                            .child(self.tr(key).to_string()),
                    );
                }
                hdr
            });

        for r in 0..6 {
            let mut row = div().flex().gap(px(2.0));
            for c in 0..7 {
                let d = grid[r * 7 + c];
                let in_month = d.month == self.picker_month;
                let is_sel = selected_date == Some(d);
                let is_today = d == today;
                row = row.child(
                    div()
                        .id(("ev-cal-day", r * 7 + c))
                        .flex_1()
                        .h(px(s(24.0)))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(xs_sz))
                        .cursor_pointer()
                        .when(is_sel, |el| {
                            el.bg(rgb(accent))
                                .text_color(rgb(0xFFFFFF))
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!is_sel && is_today, |el| {
                            el.bg(rgb(bg_card))
                                .border_1()
                                .border_color(rgb(accent))
                                .text_color(rgb(accent))
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!is_sel && !is_today, |el| {
                            el.text_color(rgb(if in_month { fg } else { muted }))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.pick_event_date(d, cx);
                            }),
                        )
                        .child(format!("{}", d.day)),
                );
            }
            panel = panel.child(row);
        }

        panel
    }

    #[allow(clippy::too_many_arguments)]
    fn render_event_time_picker(
        &self,
        is_end: bool,
        bg_card: u32,
        bg_inset: u32,
        border: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        small_sz: f32,
        xs_sz: f32,
        s: &impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let cur_start = CivilTime::parse(&self.event_draft.start_str)
            .unwrap_or(CivilTime { hour: 14, minute: 0 });
        let cur_end = CivilTime::parse(&self.event_draft.end_str)
            .unwrap_or(CivilTime { hour: 15, minute: 0 });
        let cur_start_d = CivilDate::parse(&self.event_draft.date_str).unwrap_or(self.focus_date);
        let cur_end_d = CivilDate::parse(&self.event_draft.end_date_str).unwrap_or(cur_start_d);
        let is_multi_day = cur_end_d > cur_start_d;
        let active_t = if is_end { cur_end } else { cur_start };
        let label = if is_end {
            self.tr("End")
        } else {
            self.tr("Start")
        };
        let dur_label = format_duration_compact_dates(cur_start_d, cur_start, cur_end_d, cur_end);

        let mut panel = div()
            .p(px(s(10.0)))
            .rounded(px(7.0))
            .bg(rgb(bg_inset))
            .border_1()
            .border_color(rgb(border))
            .flex()
            .flex_col()
            .gap(px(s(7.0)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(fg))
                                    .child(format!("{label}: {}", active_t.to_hhmm())),
                            )
                            .child(
                                div()
                                    .text_size(px((xs_sz * 0.92).round()))
                                    .text_color(rgb(muted))
                                    .child(dur_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s(4.0)))
                            .child(
                                div()
                                    .id("ev-time-minus")
                                    .h(px(s(22.0)))
                                    .px(px(s(7.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(bg_card))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev, _w, cx| {
                                            this.step_event_time(is_end, -5, cx);
                                        }),
                                    )
                                    .child("−5m"),
                            )
                            .child(
                                div()
                                    .id("ev-time-plus")
                                    .h(px(s(22.0)))
                                    .px(px(s(7.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(bg_card))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev, _w, cx| {
                                            this.step_event_time(is_end, 5, cx);
                                        }),
                                    )
                                    .child("+5m"),
                            )
                            .child(
                                div()
                                    .id("ev-time-close")
                                    .h(px(s(22.0)))
                                    .px(px(s(8.0)))
                                    .rounded(px(4.0))
                                    .bg(rgb(bg_card))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .flex()
                                    .items_center()
                                    .text_size(px(xs_sz))
                                    .text_color(rgb(accent))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.event_picker = EventPicker::None;
                                            cx.notify();
                                        }),
                                    )
                                    .child(self.tr("Close").to_string()),
                            ),
                    ),
            )
            .child(
                div()
                    .text_size(px((xs_sz * 0.90).round()))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(muted))
                    .child(self.tr("Hour").to_string()),
            );

        // 24-hour grid (4 rows x 6 cols)
        let mut hr_grid = div().flex().flex_col().gap(px(3.0));
        for row_idx in 0..4u8 {
            let mut row = div().flex().gap(px(3.0));
            for col_idx in 0..6u8 {
                let h = row_idx * 6 + col_idx;
                let selected = active_t.hour == h;
                let earlier = is_end && !is_multi_day && h < cur_start.hour;
                let target_t = CivilTime {
                    hour: h,
                    minute: active_t.minute,
                };
                row = row.child(
                    div()
                        .id(("ev-time-hr", h as usize))
                        .flex_1()
                        .h(px(s(22.0)))
                        .rounded(px(4.0))
                        .when_else(
                            selected,
                            |el| {
                                el.bg(rgb(accent))
                                    .text_color(rgb(0xFFFFFF))
                                    .font_weight(FontWeight::SEMIBOLD)
                            },
                            |el| {
                                el.bg(rgb(bg_card))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_color(rgb(if earlier { muted } else { fg }))
                            },
                        )
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(xs_sz))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.pick_event_time(is_end, target_t, cx);
                            }),
                        )
                        .child(format!("{h:02}")),
                );
            }
            hr_grid = hr_grid.child(row);
        }
        panel = panel.child(hr_grid);

        // Minute quick selector (:00, :15, :30, :45)
        panel = panel.child(
            div()
                .text_size(px((xs_sz * 0.90).round()))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(muted))
                .child(self.tr("Minute").to_string()),
        );
        let mut min_row = div().flex().gap(px(4.0));
        for &m in &[0u8, 15, 30, 45] {
            let selected = active_t.minute == m;
            let target_t = CivilTime {
                hour: active_t.hour,
                minute: m,
            };
            min_row = min_row.child(
                div()
                    .id(("ev-time-min", m as usize))
                    .flex_1()
                    .h(px(s(24.0)))
                    .rounded(px(4.0))
                    .when_else(
                        selected,
                        |el| {
                            el.bg(rgb(accent))
                                .text_color(rgb(0xFFFFFF))
                                .font_weight(FontWeight::SEMIBOLD)
                        },
                        |el| {
                            el.bg(rgb(bg_card))
                                .border_1()
                                .border_color(rgb(border))
                                .text_color(rgb(fg))
                        },
                    )
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(small_sz))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _w, cx| {
                            this.pick_event_time(is_end, target_t, cx);
                        }),
                    )
                    .child(format!(":{m:02}")),
            );
        }
        panel.child(min_row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AppContext, Application, Bounds, Keystroke, Modifiers, MouseDownEvent, MouseMoveEvent,
        MouseUpEvent, PlatformInput, Point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase,
        WindowBounds, WindowOptions, size,
    };
    use gpui_renku::RenkuPlatform;

    fn mouse_down(button: MouseButton, x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position: Point::new(px(x), px(y)),
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        })
    }

    fn mouse_move(pressed: Option<MouseButton>, x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseMove(MouseMoveEvent {
            position: Point::new(px(x), px(y)),
            pressed_button: pressed,
            modifiers: Modifiers::default(),
        })
    }

    fn mouse_up(button: MouseButton, x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position: Point::new(px(x), px(y)),
            modifiers: Modifiers::default(),
            click_count: 1,
        })
    }

    fn scroll_wheel(x: f32, y: f32, delta_y_px: f32) -> PlatformInput {
        PlatformInput::Scroll(ScrollEvent {
            position: Point::new(px(x), px(y)),
            delta: ScrollDelta::Pixels(Point::new(px(0.0), px(delta_y_px))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        })
    }

    fn key_down(key: &str) -> PlatformInput {
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers::default(),
                key: key.to_string(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        })
    }

    #[test]
    fn edit_and_delete_work_from_inspector_menubar_context_menu_and_keyboard() {
        let tmp = std::env::temp_dir().join(format!("renku_cal_ui_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        ws.calendars.push(renku_calendar_core::model::CalendarSource {
            id: "cal-readonly".to_string(),
            account_id: "local".to_string(),
            name: "Read Only".to_string(),
            color_rgb: 0x8F5FD3,
            visible: true,
            remote_href: String::new(),
            sync_token: String::new(),
            read_only: true,
        });
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let mut ev = CalendarEvent::new(
            "cal-personal",
            "Late Afternoon Test",
            today,
            CivilTime { hour: 17, minute: 0 },
            today,
            CivilTime { hour: 18, minute: 0 },
        )
        .unwrap();
        ev.uid = "ev-late-test".to_string();
        ws.events.push(ev);

        let mut ro_ev = CalendarEvent::new(
            "cal-readonly",
            "Immutable Holiday",
            today,
            CivilTime { hour: 9, minute: 0 },
            today,
            CivilTime { hour: 10, minute: 0 },
        )
        .unwrap();
        ro_ev.uid = "ev-readonly".to_string();
        ws.events.push(ro_ev);
        store.save_workspace(&ws).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(660.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                initial_date: Some(today),
                initial_view: CalendarViewMode::Week,
                demo_mode: false,
                ..CalendarLaunchConfig::default()
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };
                let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        window.dispatch_event(ev, cx);
                    });
                };

                draw(cx);

                // 1. Inspector "Edit" button opens edit modal and saves edits
                dispatch(cx, mouse_down(MouseButton::Left, 845.0, 632.0));
                dispatch(cx, mouse_up(MouseButton::Left, 845.0, 632.0));
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditEvent {
                            editing_uid: Some("ev-late-test".to_string()),
                            single_occurrence: None,
                        }
                    );
                    view.event_draft.title = "Edited Late Test".to_string();
                    view.commit_event_draft(cx);
                    assert_eq!(view.modal, ActiveModal::None);
                    assert_eq!(
                        view.workspace.event_by_uid("ev-late-test").unwrap().title,
                        "Edited Late Test"
                    );
                });
                draw(cx);

                // 2. Inspector "Delete" button opens ConfirmDelete warning (does NOT delete immediately)
                dispatch(cx, mouse_down(MouseButton::Left, 910.0, 632.0));
                dispatch(cx, mouse_up(MouseButton::Left, 910.0, 632.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::ConfirmDelete {
                            uid: "ev-late-test".to_string(),
                            title: "Edited Late Test".to_string(),
                            occurrence_date: Some(today),
                            is_recurring: false,
                        }
                    );
                    assert_eq!(view.workspace.events.len(), 2);
                });
                // Escape cancels deletion safely
                dispatch(cx, key_down("escape"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.modal, ActiveModal::None);
                    assert_eq!(view.workspace.events.len(), 2);
                });
                draw(cx);

                // 3. Top Menu Bar "Edit" -> "Edit Event" & "Edit" -> "Delete"
                dispatch(cx, mouse_down(MouseButton::Left, 48.0, 10.0));
                draw(cx);
                dispatch(cx, mouse_down(MouseButton::Left, 65.0, 88.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditEvent {
                            editing_uid: Some("ev-late-test".to_string()),
                            single_occurrence: None,
                        }
                    );
                    view.close_modal();
                });
                draw(cx);

                dispatch(cx, mouse_down(MouseButton::Left, 48.0, 10.0));
                draw(cx);
                dispatch(cx, mouse_down(MouseButton::Left, 65.0, 158.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(matches!(view.modal, ActiveModal::ConfirmDelete { .. }));
                    view.close_modal();
                });
                draw(cx);

                // 4. Right-click context menu on 17:00-18:00 event -> Edit Event & Delete
                dispatch(cx, mouse_down(MouseButton::Right, 380.0, 520.0));
                draw(cx);
                let ctx_pos = handle
                    .update(cx, |view, _, _| view.context_menu.as_ref().map(|p| (p.x, p.y)))
                    .unwrap()
                    .expect("right-click on timed event must open context menu");
                dispatch(cx, mouse_down(MouseButton::Left, ctx_pos.0 + 40.0, ctx_pos.1 + 16.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditEvent {
                            editing_uid: Some("ev-late-test".to_string()),
                            single_occurrence: None,
                        }
                    );
                    view.close_modal();
                });
                draw(cx);

                dispatch(cx, mouse_down(MouseButton::Right, 380.0, 520.0));
                draw(cx);
                dispatch(cx, mouse_down(MouseButton::Left, ctx_pos.0 + 40.0, ctx_pos.1 + 88.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(matches!(view.modal, ActiveModal::ConfirmDelete { .. }));
                    view.close_modal();
                });
                draw(cx);

                // 5. Keyboard Delete key opens ConfirmDelete, Enter confirms and deletes
                dispatch(cx, key_down("delete"));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(matches!(view.modal, ActiveModal::ConfirmDelete { .. }));
                });
                dispatch(cx, key_down("enter"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.modal, ActiveModal::None);
                    assert!(view.workspace.event_by_uid("ev-late-test").is_none());
                    assert_eq!(view.workspace.events.len(), 1);
                });
                draw(cx);

                // 6. Read-only event cannot be edited or deleted
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_event_uid = Some("ev-readonly".to_string());
                    view.dispatch_cmd(CalCmd::EditSelected, cx);
                    assert_eq!(view.modal, ActiveModal::None);
                    view.dispatch_cmd(CalCmd::DeleteSelected, cx);
                    assert_eq!(view.modal, ActiveModal::None);
                    assert!(view.workspace.event_by_uid("ev-readonly").is_some());
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "headless Edit & Delete click verification must finish");
        let reloaded = store.load_workspace().unwrap();
        assert!(reloaded.event_by_uid("ev-late-test").is_none());
        assert!(reloaded.event_by_uid("ev-readonly").is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn full_feature_matrix_search_navigation_repeat_alert_visibility_and_scroll() {
        let tmp =
            std::env::temp_dir().join(format!("renku_cal_full_matrix_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let future = CivilDate::new(2027, 2, 14).unwrap();

        let mut ev1 = CalendarEvent::new(
            "cal-personal",
            "Morning Standup",
            today,
            CivilTime { hour: 9, minute: 0 },
            today,
            CivilTime { hour: 10, minute: 0 },
        )
        .unwrap();
        ev1.uid = "ev-standup".to_string();
        ws.events.push(ev1);

        // Overlapping event on same day
        let mut ev2 = CalendarEvent::new(
            "cal-renkuos",
            "Kernel Sync",
            today,
            CivilTime { hour: 9, minute: 30 },
            today,
            CivilTime { hour: 10, minute: 30 },
        )
        .unwrap();
        ev2.uid = "ev-overlap".to_string();
        ws.events.push(ev2);

        // Future-month late-evening event to test cross-date search + auto grid scroll
        let mut ev3 = CalendarEvent::new(
            "cal-renkuos",
            "Valentine Evening Gala",
            future,
            CivilTime { hour: 21, minute: 0 },
            future,
            CivilTime { hour: 22, minute: 30 },
        )
        .unwrap();
        ev3.uid = "ev-gala".to_string();
        ws.events.push(ev3);
        store.save_workspace(&ws).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(660.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                initial_date: Some(today),
                initial_view: CalendarViewMode::Week,
                demo_mode: false,
                ..CalendarLaunchConfig::default()
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };
                let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        window.dispatch_event(ev, cx);
                    });
                };

                draw(cx);

                // 1. Search across future months + Enter jump + auto-scroll to 21:00
                let _ = handle.update(cx, |view, _, cx| {
                    view.dispatch_cmd(CalCmd::FocusSearch, cx);
                    view.insert_into_active_field("Valentine");
                    assert!(view.search_dropdown_open);
                    assert_eq!(view.workspace.search_events(&view.search_query).len(), 1);
                });
                draw(cx);
                // Pressing Alt+A while typing in Search must NOT open AddAccount modal
                dispatch(
                    cx,
                    PlatformInput::KeyDown(KeyDownEvent {
                        keystroke: Keystroke {
                            modifiers: Modifiers {
                                alt: true,
                                ..Default::default()
                            },
                            key: "a".to_string(),
                            key_char: None,
                        },
                        is_held: false,
                        prefer_character_input: false,
                    }),
                );
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.modal, ActiveModal::None);
                });
                // Pressing Enter jumps focus_date to 2027-02-14, selects ev-gala, and scrolls grid
                dispatch(cx, key_down("enter"));
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(view.focus_date, future);
                    assert_eq!(view.selected_event_uid.as_deref(), Some("ev-gala"));
                    assert!(view.grid_start_hour() >= 11);
                    assert!(!view.search_dropdown_open);
                    view.clear_search(cx);
                    assert!(view.search_query.is_empty());
                });
                draw(cx);

                // 2. Views (Day / Week / Month / Year) + Prev / Next / Today
                let _ = handle.update(cx, |view, _, cx| {
                    view.dispatch_cmd(CalCmd::GoToday, cx);
                    assert_eq!(view.focus_date, today);
                    view.dispatch_cmd(CalCmd::ViewDay, cx);
                    assert_eq!(view.view_mode, CalendarViewMode::Day);
                    view.dispatch_cmd(CalCmd::GoNext, cx);
                    assert_eq!(view.focus_date, today.add_days(1));
                    view.dispatch_cmd(CalCmd::GoPrev, cx);
                    assert_eq!(view.focus_date, today);
                    view.dispatch_cmd(CalCmd::ViewMonth, cx);
                    assert_eq!(view.view_mode, CalendarViewMode::Month);
                    view.dispatch_cmd(CalCmd::ViewYear, cx);
                    assert_eq!(view.view_mode, CalendarViewMode::Year);
                    view.dispatch_cmd(CalCmd::ViewWeek, cx);
                });
                draw(cx);

                // 3. Copy Title & Copy Details + Sync feedback when local-only
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_event_uid = Some("ev-standup".to_string());
                    view.dispatch_cmd(CalCmd::CopyTitle, cx);
                    assert_eq!(
                        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                        Some("Morning Standup")
                    );
                    view.dispatch_cmd(CalCmd::CopyDetails, cx);
                    assert!(
                        cx.read_from_clipboard()
                            .and_then(|c| c.text())
                            .unwrap_or_default()
                            .contains("Morning Standup")
                    );
                    view.dispatch_cmd(CalCmd::SyncAll, cx);
                    assert!(view.toast_msg.is_some());
                });

                // 4. Create event with custom Calendar Source, Repeat=Weekly, Alert=30m
                let _ = handle.update(cx, |view, _, cx| {
                    view.open_new_event_modal_at(today, 11, cx);
                    assert_eq!(view.event_draft.start_str, "11:00");
                    assert_eq!(view.event_draft.end_str, "12:00");
                    view.event_draft.title = "Weekly Architecture".to_string();
                    view.event_draft.calendar_id = "cal-renkuos".to_string();
                    view.event_draft.repeat = Some(Frequency::Weekly);
                    view.event_draft.alert_minutes = Some(30);
                    view.commit_event_draft(cx);
                    let created = view
                        .workspace
                        .events
                        .iter()
                        .find(|e| e.title == "Weekly Architecture")
                        .expect("created recurring event");
                    assert_eq!(created.calendar_id, "cal-renkuos");
                    assert_eq!(created.rrule.as_ref().map(|r| r.freq), Some(Frequency::Weekly));
                    assert_eq!(created.alert_minutes, Some(30));
                });

                // 5. Hiding cal-renkuos clears Inspector selection off hidden calendar
                let _ = handle.update(cx, |view, _, cx| {
                    view.run_e2e_action(
                        E2eAction::Cmd("toggle-calendar cal-renkuos".to_string()),
                        cx,
                    );
                    let sel = view.selected_event().expect("should fall back to visible event");
                    assert_eq!(sel.calendar_id, "cal-personal");
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "full feature matrix test must finish");
        let reloaded = store.load_workspace().unwrap();
        let persisted = reloaded
            .events
            .iter()
            .find(|e| e.title == "Weekly Architecture")
            .expect("recurring event persisted to ICS");
        assert_eq!(persisted.alert_minutes, Some(30));
        assert_eq!(
            persisted.rrule.as_ref().map(|r| r.freq),
            Some(Frequency::Weekly)
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn real_mouse_drag_move_and_resize_persist_to_ics() {
        let tmp = std::env::temp_dir().join(format!("renku_cal_mouse_drag_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        let tue = CivilDate::new(2026, 12, 29).unwrap();
        let thu = CivilDate::new(2026, 12, 31).unwrap();
        let mut ev = CalendarEvent::new(
            "cal-personal",
            "Mouse Drag Event",
            tue,
            CivilTime { hour: 10, minute: 0 },
            tue,
            CivilTime { hour: 11, minute: 0 },
        )
        .unwrap();
        ev.uid = "ev-drag-mouse".to_string();
        ws.events.push(ev);
        store.save_workspace(&ws).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(660.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                initial_date: Some(tue),
                initial_view: CalendarViewMode::Week,
                demo_mode: false,
                ..CalendarLaunchConfig::default()
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };
                let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        window.dispatch_event(ev, cx);
                    });
                };

                draw(cx);

                let (grid, start_h, end_h) = handle
                    .update(cx, |view, _, _| {
                        (
                            view.week_grid_rect.get(),
                            view.grid_start_hour(),
                            view.grid_end_hour(),
                        )
                    })
                    .unwrap();
                assert!(grid.is_valid(), "week grid rect must be measured after draw");
                let col_w = grid.width / 7.0;
                let total_h = (end_h - start_h + 1) as f32;
                let hour_h = grid.height / total_h;

                // 1. Real mouse drag-move: Tuesday 10:30 -> Thursday 13:30 (preserving 1h duration)
                let start_x = grid.x + col_w * 1.5;
                let start_y = grid.y + (10.5 - start_h as f32) * hour_h;
                let dst_x = grid.x + col_w * 3.5;
                let dst_y = grid.y + (13.5 - start_h as f32) * hour_h;

                dispatch(cx, mouse_down(MouseButton::Left, start_x, start_y));
                dispatch(cx, mouse_move(Some(MouseButton::Left), dst_x, dst_y));
                dispatch(cx, mouse_up(MouseButton::Left, dst_x, dst_y));
                draw(cx);

                let _ = handle.update(cx, |view, _, _| {
                    let moved = view.workspace.event_by_uid("ev-drag-mouse").unwrap();
                    assert_eq!(moved.start_date, thu);
                    assert_eq!(moved.start_time, CivilTime { hour: 13, minute: 0 });
                    assert_eq!(moved.end_time, CivilTime { hour: 14, minute: 0 });
                });

                // 2. Real mouse resize handle drag: Thursday bottom edge (14:00) -> 15:30
                // Card spans top_px = +1, h_px = hour_h - 3, so bottom is -2px; center of 7px handle is -5.5px.
                let resize_x = grid.x + col_w * 3.5;
                let resize_y = grid.y + (14.0 - start_h as f32) * hour_h - 5.5;
                let resize_dst_y = grid.y + (15.5 - start_h as f32) * hour_h;

                dispatch(cx, mouse_down(MouseButton::Left, resize_x, resize_y));
                dispatch(cx, mouse_move(Some(MouseButton::Left), resize_x, resize_dst_y));
                dispatch(cx, mouse_up(MouseButton::Left, resize_x, resize_dst_y));
                draw(cx);

                let _ = handle.update(cx, |view, _, _| {
                    let resized = view.workspace.event_by_uid("ev-drag-mouse").unwrap();
                    assert_eq!(resized.start_date, thu);
                    assert_eq!(resized.start_time, CivilTime { hour: 13, minute: 0 });
                    assert_eq!(resized.end_time, CivilTime { hour: 15, minute: 30 });
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "real mouse drag move & resize test must finish");
        let reloaded = store.load_workspace().unwrap();
        let persisted = reloaded.event_by_uid("ev-drag-mouse").unwrap();
        assert_eq!(persisted.start_date, thu);
        assert_eq!(persisted.start_time, CivilTime { hour: 13, minute: 0 });
        assert_eq!(persisted.end_time, CivilTime { hour: 15, minute: 30 });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn real_mouse_drag_create_down_and_up_opens_prefilled_modal_and_persists() {
        let tmp = std::env::temp_dir().join(format!(
            "renku_cal_mouse_drag_create_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let ws = CalendarWorkspace::new_default();
        store.save_workspace(&ws).unwrap();

        let tue = CivilDate::new(2026, 12, 29).unwrap();
        let wed = CivilDate::new(2026, 12, 30).unwrap();
        let thu = CivilDate::new(2026, 12, 31).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(660.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                initial_date: Some(tue),
                initial_view: CalendarViewMode::Week,
                demo_mode: false,
                ..CalendarLaunchConfig::default()
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };
                let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        window.dispatch_event(ev, cx);
                    });
                };

                draw(cx);
                let (grid, start_h, end_h) = handle
                    .update(cx, |view, _, _| {
                        (
                            view.week_grid_rect.get(),
                            view.grid_start_hour(),
                            view.grid_end_hour(),
                        )
                    })
                    .unwrap();
                let col_w = grid.width / 7.0;
                let total_h = (end_h - start_h + 1) as f32;
                let hour_h = grid.height / total_h;

                // 1. Hold mouse down on Wednesday 10:00 and slide DOWN to 11:30 -> release opens prefilled modal
                let wed_x = grid.x + col_w * 2.5;
                let y_1000 = grid.y + (10.0 - start_h as f32) * hour_h;
                let y_1130 = grid.y + (11.5 - start_h as f32) * hour_h;
                dispatch(cx, mouse_down(MouseButton::Left, wed_x, y_1000));
                dispatch(cx, mouse_move(Some(MouseButton::Left), wed_x, y_1130));
                draw(cx);
                let _ = handle.update(cx, |view, _, _| {
                    let dr = view.active_drag().expect("live create drag active");
                    assert_eq!(dr.kind, DragKind::CreateTimed);
                    assert_eq!(dr.target_date, wed);
                    assert_eq!(dr.target_start_time, CivilTime { hour: 10, minute: 0 });
                    assert_eq!(dr.target_end_time, CivilTime { hour: 11, minute: 30 });
                });
                dispatch(cx, mouse_up(MouseButton::Left, wed_x, y_1130));
                draw(cx);
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditEvent {
                            editing_uid: None,
                            single_occurrence: None,
                        }
                    );
                    assert_eq!(view.event_draft.date_str, "2026-12-30");
                    assert_eq!(view.event_draft.start_str, "10:00");
                    assert_eq!(view.event_draft.end_str, "11:30");
                    view.event_draft.title = "Drag Down Created".to_string();
                    view.commit_event_draft(cx);
                });
                draw(cx);

                // 2. Hold mouse down on Thursday 15:00 and slide UP to 13:45 -> release opens prefilled modal
                let thu_x = grid.x + col_w * 3.5;
                let y_1500 = grid.y + (15.0 - start_h as f32) * hour_h;
                let y_1345 = grid.y + (13.75 - start_h as f32) * hour_h;
                dispatch(cx, mouse_down(MouseButton::Left, thu_x, y_1500));
                dispatch(cx, mouse_move(Some(MouseButton::Left), thu_x, y_1345));
                dispatch(cx, mouse_up(MouseButton::Left, thu_x, y_1345));
                draw(cx);
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditEvent {
                            editing_uid: None,
                            single_occurrence: None,
                        }
                    );
                    assert_eq!(view.event_draft.date_str, "2026-12-31");
                    assert_eq!(view.event_draft.start_str, "13:45");
                    assert_eq!(view.event_draft.end_str, "15:00");
                    view.event_draft.title = "Drag Up Created".to_string();
                    view.commit_event_draft(cx);
                });
                draw(cx);

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "real mouse drag-to-create test must finish");
        let reloaded = store.load_workspace().unwrap();
        let ev1 = reloaded
            .events
            .iter()
            .find(|e| e.title == "Drag Down Created")
            .expect("downward drag-created event persisted");
        assert_eq!(ev1.start_date, wed);
        assert_eq!(ev1.start_time, CivilTime { hour: 10, minute: 0 });
        assert_eq!(ev1.end_time, CivilTime { hour: 11, minute: 30 });

        let ev2 = reloaded
            .events
            .iter()
            .find(|e| e.title == "Drag Up Created")
            .expect("upward drag-created event persisted");
        assert_eq!(ev2.start_date, thu);
        assert_eq!(ev2.start_time, CivilTime { hour: 13, minute: 45 });
        assert_eq!(ev2.end_time, CivilTime { hour: 15, minute: 0 });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn add_account_allday_search_dismiss_and_scrollable_panels() {
        let tmp = std::env::temp_dir().join(format!("renku_cal_acc_scroll_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        let today = CivilDate::new(2026, 12, 29).unwrap();
        for i in 0..14 {
            ws.calendars.push(renku_calendar_core::model::CalendarSource {
                id: format!("cal-extra-{i}"),
                account_id: "local".to_string(),
                name: format!("Extra Calendar {i}"),
                color_rgb: 0x2F7CF6,
                visible: true,
                remote_href: String::new(),
                sync_token: String::new(),
                read_only: false,
            });
        }
        let mut ev = CalendarEvent::new(
            "cal-personal",
            "Long Notes Event",
            today,
            CivilTime { hour: 10, minute: 0 },
            today,
            CivilTime { hour: 11, minute: 0 },
        )
        .unwrap();
        ev.uid = "ev-scroll-test".to_string();
        ev.location = "Main Conference Room B".to_string();
        ev.notes = (0..40)
            .map(|i| format!("Detailed agenda line {i}: review quarterly milestones."))
            .collect::<Vec<_>>()
            .join("\n");
        ws.events.push(ev);
        store.save_workspace(&ws).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(520.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                initial_date: Some(today),
                initial_view: CalendarViewMode::Week,
                demo_mode: false,
                ..CalendarLaunchConfig::default()
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };
                let dispatch = |cx: &mut gpui::AsyncApp, ev: PlatformInput| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        window.dispatch_event(ev, cx);
                    });
                };

                draw(cx);

                // 1. AddAccount provider selection + Google OAuth-only view + invalid URL + valid submit
                let _ = handle.update(cx, |view, _, cx| {
                    view.dispatch_cmd(CalCmd::OpenAddAccount, cx);
                    assert_eq!(view.modal, ActiveModal::AddAccount);
                    view.select_account_provider(AccountProvider::GoogleCalendar, cx);
                    assert_eq!(view.account_draft.provider, AccountProvider::GoogleCalendar);
                    assert_eq!(view.active_field, ActiveField::AccName);

                    view.select_account_provider(AccountProvider::AppleIcloud, cx);
                    assert_eq!(view.account_draft.provider, AccountProvider::AppleIcloud);
                    view.select_account_provider(AccountProvider::CalDav, cx);
                    assert_eq!(view.account_draft.provider, AccountProvider::CalDav);
                    view.select_account_provider(AccountProvider::IcsSubscription, cx);
                    assert_eq!(view.account_draft.provider, AccountProvider::IcsSubscription);

                    // Invalid URL rejected with validation toast, modal stays open
                    view.account_draft.server_url = "not-a-url".to_string();
                    view.commit_add_account(cx);
                    assert_eq!(view.modal, ActiveModal::AddAccount);
                    assert!(view.toast_msg.is_some());

                    // Valid URL submits & persists
                    view.account_draft.server_url = "http://127.0.0.1:18443/holidays.ics".to_string();
                    view.account_draft.display_name = "Team Holidays".to_string();
                    view.commit_add_account(cx);
                    assert_eq!(view.modal, ActiveModal::None);
                    assert!(
                        view.workspace
                            .accounts
                            .iter()
                            .any(|a| a.display_name == "Team Holidays")
                    );
                });
                draw(cx);

                // 2. All-day event creation via EditEvent modal
                let _ = handle.update(cx, |view, _, cx| {
                    view.open_new_event_modal_at(today, 9, cx);
                    view.event_draft.title = "Release Freeze".to_string();
                    view.event_draft.all_day = true;
                    view.commit_event_draft(cx);
                    let created = view
                        .workspace
                        .events
                        .iter()
                        .find(|e| e.title == "Release Freeze")
                        .expect("all-day event created");
                    assert!(created.all_day);
                });
                draw(cx);

                // 3. Search dropdown dismissed on grid event click (begin_event_drag) & menu bar open
                let (grid, start_h, end_h) = handle
                    .update(cx, |view, _, cx| {
                        view.dispatch_cmd(CalCmd::FocusSearch, cx);
                        view.insert_into_active_field("Long");
                        assert!(view.search_dropdown_open);
                        (
                            view.week_grid_rect.get(),
                            view.grid_start_hour(),
                            view.grid_end_hour(),
                        )
                    })
                    .unwrap();
                let col_w = grid.width / 7.0;
                let hour_h = grid.height / ((end_h - start_h + 1) as f32);
                let ev_x = grid.x + col_w * 1.5;
                let ev_y = grid.y + (10.5 - start_h as f32) * hour_h;
                dispatch(cx, mouse_down(MouseButton::Left, ev_x, ev_y));
                dispatch(cx, mouse_up(MouseButton::Left, ev_x, ev_y));
                let _ = handle.update(cx, |view, _, cx| {
                    assert!(
                        !view.search_dropdown_open,
                        "clicking event on grid must dismiss search dropdown"
                    );
                    view.dispatch_cmd(CalCmd::FocusSearch, cx);
                    view.search_dropdown_open = true;
                });
                draw(cx);
                // Click top menu bar ("File" at x=20, y=10)
                dispatch(cx, mouse_down(MouseButton::Left, 20.0, 10.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        !view.search_dropdown_open,
                        "opening top menu bar must dismiss search dropdown"
                    );
                    view.menu_state.close();
                });
                draw(cx);

                // 4. Sidebar calendar list & Inspector details are scrollable
                let (sb_max, insp_max) = handle
                    .update(cx, |view, _, _| {
                        (
                            view.sidebar_cal_scroll.max_offset().y,
                            view.inspector_scroll.max_offset().y,
                        )
                    })
                    .unwrap();
                assert!(sb_max > px(0.0), "sidebar calendar list must overflow/scroll");
                assert!(insp_max > px(0.0), "inspector details must overflow/scroll");

                // Dispatch wheel scroll over sidebar calendar list and inspector details
                dispatch(cx, scroll_wheel(100.0, 420.0, -80.0));
                dispatch(cx, scroll_wheel(950.0, 260.0, -80.0));
                draw(cx);
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        view.sidebar_cal_scroll.offset().y < px(0.0),
                        "sidebar calendar list must scroll on wheel"
                    );
                    assert!(
                        view.inspector_scroll.offset().y < px(0.0),
                        "inspector details must scroll on wheel"
                    );
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "add_account/allday/search/scroll test must finish");
        let reloaded = store.load_workspace().unwrap();
        assert!(
            reloaded
                .accounts
                .iter()
                .any(|a| a.display_name == "Team Holidays")
        );
        assert!(
            reloaded
                .events
                .iter()
                .any(|e| e.title == "Release Freeze" && e.all_day)
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pillars_1_2_3_end_to_end_ui_flows() {
        let tmp = std::env::temp_dir().join(format!("renku_cal_pillars_ui_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        let today = CivilDate::new(2026, 12, 29).unwrap();

        // Add a remote account to verify Manage Accounts -> Remove Account
        ws.accounts.push(CalendarAccount {
            id: "acc-ic-rm".to_string(),
            provider: AccountProvider::AppleIcloud,
            display_name: "Test iCloud".to_string(),
            username: "test@icloud.com".to_string(),
            server_url: "https://caldav.icloud.com/".to_string(),
            oauth_client_id: String::new(),
            sync_tasks: false,
            last_sync_unix: 1_798_000_000,
            last_sync_error: None,
        });

        // Recurring event with attendee & meeting link
        let mut rec = CalendarEvent::new(
            "cal-personal",
            "Weekly Sync",
            today,
            CivilTime::new(10, 0).unwrap(),
            today,
            CivilTime::new(11, 0).unwrap(),
        )
        .unwrap();
        rec.uid = "rec-sync-1".to_string();
        rec.rrule = Some(RecurrenceRule::daily());
        rec.meeting_url = Some("https://meet.google.com/abc-defg-hij".to_string());
        rec.attendees.push(renku_calendar_core::model::EventAttendee {
            email: "me@example.com".to_string(),
            name: "Me".to_string(),
            status: AttendeeStatus::NeedsAction,
            is_self: true,
        });
        ws.events.push(rec);

        // Dated task on today
        let mut task = TaskItem::new("list-inbox", "Verify Grid Pill").unwrap();
        task.uid = "task-grid-1".to_string();
        task.due_date = Some(today);
        ws.tasks.push(task);
        store.save_workspace(&ws).unwrap();

        // External .ics file for Import Preview modal
        let ics_path = tmp.join("external_invite.ics");
        std::fs::write(
            &ics_path,
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ext-ics-1\r\nDTSTART:20261230T150000Z\r\nDTEND:20261230T160000Z\r\nSUMMARY:Imported Invite\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let ics_for_test = ics_path.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(660.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                initial_date: Some(today),
                initial_view: CalendarViewMode::Week,
                ..CalendarLaunchConfig::default()
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };
                draw(cx);

                // 1. Multi-day event with End Date + IANA Timezone + Participants Edit + Undo/Redo
                let _ = handle.update(cx, |v, _, cx| {
                    v.open_new_event_modal_at(today, 14, cx);
                    v.event_draft.title = "Conference Trip".to_string();
                    v.event_draft.end_date_str = today.add_days(2).to_iso();
                    v.event_draft.tzid = Some("Europe/Paris".to_string());
                    // Invalid email must be rejected cleanly with inline error and focus on EvAttendee
                    v.event_draft.attendee_input = "not-an-email".to_string();
                    assert!(!v.add_draft_attendees_from_input(cx));
                    assert!(v.event_draft.attendees.is_empty());
                    assert_eq!(v.active_field, ActiveField::EvAttendee);
                    assert!(v.event_draft.attendee_error.is_some());
                    v.backspace_active_field();
                    assert!(v.event_draft.attendee_error.is_none());
                    // Add two participants, reject duplicate with inline error, remove one, leave a third typed in input to auto-flush on Save
                    v.event_draft.attendee_input = "alice@renku.dev, temp@renku.dev".to_string();
                    assert!(v.add_draft_attendees_from_input(cx));
                    assert_eq!(v.event_draft.attendees.len(), 2);
                    assert!(v.event_draft.attendee_error.is_none());
                    v.event_draft.attendee_input = "ALICE@renku.dev".to_string();
                    assert!(v.add_draft_attendees_from_input(cx));
                    assert_eq!(v.event_draft.attendees.len(), 2);
                    assert!(v.event_draft.attendee_error.is_some());
                    v.remove_draft_attendee(1, cx);
                    assert_eq!(v.event_draft.attendees.len(), 1);
                    v.event_draft.attendee_input = "bob@renku.dev".to_string();
                    v.commit_event_draft(cx);
                    let created = v
                        .workspace
                        .events
                        .iter()
                        .find(|e| e.title == "Conference Trip")
                        .expect("multi-day event created");
                    assert_eq!(created.end_date, today.add_days(2));
                    assert_eq!(created.tzid.as_deref(), Some("Europe/Paris"));
                    assert_eq!(created.attendees.len(), 2);
                    assert_eq!(created.attendees[0].email, "alice@renku.dev");
                    assert_eq!(created.attendees[1].email, "bob@renku.dev");

                    // Distinct visual styles for Accepted, Tentative (Maybe), Declined, and NeedsAction
                    let st_acc = rsvp_grid_style(
                        Some(AttendeeStatus::Accepted),
                        COLOR_BLUE,
                        0xFFFFFF,
                        0x1A1A1A,
                        0x6E6E6E,
                        false,
                        false,
                    );
                    let st_may = rsvp_grid_style(
                        Some(AttendeeStatus::Tentative),
                        COLOR_BLUE,
                        0xFFFFFF,
                        0x1A1A1A,
                        0x6E6E6E,
                        false,
                        false,
                    );
                    let st_dec = rsvp_grid_style(
                        Some(AttendeeStatus::Declined),
                        COLOR_BLUE,
                        0xFFFFFF,
                        0x1A1A1A,
                        0x6E6E6E,
                        false,
                        false,
                    );
                    let st_pen = rsvp_grid_style(
                        Some(AttendeeStatus::NeedsAction),
                        COLOR_BLUE,
                        0xFFFFFF,
                        0x1A1A1A,
                        0x6E6E6E,
                        false,
                        false,
                    );
                    assert!(!st_acc.strike && st_acc.badge.is_none());
                    assert_eq!(st_may.bar_color, RSVP_AMBER_BAR);
                    assert_eq!(st_may.badge, Some(AttendeeStatus::Tentative));
                    assert_ne!(st_may.fill, st_acc.fill);
                    assert!(st_dec.strike && st_dec.fill == 0xFFFFFF);
                    assert_eq!(st_dec.badge, Some(AttendeeStatus::Declined));
                    assert!(st_pen.strong_border && st_pen.fill == 0xFFFFFF);
                    assert_eq!(st_pen.badge, Some(AttendeeStatus::NeedsAction));

                    // Undo removes it, Redo restores it
                    v.dispatch_cmd(CalCmd::Undo, cx);
                    assert!(
                        !v.workspace
                            .events
                            .iter()
                            .any(|e| e.title == "Conference Trip")
                    );
                    v.dispatch_cmd(CalCmd::Redo, cx);
                    assert!(
                        v.workspace
                            .events
                            .iter()
                            .any(|e| e.title == "Conference Trip")
                    );
                });
                draw(cx);

                // 2. Recurring event RSVP (Accept -> Maybe -> Decline) + single-occurrence delete (EXDATE) + single-occurrence edit
                let _ = handle.update(cx, |v, _, cx| {
                    v.selected_event_uid = Some("rec-sync-1".to_string());
                    v.selected_occurrence_date = Some(today.add_days(1));
                    v.set_selected_rsvp(AttendeeStatus::Tentative, cx);
                    assert_eq!(
                        v.workspace.event_self_rsvp(v.workspace.event_by_uid("rec-sync-1").unwrap()),
                        Some(AttendeeStatus::Tentative)
                    );
                    v.set_selected_rsvp(AttendeeStatus::Declined, cx);
                    assert_eq!(
                        v.workspace.event_self_rsvp(v.workspace.event_by_uid("rec-sync-1").unwrap()),
                        Some(AttendeeStatus::Declined)
                    );
                    v.set_selected_rsvp(AttendeeStatus::Accepted, cx);
                    assert_eq!(
                        v.workspace.event_by_uid("rec-sync-1").unwrap().attendees[0].status,
                        AttendeeStatus::Accepted
                    );

                    // Delete only Dec 30 occurrence via EXDATE
                    v.request_delete_selected(cx);
                    assert!(matches!(
                        v.modal,
                        ActiveModal::ConfirmDelete {
                            is_recurring: true,
                            ..
                        }
                    ));
                    v.confirm_delete_event_scoped(true, cx);
                    assert!(
                        v.workspace
                            .event_by_uid("rec-sync-1")
                            .unwrap()
                            .exdates
                            .contains(&today.add_days(1))
                    );

                    // Edit only Dec 31 occurrence -> detaches override event
                    v.selected_event_uid = Some("rec-sync-1".to_string());
                    v.selected_occurrence_date = Some(today.add_days(2));
                    v.open_edit_event_modal(cx);
                    assert!(matches!(v.modal, ActiveModal::RecurringEditChoice { .. }));
                    let parent = v.workspace.event_by_uid("rec-sync-1").unwrap().clone();
                    v.open_edit_event_modal_direct(parent, Some(today.add_days(2)), cx);
                    v.event_draft.title = "Special Sync".to_string();
                    v.commit_event_draft(cx);
                    assert!(
                        v.workspace
                            .events
                            .iter()
                            .any(|e| e.title == "Special Sync" && e.rrule.is_none())
                    );
                });
                draw(cx);

                // 3. Local Calendar Create -> Rename/Recolor -> Delete + Manage Accounts -> Remove
                let _ = handle.update(cx, |v, _, cx| {
                    v.open_local_calendar_modal(None, cx);
                    v.cal_draft_name = "Hobby".to_string();
                    v.cal_draft_color = 0x8F5FD3;
                    v.commit_local_calendar_draft(cx);
                    let cid = v
                        .workspace
                        .calendars
                        .iter()
                        .find(|c| c.name == "Hobby")
                        .expect("local cal created")
                        .id
                        .clone();
                    v.open_local_calendar_modal(Some(cid.clone()), cx);
                    v.cal_draft_name = "Hobbies".to_string();
                    v.commit_local_calendar_draft(cx);
                    assert!(v.workspace.calendars.iter().any(|c| c.name == "Hobbies"));
                    v.modal = ActiveModal::ConfirmDeleteCalendar {
                        calendar_id: cid,
                        name: "Hobbies".to_string(),
                    };
                    v.confirm_delete_local_calendar(cx);
                    assert!(!v.workspace.calendars.iter().any(|c| c.name == "Hobbies"));

                    v.open_manage_accounts_modal(cx);
                    assert_eq!(v.modal, ActiveModal::ManageAccounts);
                    // Reconnecting an existing account must update it in place (never create a duplicate)
                    let acc_cnt_before = v.workspace.accounts.len();
                    v.reconnect_account("acc-ic-rm", cx);
                    assert_eq!(
                        v.account_draft.reconnecting_account_id.as_deref(),
                        Some("acc-ic-rm")
                    );
                    v.account_draft.display_name = "Test iCloud Reconnected".to_string();
                    v.commit_add_account(cx);
                    assert_eq!(v.workspace.accounts.len(), acc_cnt_before);
                    assert_eq!(
                        v.workspace.account_by_id("acc-ic-rm").unwrap().display_name,
                        "Test iCloud Reconnected"
                    );

                    // Overnight multi-day event time picker must allow 06:00 end time when end_date > start_date
                    v.open_new_event_modal(cx);
                    v.event_draft.date_str = "2026-12-30".to_string();
                    v.event_draft.end_date_str = "2026-12-31".to_string();
                    v.event_draft.start_str = "22:00".to_string();
                    v.pick_event_time(true, CivilTime { hour: 6, minute: 0 }, cx);
                    assert_eq!(v.event_draft.end_str, "06:00");
                    assert!(COMMON_TIMEZONES.contains(&"Asia/Tokyo"));
                    v.close_modal();

                    v.open_manage_accounts_modal(cx);
                    v.modal = ActiveModal::ConfirmRemoveAccount {
                        account_id: "acc-ic-rm".to_string(),
                        name: "Test iCloud Reconnected".to_string(),
                    };
                    v.confirm_remove_account(cx);
                    assert!(v.workspace.account_by_id("acc-ic-rm").is_none());
                    v.close_modal();
                });
                draw(cx);

                // 4. .ics Import Preview modal & Tasks toggle + completion on grid
                let _ = handle.update(cx, |v, _, cx| {
                    v.open_ics_import_preview(&ics_for_test, cx);
                    assert!(matches!(v.modal, ActiveModal::ImportIcs { .. }));
                    v.confirm_import_ics(cx);
                    assert!(
                        v.workspace
                            .events
                            .iter()
                            .any(|e| e.title == "Imported Invite")
                    );

                    v.toggle_task_completion("task-grid-1", cx);
                    assert!(v.workspace.task_by_uid("task-grid-1").unwrap().completed);
                    v.dispatch_cmd(CalCmd::ToggleShowTasks, cx);
                    assert!(!v.show_tasks_on_grid);
                });
                draw(cx);

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "pillars 1-3 headless GPUI test must finish");
        let reloaded = store.load_workspace().unwrap();
        assert!(reloaded.events.iter().any(|e| e.title == "Imported Invite"));
        assert!(reloaded.events.iter().any(|e| e.title == "Conference Trip"));
        assert!(reloaded.events.iter().any(|e| e.title == "Special Sync"));
        assert!(reloaded.task_by_uid("task-grid-1").unwrap().completed);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn calendar_caret_blink_advanced_oauth_open_ics_and_allday_truncation() {
        let tmp = std::env::temp_dir().join("renku_cal_caret_trunc_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let today = CivilDate::new(2026, 4, 21).unwrap();
        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();

        // Add long all-day event and long task that previously clipped mid-letter in narrow columns
        let mut allday = CalendarEvent::new(
            "cal-personal",
            "RenkuOS 0.2 Feature Freeze & Release Checklist",
            today,
            CivilTime { hour: 0, minute: 0 },
            today,
            CivilTime { hour: 23, minute: 59 },
        )
        .unwrap();
        allday.uid = "ev-long-allday".to_string();
        allday.all_day = true;
        ws.events.push(allday);

        let mut task = TaskItem::new("list-inbox", "Oat milk, apples, sourdough bread").unwrap();
        task.uid = "tk-long-allday".to_string();
        task.due_date = Some(today);
        ws.tasks.push(task);
        store.save_workspace(&ws).unwrap();

        let ics_path = tmp.join("event_open.ics");
        std::fs::write(
            &ics_path,
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ics-open-1\r\nSUMMARY:Event Driven ICS\r\nDTSTART:20260422T100000\r\nDTEND:20260422T110000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let ics_for_test = ics_path.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            // Narrower window to exercise all-day ellipsis truncation across 7 week columns
            let bounds = Bounds::centered(None, size(px(960.0), px(620.0)), cx);
            let cfg = CalendarLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                initial_date: Some(today),
                initial_view: CalendarViewMode::Week,
                demo_mode: false,
                initial_ics_files: Vec::new(),
                open_paths_poller: None,
            };
            let passed_win = passed_app.clone();
            let open_task = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let theme = HaikuTheme::light();
                    let catalog = Catalog::load_for_locale(Some("en"));
                    cx.new(|cx| CalendarView::new(theme, catalog, cfg, window, cx))
                },
            );

            cx.spawn(async move |cx| {
                let handle = open_task.await.unwrap();
                let any_win: gpui::AnyWindowHandle = handle.into();
                let draw = |cx: &mut gpui::AsyncApp| {
                    let _ = cx.update_window(any_win, |_, window, cx| {
                        let _ = window.draw(cx);
                    });
                };

                // 1. Initial idle render (Week view with long all-day pills) -> 0 Hz caret idle
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    assert_eq!(v.active_field, ActiveField::None);
                    assert!(
                        !v.caret_blink.is_timer_armed(),
                        "unfocused CalendarView must stay at 0 Hz idle"
                    );
                    assert!(v.week_allday_rect.get().is_valid());

                    // Day & Month views also draw truncated all-day/task pills cleanly
                    v.dispatch_cmd(CalCmd::ViewDay, cx);
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    v.dispatch_cmd(CalCmd::ViewMonth, cx);
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    v.dispatch_cmd(CalCmd::ViewWeek, cx);

                    // 2. Search box focus arms CaretBlinkState; Escape disarms to 0 Hz
                    v.dispatch_cmd(CalCmd::FocusSearch, cx);
                    assert_eq!(v.active_field, ActiveField::Search);
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    assert!(v.caret_blink.is_timer_armed());
                    assert!(v.caret_blink.is_visible());
                    v.handle_named_key("escape", false, cx);
                    assert_eq!(v.active_field, ActiveField::None);
                    assert!(!v.caret_blink.is_timer_armed());

                    // 3. EditEvent modal carets: title, date/time, picker suppression, attendee
                    v.open_new_event_modal(cx);
                    assert_eq!(v.active_field, ActiveField::EvTitle);
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    assert!(v.caret_blink.is_timer_armed());
                    // Opening date picker suppresses text caret -> 0 Hz while picking
                    v.toggle_event_picker(EventPicker::Date, cx);
                    assert!(!v.has_active_text_caret());
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    assert!(!v.caret_blink.is_timer_armed());
                    // Switching to attendee field re-arms text caret
                    v.event_picker = EventPicker::None;
                    v.set_active_field(ActiveField::EvAttendee);
                    cx.notify();
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    assert!(v.caret_blink.is_timer_armed());
                    v.close_modal();
                    assert!(!v.caret_blink.is_timer_armed());

                    // 4. AddAccount collapsible "Advanced" Google OAuth fields (Krug #6)
                    v.dispatch_cmd(CalCmd::OpenAddAccount, cx);
                    v.select_account_provider(AccountProvider::GoogleCalendar, cx);
                    assert!(
                        !v.account_draft.show_advanced_oauth,
                        "Advanced OAuth fields must be collapsed by default"
                    );
                    v.account_draft.show_advanced_oauth = true;
                    v.handle_named_key("tab", false, cx);
                    assert_eq!(v.active_field, ActiveField::AccOAuthClientId);
                    v.insert_into_active_field("custom-cid-123");
                    v.handle_named_key("tab", false, cx);
                    assert_eq!(v.active_field, ActiveField::AccOAuthClientSecret);
                    v.insert_into_active_field("custom-secret-xyz");
                    cx.notify();
                });
                draw(cx);
                let _ = handle.update(cx, |v, _, cx| {
                    assert!(v.caret_blink.is_timer_armed());
                    assert_eq!(v.account_draft.oauth_client_id, "custom-cid-123");
                    assert_eq!(v.account_draft.oauth_client_secret.expose(), "custom-secret-xyz");
                    // Closing clears secrets & collapses Advanced toggle
                    v.close_modal();
                    assert!(!v.account_draft.show_advanced_oauth);
                    assert!(v.account_draft.oauth_client_id.is_empty());
                    assert!(v.account_draft.oauth_client_secret.is_empty());
                    assert!(!v.caret_blink.is_timer_armed());

                    // 5. Event-driven `handle_open_ics_paths` opens preview modal immediately
                    v.handle_open_ics_paths(vec![ics_for_test.clone()], cx);
                    assert!(matches!(v.modal, ActiveModal::ImportIcs { .. }));
                });
                draw(cx);

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "calendar caret, OAuth advanced, and all-day test must finish");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
