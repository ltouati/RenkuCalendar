// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native BeOS-style GPUI UI for **Tasks** (`apps/Tasks`):
//! 3-pane layout matching the approved mockup (2×2 Smart Summary Cards + Lists
//! sidebar, Today/List task pane with Completed Today + quick-add bar, right
//! inspector with Notes, Due/Time/Priority/List/Linked Calendar Event, Subtasks,
//! and Mark Complete / Delete actions).

use crate::icons::{TaskIcon, task_icon_image};
use gpui::prelude::FluentBuilder;
use gpui::{
    ClipboardItem, Context, FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, ScrollHandle, StatefulInteractiveElement,
    Styled, Window, deferred, div, img, px, rgb, rgba,
};
use renku_calendar_core::datetime::{CivilDate, CivilTime, now_unix_secs, today_utc};
use renku_calendar_core::fs_util::{read_regular_text_bounded, sanitize_display_text};
use renku_calendar_core::i18n::Catalog;
use renku_calendar_core::model::{
    COLOR_AMBER, COLOR_BLUE, COLOR_CORAL, CalendarWorkspace, PALETTE_COLORS, SmartListFilter,
    Subtask, TaskItem, TaskList, TaskPriority, TaskSortOrder, default_data_dir,
};
use renku_calendar_core::secret::random_uuid_v4;
use renku_calendar_core::store::CalendarStore;
use renku_calendar_core::ui_common::{
    E2eAction, lerp_rgb, parse_e2e_actions, soft_tint_rgb, write_e2e_marker,
};
use renku_kit::{
    CaretBlinkState, HaikuTheme, MenuBarState, MenuItem, TopMenu, drain_evicted_aa_images,
    renku_menu_bar_backdrop, renku_menu_bar_interactive, renku_popup_menu_items,
};
use std::path::PathBuf;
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

fn smart_card_dot_color(filter: SmartListFilter, dark: bool) -> u32 {
    match filter {
        SmartListFilter::Today => {
            if dark {
                0x5C9EFF
            } else {
                COLOR_BLUE
            }
        }
        SmartListFilter::Scheduled => COLOR_CORAL,
        SmartListFilter::All => {
            if dark {
                0xA0A5B0
            } else {
                0x4A4D55
            }
        }
        SmartListFilter::Flagged => COLOR_AMBER,
        SmartListFilter::Completed => 0x2EA056,
    }
}

#[derive(Debug, Clone, Default)]
pub struct TasksLaunchConfig {
    pub data_dir: Option<PathBuf>,
    pub e2e_actions_path: Option<PathBuf>,
    pub reference_date: Option<CivilDate>,
    pub demo_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCmd {
    NewTask,
    EditSelected,
    ToggleComplete,
    ToggleFlag,
    DeleteSelected,
    CopyTitle,
    FilterToday,
    FilterScheduled,
    FilterAll,
    FilterFlagged,
    FilterCompleted,
    CycleSort,
    FocusSearch,
    OpenAddList,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    Search,
    QuickAdd,
    SubtaskAdd,
    EditTitle,
    EditDueDate,
    EditDueTime,
    EditNotes,
    NewListName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveModal {
    None,
    EditTask { editing_uid: Option<String> },
    ConfirmDelete { uid: String, title: String },
    AddList,
}

#[derive(Debug, Clone, Default)]
struct TaskDraft {
    title: String,
    due_date_str: String,
    due_time_str: String,
    alert_minutes: Option<u32>,
    priority: TaskPriority,
    flagged: bool,
    list_id: String,
    notes: String,
}

struct ContextMenuPopup {
    x: f32,
    y: f32,
    task_uid: String,
}

pub struct TasksView {
    theme: HaikuTheme,
    catalog: Catalog,
    focus_handle: FocusHandle,
    menu_state: MenuBarState,
    menu_commands: Vec<Vec<Option<TaskCmd>>>,
    demo_mode: bool,
    store: CalendarStore,
    workspace: CalendarWorkspace,
    today: CivilDate,
    smart_filter: Option<SmartListFilter>,
    selected_list_id: Option<String>,
    sort_order: TaskSortOrder,
    search_query: String,
    quick_add_text: String,
    subtask_add_text: String,
    new_list_name: String,
    selected_task_uid: Option<String>,
    active_field: ActiveField,
    caret_blink: CaretBlinkState,
    modal: ActiveModal,
    draft: TaskDraft,
    context_menu: Option<ContextMenuPopup>,
    sidebar_lists_scroll: ScrollHandle,
    task_list_scroll: ScrollHandle,
    inspector_scroll: ScrollHandle,
    toast_msg: Option<(String, Instant)>,
    toast_expiry_scheduled: Option<Instant>,
}

impl TasksView {
    pub fn new(
        theme: HaikuTheme,
        catalog: Catalog,
        config: TasksLaunchConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let today = config.reference_date.unwrap_or_else(today_utc);
        let data_dir = config.data_dir.unwrap_or_else(default_data_dir);
        let store = CalendarStore::new(data_dir);
        let workspace = if config.demo_mode {
            CalendarWorkspace::build_demo_workspace(today)
        } else {
            store
                .load_workspace()
                .unwrap_or_else(|_| CalendarWorkspace::new_default())
        };

        let smart_filter = Some(SmartListFilter::Today);
        let initial_sel = if config.demo_mode {
            Some("demo-task-mocks".to_string())
        } else {
            workspace
                .filtered_tasks(smart_filter, None, today, "", TaskSortOrder::DueDate, false)
                .first()
                .map(|t| t.uid.clone())
                .or_else(|| workspace.tasks.first().map(|t| t.uid.clone()))
        };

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
            smart_filter,
            selected_list_id: None,
            sort_order: TaskSortOrder::DueDate,
            search_query: String::new(),
            quick_add_text: String::new(),
            subtask_add_text: String::new(),
            new_list_name: String::new(),
            selected_task_uid: initial_sel,
            active_field: ActiveField::None,
            caret_blink: CaretBlinkState::new(),
            modal: ActiveModal::None,
            draft: TaskDraft::default(),
            context_menu: None,
            sidebar_lists_scroll: ScrollHandle::new(),
            task_list_scroll: ScrollHandle::new(),
            inspector_scroll: ScrollHandle::new(),
            toast_msg: None,
            toast_expiry_scheduled: None,
        };
        view.rebuild_menus();

        let has_e2e = config.e2e_actions_path.is_some();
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
                        renku_calendar_core::tz::now_civil_local(),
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
        if let Err(e) = self.store.save_tasks_domain(&self.workspace) {
            self.show_toast(e);
        }
    }

    fn selected_task(&self) -> Option<&TaskItem> {
        let uid = self.selected_task_uid.as_deref()?;
        self.workspace.task_by_uid(uid)
    }

    fn visible_task_uids_ordered(&self) -> Vec<String> {
        let all = self.workspace.filtered_tasks(
            self.smart_filter,
            self.selected_list_id.as_deref(),
            self.today,
            &self.search_query,
            self.sort_order,
            true,
        );
        let mut out = Vec::with_capacity(all.len());
        for t in all.iter().filter(|t| !t.completed) {
            out.push(t.uid.clone());
        }
        for t in all.iter().filter(|t| t.completed) {
            out.push(t.uid.clone());
        }
        out
    }

    fn ensure_valid_selection(&mut self) {
        let visible = self.visible_task_uids_ordered();
        if let Some(ref cur) = self.selected_task_uid
            && visible.iter().any(|id| id == cur)
        {
            return;
        }
        self.selected_task_uid = visible.into_iter().next();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let visible = self.visible_task_uids_ordered();
        if visible.is_empty() {
            return;
        }
        let next_idx = match self
            .selected_task_uid
            .as_deref()
            .and_then(|cur| visible.iter().position(|id| id == cur))
        {
            Some(idx) => {
                let target = idx as isize + delta;
                target.clamp(0, (visible.len() - 1) as isize) as usize
            }
            None => 0,
        };
        if self.selected_task_uid.as_deref() != Some(visible[next_idx].as_str()) {
            self.selected_task_uid = Some(visible[next_idx].clone());
            self.rebuild_menus();
            cx.notify();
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

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search_query.clear();
        if self.active_field == ActiveField::Search {
            self.set_active_field(ActiveField::None);
        }
        self.ensure_valid_selection();
        self.rebuild_menus();
        cx.notify();
    }

    fn rebuild_menus(&mut self) {
        let has_sel = self.selected_task().is_some();
        let sel_done = self.selected_task().is_some_and(|t| t.completed);
        let toggle_label = if sel_done {
            self.tr("Mark Incomplete")
        } else {
            self.tr("Mark Complete")
        };
        type MenuGroup = (String, Vec<(MenuItem, Option<TaskCmd>)>);
        let groups: Vec<MenuGroup> = vec![
            (
                self.tr("File").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("New Task")).with_shortcut("Alt+N"),
                        Some(TaskCmd::NewTask),
                    ),
                    (
                        MenuItem::action(self.tr("New List")).with_shortcut("Alt+L"),
                        Some(TaskCmd::OpenAddList),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Quit")).with_shortcut("Alt+Q"),
                        Some(TaskCmd::Quit),
                    ),
                ],
            ),
            (
                self.tr("Edit").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("Edit Task"))
                            .with_shortcut("Alt+E")
                            .with_enabled(has_sel),
                        Some(TaskCmd::EditSelected),
                    ),
                    (
                        MenuItem::action(self.tr("Copy Title"))
                            .with_shortcut("Alt+C")
                            .with_enabled(has_sel),
                        Some(TaskCmd::CopyTitle),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Delete"))
                            .with_shortcut("Del")
                            .with_enabled(has_sel),
                        Some(TaskCmd::DeleteSelected),
                    ),
                ],
            ),
            (
                self.tr("View").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("Today")).with_shortcut("Alt+1"),
                        Some(TaskCmd::FilterToday),
                    ),
                    (
                        MenuItem::action(self.tr("Scheduled")).with_shortcut("Alt+2"),
                        Some(TaskCmd::FilterScheduled),
                    ),
                    (
                        MenuItem::action(self.tr("All")).with_shortcut("Alt+3"),
                        Some(TaskCmd::FilterAll),
                    ),
                    (
                        MenuItem::action(self.tr("Flagged")).with_shortcut("Alt+4"),
                        Some(TaskCmd::FilterFlagged),
                    ),
                    (
                        MenuItem::action(self.tr("Completed")).with_shortcut("Alt+5"),
                        Some(TaskCmd::FilterCompleted),
                    ),
                ],
            ),
            (
                self.tr("Task").to_string(),
                vec![
                    (
                        MenuItem::action(toggle_label)
                            .with_shortcut("Alt+D")
                            .with_enabled(has_sel),
                        Some(TaskCmd::ToggleComplete),
                    ),
                    (
                        MenuItem::action(self.tr("Toggle Flag"))
                            .with_shortcut("Alt+G")
                            .with_enabled(has_sel),
                        Some(TaskCmd::ToggleFlag),
                    ),
                    (MenuItem::Separator, None),
                    (
                        MenuItem::action(self.tr("Search tasks…")).with_shortcut("Alt+F"),
                        Some(TaskCmd::FocusSearch),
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

    fn close_modal(&mut self) {
        self.modal = ActiveModal::None;
        self.set_active_field(ActiveField::None);
    }

    fn default_list_id(&self) -> String {
        self.selected_list_id
            .clone()
            .or_else(|| self.workspace.task_lists.first().map(|l| l.id.clone()))
            .unwrap_or_else(|| "list-inbox".to_string())
    }

    fn open_new_task_modal(&mut self, cx: &mut Context<Self>) {
        self.draft = TaskDraft {
            title: String::new(),
            due_date_str: if self.smart_filter == Some(SmartListFilter::Today) {
                self.today.to_iso()
            } else {
                String::new()
            },
            due_time_str: String::new(),
            alert_minutes: if self.smart_filter == Some(SmartListFilter::Today) {
                Some(15)
            } else {
                None
            },
            priority: TaskPriority::Medium,
            flagged: self.smart_filter == Some(SmartListFilter::Flagged),
            list_id: self.default_list_id(),
            notes: String::new(),
        };
        self.modal = ActiveModal::EditTask { editing_uid: None };
        self.set_active_field(ActiveField::EditTitle);
        self.context_menu = None;
        cx.notify();
    }

    fn open_edit_task_modal(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.selected_task().cloned() else {
            return;
        };
        self.draft = TaskDraft {
            title: t.title,
            due_date_str: t.due_date.map_or_else(String::new, CivilDate::to_iso),
            due_time_str: t.due_time.map_or_else(String::new, CivilTime::to_hhmm),
            alert_minutes: t.alert_minutes,
            priority: t.priority,
            flagged: t.flagged,
            list_id: t.list_id,
            notes: t.notes,
        };
        self.modal = ActiveModal::EditTask {
            editing_uid: Some(t.uid),
        };
        self.set_active_field(ActiveField::EditTitle);
        self.context_menu = None;
        cx.notify();
    }

    fn commit_task_draft(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::EditTask { editing_uid } = self.modal.clone() else {
            return;
        };
        let title = self.draft.title.trim().to_string();
        if title.is_empty() {
            let msg = self.tr("Title is required.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        let due_date = if self.draft.due_date_str.trim().is_empty() {
            None
        } else {
            match CivilDate::parse(&self.draft.due_date_str) {
                Some(d) => Some(d),
                None => {
                    let msg = self.tr("Invalid due date (use YYYY-MM-DD)").to_string();
                    self.show_toast(msg);
                    cx.notify();
                    return;
                }
            }
        };
        let due_time = if self.draft.due_time_str.trim().is_empty() {
            None
        } else {
            match CivilTime::parse(&self.draft.due_time_str) {
                Some(t) => Some(t),
                None => {
                    let msg = self.tr("Invalid due time (use HH:MM)").to_string();
                    self.show_toast(msg);
                    cx.notify();
                    return;
                }
            }
        };
        let clean_title = sanitize_display_text(&title, false);
        let clean_notes = sanitize_display_text(&self.draft.notes, true);

        if let Some(uid) = editing_uid {
            if let Some(t) = self.workspace.task_by_uid_mut(&uid) {
                t.title = clean_title;
                t.due_date = due_date;
                t.due_time = due_time;
                t.alert_minutes = self.draft.alert_minutes;
                t.priority = self.draft.priority;
                t.flagged = self.draft.flagged;
                t.list_id = self.draft.list_id.clone();
                t.notes = clean_notes;
                t.modified_unix = now_unix_secs();
            }
            self.selected_task_uid = Some(uid);
        } else if let Ok(mut t) = TaskItem::new(&self.draft.list_id, clean_title) {
            t.due_date = due_date;
            t.due_time = due_time;
            t.alert_minutes = self.draft.alert_minutes;
            t.priority = self.draft.priority;
            t.flagged = self.draft.flagged;
            t.notes = clean_notes;
            let uid = t.uid.clone();
            self.workspace.tasks.push(t);
            self.selected_task_uid = Some(uid);
        }
        self.close_modal();
        self.persist_if_writable();
        let msg = self.tr("Saved.").to_string();
        self.show_toast(msg);
        self.rebuild_menus();
        cx.notify();
    }

    fn commit_quick_add(&mut self, cx: &mut Context<Self>) {
        let title = self.quick_add_text.trim().to_string();
        if title.is_empty() {
            return;
        }
        let list_id = self.default_list_id();
        if let Ok(mut t) = TaskItem::new(list_id, title) {
            if self.smart_filter == Some(SmartListFilter::Today)
                || self.smart_filter == Some(SmartListFilter::Scheduled)
            {
                t.due_date = Some(self.today);
            }
            if self.smart_filter == Some(SmartListFilter::Flagged) {
                t.flagged = true;
            }
            let uid = t.uid.clone();
            self.workspace.tasks.push(t);
            self.selected_task_uid = Some(uid);
            self.quick_add_text.clear();
            self.persist_if_writable();
            self.rebuild_menus();
            cx.notify();
        }
    }

    fn commit_subtask_add(&mut self, cx: &mut Context<Self>) {
        let title = self.subtask_add_text.trim().to_string();
        if title.is_empty() {
            return;
        }
        let Some(uid) = self.selected_task_uid.clone() else {
            return;
        };
        if let Ok(st) = Subtask::new(title, false)
            && let Some(t) = self.workspace.task_by_uid_mut(&uid)
        {
            t.subtasks.push(st);
            self.subtask_add_text.clear();
            self.persist_if_writable();
            cx.notify();
        }
    }

    fn request_delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.selected_task().cloned() else {
            return;
        };
        self.context_menu = None;
        self.menu_state.close();
        self.set_active_field(ActiveField::None);
        self.modal = ActiveModal::ConfirmDelete {
            uid: t.uid,
            title: t.title,
        };
        cx.notify();
    }

    fn confirm_delete_task(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::ConfirmDelete { uid, .. } = self.modal.clone() else {
            return;
        };
        let before = self.workspace.tasks.len();
        self.workspace.tasks.retain(|t| t.uid != uid);
        self.close_modal();
        if self.workspace.tasks.len() != before {
            if self.selected_task_uid.as_deref() == Some(uid.as_str()) {
                self.selected_task_uid = None;
            }
            self.persist_if_writable();
            self.ensure_valid_selection();
            let msg = self.tr("Task deleted.").to_string();
            self.show_toast(msg);
            self.rebuild_menus();
        }
        cx.notify();
    }

    fn commit_add_list(&mut self, cx: &mut Context<Self>) {
        let name = self.new_list_name.trim().to_string();
        if name.is_empty() {
            let msg = self.tr("List name is required.").to_string();
            self.show_toast(msg);
            cx.notify();
            return;
        }
        if let Ok(uuid) = random_uuid_v4() {
            let id = format!("list-{}", &uuid[..8]);
            let color = PALETTE_COLORS[self.workspace.task_lists.len() % PALETTE_COLORS.len()];
            self.workspace.task_lists.push(TaskList {
                id: id.clone(),
                account_id: "local".to_string(),
                name,
                color_rgb: color,
                remote_href: String::new(),
            });
            self.selected_list_id = Some(id);
            self.smart_filter = None;
            self.new_list_name.clear();
            self.close_modal();
            self.persist_if_writable();
            self.ensure_valid_selection();
            cx.notify();
        }
    }

    fn toggle_task_complete(&mut self, uid: &str, cx: &mut Context<Self>) {
        if let Some(t) = self.workspace.task_by_uid_mut(uid) {
            t.completed = !t.completed;
            t.completed_at_unix = t.completed.then(now_unix_secs);
            self.persist_if_writable();
            self.rebuild_menus();
            cx.notify();
        }
    }

    fn set_task_priority(&mut self, prio: TaskPriority, cx: &mut Context<Self>) {
        let Some(uid) = self.selected_task_uid.clone() else {
            return;
        };
        if let Some(t) = self.workspace.task_by_uid_mut(&uid) {
            t.priority = prio;
            self.persist_if_writable();
            cx.notify();
        }
    }

    fn dispatch_cmd(&mut self, cmd: TaskCmd, cx: &mut Context<Self>) {
        self.menu_state.close();
        self.context_menu = None;
        match cmd {
            TaskCmd::NewTask => self.open_new_task_modal(cx),
            TaskCmd::EditSelected => self.open_edit_task_modal(cx),
            TaskCmd::ToggleComplete => {
                if let Some(uid) = self.selected_task_uid.clone() {
                    self.toggle_task_complete(&uid, cx);
                }
            }
            TaskCmd::ToggleFlag => {
                if let Some(uid) = self.selected_task_uid.clone()
                    && let Some(t) = self.workspace.task_by_uid_mut(&uid)
                {
                    t.flagged = !t.flagged;
                    self.persist_if_writable();
                    cx.notify();
                }
            }
            TaskCmd::DeleteSelected => self.request_delete_selected(cx),
            TaskCmd::CopyTitle => {
                if let Some(t) = self.selected_task() {
                    cx.write_to_clipboard(ClipboardItem::new_string(t.title.clone()));
                    let msg = self.tr("Copied!").to_string();
                    self.show_toast(msg);
                    cx.notify();
                }
            }
            TaskCmd::FilterToday => self.select_smart(SmartListFilter::Today, cx),
            TaskCmd::FilterScheduled => self.select_smart(SmartListFilter::Scheduled, cx),
            TaskCmd::FilterAll => self.select_smart(SmartListFilter::All, cx),
            TaskCmd::FilterFlagged => self.select_smart(SmartListFilter::Flagged, cx),
            TaskCmd::FilterCompleted => self.select_smart(SmartListFilter::Completed, cx),
            TaskCmd::CycleSort => {
                self.sort_order = match self.sort_order {
                    TaskSortOrder::DueDate => TaskSortOrder::Priority,
                    TaskSortOrder::Priority => TaskSortOrder::Title,
                    TaskSortOrder::Title => TaskSortOrder::DueDate,
                };
                cx.notify();
            }
            TaskCmd::FocusSearch => {
                self.set_active_field(ActiveField::Search);
                cx.notify();
            }
            TaskCmd::OpenAddList => {
                self.new_list_name.clear();
                self.modal = ActiveModal::AddList;
                self.set_active_field(ActiveField::NewListName);
                cx.notify();
            }
            TaskCmd::Quit => cx.quit(),
        }
    }

    fn select_smart(&mut self, filter: SmartListFilter, cx: &mut Context<Self>) {
        self.smart_filter = Some(filter);
        self.selected_list_id = None;
        self.set_active_field(ActiveField::None);
        self.ensure_valid_selection();
        self.rebuild_menus();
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
                "new" => self.dispatch_cmd(TaskCmd::NewTask, cx),
                "edit" => self.dispatch_cmd(TaskCmd::EditSelected, cx),
                "delete" => self.dispatch_cmd(TaskCmd::DeleteSelected, cx),
                "confirm-delete" => self.confirm_delete_task(cx),
                "cancel-delete" => {
                    if matches!(self.modal, ActiveModal::ConfirmDelete { .. }) {
                        self.close_modal();
                        cx.notify();
                    }
                }
                "quick-add" => {
                    self.set_active_field(ActiveField::QuickAdd);
                    cx.notify();
                }
                "subtask-add" => {
                    self.set_active_field(ActiveField::SubtaskAdd);
                    cx.notify();
                }
                "toggle-done" => self.dispatch_cmd(TaskCmd::ToggleComplete, cx),
                "toggle-flag" => self.dispatch_cmd(TaskCmd::ToggleFlag, cx),
                "add-list" => self.dispatch_cmd(TaskCmd::OpenAddList, cx),
                "sort" => self.dispatch_cmd(TaskCmd::CycleSort, cx),
                "today" => self.dispatch_cmd(TaskCmd::FilterToday, cx),
                "scheduled" => self.dispatch_cmd(TaskCmd::FilterScheduled, cx),
                "all" => self.dispatch_cmd(TaskCmd::FilterAll, cx),
                "flagged" => self.dispatch_cmd(TaskCmd::FilterFlagged, cx),
                "completed" => self.dispatch_cmd(TaskCmd::FilterCompleted, cx),
                "clear-search" => self.clear_search(cx),
                "close-modal" => {
                    self.close_modal();
                    cx.notify();
                }
                "quit" => self.dispatch_cmd(TaskCmd::Quit, cx),
                other => {
                    if let Some(rest) = other.strip_prefix("set-alert ") {
                        let raw = rest.trim().to_ascii_lowercase();
                        self.draft.alert_minutes = if raw == "none" || raw == "off" {
                            None
                        } else {
                            raw.parse::<u32>().ok()
                        };
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("priority ") {
                        let prio = match rest.trim().to_ascii_lowercase().as_str() {
                            "low" => TaskPriority::Low,
                            "high" => TaskPriority::High,
                            _ => TaskPriority::Medium,
                        };
                        if matches!(self.modal, ActiveModal::EditTask { .. }) {
                            self.draft.priority = prio;
                            cx.notify();
                        } else {
                            self.set_task_priority(prio, cx);
                        }
                    } else if let Some(rest) = other.strip_prefix("toggle-subtask ")
                        && let Ok(idx) = rest.trim().parse::<usize>()
                        && let Some(uid) = self.selected_task_uid.clone()
                        && let Some(t) = self.workspace.task_by_uid_mut(&uid)
                        && let Some(st) = t.subtasks.get_mut(idx)
                    {
                        st.completed = !st.completed;
                        self.persist_if_writable();
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("search ") {
                        self.set_active_field(ActiveField::Search);
                        self.search_query = rest.trim().to_string();
                        self.ensure_valid_selection();
                        self.rebuild_menus();
                        cx.notify();
                    } else if let Some(rest) = other.strip_prefix("select-task ") {
                        let needle = rest.trim();
                        if let Some(uid) = self
                            .workspace
                            .tasks
                            .iter()
                            .find(|t| t.title.eq_ignore_ascii_case(needle))
                            .map(|t| t.uid.clone())
                        {
                            self.selected_task_uid = Some(uid);
                            self.rebuild_menus();
                            cx.notify();
                        }
                    } else if let Some(rest) = other.strip_prefix("set-list ") {
                        let needle = rest.trim();
                        if let Some(lid) = self
                            .workspace
                            .task_lists
                            .iter()
                            .find(|l| l.name.eq_ignore_ascii_case(needle))
                            .map(|l| l.id.clone())
                        {
                            self.draft.list_id = lid;
                            cx.notify();
                        }
                    } else if let Some(rest) = other.strip_prefix("select-list ") {
                        let needle = rest.trim();
                        if let Some(lid) = self
                            .workspace
                            .task_lists
                            .iter()
                            .find(|l| l.name.eq_ignore_ascii_case(needle))
                            .map(|l| l.id.clone())
                        {
                            self.selected_list_id = Some(lid);
                            self.smart_filter = None;
                            self.ensure_valid_selection();
                            self.rebuild_menus();
                            cx.notify();
                        }
                    }
                }
            },
            E2eAction::Marker(path) => {
                let open = self.workspace.tasks.iter().filter(|t| !t.completed).count();
                let done = self.workspace.tasks.iter().filter(|t| t.completed).count();
                let modal = match &self.modal {
                    ActiveModal::None => "none",
                    ActiveModal::EditTask { .. } => "edit_task",
                    ActiveModal::ConfirmDelete { .. } => "confirm_delete",
                    ActiveModal::AddList => "add_list",
                };
                let sel = self
                    .selected_task()
                    .map(|t| t.title.as_str())
                    .unwrap_or("none");
                let content = format!(
                    "tasks={} open={} completed={} lists={} modal={} selected={}\n",
                    self.workspace.tasks.len(),
                    open,
                    done,
                    self.workspace.task_lists.len(),
                    modal,
                    sel
                );
                write_e2e_marker(&path, &content);
            }
        }
    }

    fn handle_named_key(&mut self, key: &str, shift: bool, cx: &mut Context<Self>) {
        match key {
            "escape" => {
                if self.menu_state.open_menu.is_some() {
                    self.menu_state.close();
                } else if self.context_menu.is_some() {
                    self.context_menu = None;
                } else if self.modal != ActiveModal::None {
                    self.close_modal();
                } else if self.active_field != ActiveField::None {
                    self.set_active_field(ActiveField::None);
                }
                cx.notify();
            }
            "tab" if matches!(self.modal, ActiveModal::EditTask { .. }) => {
                const FIELDS: [ActiveField; 4] = [
                    ActiveField::EditTitle,
                    ActiveField::EditDueDate,
                    ActiveField::EditDueTime,
                    ActiveField::EditNotes,
                ];
                let cur = FIELDS.iter().position(|&f| f == self.active_field).unwrap_or(0);
                let next = if shift {
                    (cur + FIELDS.len() - 1) % FIELDS.len()
                } else {
                    (cur + 1) % FIELDS.len()
                };
                self.set_active_field(FIELDS[next]);
                cx.notify();
            }
            "enter" | "return" => match self.modal {
                ActiveModal::EditTask { .. } => self.commit_task_draft(cx),
                ActiveModal::ConfirmDelete { .. } => self.confirm_delete_task(cx),
                ActiveModal::AddList => self.commit_add_list(cx),
                ActiveModal::None => match self.active_field {
                    ActiveField::QuickAdd => self.commit_quick_add(cx),
                    ActiveField::SubtaskAdd => self.commit_subtask_add(cx),
                    _ => {}
                },
            },
            "delete" if self.modal == ActiveModal::None && self.active_field == ActiveField::None => {
                self.dispatch_cmd(TaskCmd::DeleteSelected, cx);
            }
            "up" if self.modal == ActiveModal::None => {
                self.move_selection(-1, cx);
            }
            "down" if self.modal == ActiveModal::None => {
                self.move_selection(1, cx);
            }
            "backspace" => {
                self.backspace_active_field();
                cx.notify();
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
                "q" => self.dispatch_cmd(TaskCmd::Quit, cx),
                "n" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::NewTask, cx),
                "e" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::EditSelected, cx),
                "d" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::ToggleComplete, cx),
                "g" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::ToggleFlag, cx),
                "c" if !in_modal && !typing => {
                    self.dispatch_cmd(TaskCmd::CopyTitle, cx);
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(txt) = item.text()
                    {
                        self.insert_into_active_field(&txt);
                        cx.notify();
                    }
                }
                "f" if !in_modal => self.dispatch_cmd(TaskCmd::FocusSearch, cx),
                "l" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::OpenAddList, cx),
                "1" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::FilterToday, cx),
                "2" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::FilterScheduled, cx),
                "3" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::FilterAll, cx),
                "4" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::FilterFlagged, cx),
                "5" if !in_modal && !typing => self.dispatch_cmd(TaskCmd::FilterCompleted, cx),
                _ => {}
            }
            return;
        }
        if matches!(
            key,
            "tab" | "enter" | "return" | "backspace" | "delete" | "up" | "down"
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
                self.ensure_valid_selection();
                self.rebuild_menus();
            }
            ActiveField::QuickAdd => self.quick_add_text.clear(),
            ActiveField::SubtaskAdd => self.subtask_add_text.clear(),
            ActiveField::EditTitle => self.draft.title.clear(),
            ActiveField::EditDueDate => self.draft.due_date_str.clear(),
            ActiveField::EditDueTime => self.draft.due_time_str.clear(),
            ActiveField::EditNotes => self.draft.notes.clear(),
            ActiveField::NewListName => self.new_list_name.clear(),
        }
    }

    fn insert_into_active_field(&mut self, text: &str) {
        if self.active_field != ActiveField::None {
            self.caret_blink.reset();
        }
        let clean: String = sanitize_display_text(text, false)
            .chars()
            .take(512)
            .collect();
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => {
                self.search_query.push_str(&clean);
                self.ensure_valid_selection();
                self.rebuild_menus();
            }
            ActiveField::QuickAdd => self.quick_add_text.push_str(&clean),
            ActiveField::SubtaskAdd => self.subtask_add_text.push_str(&clean),
            ActiveField::EditTitle => self.draft.title.push_str(&clean),
            ActiveField::EditDueDate => self.draft.due_date_str.push_str(&clean),
            ActiveField::EditDueTime => self.draft.due_time_str.push_str(&clean),
            ActiveField::EditNotes => self.draft.notes.push_str(&clean),
            ActiveField::NewListName => self.new_list_name.push_str(&clean),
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
                self.ensure_valid_selection();
                self.rebuild_menus();
            }
            ActiveField::QuickAdd => {
                self.quick_add_text.pop();
            }
            ActiveField::SubtaskAdd => {
                self.subtask_add_text.pop();
            }
            ActiveField::EditTitle => {
                self.draft.title.pop();
            }
            ActiveField::EditDueDate => {
                self.draft.due_date_str.pop();
            }
            ActiveField::EditDueTime => {
                self.draft.due_time_str.pop();
            }
            ActiveField::EditNotes => {
                self.draft.notes.pop();
            }
            ActiveField::NewListName => {
                self.new_list_name.pop();
            }
        }
    }
}

impl Focusable for TasksView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TasksView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for evicted in drain_evicted_aa_images() {
            let _ = window.drop_image(evicted);
        }

        let dark = self.is_dark();
        let bg_chrome = self.theme.panel_bg;
        let bg_toolbar = lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, 0.35);
        let bg_sidebar = lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, 0.25);
        let bg_list = self.theme.doc_bg;
        let bg_inspector = lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, if dark { 0.14 } else { 0.60 });
        let bg_card = if dark {
            lerp_rgb(self.theme.panel_bg, self.theme.doc_bg, 0.35)
        } else {
            self.theme.doc_bg
        };
        let border = self.theme.control_border;
        let hairline = lerp_rgb(border, bg_list, 0.55);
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

        // 2. Icon-free Top Toolbar (Search tasks...   Sort: Due Date   + New Task)
        let caret_active = self.active_field != ActiveField::None;
        self.caret_blink.ensure(caret_active, cx);
        let caret_visible = caret_active && self.caret_blink.is_visible();

        let search_focused = self.active_field == ActiveField::Search;
        let sort_label = match self.sort_order {
            TaskSortOrder::DueDate => self.tr("Sort: Due Date"),
            TaskSortOrder::Priority => self.tr("Sort: Priority"),
            TaskSortOrder::Title => self.tr("Sort: Title"),
        };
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
                    .id("tasks-search")
                    .w(px(s(220.0)))
                    .h(px(s(28.0)))
                    .px(px(s(9.0)))
                    .rounded(px(6.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(if search_focused { accent } else { border }))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| {
                            this.set_active_field(ActiveField::Search);
                            cx.notify();
                        }),
                    )
                    .child(
                        img(task_icon_image(TaskIcon::Search, s(13.0) as u32, muted))
                            .w(px(s(13.0)))
                            .h(px(s(13.0))),
                    )
                    .child(render_text_with_caret(
                        self.search_query.clone(),
                        Some(self.tr("Search tasks…").to_string()),
                        search_focused,
                        caret_visible,
                        small_sz,
                        fg,
                        muted,
                        fg,
                    ))
                    .when(!self.search_query.is_empty(), |el| {
                        el.child(
                            div()
                                .id("tasks-search-clear")
                                .px(px(4.0))
                                .rounded(px(4.0))
                                .text_size(px(small_sz))
                                .text_color(rgb(muted))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    this.clear_search(cx);
                                }))
                                .child("×"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .id("tasks-sort")
                            .h(px(s(28.0)))
                            .px(px(s(10.0)))
                            .rounded(px(6.0))
                            .bg(rgb(bg_card))
                            .border_1()
                            .border_color(rgb(border))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(small_sz))
                            .text_color(rgb(fg))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.dispatch_cmd(TaskCmd::CycleSort, cx);
                            }))
                            .child(sort_label.to_string())
                            .child(
                                img(task_icon_image(TaskIcon::ChevronDown, s(11.0) as u32, muted))
                                    .w(px(s(11.0)))
                                    .h(px(s(11.0))),
                            ),
                    )
                    .child(
                        div()
                            .id("tasks-btn-new")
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
                                this.dispatch_cmd(TaskCmd::NewTask, cx);
                            }))
                            .child(self.tr("+ New Task").to_string()),
                    ),
            );

        // 3. Left Sidebar: 2×2 Smart Summary Cards + Lists + Footer
        let sidebar = self.render_sidebar(bg_sidebar, bg_card, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx);

        // 4. Center Task List Pane
        let center = self.render_center_list(bg_list, bg_card, border, hairline, fg, muted, accent, dark, caret_visible, font_sz, small_sz, xs_sz, s, cx);

        // 5. Right Inspector Panel
        let inspector = self.render_inspector(bg_inspector, bg_card, border, hairline, fg, muted, accent, danger, dark, caret_visible, font_sz, small_sz, xs_sz, s, cx);

        let mut root = div()
            .id("tasks-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(bg_chrome))
            .text_color(rgb(fg))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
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

        if let Some(ref popup) = self.context_menu {
            let uid = popup.task_uid.clone();
            let is_done = self.workspace.task_by_uid(&uid).is_some_and(|t| t.completed);
            let toggle_lbl = if is_done {
                self.tr("Mark Incomplete")
            } else {
                self.tr("Mark Complete")
            };
            let items = vec![
                MenuItem::action(toggle_lbl).with_shortcut("Alt+D"),
                MenuItem::action(self.tr("Edit Task")).with_shortcut("Alt+E"),
                MenuItem::action(self.tr("Toggle Flag")).with_shortcut("Alt+G"),
                MenuItem::action(self.tr("Copy Title")).with_shortcut("Alt+C"),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete")).with_shortcut("Del"),
            ];
            let vp = window.viewport_size();
            let vp_w: f32 = vp.width.into();
            let vp_h: f32 = vp.height.into();
            let menu_w = s(200.0);
            let item_h = (self.theme.plain_font_size + 10.0).ceil();
            let menu_h = item_h * 5.0 + 18.0;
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
                        .id("tasks-ctx-backdrop")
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
                                        v.selected_task_uid = Some(uid.clone());
                                        let cmd = match idx {
                                            0 => Some(TaskCmd::ToggleComplete),
                                            1 => Some(TaskCmd::EditSelected),
                                            2 => Some(TaskCmd::ToggleFlag),
                                            3 => Some(TaskCmd::CopyTitle),
                                            5 => Some(TaskCmd::DeleteSelected),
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

        if self.modal != ActiveModal::None {
            root = root.child(self.render_modal(
                bg_card, border, fg, muted, accent, danger, dark, caret_visible, font_sz, small_sz,
                xs_sz, s, cx,
            ));
        }

        // Toast rendered after modals so validation errors appear above the modal backdrop
        // (one-shot expiry timer — zero idle wakeups)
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
                root = root.child(
                    div()
                        .id("tasks-toast")
                        .absolute()
                        .bottom(px(s(14.0)))
                        .right(px(s(280.0)))
                        .px(px(s(12.0)))
                        .py(px(s(6.0)))
                        .rounded(px(6.0))
                        .bg(rgb(if dark { 0x262930 } else { 0x1F242D }))
                        .text_size(px(small_sz))
                        .text_color(rgb(0xFFFFFF))
                        .child(msg.clone()),
                );
            }
        }

        root
    }
}

impl TasksView {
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
        dark: bool,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let counts = self.workspace.smart_list_counts(self.today);
        let sel_bg = soft_tint_rgb(accent, bg_card, dark);

        let smart_card = |id: &'static str,
                          filter: SmartListFilter,
                          dot_color: u32,
                          count: usize,
                          label: String,
                          cx: &mut Context<Self>| {
            let active = self.selected_list_id.is_none() && self.smart_filter == Some(filter);
            let card_bg = if active { sel_bg } else { bg_card };
            let dot_ring = lerp_rgb(dot_color, card_bg, 0.30);
            div()
                .id(id)
                .flex_1()
                .h(px(s(76.0)))
                .p(px(s(10.0)))
                .rounded(px(8.0))
                .bg(rgb(card_bg))
                .border_1()
                .border_color(rgb(if active { accent } else { border }))
                .flex()
                .flex_col()
                .justify_between()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _w, cx| this.select_smart(filter, cx)),
                )
                .child(
                    div()
                        .w(px(s(10.0)))
                        .h(px(s(10.0)))
                        .rounded(px(s(5.0)))
                        .bg(rgb(dot_color))
                        .border_1()
                        .border_color(rgb(dot_ring)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .text_size(px((font_sz * 1.6).round()))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(if active { accent } else { fg }))
                                .child(format!("{count}")),
                        )
                        .child(
                            div()
                                .text_size(px(xs_sz))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if active { accent } else { muted }))
                                .child(label),
                        ),
                )
        };

        let smart_grid = div()
            .p(px(s(12.0)))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                div()
                    .flex()
                    .gap(px(s(8.0)))
                    .child(smart_card(
                        "sm-today",
                        SmartListFilter::Today,
                        smart_card_dot_color(SmartListFilter::Today, dark),
                        counts.today,
                        self.tr("Today").to_string(),
                        cx,
                    ))
                    .child(smart_card(
                        "sm-sched",
                        SmartListFilter::Scheduled,
                        smart_card_dot_color(SmartListFilter::Scheduled, dark),
                        counts.scheduled,
                        self.tr("Scheduled").to_string(),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s(8.0)))
                    .child(smart_card(
                        "sm-all",
                        SmartListFilter::All,
                        smart_card_dot_color(SmartListFilter::All, dark),
                        counts.all,
                        self.tr("All").to_string(),
                        cx,
                    ))
                    .child(smart_card(
                        "sm-flag",
                        SmartListFilter::Flagged,
                        smart_card_dot_color(SmartListFilter::Flagged, dark),
                        counts.flagged,
                        self.tr("Flagged").to_string(),
                        cx,
                    )),
            );

        let mut lists_col = div()
            .id("tasks-sidebar-lists")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_lists_scroll)
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(
                div()
                    .pb(px(s(4.0)))
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(muted))
                    .child(self.tr("LISTS").to_string()),
            );

        for (idx, list) in self.workspace.task_lists.iter().enumerate() {
            let active = self.selected_list_id.as_deref() == Some(list.id.as_str());
            let open_cnt = self.workspace.open_count_for_list(&list.id);
            let lid = list.id.clone();
            lists_col = lists_col.child(
                div()
                    .id(("tlist", idx))
                    .h(px(s(28.0)))
                    .px(px(s(8.0)))
                    .rounded(px(6.0))
                    .when(active, |el| el.bg(rgb(sel_bg)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _w, cx| {
                            this.selected_list_id = Some(lid.clone());
                            this.smart_filter = None;
                            this.set_active_field(ActiveField::None);
                            this.ensure_valid_selection();
                            this.rebuild_menus();
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .w(px(s(9.0)))
                                    .h(px(s(9.0)))
                                    .rounded(px(s(5.0)))
                                    .bg(rgb(list.color_rgb)),
                            )
                            .child(
                                div()
                                    .text_size(px(small_sz))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(fg))
                                    .child(list.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .child(format!("{open_cnt}")),
                    ),
            );
        }

        let comp_label = self.tr_fmt("Completed ({n})", &[("{n}", &counts.completed.to_string())]);
        let footer = div()
            .h(px(s(34.0)))
            .px(px(s(12.0)))
            .border_t_1()
            .border_color(rgb(hairline))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("tasks-add-list-btn")
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| {
                            this.dispatch_cmd(TaskCmd::OpenAddList, cx);
                        }),
                    )
                    .child(self.tr("+ Add List").to_string()),
            )
            .child(
                div()
                    .id("tasks-show-completed")
                    .text_size(px(xs_sz))
                    .text_color(rgb(
                        if self.smart_filter == Some(SmartListFilter::Completed) {
                            accent
                        } else {
                            muted
                        },
                    ))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| {
                            this.dispatch_cmd(TaskCmd::FilterCompleted, cx);
                        }),
                    )
                    .child(comp_label),
            );

        div()
            .w(px(s(226.0)))
            .h_full()
            .bg(rgb(bg_sidebar))
            .border_r_1()
            .border_color(rgb(border))
            .flex()
            .flex_col()
            .child(smart_grid)
            .child(lists_col)
            .child(footer)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_center_list(
        &self,
        bg_list: u32,
        bg_card: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        dark: bool,
        caret_visible: bool,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let heading = if let Some(ref lid) = self.selected_list_id {
            self.workspace
                .task_list_by_id(lid)
                .map_or("Inbox", |l| l.name.as_str())
                .to_string()
        } else {
            match self.smart_filter.unwrap_or(SmartListFilter::Today) {
                SmartListFilter::Today => self.tr("Today").to_string(),
                SmartListFilter::Scheduled => self.tr("Scheduled").to_string(),
                SmartListFilter::All => self.tr("All").to_string(),
                SmartListFilter::Flagged => self.tr("Flagged").to_string(),
                SmartListFilter::Completed => self.tr("Completed").to_string(),
            }
        };

        let all_filtered = self.workspace.filtered_tasks(
            self.smart_filter,
            self.selected_list_id.as_deref(),
            self.today,
            &self.search_query,
            self.sort_order,
            true,
        );
        let open_tasks: Vec<&TaskItem> = all_filtered.iter().copied().filter(|t| !t.completed).collect();
        let done_tasks: Vec<&TaskItem> = all_filtered.iter().copied().filter(|t| t.completed).collect();

        let rem_label = if open_tasks.len() == 1 {
            self.tr("1 remaining").to_string()
        } else {
            self.tr_fmt("{n} remaining", &[("{n}", &open_tasks.len().to_string())])
        };

        let sel_bg = soft_tint_rgb(accent, bg_list, dark);
        let high_bg = soft_tint_rgb(COLOR_AMBER, bg_list, dark);

        let mut rows = div()
            .id("tasks-center-list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.task_list_scroll)
            .px(px(s(14.0)))
            .flex()
            .flex_col()
            .gap(px(s(2.0)));

        if open_tasks.is_empty() && done_tasks.is_empty() {
            rows = rows.child(
                div()
                    .py(px(s(24.0)))
                    .text_size(px(small_sz))
                    .text_color(rgb(muted))
                    .child(self.tr("No tasks in this list.").to_string()),
            );
        }

        for (idx, t) in open_tasks.iter().enumerate() {
            let selected = self.selected_task_uid.as_deref() == Some(t.uid.as_str());
            let uid_chk = t.uid.clone();
            let uid_sel = t.uid.clone();
            let uid_ctx = t.uid.clone();
            let list_name = self
                .workspace
                .task_list_by_id(&t.list_id)
                .map_or("Inbox", |l| l.name.as_str());

            let mut meta_parts = Vec::new();
            if let Some(d) = t.due_date {
                let d_str = if d == self.today {
                    self.tr("Today").to_string()
                } else {
                    d.to_iso()
                };
                if let Some(tm) = t.due_time {
                    meta_parts.push(format!("{d_str}, {tm}"));
                } else {
                    meta_parts.push(d_str);
                }
            }
            meta_parts.push(list_name.to_string());
            if !t.subtasks.is_empty() {
                let st_lbl = if t.subtasks.len() == 1 {
                    self.tr("1 subtask").to_string()
                } else {
                    self.tr_fmt("{n} subtasks", &[("{n}", &t.subtasks.len().to_string())])
                };
                meta_parts.push(st_lbl);
            }

            rows = rows.child(
                div()
                    .id(("task-row", idx))
                    .px(px(s(10.0)))
                    .py(px(s(9.0)))
                    .when_else(
                        selected,
                        |el| {
                            el.rounded(px(7.0))
                                .bg(rgb(sel_bg))
                                .border_1()
                                .border_color(rgb(accent))
                        },
                        |el| el.border_b_1().border_color(rgb(hairline)),
                    )
                    .flex()
                    .items_center()
                    .gap(px(s(10.0)))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev_m: &gpui::MouseDownEvent, _w, cx| {
                            this.selected_task_uid = Some(uid_sel.clone());
                            this.set_active_field(ActiveField::None);
                            this.context_menu = None;
                            this.rebuild_menus();
                            if ev_m.click_count >= 2 {
                                this.open_edit_task_modal(cx);
                            } else {
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev_m: &gpui::MouseDownEvent, _w, cx| {
                            let x: f32 = ev_m.position.x.into();
                            let y: f32 = ev_m.position.y.into();
                            if x.is_finite() && y.is_finite() {
                                this.selected_task_uid = Some(uid_ctx.clone());
                                this.context_menu = Some(ContextMenuPopup {
                                    x: x.max(8.0),
                                    y: y.max(8.0),
                                    task_uid: uid_ctx.clone(),
                                });
                                this.rebuild_menus();
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .id(("task-chk", idx))
                            .w(px(s(17.0)))
                            .h(px(s(17.0)))
                            .rounded(px(s(9.0)))
                            .bg(rgb(bg_card))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    this.toggle_task_complete(&uid_chk, cx);
                                }),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(font_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(fg))
                                    .child(t.title.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(s(6.0)))
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .text_color(rgb(muted))
                                            .child(meta_parts.join("  •  ")),
                                    )
                                    .when(t.priority == TaskPriority::High, |el| {
                                        el.child(
                                            div()
                                                .px(px(s(6.0)))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(rgb(high_bg))
                                                .text_size(px((xs_sz * 0.9).round()))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(if dark { 0xF5B942 } else { 0xA66A00 }))
                                                .child(self.tr("High").to_string()),
                                        )
                                    }),
                            ),
                    ),
            );
        }

        if !done_tasks.is_empty() {
            let done_hdr = if self.selected_list_id.is_none()
                && self.smart_filter == Some(SmartListFilter::Today)
            {
                self.tr("COMPLETED TODAY").to_string()
            } else {
                self.tr("Completed").to_string().to_uppercase()
            };
            rows = rows.child(
                div()
                    .pt(px(s(12.0)))
                    .pb(px(s(4.0)))
                    .px(px(s(10.0)))
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(muted))
                    .child(done_hdr),
            );
            for (idx, t) in done_tasks.iter().enumerate() {
                let selected = self.selected_task_uid.as_deref() == Some(t.uid.as_str());
                let uid_chk = t.uid.clone();
                let uid_sel = t.uid.clone();
                let uid_ctx = t.uid.clone();
                let list_name = self
                    .workspace
                    .task_list_by_id(&t.list_id)
                    .map_or("Inbox", |l| l.name.as_str());
                rows = rows.child(
                    div()
                        .id(("done-row", idx))
                        .px(px(s(10.0)))
                        .py(px(s(7.0)))
                        .when_else(
                            selected,
                            |el| {
                                el.rounded(px(7.0))
                                    .bg(rgb(sel_bg))
                                    .border_1()
                                    .border_color(rgb(accent))
                            },
                            |el| el.border_b_1().border_color(rgb(hairline)),
                        )
                        .flex()
                        .items_center()
                        .gap(px(s(10.0)))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev_m: &gpui::MouseDownEvent, _w, cx| {
                                this.selected_task_uid = Some(uid_sel.clone());
                                this.set_active_field(ActiveField::None);
                                this.context_menu = None;
                                this.rebuild_menus();
                                if ev_m.click_count >= 2 {
                                    this.open_edit_task_modal(cx);
                                } else {
                                    cx.notify();
                                }
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev_m: &gpui::MouseDownEvent, _w, cx| {
                                let x: f32 = ev_m.position.x.into();
                                let y: f32 = ev_m.position.y.into();
                                if x.is_finite() && y.is_finite() {
                                    this.selected_task_uid = Some(uid_ctx.clone());
                                    this.context_menu = Some(ContextMenuPopup {
                                        x: x.max(8.0),
                                        y: y.max(8.0),
                                        task_uid: uid_ctx.clone(),
                                    });
                                    this.rebuild_menus();
                                    cx.notify();
                                }
                            }),
                        )
                        .child(
                            div()
                                .id(("done-chk", idx))
                                .w(px(s(17.0)))
                                .h(px(s(17.0)))
                                .rounded(px(s(9.0)))
                                .bg(rgb(accent))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _ev, _w, cx| {
                                        cx.stop_propagation();
                                        this.toggle_task_complete(&uid_chk, cx);
                                    }),
                                )
                                .child(
                                    img(task_icon_image(TaskIcon::Check, s(11.0) as u32, 0xFFFFFF))
                                        .w(px(s(11.0)))
                                        .h(px(s(11.0))),
                                ),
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
                                        .text_color(rgb(muted))
                                        .line_through()
                                        .child(t.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(xs_sz))
                                        .text_color(rgb(muted))
                                        .child(format!("{}  •  {list_name}", self.tr("Completed"))),
                                ),
                        ),
                );
            }
        }

        let qa_focused = self.active_field == ActiveField::QuickAdd;
        let quick_add = div()
            .p(px(s(12.0)))
            .border_t_1()
            .border_color(rgb(hairline))
            .child(
                div()
                    .id("tasks-quick-add")
                    .h(px(s(32.0)))
                    .px(px(s(10.0)))
                    .rounded(px(6.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(if qa_focused { accent } else { border }))
                    .flex()
                    .items_center()
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| {
                            this.set_active_field(ActiveField::QuickAdd);
                            cx.notify();
                        }),
                    )
                    .child(render_text_with_caret(
                        self.quick_add_text.clone(),
                        Some(self.tr("+ Add a task…").to_string()),
                        qa_focused,
                        caret_visible,
                        small_sz,
                        fg,
                        muted,
                        fg,
                    )),
            );

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(bg_list))
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(s(18.0)))
                    .pt(px(s(14.0)))
                    .pb(px(s(10.0)))
                    .flex()
                    .items_end()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px((font_sz * 1.5).round()))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(fg))
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(muted))
                                    .child(self.catalog.format_today_subtitle(self.today)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(small_sz))
                            .text_color(rgb(muted))
                            .child(rem_label),
                    ),
            )
            .child(rows)
            .child(quick_add)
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
        caret_visible: bool,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let panel = div()
            .w(px(s(280.0)))
            .h_full()
            .bg(rgb(bg_inspector))
            .border_l_1()
            .border_color(rgb(border))
            .p(px(s(14.0)))
            .flex()
            .flex_col()
            .gap(px(s(11.0)));

        let Some(task) = self.selected_task() else {
            return panel.child(
                div()
                    .py(px(s(24.0)))
                    .text_size(px(small_sz))
                    .text_color(rgb(muted))
                    .child(self.tr("Select a task to view details.").to_string()),
            );
        };

        let list = self.workspace.task_list_by_id(&task.list_id);
        let list_name = list.map_or("Inbox", |l| l.name.as_str()).to_string();
        let list_color = list.map_or(accent, |l| l.color_rgb);

        let due_str = match task.due_date {
            Some(d) => self.catalog.format_date_long(d),
            None => self.tr("None").to_string(),
        };
        let time_str = match task.due_time {
            Some(t) => t.to_hhmm(),
            None => self.tr("None").to_string(),
        };
        let alert_str = match task.alert_minutes {
            Some(0) => self.tr("At time").to_string(),
            Some(m) => self.tr_fmt("{mins} min before", &[("{mins}", &m.to_string())]),
            None => self.tr("None").to_string(),
        };

        let prio_pill = |id: &'static str, p: TaskPriority, label: String, active: bool, cx: &mut Context<Self>| {
            let hi_bg = soft_tint_rgb(COLOR_AMBER, bg_card, dark);
            div()
                .id(id)
                .px(px(s(7.0)))
                .py(px(2.0))
                .rounded(px(4.0))
                .when(active, |el| {
                    el.bg(rgb(if p == TaskPriority::High {
                        hi_bg
                    } else {
                        soft_tint_rgb(accent, bg_card, dark)
                    }))
                    .font_weight(FontWeight::SEMIBOLD)
                })
                .text_size(px(xs_sz))
                .text_color(rgb(if active && p == TaskPriority::High {
                    if dark { 0xF5B942 } else { 0xA66A00 }
                } else if active {
                    accent
                } else {
                    muted
                }))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _w, cx| this.set_task_priority(p, cx)),
                )
                .child(label)
        };

        let mut meta_card = div()
            .rounded(px(7.0))
            .bg(rgb(bg_card))
            .border_1()
            .border_color(rgb(border))
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(7.0)))
                    .flex()
                    .justify_between()
                    .child(div().text_size(px(xs_sz)).text_color(rgb(muted)).child(self.tr("Due Date").to_string()))
                    .child(div().text_size(px(xs_sz)).font_weight(FontWeight::MEDIUM).text_color(rgb(fg)).child(due_str)),
            )
            .child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(7.0)))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .justify_between()
                    .child(div().text_size(px(xs_sz)).text_color(rgb(muted)).child(self.tr("Time").to_string()))
                    .child(div().text_size(px(xs_sz)).font_weight(FontWeight::MEDIUM).text_color(rgb(fg)).child(time_str)),
            )
            .child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(7.0)))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .justify_between()
                    .child(div().text_size(px(xs_sz)).text_color(rgb(muted)).child(self.tr("Alert").to_string()))
                    .child(div().text_size(px(xs_sz)).font_weight(FontWeight::MEDIUM).text_color(rgb(fg)).child(alert_str)),
            )
            .child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(6.0)))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(xs_sz)).text_color(rgb(muted)).child(self.tr("Priority").to_string()))
                    .child(
                        div()
                            .p(px(2.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(rgb(hairline))
                            .flex()
                            .gap(px(2.0))
                            .child(prio_pill("pr-low", TaskPriority::Low, self.tr("Low").to_string(), task.priority == TaskPriority::Low, cx))
                            .child(prio_pill("pr-med", TaskPriority::Medium, self.tr("Med").to_string(), task.priority == TaskPriority::Medium, cx))
                            .child(prio_pill("pr-hi", TaskPriority::High, self.tr("High").to_string(), task.priority == TaskPriority::High, cx)),
                    ),
            )
            .child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(7.0)))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(xs_sz)).text_color(rgb(muted)).child(self.tr("List").to_string()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(div().w(px(8.0)).h(px(8.0)).rounded(px(4.0)).bg(rgb(list_color)))
                            .child(div().text_size(px(xs_sz)).font_weight(FontWeight::MEDIUM).text_color(rgb(fg)).child(list_name)),
                    ),
            );

        if let Some(ref eid) = task.linked_event_id
            && let Some(ev) = self.workspace.event_by_uid(eid)
        {
            let chip_bg = soft_tint_rgb(accent, bg_card, dark);
            meta_card = meta_card.child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(7.0)))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .child(self.tr("Linked Calendar Event").to_string()),
                    )
                    .child(
                        div()
                            .px(px(s(7.0)))
                            .py(px(s(3.0)))
                            .rounded(px(5.0))
                            .bg(rgb(chip_bg))
                            .text_size(px((xs_sz * 0.94).round()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(accent))
                            .child(format!("{} · {}", ev.title, ev.start_time)),
                    ),
            );
        }

        // Subtasks card
        let task_uid_for_st = task.uid.clone();
        let st_focused = self.active_field == ActiveField::SubtaskAdd;
        let mut subtasks_card = div()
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
                    .text_size(px(xs_sz))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child(self.tr("Subtasks").to_string()),
            );

        for (s_idx, st) in task.subtasks.iter().enumerate() {
            let t_uid = task_uid_for_st.clone();
            let done = st.completed;
            subtasks_card = subtasks_card.child(
                div()
                    .id(("subtask-row", s_idx))
                    .flex()
                    .items_center()
                    .gap(px(s(7.0)))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _w, cx| {
                            if let Some(tk) = this.workspace.task_by_uid_mut(&t_uid)
                                && let Some(item) = tk.subtasks.get_mut(s_idx)
                            {
                                item.completed = !item.completed;
                                this.persist_if_writable();
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .w(px(s(13.0)))
                            .h(px(s(13.0)))
                            .rounded(px(3.0))
                            .bg(rgb(if done { accent } else { bg_card }))
                            .border_1()
                            .border_color(rgb(if done { accent } else { border }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(done, |el| {
                                el.child(
                                    img(task_icon_image(TaskIcon::Check, s(9.0) as u32, 0xFFFFFF))
                                        .w(px(s(9.0)))
                                        .h(px(s(9.0))),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(xs_sz))
                            .text_color(rgb(if done { muted } else { fg }))
                            .when(done, |el| el.line_through())
                            .child(st.title.clone()),
                    ),
            );
        }

        subtasks_card = subtasks_card.child(
            div()
                .id("subtask-add-in")
                .pt(px(2.0))
                .flex()
                .items_center()
                .cursor_text()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.set_active_field(ActiveField::SubtaskAdd);
                        cx.notify();
                    }),
                )
                .child(render_text_with_caret(
                    self.subtask_add_text.clone(),
                    Some(self.tr("+ Add subtask…").to_string()),
                    st_focused,
                    caret_visible,
                    xs_sz,
                    fg,
                    muted,
                    fg,
                )),
        );

        let mut details = div()
            .id("tasks-insp-details")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.inspector_scroll)
            .flex()
            .flex_col()
            .gap(px(s(11.0)))
            .child(
                div()
                    .text_size(px((font_sz * 1.15).round()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child(task.title.clone()),
            );

        if !task.notes.is_empty() {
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
                            .child(task.notes.clone()),
                    ),
            );
        }

        details = details.child(meta_card).child(subtasks_card);

        let complete_btn_label = if task.completed {
            self.tr("Mark Incomplete")
        } else {
            self.tr("Mark Complete")
        };
        let del_border = lerp_rgb(danger, border, 0.45);

        panel
            .child(details)
            .child(
                div()
                    .flex_shrink_0()
                    .pt(px(s(6.0)))
                    .border_t_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .id("task-insp-complete")
                            .h(px(s(28.0)))
                            .px(px(s(10.0)))
                            .rounded(px(6.0))
                            .bg(rgb(accent))
                            .flex()
                            .items_center()
                            .text_size(px(small_sz))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFFFF))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                cx.stop_propagation();
                                this.dispatch_cmd(TaskCmd::ToggleComplete, cx);
                            }))
                            .child(complete_btn_label.to_string()),
                    )
                    .child(
                        div()
                            .id("task-insp-edit")
                            .h(px(s(28.0)))
                            .px(px(s(10.0)))
                            .rounded(px(6.0))
                            .bg(rgb(bg_card))
                            .border_1()
                            .border_color(rgb(border))
                            .flex()
                            .items_center()
                            .text_size(px(small_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(fg))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                cx.stop_propagation();
                                this.dispatch_cmd(TaskCmd::EditSelected, cx);
                            }))
                            .child(self.tr("Edit").to_string()),
                    )
                    .child(
                        div()
                            .id("task-insp-del")
                            .h(px(s(28.0)))
                            .px(px(s(10.0)))
                            .rounded(px(6.0))
                            .bg(rgb(bg_card))
                            .border_1()
                            .border_color(rgb(del_border))
                            .flex()
                            .items_center()
                            .text_size(px(small_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(danger))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                cx.stop_propagation();
                                this.dispatch_cmd(TaskCmd::DeleteSelected, cx);
                            }))
                            .child(self.tr("Delete").to_string()),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modal(
        &self,
        bg_card: u32,
        border: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        danger: u32,
        dark: bool,
        caret_visible: bool,
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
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
            ActiveModal::EditTask { editing_uid } => {
                let title_lbl = if editing_uid.is_some() {
                    self.tr("Edit Task")
                } else {
                    self.tr("New Task")
                };
                let draft_prio_pill = |id: &'static str,
                                       p: TaskPriority,
                                       label: String,
                                       active: bool,
                                       cx: &mut Context<Self>| {
                    let hi_bg = soft_tint_rgb(COLOR_AMBER, bg_card, dark);
                    div()
                        .id(id)
                        .h(px(s(26.0)))
                        .px(px(s(10.0)))
                        .rounded(px(5.0))
                        .bg(rgb(if active && p == TaskPriority::High {
                            hi_bg
                        } else if active {
                            soft_tint_rgb(accent, bg_card, dark)
                        } else {
                            bg_card
                        }))
                        .border_1()
                        .border_color(rgb(if active && p == TaskPriority::High {
                            COLOR_AMBER
                        } else if active {
                            accent
                        } else {
                            border
                        }))
                        .flex()
                        .items_center()
                        .text_size(px(xs_sz))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(rgb(if active && p == TaskPriority::High {
                            if dark { 0xF5B942 } else { 0xA66A00 }
                        } else if active {
                            accent
                        } else {
                            fg
                        }))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.draft.priority = p;
                                cx.notify();
                            }),
                        )
                        .child(label)
                };

                let flag_active = self.draft.flagged;
                let flag_bg = soft_tint_rgb(COLOR_AMBER, bg_card, dark);
                let mut list_chips = div().flex().flex_wrap().gap(px(s(6.0)));
                for (idx, list) in self.workspace.task_lists.iter().enumerate() {
                    let active = self.draft.list_id == list.id;
                    let lid = list.id.clone();
                    let lcol = list.color_rgb;
                    let chip_bg = soft_tint_rgb(lcol, bg_card, dark);
                    list_chips = list_chips.child(
                        div()
                            .id(("tk-draft-list", idx))
                            .h(px(s(24.0)))
                            .px(px(s(8.0)))
                            .rounded(px(5.0))
                            .bg(rgb(if active { chip_bg } else { bg_card }))
                            .border_1()
                            .border_color(rgb(if active { lcol } else { border }))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _ev, _w, cx| {
                                    this.draft.list_id = lid.clone();
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .w(px(s(7.0)))
                                    .h(px(s(7.0)))
                                    .rounded(px(s(4.0)))
                                    .bg(rgb(lcol)),
                            )
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(rgb(fg))
                                    .child(list.name.clone()),
                            ),
                    );
                }

                div()
                    .w(px(s(440.0)))
                    .p(px(s(18.0)))
                    .rounded(px(9.0))
                    .bg(rgb(bg_card))
                    .border_1()
                    .border_color(rgb(border))
                    .flex()
                    .flex_col()
                    .gap(px(s(10.0)))
                    .child(
                        div()
                            .text_size(px((font_sz * 1.25).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(title_lbl.to_string()),
                    )
                    .child(input_row(
                        "tk-in-title",
                        self.tr("Title").to_string(),
                        self.draft.title.clone(),
                        ActiveField::EditTitle,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .gap(px(s(8.0)))
                            .child(div().flex_1().child(input_row(
                                "tk-in-due",
                                self.tr("Due Date").to_string(),
                                self.draft.due_date_str.clone(),
                                ActiveField::EditDueDate,
                                cx,
                            )))
                            .child(div().w(px(s(100.0))).child(input_row(
                                "tk-in-time",
                                self.tr("Time").to_string(),
                                self.draft.due_time_str.clone(),
                                ActiveField::EditDueTime,
                                cx,
                            ))),
                    )
                    .child({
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
                            let active = self.draft.alert_minutes == mins;
                            alert_row = alert_row.child(
                                div()
                                    .id(("tk-alert-pick", idx))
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
                                            this.draft.alert_minutes = mins;
                                            cx.notify();
                                        }),
                                    )
                                    .child(lbl),
                            );
                        }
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
                            .child(alert_row)
                    })
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .justify_between()
                            .gap(px(s(10.0)))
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
                                            .child(self.tr("Priority").to_string()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(s(4.0)))
                                            .child(draft_prio_pill(
                                                "tk-draft-pr-low",
                                                TaskPriority::Low,
                                                self.tr("Low").to_string(),
                                                self.draft.priority == TaskPriority::Low,
                                                cx,
                                            ))
                                            .child(draft_prio_pill(
                                                "tk-draft-pr-med",
                                                TaskPriority::Medium,
                                                self.tr("Med").to_string(),
                                                self.draft.priority == TaskPriority::Medium,
                                                cx,
                                            ))
                                            .child(draft_prio_pill(
                                                "tk-draft-pr-hi",
                                                TaskPriority::High,
                                                self.tr("High").to_string(),
                                                self.draft.priority == TaskPriority::High,
                                                cx,
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("tk-draft-flagged")
                                    .h(px(s(26.0)))
                                    .px(px(s(10.0)))
                                    .rounded(px(5.0))
                                    .bg(rgb(if flag_active { flag_bg } else { bg_card }))
                                    .border_1()
                                    .border_color(rgb(if flag_active { COLOR_AMBER } else { border }))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.draft.flagged = !this.draft.flagged;
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .w(px(s(8.0)))
                                            .h(px(s(8.0)))
                                            .rounded(px(s(4.0)))
                                            .bg(rgb(if flag_active { COLOR_AMBER } else { border })),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(xs_sz))
                                            .font_weight(if flag_active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(rgb(if flag_active {
                                                if dark { 0xF5B942 } else { 0xA66A00 }
                                            } else {
                                                fg
                                            }))
                                            .child(self.tr("Flagged").to_string()),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(xs_sz))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(muted))
                                    .child(self.tr("List").to_string()),
                            )
                            .child(list_chips),
                    )
                    .child(input_row(
                        "tk-in-notes",
                        self.tr("Notes").to_string(),
                        self.draft.notes.clone(),
                        ActiveField::EditNotes,
                        cx,
                    ))
                    .child(
                        div()
                            .pt(px(s(6.0)))
                            .flex()
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("tk-cancel")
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
                                    .id("tk-save")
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
                                        this.commit_task_draft(cx);
                                    }))
                                    .child(self.tr("Save").to_string()),
                            ),
                    )
            }
            ActiveModal::ConfirmDelete { title, .. } => {
                let body = self.tr_fmt(
                    "Are you sure you want to delete \"{title}\"? This action cannot be undone.",
                    &[("{title}", title.as_str())],
                );
                let warn_bg = soft_tint_rgb(danger, bg_card, dark);
                div()
                    .w(px(s(400.0)))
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
                                    .w(px(s(36.0)))
                                    .h(px(s(36.0)))
                                    .rounded(px(s(18.0)))
                                    .bg(rgb(warn_bg))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(task_icon_image(
                                            TaskIcon::Warning,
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
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(s(4.0)))
                                    .child(
                                        div()
                                            .text_size(px((font_sz * 1.18).round()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(fg))
                                            .child(self.tr("Delete Task?").to_string()),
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
                            .justify_end()
                            .gap(px(s(8.0)))
                            .child(
                                div()
                                    .id("tk-del-cancel")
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
                                    .id("tk-del-confirm")
                                    .h(px(s(28.0)))
                                    .px(px(s(14.0)))
                                    .rounded(px(6.0))
                                    .bg(rgb(danger))
                                    .flex()
                                    .items_center()
                                    .text_size(px(small_sz))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.confirm_delete_task(cx);
                                    }))
                                    .child(self.tr("Delete").to_string()),
                            ),
                    )
            }
            ActiveModal::AddList => div()
                .w(px(s(360.0)))
                .p(px(s(18.0)))
                .rounded(px(9.0))
                .bg(rgb(bg_card))
                .border_1()
                .border_color(rgb(border))
                .flex()
                .flex_col()
                .gap(px(s(10.0)))
                .child(
                    div()
                        .text_size(px((font_sz * 1.25).round()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(fg))
                        .child(self.tr("New List").to_string()),
                )
                .child(input_row(
                    "lst-in-name",
                    self.tr("List Name").to_string(),
                    self.new_list_name.clone(),
                    ActiveField::NewListName,
                    cx,
                ))
                .child(
                    div()
                        .pt(px(s(6.0)))
                        .flex()
                        .justify_end()
                        .gap(px(s(8.0)))
                        .child(
                            div()
                                .id("lst-cancel")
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
                                .id("lst-save")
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
                                    this.commit_add_list(cx);
                                }))
                                .child(self.tr("Add List").to_string()),
                        ),
                ),
            ActiveModal::None => div(),
        };

        div()
            .id("tasks-modal-backdrop")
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
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .child(content),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AppContext, Application, Bounds, Keystroke, Modifiers, MouseDownEvent, MouseUpEvent,
        PlatformInput, Point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, WindowBounds,
        WindowOptions, size,
    };
    use gpui_renku::RenkuPlatform;

    fn mouse_down_clicks(button: MouseButton, x: f32, y: f32, click_count: usize) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position: Point::new(px(x), px(y)),
            modifiers: Modifiers::default(),
            click_count,
            first_mouse: false,
        })
    }

    fn mouse_down(button: MouseButton, x: f32, y: f32) -> PlatformInput {
        mouse_down_clicks(button, x, y, 1)
    }

    fn mouse_up(button: MouseButton, x: f32, y: f32) -> PlatformInput {
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position: Point::new(px(x), px(y)),
            modifiers: Modifiers::default(),
            click_count: 1,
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

    fn alt_key(key: &str) -> PlatformInput {
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers {
                    alt: true,
                    ..Default::default()
                },
                key: key.to_string(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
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

    #[test]
    fn tasks_full_crud_edit_modal_toggle_complete_and_confirm_delete() {
        let tmp = std::env::temp_dir().join(format!("renku_tasks_crud_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        ws.task_lists.push(TaskList {
            id: "list-work".to_string(),
            account_id: "local".to_string(),
            name: "Work".to_string(),
            color_rgb: 0x34A853,
            remote_href: String::new(),
        });
        let today = CivilDate::new(2026, 12, 29).unwrap();
        let mut seed = TaskItem::new("list-inbox", "Seed Task").unwrap();
        seed.uid = "task-seed".to_string();
        seed.due_date = Some(today);
        ws.tasks.push(seed);
        store.save_workspace(&ws).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(660.0)), cx);
            let cfg = TasksLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                reference_date: Some(today),
                demo_mode: false,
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
                    cx.new(|cx| TasksView::new(theme, catalog, cfg, window, cx))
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

                // 1. Quick-Add persists new task
                let _ = handle.update(cx, |view, _, cx| {
                    view.active_field = ActiveField::QuickAdd;
                    view.insert_into_active_field("Quick Added Task");
                    cx.notify();
                });
                dispatch(cx, key_down("enter"));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        view.workspace
                            .tasks
                            .iter()
                            .any(|t| t.title == "Quick Added Task")
                    );
                    view.active_field = ActiveField::None;
                });
                draw(cx);

                // 2. Alt+N opens New Task modal; empty title shows validation toast while modal stays open
                dispatch(cx, alt_key("n"));
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(view.modal, ActiveModal::EditTask { editing_uid: None });
                    view.commit_task_draft(cx);
                    assert_eq!(view.modal, ActiveModal::EditTask { editing_uid: None });
                    assert!(view.toast_msg.is_some());

                    // Fill Priority, Flagged, List, Due Date, Time, Notes and save
                    view.draft.title = "Modal Created Task".to_string();
                    view.draft.priority = TaskPriority::High;
                    view.draft.flagged = true;
                    view.draft.list_id = "list-work".to_string();
                    view.draft.due_date_str = "2026-12-29".to_string();
                    view.draft.due_time_str = "15:30".to_string();
                    view.draft.alert_minutes = Some(30);
                    view.draft.notes = "Ship clean release".to_string();
                    view.commit_task_draft(cx);
                    assert_eq!(view.modal, ActiveModal::None);
                    let created = view
                        .workspace
                        .tasks
                        .iter()
                        .find(|t| t.title == "Modal Created Task")
                        .expect("modal task created");
                    assert_eq!(created.priority, TaskPriority::High);
                    assert!(created.flagged);
                    assert_eq!(created.list_id, "list-work");
                    assert_eq!(created.due_time, Some(CivilTime { hour: 15, minute: 30 }));
                    assert_eq!(created.alert_minutes, Some(30));
                    assert_eq!(created.notes, "Ship clean release");
                });
                draw(cx);

                // 3. Edit Task modal via Alt+E, Inspector Edit button, double-click, and context menu
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_task_uid = Some("task-seed".to_string());
                    view.active_field = ActiveField::None;
                    view.rebuild_menus();
                    cx.notify();
                });
                draw(cx);

                // Alt+E opens EditTask for selected task
                dispatch(cx, alt_key("e"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditTask {
                            editing_uid: Some("task-seed".to_string())
                        }
                    );
                    view.close_modal();
                });
                draw(cx);

                // Double-clicking a task row opens EditTask modal
                dispatch(cx, mouse_down_clicks(MouseButton::Left, 400.0, 150.0, 2));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        matches!(view.modal, ActiveModal::EditTask { editing_uid: Some(_) }),
                        "double-clicking a task row must open EditTask modal"
                    );
                    view.close_modal();
                });
                draw(cx);

                // Right-click context menu on open task row -> Edit Task
                dispatch(cx, mouse_down(MouseButton::Right, 400.0, 150.0));
                draw(cx);
                let ctx_pos = handle
                    .update(cx, |view, _, _| view.context_menu.as_ref().map(|p| (p.x, p.y)))
                    .unwrap()
                    .expect("right-click on open task row must open context menu");
                // Item 1 in context menu is "Edit Task" (item 0 is Mark Complete, ~22px per row)
                dispatch(
                    cx,
                    mouse_down(MouseButton::Left, ctx_pos.0 + 40.0, ctx_pos.1 + 36.0),
                );
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        matches!(view.modal, ActiveModal::EditTask { editing_uid: Some(_) }),
                        "context menu Edit Task must open EditTask modal"
                    );
                    view.close_modal();
                });
                draw(cx);

                // Row checkbox (task-chk) toggles completion
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_task_uid = Some("task-seed".to_string());
                    view.rebuild_menus();
                    cx.notify();
                });
                draw(cx);
                // Click task-chk circle on the first open row using exact measured row bounds
                let (chk_x, chk_y) = handle
                    .update(cx, |view, _, _| {
                        let b = view
                            .task_list_scroll
                            .bounds_for_item(0)
                            .expect("first task row bounds measured");
                        (f32::from(b.origin.x) + 19.0, f32::from(b.center().y))
                    })
                    .unwrap();
                dispatch(cx, mouse_down(MouseButton::Left, chk_x, chk_y));
                let _ = handle.update(cx, |view, _, _| {
                    let done_cnt = view.workspace.tasks.iter().filter(|t| t.completed).count();
                    assert_eq!(done_cnt, 1, "clicking row checkbox must toggle completion");
                });
                draw(cx);
                // Reset all tasks to incomplete before testing Inspector Edit & Toggle Complete
                let _ = handle.update(cx, |view, _, cx| {
                    for t in &mut view.workspace.tasks {
                        t.completed = false;
                    }
                    view.selected_task_uid = Some("task-seed".to_string());
                    view.rebuild_menus();
                    cx.notify();
                });
                draw(cx);

                // Inspector Edit button opens EditTask modal and saves edit
                // Inspector bottom buttons are at y ~ 632 (Mark Complete | Edit | Delete)
                dispatch(cx, mouse_down(MouseButton::Left, 955.0, 632.0));
                dispatch(cx, mouse_up(MouseButton::Left, 955.0, 632.0));
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::EditTask {
                            editing_uid: Some("task-seed".to_string())
                        }
                    );
                    view.draft.title = "Edited Seed Task".to_string();
                    view.commit_task_draft(cx);
                    assert_eq!(
                        view.workspace.task_by_uid("task-seed").unwrap().title,
                        "Edited Seed Task"
                    );
                });
                draw(cx);

                // 4. Toggle Complete (Alt+D & Inspector button) + dynamic Task menu label
                let _ = handle.update(cx, |view, _, _| {
                    let task_menu_label = match &view.menu_state.menus[3].items[0] {
                        MenuItem::Action { label, .. } => label.clone(),
                        _ => String::new(),
                    };
                    assert_eq!(task_menu_label, "Mark Complete");
                });
                dispatch(cx, alt_key("d"));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(view.workspace.task_by_uid("task-seed").unwrap().completed);
                    let task_menu_label = match &view.menu_state.menus[3].items[0] {
                        MenuItem::Action { label, .. } => label.clone(),
                        _ => String::new(),
                    };
                    assert_eq!(
                        task_menu_label, "Mark Incomplete",
                        "Task menu must dynamically switch to Mark Incomplete for completed task"
                    );
                });
                draw(cx);
                // Click Inspector Mark Incomplete button to toggle back to incomplete
                dispatch(cx, mouse_down(MouseButton::Left, 855.0, 632.0));
                dispatch(cx, mouse_up(MouseButton::Left, 855.0, 632.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(!view.workspace.task_by_uid("task-seed").unwrap().completed);
                });
                draw(cx);

                // 5. Delete NEVER deletes immediately — opens ConfirmDelete modal
                let count_before = handle
                    .update(cx, |view, _, _| view.workspace.tasks.len())
                    .unwrap();

                // Via Inspector Delete button
                dispatch(cx, mouse_down(MouseButton::Left, 1020.0, 632.0));
                dispatch(cx, mouse_up(MouseButton::Left, 1020.0, 632.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(
                        view.modal,
                        ActiveModal::ConfirmDelete {
                            uid: "task-seed".to_string(),
                            title: "Edited Seed Task".to_string(),
                        }
                    );
                    assert_eq!(view.workspace.tasks.len(), count_before);
                });
                // Escape cancels safely
                dispatch(cx, key_down("escape"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.modal, ActiveModal::None);
                    assert_eq!(view.workspace.tasks.len(), count_before);
                });
                draw(cx);

                // Via Top Menu Bar Edit -> Delete -> ConfirmDelete -> Cancel preserves task
                dispatch(cx, mouse_down(MouseButton::Left, 48.0, 10.0));
                draw(cx);
                dispatch(cx, mouse_down(MouseButton::Left, 65.0, 84.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        matches!(view.modal, ActiveModal::ConfirmDelete { .. }),
                        "Edit -> Delete must open ConfirmDelete"
                    );
                    view.close_modal();
                    assert_eq!(view.workspace.tasks.len(), count_before);
                });
                draw(cx);

                // Via Right-click context menu Delete -> ConfirmDelete -> Cancel preserves task
                dispatch(cx, mouse_down(MouseButton::Right, 400.0, 150.0));
                draw(cx);
                let ctx_pos = handle
                    .update(cx, |view, _, _| view.context_menu.as_ref().map(|p| (p.x, p.y)))
                    .unwrap()
                    .expect("context menu open for delete");
                dispatch(
                    cx,
                    mouse_down(MouseButton::Left, ctx_pos.0 + 40.0, ctx_pos.1 + 114.0),
                );
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        matches!(view.modal, ActiveModal::ConfirmDelete { .. }),
                        "context menu Delete must open ConfirmDelete"
                    );
                    view.close_modal();
                    assert_eq!(view.workspace.tasks.len(), count_before);
                });
                draw(cx);

                // Via Keyboard Delete key -> opens ConfirmDelete -> Enter confirms & deletes
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_task_uid = Some("task-seed".to_string());
                    view.rebuild_menus();
                    cx.notify();
                });
                dispatch(cx, key_down("delete"));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(matches!(view.modal, ActiveModal::ConfirmDelete { .. }));
                    assert_eq!(view.workspace.tasks.len(), count_before);
                });
                dispatch(cx, key_down("enter"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.modal, ActiveModal::None);
                    assert!(view.workspace.task_by_uid("task-seed").is_none());
                    assert_eq!(view.workspace.tasks.len(), count_before - 1);
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "tasks full CRUD test must finish");
        let reloaded = store.load_workspace().unwrap();
        assert!(reloaded.task_by_uid("task-seed").is_none());
        assert!(reloaded.tasks.iter().any(|t| t.title == "Quick Added Task"));
        assert!(reloaded.tasks.iter().any(|t| {
            t.title == "Modal Created Task"
                && t.priority == TaskPriority::High
                && t.flagged
                && t.list_id == "list-work"
        }));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tasks_inspector_sidebar_search_guards_context_menu_and_scrolling() {
        let tmp = std::env::temp_dir().join(format!("renku_tasks_full_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let store = CalendarStore::new(tmp.clone());
        let mut ws = CalendarWorkspace::new_default();
        let today = CivilDate::new(2026, 12, 29).unwrap();

        for i in 0..15 {
            ws.task_lists.push(TaskList {
                id: format!("list-extra-{i}"),
                account_id: "local".to_string(),
                name: format!("Project {i}"),
                color_rgb: PALETTE_COLORS[i % PALETTE_COLORS.len()],
                remote_href: String::new(),
            });
        }

        for i in 0..24 {
            let mut t = TaskItem::new("list-inbox", format!("Task Item {i:02}")).unwrap();
            t.uid = format!("tk-{i:02}");
            t.due_date = Some(today);
            if i == 0 {
                for s in 0..16 {
                    t.subtasks
                        .push(Subtask::new(format!("Subtask step {s}"), false).unwrap());
                }
            }
            if i == 23 {
                t.completed = true;
                t.title = "Completed Milestone".to_string();
            }
            ws.tasks.push(t);
        }
        store.save_workspace(&ws).unwrap();

        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1080.0), px(540.0)), cx);
            let cfg = TasksLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                reference_date: Some(today),
                demo_mode: false,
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
                    cx.new(|cx| TasksView::new(theme, catalog, cfg, window, cx))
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

                // 1. Inspector Priority (Low/Med/High), Subtask add + toggle, Flag (Alt+G), Copy Title (Alt+C)
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_task_uid = Some("tk-00".to_string());
                    view.set_task_priority(TaskPriority::Low, cx);
                    assert_eq!(
                        view.workspace.task_by_uid("tk-00").unwrap().priority,
                        TaskPriority::Low
                    );
                    view.set_task_priority(TaskPriority::Medium, cx);
                    assert_eq!(
                        view.workspace.task_by_uid("tk-00").unwrap().priority,
                        TaskPriority::Medium
                    );
                    view.set_task_priority(TaskPriority::High, cx);
                    assert_eq!(
                        view.workspace.task_by_uid("tk-00").unwrap().priority,
                        TaskPriority::High
                    );
                    view.active_field = ActiveField::SubtaskAdd;
                    view.insert_into_active_field("Final verification");
                    view.commit_subtask_add(cx);
                    assert_eq!(view.workspace.task_by_uid("tk-00").unwrap().subtasks.len(), 17);
                    // Guard: Alt+N while in SubtaskAdd must NOT open modal
                });
                dispatch(cx, alt_key("n"));
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(view.modal, ActiveModal::None);
                    // Guard: Alt+D while in QuickAdd must NOT toggle completion
                    view.active_field = ActiveField::QuickAdd;
                    cx.notify();
                });
                dispatch(cx, alt_key("d"));
                let _ = handle.update(cx, |view, _, cx| {
                    assert!(!view.workspace.task_by_uid("tk-00").unwrap().completed);
                    // Toggle first subtask via E2E action / state and persist
                    view.run_e2e_action(E2eAction::Cmd("toggle-subtask 0".to_string()), cx);
                    assert!(view.workspace.task_by_uid("tk-00").unwrap().subtasks[0].completed);
                    view.active_field = ActiveField::None;
                });
                dispatch(cx, alt_key("g"));
                dispatch(cx, alt_key("c"));
                let _ = handle.update(cx, |view, _, cx| {
                    assert!(view.workspace.task_by_uid("tk-00").unwrap().flagged);
                    assert_eq!(
                        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                        Some("Task Item 00")
                    );
                });

                // 2. Smart list cards + Sort cycling
                let _ = handle.update(cx, |view, _, cx| {
                    view.dispatch_cmd(TaskCmd::FilterScheduled, cx);
                    assert_eq!(view.smart_filter, Some(SmartListFilter::Scheduled));
                    view.dispatch_cmd(TaskCmd::FilterAll, cx);
                    assert_eq!(view.smart_filter, Some(SmartListFilter::All));
                    view.dispatch_cmd(TaskCmd::FilterFlagged, cx);
                    assert_eq!(view.smart_filter, Some(SmartListFilter::Flagged));
                    view.dispatch_cmd(TaskCmd::FilterCompleted, cx);
                    assert_eq!(view.smart_filter, Some(SmartListFilter::Completed));
                    view.dispatch_cmd(TaskCmd::FilterToday, cx);
                    assert_eq!(view.smart_filter, Some(SmartListFilter::Today));

                    assert_eq!(view.sort_order, TaskSortOrder::DueDate);
                    view.dispatch_cmd(TaskCmd::CycleSort, cx);
                    assert_eq!(view.sort_order, TaskSortOrder::Priority);
                    view.dispatch_cmd(TaskCmd::CycleSort, cx);
                    assert_eq!(view.sort_order, TaskSortOrder::Title);
                    view.dispatch_cmd(TaskCmd::CycleSort, cx);
                    assert_eq!(view.sort_order, TaskSortOrder::DueDate);
                });

                // 3. + Add List empty validation toast + valid list creation
                let _ = handle.update(cx, |view, _, cx| {
                    view.dispatch_cmd(TaskCmd::OpenAddList, cx);
                    assert_eq!(view.modal, ActiveModal::AddList);
                    view.toast_msg = None;
                    view.commit_add_list(cx);
                    assert_eq!(view.modal, ActiveModal::AddList);
                    assert!(
                        view.toast_msg.is_some(),
                        "empty AddList submit must show validation toast"
                    );
                    view.new_list_name = "Releases".to_string();
                    view.commit_add_list(cx);
                    assert_eq!(view.modal, ActiveModal::None);
                    let rel_id = view
                        .workspace
                        .task_lists
                        .iter()
                        .find(|l| l.name == "Releases")
                        .expect("Releases list created")
                        .id
                        .clone();
                    // Move tk-00 to the new Releases list via EditTask modal
                    view.dispatch_cmd(TaskCmd::FilterToday, cx);
                    view.selected_task_uid = Some("tk-00".to_string());
                    view.open_edit_task_modal(cx);
                    view.draft.list_id = rel_id.clone();
                    view.commit_task_draft(cx);
                    assert_eq!(view.workspace.open_count_for_list(&rel_id), 1);
                });
                draw(cx);

                // 4. Search filtering + ensure_valid_selection (on type & backspace) + shortcut guards + x clear button
                let _ = handle.update(cx, |view, _, cx| {
                    view.selected_task_uid = Some("tk-00".to_string());
                    view.dispatch_cmd(TaskCmd::FocusSearch, cx);
                    view.insert_into_active_field("Completed Milestone");
                    assert_eq!(
                        view.selected_task_uid.as_deref(),
                        Some("tk-23"),
                        "search text change must call ensure_valid_selection()"
                    );
                    cx.notify();
                });
                draw(cx);
                // Global shortcuts Alt+N/E/D/G/L/1..5 must NOT fire while typing in Search!
                for k in ["n", "e", "d", "g", "l", "1", "2", "3", "4", "5"] {
                    dispatch(cx, alt_key(k));
                }
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.modal, ActiveModal::None);
                    assert_eq!(view.active_field, ActiveField::Search);
                    assert!(view.workspace.task_by_uid("tk-23").unwrap().completed);
                });
                // Right-click on completed row (done-row) opens context menu
                dispatch(cx, mouse_down(MouseButton::Right, 400.0, 185.0));
                draw(cx);
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        view.context_menu.is_some(),
                        "right-click on completed done-row must open context menu"
                    );
                    view.context_menu = None;
                });
                // Backspace in Search syncs selection when non-matching suffix is removed
                let _ = handle.update(cx, |view, _, cx| {
                    view.insert_into_active_field("ZZZ");
                    assert_eq!(view.selected_task_uid, None);
                    view.backspace_active_field();
                    view.backspace_active_field();
                    view.backspace_active_field();
                    assert_eq!(
                        view.selected_task_uid.as_deref(),
                        Some("tk-23"),
                        "backspacing search text must restore valid selection"
                    );
                    cx.notify();
                });
                draw(cx);
                // Click the clear-search '×' button inside the search box (x ~ 218, y ~ 44)
                dispatch(cx, mouse_down(MouseButton::Left, 218.0, 44.0));
                dispatch(cx, mouse_up(MouseButton::Left, 218.0, 44.0));
                let _ = handle.update(cx, |view, _, _| {
                    assert!(
                        view.search_query.is_empty(),
                        "clicking clear-search × button must clear search query"
                    );
                });
                draw(cx);

                // 5. Up/Down arrow navigation when not editing a modal
                let _ = handle.update(cx, |view, _, cx| {
                    view.active_field = ActiveField::None;
                    view.selected_task_uid = Some("tk-00".to_string());
                    cx.notify();
                });
                dispatch(cx, key_down("down"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.selected_task_uid.as_deref(), Some("tk-01"));
                });
                dispatch(cx, key_down("up"));
                let _ = handle.update(cx, |view, _, _| {
                    assert_eq!(view.selected_task_uid.as_deref(), Some("tk-00"));
                });
                draw(cx);

                // 6. All 3 panes (Sidebar Lists, Center Task List, Inspector Details) are scrollable
                let (sb_max, list_max, insp_max) = handle
                    .update(cx, |view, _, _| {
                        (
                            view.sidebar_lists_scroll.max_offset().y,
                            view.task_list_scroll.max_offset().y,
                            view.inspector_scroll.max_offset().y,
                        )
                    })
                    .unwrap();
                assert!(sb_max > px(0.0), "sidebar lists must overflow/scroll");
                assert!(list_max > px(0.0), "center task list must overflow/scroll");
                assert!(insp_max > px(0.0), "inspector details must overflow/scroll");

                dispatch(cx, scroll_wheel(100.0, 380.0, -80.0));
                dispatch(cx, scroll_wheel(450.0, 300.0, -80.0));
                dispatch(cx, scroll_wheel(940.0, 300.0, -80.0));
                draw(cx);
                let _ = handle.update(cx, |view, _, _| {
                    assert!(view.sidebar_lists_scroll.offset().y < px(0.0));
                    assert!(view.task_list_scroll.offset().y < px(0.0));
                    assert!(view.inspector_scroll.offset().y < px(0.0));
                });

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "tasks full matrix test must finish");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tasks_caret_blink_arms_on_focus_disarms_idle_and_today_dot_is_visible() {
        // Verify Today tile dot has high contrast in both light and dark themes
        assert_eq!(smart_card_dot_color(SmartListFilter::Today, false), COLOR_BLUE);
        assert_eq!(smart_card_dot_color(SmartListFilter::Today, true), 0x5C9EFF);
        assert_ne!(
            smart_card_dot_color(SmartListFilter::Today, false),
            soft_tint_rgb(COLOR_BLUE, 0xFFFFFF, false)
        );
        assert_ne!(
            smart_card_dot_color(SmartListFilter::Today, true),
            soft_tint_rgb(COLOR_BLUE, 0x262930, true)
        );

        let tmp = std::env::temp_dir().join("renku_tasks_caret_blink_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let today = CivilDate::new(2026, 4, 21).unwrap();
        let platform = RenkuPlatform::new_headless_software(2);
        let data_dir = tmp.clone();
        let passed = std::rc::Rc::new(std::cell::Cell::new(false));
        let passed_app = passed.clone();

        Application::with_platform(platform).run(move |cx| {
            let bounds = Bounds::centered(None, size(px(1040.0), px(640.0)), cx);
            let cfg = TasksLaunchConfig {
                data_dir: Some(data_dir),
                e2e_actions_path: None,
                reference_date: Some(today),
                demo_mode: true,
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
                    let catalog = Catalog::load_for_locale(Some("fr"));
                    cx.new(|cx| TasksView::new(theme, catalog, cfg, window, cx))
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

                // Initially unfocused -> 0 Hz idle disarm
                draw(cx);
                let _ = handle.update(cx, |view, _, cx| {
                    assert_eq!(view.active_field, ActiveField::None);
                    assert!(
                        !view.caret_blink.is_timer_armed(),
                        "unfocused TasksView must stay at 0 Hz idle"
                    );

                    // Focus Search box -> caret timer arms and caret is visible
                    view.dispatch_cmd(TaskCmd::FocusSearch, cx);
                    assert_eq!(view.active_field, ActiveField::Search);
                });
                draw(cx);
                let _ = handle.update(cx, |view, _, cx| {
                    assert!(
                        view.caret_blink.is_timer_armed(),
                        "focused Search box must arm CaretBlinkState timer"
                    );
                    assert!(view.caret_blink.is_visible());

                    // Focus QuickAdd and SubtaskAdd -> stay armed
                    view.set_active_field(ActiveField::QuickAdd);
                    cx.notify();
                });
                draw(cx);
                let _ = handle.update(cx, |view, _, cx| {
                    assert!(view.caret_blink.is_timer_armed());
                    view.set_active_field(ActiveField::SubtaskAdd);
                    cx.notify();
                });
                draw(cx);
                let _ = handle.update(cx, |view, _, cx| {
                    assert!(view.caret_blink.is_timer_armed());

                    // Open EditTask modal and test localized French date/time validation errors
                    view.open_new_task_modal(cx);
                    view.draft.title = "Tâche test".to_string();
                    view.draft.due_date_str = "not-a-date".to_string();
                    view.commit_task_draft(cx);
                    let err_date = view
                        .toast_msg
                        .as_ref()
                        .map(|(m, _)| m.as_str())
                        .unwrap_or("");
                    assert_eq!(err_date, "Date d’échéance invalide (format AAAA-MM-JJ)");

                    view.draft.due_date_str = "2026-04-21".to_string();
                    view.draft.due_time_str = "99:99".to_string();
                    view.commit_task_draft(cx);
                    let err_time = view
                        .toast_msg
                        .as_ref()
                        .map(|(m, _)| m.as_str())
                        .unwrap_or("");
                    assert_eq!(err_time, "Heure d’échéance invalide (format HH:MM)");

                    // Closing modal returns to ActiveField::None and disarms caret blink (0 Hz)
                    view.close_modal();
                    assert_eq!(view.active_field, ActiveField::None);
                    assert!(
                        !view.caret_blink.is_timer_armed(),
                        "closing modal must disarm CaretBlinkState immediately"
                    );
                });
                draw(cx);

                passed_win.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

        assert!(passed.get(), "tasks caret blink & i18n test must finish");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
