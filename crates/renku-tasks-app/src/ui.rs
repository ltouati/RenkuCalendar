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
    KeyDownEvent, MouseButton, ParentElement, Render, Styled, Window, div, img, px, rgb, rgba,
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
    HaikuTheme, MenuBarState, MenuItem, TopMenu, drain_evicted_aa_images, renku_menu_bar_backdrop,
    renku_menu_bar_interactive, renku_popup_menu_items,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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
    AddList,
}

#[derive(Debug, Clone, Default)]
struct TaskDraft {
    title: String,
    due_date_str: String,
    due_time_str: String,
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
    modal: ActiveModal,
    draft: TaskDraft,
    context_menu: Option<ContextMenuPopup>,
    toast_msg: Option<(String, Instant)>,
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
            modal: ActiveModal::None,
            draft: TaskDraft::default(),
            context_menu: None,
            toast_msg: None,
        };
        view.rebuild_menus();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep = this
                    .update(cx, |v, cx| {
                        if let Some((_, until)) = &v.toast_msg
                            && Instant::now() >= *until
                        {
                            v.toast_msg = None;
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

    fn ensure_valid_selection(&mut self) {
        let visible: Vec<String> = self
            .workspace
            .filtered_tasks(
                self.smart_filter,
                self.selected_list_id.as_deref(),
                self.today,
                &self.search_query,
                self.sort_order,
                true,
            )
            .into_iter()
            .map(|t| t.uid.clone())
            .collect();
        if let Some(ref cur) = self.selected_task_uid
            && visible.iter().any(|id| id == cur)
        {
            return;
        }
        self.selected_task_uid = visible.into_iter().next();
    }

    fn rebuild_menus(&mut self) {
        let has_sel = self.selected_task().is_some();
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
                        MenuItem::action(self.tr("Delete")).with_enabled(has_sel),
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
                        MenuItem::action(self.tr("Mark Complete"))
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
        self.active_field = ActiveField::None;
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
            priority: TaskPriority::Medium,
            flagged: self.smart_filter == Some(SmartListFilter::Flagged),
            list_id: self.default_list_id(),
            notes: String::new(),
        };
        self.modal = ActiveModal::EditTask { editing_uid: None };
        self.active_field = ActiveField::EditTitle;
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
            priority: t.priority,
            flagged: t.flagged,
            list_id: t.list_id,
            notes: t.notes,
        };
        self.modal = ActiveModal::EditTask {
            editing_uid: Some(t.uid),
        };
        self.active_field = ActiveField::EditTitle;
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
                    self.show_toast("Invalid due date (use YYYY-MM-DD)");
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
                    self.show_toast("Invalid due time (use HH:MM)");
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

    fn commit_add_list(&mut self, cx: &mut Context<Self>) {
        let name = self.new_list_name.trim().to_string();
        if name.is_empty() {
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
            TaskCmd::DeleteSelected => {
                if let Some(uid) = self.selected_task_uid.take() {
                    self.workspace.tasks.retain(|t| t.uid != uid);
                    self.persist_if_writable();
                    self.ensure_valid_selection();
                    self.rebuild_menus();
                    cx.notify();
                }
            }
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
                self.active_field = ActiveField::Search;
                cx.notify();
            }
            TaskCmd::OpenAddList => {
                self.new_list_name.clear();
                self.modal = ActiveModal::AddList;
                self.active_field = ActiveField::NewListName;
                cx.notify();
            }
            TaskCmd::Quit => cx.quit(),
        }
    }

    fn select_smart(&mut self, filter: SmartListFilter, cx: &mut Context<Self>) {
        self.smart_filter = Some(filter);
        self.selected_list_id = None;
        self.active_field = ActiveField::None;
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
                "quick-add" => {
                    self.active_field = ActiveField::QuickAdd;
                    cx.notify();
                }
                "toggle-done" => self.dispatch_cmd(TaskCmd::ToggleComplete, cx),
                "today" => self.dispatch_cmd(TaskCmd::FilterToday, cx),
                "all" => self.dispatch_cmd(TaskCmd::FilterAll, cx),
                "flagged" => self.dispatch_cmd(TaskCmd::FilterFlagged, cx),
                "quit" => self.dispatch_cmd(TaskCmd::Quit, cx),
                _ => {}
            },
            E2eAction::Marker(path) => {
                let open = self.workspace.tasks.iter().filter(|t| !t.completed).count();
                let done = self.workspace.tasks.iter().filter(|t| t.completed).count();
                let content = format!(
                    "tasks={} open={} completed={}\n",
                    self.workspace.tasks.len(),
                    open,
                    done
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
                    self.active_field = ActiveField::None;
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
                self.active_field = FIELDS[next];
                cx.notify();
            }
            "enter" | "return" => match self.modal {
                ActiveModal::EditTask { .. } => self.commit_task_draft(cx),
                ActiveModal::AddList => self.commit_add_list(cx),
                ActiveModal::None => match self.active_field {
                    ActiveField::QuickAdd => self.commit_quick_add(cx),
                    ActiveField::SubtaskAdd => self.commit_subtask_add(cx),
                    _ => {}
                },
            },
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
            match key {
                "q" => self.dispatch_cmd(TaskCmd::Quit, cx),
                "n" if !in_modal => self.dispatch_cmd(TaskCmd::NewTask, cx),
                "e" if !in_modal => self.dispatch_cmd(TaskCmd::EditSelected, cx),
                "d" if !in_modal => self.dispatch_cmd(TaskCmd::ToggleComplete, cx),
                "g" if !in_modal => self.dispatch_cmd(TaskCmd::ToggleFlag, cx),
                "c" if !in_modal && self.active_field == ActiveField::None => {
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
                "l" if !in_modal => self.dispatch_cmd(TaskCmd::OpenAddList, cx),
                "1" if !in_modal => self.dispatch_cmd(TaskCmd::FilterToday, cx),
                "2" if !in_modal => self.dispatch_cmd(TaskCmd::FilterScheduled, cx),
                "3" if !in_modal => self.dispatch_cmd(TaskCmd::FilterAll, cx),
                "4" if !in_modal => self.dispatch_cmd(TaskCmd::FilterFlagged, cx),
                "5" if !in_modal => self.dispatch_cmd(TaskCmd::FilterCompleted, cx),
                _ => {}
            }
            return;
        }
        if matches!(key, "tab" | "enter" | "return" | "backspace") {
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
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => self.search_query.clear(),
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
        let clean: String = sanitize_display_text(text, false)
            .chars()
            .take(512)
            .collect();
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => self.search_query.push_str(&clean),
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
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => {
                self.search_query.pop();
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
                            this.active_field = ActiveField::Search;
                            cx.notify();
                        }),
                    )
                    .child(
                        img(task_icon_image(TaskIcon::Search, s(13.0) as u32, muted))
                            .w(px(s(13.0)))
                            .h(px(s(13.0))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_size(px(small_sz))
                            .text_color(rgb(if self.search_query.is_empty() { muted } else { fg }))
                            .child(if self.search_query.is_empty() {
                                self.tr("Search tasks…").to_string()
                            } else {
                                self.search_query.clone()
                            }),
                    ),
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
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    this.dispatch_cmd(TaskCmd::CycleSort, cx);
                                }),
                            )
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
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    this.dispatch_cmd(TaskCmd::NewTask, cx);
                                }),
                            )
                            .child(self.tr("+ New Task").to_string()),
                    ),
            );

        // 3. Left Sidebar: 2×2 Smart Summary Cards + Lists + Footer
        let sidebar = self.render_sidebar(bg_sidebar, bg_card, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx);

        // 4. Center Task List Pane
        let center = self.render_center_list(bg_list, bg_card, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx);

        // 5. Right Inspector Panel
        let inspector = self.render_inspector(bg_inspector, bg_card, border, hairline, fg, muted, accent, danger, dark, font_sz, small_sz, xs_sz, s, cx);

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

        if let Some((ref msg, _)) = self.toast_msg {
            root = root.child(
                div()
                    .absolute()
                    .bottom(px(s(14.0)))
                    .right(px(s(18.0)))
                    .px(px(s(12.0)))
                    .py(px(s(6.0)))
                    .rounded(px(6.0))
                    .bg(rgb(if dark { 0x262930 } else { 0x1F242D }))
                    .text_size(px(small_sz))
                    .text_color(rgb(0xFFFFFF))
                    .child(msg.clone()),
            );
        }

        if let Some(ref popup) = self.context_menu {
            let x = popup.x;
            let y = popup.y;
            let uid = popup.task_uid.clone();
            let items = vec![
                MenuItem::action(self.tr("Mark Complete")).with_shortcut("Alt+D"),
                MenuItem::action(self.tr("Edit Task")).with_shortcut("Alt+E"),
                MenuItem::action(self.tr("Toggle Flag")).with_shortcut("Alt+G"),
                MenuItem::action(self.tr("Copy Title")).with_shortcut("Alt+C"),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete")),
            ];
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
                    div().absolute().left(px(x)).top(px(y)).child(
                        renku_popup_menu_items(&self.theme, &items, None, s(190.0), move |idx, _ev, _w, cx| {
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
                        }),
                    ),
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
            root = root.child(self.render_modal(bg_card, border, fg, muted, accent, font_sz, small_sz, xs_sz, s, cx));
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
                          dot_color: Option<u32>,
                          count: usize,
                          label: String,
                          cx: &mut Context<Self>| {
            let active = self.selected_list_id.is_none() && self.smart_filter == Some(filter);
            div()
                .id(id)
                .flex_1()
                .h(px(s(76.0)))
                .p(px(s(10.0)))
                .rounded(px(8.0))
                .bg(rgb(if active { sel_bg } else { bg_card }))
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
                .child(match dot_color {
                    Some(c) => div()
                        .w(px(s(10.0)))
                        .h(px(s(10.0)))
                        .rounded(px(s(5.0)))
                        .bg(rgb(c)),
                    None => div().h(px(s(10.0))),
                })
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
                        None,
                        counts.today,
                        self.tr("Today").to_string(),
                        cx,
                    ))
                    .child(smart_card(
                        "sm-sched",
                        SmartListFilter::Scheduled,
                        Some(COLOR_CORAL),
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
                        Some(if dark { 0xA0A5B0 } else { 0x4A4D55 }),
                        counts.all,
                        self.tr("All").to_string(),
                        cx,
                    ))
                    .child(smart_card(
                        "sm-flag",
                        SmartListFilter::Flagged,
                        Some(COLOR_AMBER),
                        counts.flagged,
                        self.tr("Flagged").to_string(),
                        cx,
                    )),
            );

        let mut lists_col = div()
            .flex_1()
            .min_h(px(0.0))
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
                            this.active_field = ActiveField::None;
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
            .flex_1()
            .min_h(px(0.0))
            .overflow_hidden()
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
                        cx.listener(move |this, _ev, _w, cx| {
                            this.selected_task_uid = Some(uid_sel.clone());
                            this.active_field = ActiveField::None;
                            this.context_menu = None;
                            this.rebuild_menus();
                            cx.notify();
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
                let uid_chk = t.uid.clone();
                let uid_sel = t.uid.clone();
                let list_name = self
                    .workspace
                    .task_list_by_id(&t.list_id)
                    .map_or("Inbox", |l| l.name.as_str());
                rows = rows.child(
                    div()
                        .id(("done-row", idx))
                        .px(px(s(10.0)))
                        .py(px(s(7.0)))
                        .flex()
                        .items_center()
                        .gap(px(s(10.0)))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.selected_task_uid = Some(uid_sel.clone());
                                this.active_field = ActiveField::None;
                                this.rebuild_menus();
                                cx.notify();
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
                    .text_size(px(small_sz))
                    .text_color(rgb(if self.quick_add_text.is_empty() && !qa_focused {
                        muted
                    } else {
                        fg
                    }))
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| {
                            this.active_field = ActiveField::QuickAdd;
                            cx.notify();
                        }),
                    )
                    .child(if self.quick_add_text.is_empty() && !qa_focused {
                        self.tr("+ Add a task…").to_string()
                    } else if qa_focused {
                        format!("{}|", self.quick_add_text)
                    } else {
                        self.quick_add_text.clone()
                    }),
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
        font_sz: f32,
        small_sz: f32,
        xs_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut panel = div()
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
                .text_size(px(xs_sz))
                .text_color(rgb(if self.subtask_add_text.is_empty() && !st_focused {
                    muted
                } else {
                    fg
                }))
                .cursor_text()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.active_field = ActiveField::SubtaskAdd;
                        cx.notify();
                    }),
                )
                .child(if self.subtask_add_text.is_empty() && !st_focused {
                    self.tr("+ Add subtask…").to_string()
                } else if st_focused {
                    format!("{}|", self.subtask_add_text)
                } else {
                    self.subtask_add_text.clone()
                }),
        );

        panel = panel.child(
            div()
                .text_size(px((font_sz * 1.15).round()))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(fg))
                .child(task.title.clone()),
        );

        if !task.notes.is_empty() {
            panel = panel.child(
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

        let complete_btn_label = if task.completed {
            self.tr("Mark Incomplete")
        } else {
            self.tr("Mark Complete")
        };

        panel
            .child(meta_card)
            .child(subtasks_card)
            .child(
                div()
                    .mt_auto()
                    .flex()
                    .items_center()
                    .gap(px(s(12.0)))
                    .child(
                        div()
                            .id("task-insp-complete")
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
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    this.dispatch_cmd(TaskCmd::ToggleComplete, cx);
                                }),
                            )
                            .child(complete_btn_label.to_string()),
                    )
                    .child(
                        div()
                            .id("task-insp-del")
                            .text_size(px(small_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(danger))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    this.dispatch_cmd(TaskCmd::DeleteSelected, cx);
                                }),
                            )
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
                        .text_size(px(small_sz))
                        .text_color(rgb(fg))
                        .cursor_text()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.active_field = field;
                                cx.notify();
                            }),
                        )
                        .child(if focused { format!("{val}|") } else { val }),
                )
        };

        let content = match &self.modal {
            ActiveModal::EditTask { editing_uid } => {
                let title_lbl = if editing_uid.is_some() {
                    self.tr("Edit Task")
                } else {
                    self.tr("New Task")
                };
                div()
                    .w(px(s(420.0)))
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
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.close_modal();
                                            cx.notify();
                                        }),
                                    )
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
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.commit_task_draft(cx);
                                        }),
                                    )
                                    .child(self.tr("Save").to_string()),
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
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _ev, _w, cx| {
                                        this.close_modal();
                                        cx.notify();
                                    }),
                                )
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
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _ev, _w, cx| {
                                        this.commit_add_list(cx);
                                    }),
                                )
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
