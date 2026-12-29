// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Native BeOS-style GPUI UI for **Calendar** (`apps/Calendar`):
//! 3-pane layout (mini-calendar + Google/iCloud/CalDAV/Local sidebar,
//! Day/Week/Month/Year views, right event inspector with linked task),
//! native Haiku menu bar, right-click context menu, Add Account modal,
//! and New/Edit Event modal.

use crate::icons::{CalIcon, cal_icon_image};
use gpui::prelude::FluentBuilder;
use gpui::{
    ClipboardItem, Context, FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Render, Styled, Window, div, img, px, rgb, rgba,
};
use renku_calendar_core::datetime::{CivilDate, CivilTime, now_civil_utc, now_unix_secs, today_utc};
use renku_calendar_core::fs_util::{read_regular_text_bounded, sanitize_display_text};
use renku_calendar_core::i18n::Catalog;
use renku_calendar_core::model::{
    AccountCredential, AccountProvider, COLOR_BLUE, CalendarAccount, CalendarEvent,
    CalendarWorkspace, default_data_dir,
};
use renku_calendar_core::rrule::{Frequency, RecurrenceRule};
use renku_calendar_core::secret::{SecretString, random_uuid_v4};
use renku_calendar_core::store::CalendarStore;
use renku_calendar_core::sync::{ParsedUrl, sync_account};
use renku_calendar_core::ui_common::{
    E2eAction, lerp_rgb, parse_e2e_actions, soft_tint_rgb, write_e2e_marker,
};
use renku_kit::{
    HaikuTheme, MenuBarState, MenuItem, TopMenu, drain_evicted_aa_images, renku_menu_bar_backdrop,
    renku_menu_bar_interactive, renku_popup_menu_items,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalendarViewMode {
    Day,
    #[default]
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, Default)]
pub struct CalendarLaunchConfig {
    pub data_dir: Option<PathBuf>,
    pub e2e_actions_path: Option<PathBuf>,
    pub initial_date: Option<CivilDate>,
    pub initial_view: CalendarViewMode,
    pub demo_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalCmd {
    NewEvent,
    EditSelected,
    DeleteSelected,
    CopyTitle,
    CopyDetails,
    ViewDay,
    ViewWeek,
    ViewMonth,
    ViewYear,
    GoToday,
    GoPrev,
    GoNext,
    FocusSearch,
    OpenAddAccount,
    SyncAll,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    Search,
    EvTitle,
    EvDate,
    EvStart,
    EvEnd,
    EvLocation,
    EvNotes,
    AccName,
    AccUrl,
    AccUser,
    AccSecret,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveModal {
    None,
    EditEvent { editing_uid: Option<String> },
    AddAccount,
}

#[derive(Debug, Clone, Default)]
struct EventDraft {
    title: String,
    date_str: String,
    start_str: String,
    end_str: String,
    all_day: bool,
    calendar_id: String,
    location: String,
    notes: String,
    repeat: Option<Frequency>,
    alert_minutes: Option<u32>,
}

#[derive(Debug, Clone)]
struct AccountDraft {
    provider: AccountProvider,
    display_name: String,
    server_url: String,
    username: String,
    secret: SecretString,
    sync_tasks: bool,
}

impl Default for AccountDraft {
    fn default() -> Self {
        Self {
            provider: AccountProvider::CalDav,
            display_name: String::new(),
            server_url: "https://".to_string(),
            username: String::new(),
            secret: SecretString::default(),
            sync_tasks: true,
        }
    }
}

struct ContextMenuPopup {
    x: f32,
    y: f32,
    event_uid: String,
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
    selected_event_uid: Option<String>,
    active_field: ActiveField,
    modal: ActiveModal,
    event_draft: EventDraft,
    account_draft: AccountDraft,
    context_menu: Option<ContextMenuPopup>,
    syncing: bool,
    toast_msg: Option<(String, Instant)>,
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

        let today = config.initial_date.unwrap_or_else(today_utc);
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
            selected_event_uid,
            active_field: ActiveField::None,
            modal: ActiveModal::None,
            event_draft: EventDraft::default(),
            account_draft: AccountDraft::default(),
            context_menu: None,
            syncing: false,
            toast_msg: None,
        };
        view.rebuild_menus();

        // 1s ticker to clear expired toasts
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
        }
    }

    fn selected_event(&self) -> Option<&CalendarEvent> {
        let uid = self.selected_event_uid.as_deref()?;
        self.workspace.event_by_uid(uid)
    }

    fn rebuild_menus(&mut self) {
        let has_sel = self.selected_event().is_some();
        type MenuGroup = (String, Vec<(MenuItem, Option<CalCmd>)>);
        let groups: Vec<MenuGroup> = vec![
            (
                self.tr("File").to_string(),
                vec![
                    (
                        MenuItem::action(self.tr("New Event")).with_shortcut("Alt+N"),
                        Some(CalCmd::NewEvent),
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
                        MenuItem::action(self.tr("Edit Event"))
                            .with_shortcut("Alt+E")
                            .with_enabled(has_sel),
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
                        MenuItem::action(self.tr("Delete")).with_enabled(has_sel),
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

    fn close_modal(&mut self) {
        self.account_draft.secret.clear();
        self.modal = ActiveModal::None;
        self.active_field = ActiveField::None;
    }

    fn open_new_event_modal(&mut self, cx: &mut Context<Self>) {
        let cal_id = self
            .workspace
            .calendars
            .iter()
            .find(|c| !c.read_only)
            .map(|c| c.id.clone())
            .unwrap_or_else(|| "cal-personal".to_string());
        self.event_draft = EventDraft {
            title: String::new(),
            date_str: self.focus_date.to_iso(),
            start_str: "14:00".to_string(),
            end_str: "15:00".to_string(),
            all_day: false,
            calendar_id: cal_id,
            location: String::new(),
            notes: String::new(),
            repeat: None,
            alert_minutes: Some(15),
        };
        self.modal = ActiveModal::EditEvent { editing_uid: None };
        self.active_field = ActiveField::EvTitle;
        self.context_menu = None;
        cx.notify();
    }

    fn open_edit_event_modal(&mut self, cx: &mut Context<Self>) {
        let Some(ev) = self.selected_event().cloned() else {
            return;
        };
        self.event_draft = EventDraft {
            title: ev.title,
            date_str: ev.start_date.to_iso(),
            start_str: ev.start_time.to_hhmm(),
            end_str: ev.end_time.to_hhmm(),
            all_day: ev.all_day,
            calendar_id: ev.calendar_id,
            location: ev.location,
            notes: ev.notes,
            repeat: ev.rrule.map(|r| r.freq),
            alert_minutes: ev.alert_minutes,
        };
        self.modal = ActiveModal::EditEvent {
            editing_uid: Some(ev.uid),
        };
        self.active_field = ActiveField::EvTitle;
        self.context_menu = None;
        cx.notify();
    }

    fn open_add_account_modal(&mut self, cx: &mut Context<Self>) {
        self.account_draft = AccountDraft {
            provider: AccountProvider::CalDav,
            display_name: "Nextcloud".to_string(),
            server_url: "https://cloud.example.org/remote.php/dav/".to_string(),
            username: String::new(),
            secret: SecretString::default(),
            sync_tasks: true,
        };
        self.modal = ActiveModal::AddAccount;
        self.active_field = ActiveField::AccUrl;
        self.context_menu = None;
        cx.notify();
    }

    fn select_account_provider(&mut self, provider: AccountProvider, cx: &mut Context<Self>) {
        self.account_draft.secret.clear();
        self.account_draft.provider = provider;
        self.account_draft.server_url = provider.default_server_url().to_string();
        self.account_draft.display_name = match provider {
            AccountProvider::GoogleCalendar => "Google Calendar".to_string(),
            AccountProvider::AppleIcloud => "iCloud".to_string(),
            AccountProvider::CalDav => "CalDAV".to_string(),
            AccountProvider::IcsSubscription => "Subscribed Calendar".to_string(),
            AccountProvider::Local => "On This Computer".to_string(),
        };
        self.active_field = match provider {
            AccountProvider::GoogleCalendar | AccountProvider::AppleIcloud => ActiveField::AccUser,
            _ => ActiveField::AccUrl,
        };
        cx.notify();
    }

    fn commit_event_draft(&mut self, cx: &mut Context<Self>) {
        let ActiveModal::EditEvent { editing_uid } = self.modal.clone() else {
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
            self.show_toast("Invalid date (use YYYY-MM-DD)");
            cx.notify();
            return;
        };
        let Some(start_t) = CivilTime::parse(&self.event_draft.start_str) else {
            self.show_toast("Invalid start time (use HH:MM)");
            cx.notify();
            return;
        };
        let Some(end_t) = CivilTime::parse(&self.event_draft.end_str) else {
            self.show_toast("Invalid end time (use HH:MM)");
            cx.notify();
            return;
        };
        if !self.event_draft.all_day && end_t < start_t {
            self.show_toast("End time must be after start time");
            cx.notify();
            return;
        }
        let clean_title = sanitize_display_text(&title, false);
        let clean_loc = sanitize_display_text(self.event_draft.location.trim(), false);
        let clean_notes = sanitize_display_text(&self.event_draft.notes, true);
        let rrule = self.event_draft.repeat.map(|f| match f {
            Frequency::Daily => RecurrenceRule::daily(),
            Frequency::Weekly => RecurrenceRule::weekly_on(date.weekday_mon0()),
            Frequency::Monthly => RecurrenceRule::monthly(),
            Frequency::Yearly => RecurrenceRule::yearly(),
        });

        if let Some(uid) = editing_uid {
            if let Some(ev) = self.workspace.event_by_uid_mut(&uid) {
                let prev_span = ev
                    .end_date
                    .days_since_epoch()
                    .saturating_sub(ev.start_date.days_since_epoch())
                    .max(0);
                ev.title = clean_title;
                ev.start_date = date;
                ev.end_date = date.add_days(prev_span);
                ev.start_time = start_t;
                ev.end_time = end_t;
                ev.all_day = self.event_draft.all_day;
                ev.calendar_id = self.event_draft.calendar_id.clone();
                ev.location = clean_loc;
                ev.notes = clean_notes;
                ev.rrule = rrule;
                ev.alert_minutes = self.event_draft.alert_minutes;
                ev.modified_unix = now_unix_secs();
            }
            self.selected_event_uid = Some(uid);
        } else if let Ok(mut ev) = CalendarEvent::new(
            &self.event_draft.calendar_id,
            clean_title,
            date,
            start_t,
            date,
            end_t,
        ) {
            ev.all_day = self.event_draft.all_day;
            ev.location = clean_loc;
            ev.notes = clean_notes;
            ev.rrule = rrule;
            ev.alert_minutes = self.event_draft.alert_minutes;
            let uid = ev.uid.clone();
            self.workspace.events.push(ev);
            self.selected_event_uid = Some(uid);
        }
        self.focus_date = date;
        self.mini_month_year = date.year;
        self.mini_month = date.month;
        self.close_modal();
        self.persist_if_writable();
        let saved = self.tr("Saved.").to_string();
        self.show_toast(saved);
        self.rebuild_menus();
        cx.notify();
    }

    fn commit_add_account(&mut self, cx: &mut Context<Self>) {
        let url_raw = self.account_draft.server_url.trim().to_string();
        if let Err(err) = ParsedUrl::parse(&url_raw) {
            self.show_toast(err);
            cx.notify();
            return;
        }
        let Ok(uuid) = random_uuid_v4() else {
            return;
        };
        let acc_id = format!("acc-{}", &uuid[..8]);
        let display_name = if self.account_draft.display_name.trim().is_empty() {
            self.tr(self.account_draft.provider.label_key()).to_string()
        } else {
            self.account_draft.display_name.trim().to_string()
        };
        let acc = CalendarAccount {
            id: acc_id.clone(),
            provider: self.account_draft.provider,
            display_name,
            username: self.account_draft.username.trim().to_string(),
            server_url: url_raw,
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
            if let Err(err) = self.store.save_credential(cred) {
                self.show_toast(err);
                cx.notify();
                return;
            }
            self.workspace.accounts.push(acc);
            self.persist_if_writable();
        } else {
            self.workspace.accounts.push(acc);
        }
        self.close_modal();
        let msg = self.tr("Account connected.").to_string();
        self.show_toast(msg);
        self.trigger_sync_all(cx);
        cx.notify();
    }

    fn trigger_sync_all(&mut self, cx: &mut Context<Self>) {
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
            return;
        }
        self.syncing = true;
        let root = self.store.root().to_path_buf();
        let mut ws_clone = self.workspace.clone();
        let remote_ids_copy = remote_ids.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let st = CalendarStore::new(root);
                    let mut total_ev = 0usize;
                    let mut total_tasks = 0usize;
                    let mut last_err: Option<String> = None;
                    for aid in &remote_ids {
                        let cred = st.get_credential(aid).ok().flatten();
                        match sync_account(&mut ws_clone, aid, cred.as_ref()) {
                            Ok(rep) => {
                                total_ev += rep.events_synced;
                                total_tasks += rep.tasks_synced;
                            }
                            Err(e) => {
                                if let Some(acc) =
                                    ws_clone.accounts.iter_mut().find(|a| a.id == *aid)
                                {
                                    acc.last_sync_error = Some(e.clone());
                                }
                                last_err = Some(e);
                            }
                        }
                    }
                    (ws_clone, total_ev, total_tasks, last_err)
                })
                .await;

            let _ = this.update(cx, |v, cx| {
                v.syncing = false;
                let synced_ws = result.0;
                // Merge only synced remote accounts' calendars, events, and tasks so live local UI edits are never clobbered.
                for aid in &remote_ids_copy {
                    if let Some(src_acc) = synced_ws.account_by_id(aid)
                        && let Some(dst_acc) = v.workspace.accounts.iter_mut().find(|a| a.id == *aid)
                    {
                        dst_acc.last_sync_unix = src_acc.last_sync_unix;
                        dst_acc.last_sync_error = src_acc.last_sync_error.clone();
                    }
                    for cal in synced_ws.calendars.iter().filter(|c| c.account_id == *aid) {
                        if let Some(dst) = v.workspace.calendars.iter_mut().find(|c| c.id == cal.id)
                        {
                            dst.name = cal.name.clone();
                            dst.color_rgb = cal.color_rgb;
                            dst.remote_href = cal.remote_href.clone();
                        } else {
                            v.workspace.calendars.push(cal.clone());
                        }
                    }
                    for list in synced_ws.task_lists.iter().filter(|l| l.account_id == *aid) {
                        if let Some(dst) =
                            v.workspace.task_lists.iter_mut().find(|l| l.id == list.id)
                        {
                            dst.name = list.name.clone();
                            dst.color_rgb = list.color_rgb;
                            dst.remote_href = list.remote_href.clone();
                        } else {
                            v.workspace.task_lists.push(list.clone());
                        }
                    }
                }
                let remote_cal_ids: Vec<String> = v
                    .workspace
                    .calendars
                    .iter()
                    .filter(|c| remote_ids_copy.contains(&c.account_id))
                    .map(|c| c.id.clone())
                    .collect();
                for ev in synced_ws
                    .events
                    .into_iter()
                    .filter(|e| remote_cal_ids.contains(&e.calendar_id))
                {
                    if let Some(dst) = v
                        .workspace
                        .events
                        .iter_mut()
                        .find(|e| e.calendar_id == ev.calendar_id && e.uid == ev.uid)
                    {
                        *dst = ev;
                    } else {
                        v.workspace.events.push(ev);
                    }
                }
                let remote_list_ids: Vec<String> = v
                    .workspace
                    .task_lists
                    .iter()
                    .filter(|l| remote_ids_copy.contains(&l.account_id))
                    .map(|l| l.id.clone())
                    .collect();
                for tk in synced_ws
                    .tasks
                    .into_iter()
                    .filter(|t| remote_list_ids.contains(&t.list_id))
                {
                    if let Some(dst) = v
                        .workspace
                        .tasks
                        .iter_mut()
                        .find(|t| t.list_id == tk.list_id && t.uid == tk.uid)
                    {
                        *dst = tk;
                    } else {
                        v.workspace.tasks.push(tk);
                    }
                }
                if let Err(save_err) = v.store.save_workspace(&v.workspace) {
                    v.show_toast(save_err);
                } else if let Some(err) = result.3 {
                    v.show_toast(err);
                } else {
                    let msg = v.tr_fmt(
                        "Synced {events} events, {tasks} tasks.",
                        &[
                            ("{events}", &result.1.to_string()),
                            ("{tasks}", &result.2.to_string()),
                        ],
                    );
                    v.show_toast(msg);
                }
                if v.selected_event_uid.is_none() {
                    v.selected_event_uid = v.workspace.events.first().map(|e| e.uid.clone());
                }
                v.rebuild_menus();
                cx.notify();
            });
        })
        .detach();
    }

    fn dispatch_cmd(&mut self, cmd: CalCmd, cx: &mut Context<Self>) {
        self.menu_state.close();
        self.context_menu = None;
        match cmd {
            CalCmd::NewEvent => self.open_new_event_modal(cx),
            CalCmd::EditSelected => self.open_edit_event_modal(cx),
            CalCmd::DeleteSelected => {
                if let Some(uid) = self.selected_event_uid.take() {
                    self.workspace.events.retain(|e| e.uid != uid);
                    self.selected_event_uid = self.workspace.events.first().map(|e| e.uid.clone());
                    self.persist_if_writable();
                    self.rebuild_menus();
                    cx.notify();
                }
            }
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
            CalCmd::FocusSearch => {
                self.active_field = ActiveField::Search;
                cx.notify();
            }
            CalCmd::OpenAddAccount => self.open_add_account_modal(cx),
            CalCmd::SyncAll => self.trigger_sync_all(cx),
            CalCmd::Quit => cx.quit(),
        }
    }

    fn step_period(&mut self, dir: i32) {
        self.focus_date = match self.view_mode {
            CalendarViewMode::Day => self.focus_date.add_days(i64::from(dir)),
            CalendarViewMode::Week => self.focus_date.add_days(i64::from(dir) * 7),
            CalendarViewMode::Month => self.focus_date.add_months(dir),
            CalendarViewMode::Year => self.focus_date.add_months(dir * 12),
        };
        self.mini_month_year = self.focus_date.year;
        self.mini_month = self.focus_date.month;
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
                "accounts" => self.dispatch_cmd(CalCmd::OpenAddAccount, cx),
                "provider-google" => self.select_account_provider(AccountProvider::GoogleCalendar, cx),
                "provider-icloud" => self.select_account_provider(AccountProvider::AppleIcloud, cx),
                "provider-caldav" => self.select_account_provider(AccountProvider::CalDav, cx),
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
                "quit" => self.dispatch_cmd(CalCmd::Quit, cx),
                _ => {}
            },
            E2eAction::Marker(path) => {
                let modal = match &self.modal {
                    ActiveModal::None => "none",
                    ActiveModal::EditEvent { .. } => "edit_event",
                    ActiveModal::AddAccount => "add_account",
                };
                let view = match self.view_mode {
                    CalendarViewMode::Day => "day",
                    CalendarViewMode::Week => "week",
                    CalendarViewMode::Month => "month",
                    CalendarViewMode::Year => "year",
                };
                let content = format!(
                    "events={} accounts={} view={} modal={}\n",
                    self.workspace.events.len(),
                    self.workspace.accounts.len(),
                    view,
                    modal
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
                } else if !self.search_query.is_empty() {
                    self.search_query.clear();
                } else if self.active_field != ActiveField::None {
                    self.active_field = ActiveField::None;
                }
                cx.notify();
            }
            "tab" if matches!(self.modal, ActiveModal::EditEvent { .. }) => {
                const FIELDS: [ActiveField; 6] = [
                    ActiveField::EvTitle,
                    ActiveField::EvDate,
                    ActiveField::EvStart,
                    ActiveField::EvEnd,
                    ActiveField::EvLocation,
                    ActiveField::EvNotes,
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
            "tab" if self.modal == ActiveModal::AddAccount => {
                const FIELDS: [ActiveField; 4] = [
                    ActiveField::AccUrl,
                    ActiveField::AccName,
                    ActiveField::AccUser,
                    ActiveField::AccSecret,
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
                ActiveModal::EditEvent { .. } => self.commit_event_draft(cx),
                ActiveModal::AddAccount => self.commit_add_account(cx),
                ActiveModal::None => {}
            },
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
            match key {
                "q" => self.dispatch_cmd(CalCmd::Quit, cx),
                "n" if !in_modal => self.dispatch_cmd(CalCmd::NewEvent, cx),
                "e" if !in_modal => self.dispatch_cmd(CalCmd::EditSelected, cx),
                "c" if !in_modal && self.active_field == ActiveField::None => {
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
                "a" if !in_modal => self.dispatch_cmd(CalCmd::OpenAddAccount, cx),
                "r" if !in_modal => self.dispatch_cmd(CalCmd::SyncAll, cx),
                "t" if !in_modal => self.dispatch_cmd(CalCmd::GoToday, cx),
                "f" if !in_modal => self.dispatch_cmd(CalCmd::FocusSearch, cx),
                "1" if !in_modal => self.dispatch_cmd(CalCmd::ViewDay, cx),
                "2" if !in_modal => self.dispatch_cmd(CalCmd::ViewWeek, cx),
                "3" if !in_modal => self.dispatch_cmd(CalCmd::ViewMonth, cx),
                "4" if !in_modal => self.dispatch_cmd(CalCmd::ViewYear, cx),
                _ => {}
            }
            return;
        }
        if matches!(key, "tab" | "enter" | "return" | "backspace" | "left" | "right") {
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
            ActiveField::EvTitle => self.event_draft.title.clear(),
            ActiveField::EvDate => self.event_draft.date_str.clear(),
            ActiveField::EvStart => self.event_draft.start_str.clear(),
            ActiveField::EvEnd => self.event_draft.end_str.clear(),
            ActiveField::EvLocation => self.event_draft.location.clear(),
            ActiveField::EvNotes => self.event_draft.notes.clear(),
            ActiveField::AccName => self.account_draft.display_name.clear(),
            ActiveField::AccUrl => self.account_draft.server_url.clear(),
            ActiveField::AccUser => self.account_draft.username.clear(),
            ActiveField::AccSecret => self.account_draft.secret.clear(),
        }
    }

    fn insert_into_active_field(&mut self, text: &str) {
        let clean = zeroize::Zeroizing::new(
            sanitize_display_text(text, false)
                .chars()
                .take(512)
                .collect::<String>(),
        );
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => self.search_query.push_str(&clean),
            ActiveField::EvTitle => self.event_draft.title.push_str(&clean),
            ActiveField::EvDate => self.event_draft.date_str.push_str(&clean),
            ActiveField::EvStart => self.event_draft.start_str.push_str(&clean),
            ActiveField::EvEnd => self.event_draft.end_str.push_str(&clean),
            ActiveField::EvLocation => self.event_draft.location.push_str(&clean),
            ActiveField::EvNotes => self.event_draft.notes.push_str(&clean),
            ActiveField::AccName => self.account_draft.display_name.push_str(&clean),
            ActiveField::AccUrl => self.account_draft.server_url.push_str(&clean),
            ActiveField::AccUser => self.account_draft.username.push_str(&clean),
            ActiveField::AccSecret => self.account_draft.secret.push_str(&clean),
        }
    }

    fn backspace_active_field(&mut self) {
        match self.active_field {
            ActiveField::None => {}
            ActiveField::Search => {
                self.search_query.pop();
            }
            ActiveField::EvTitle => {
                self.event_draft.title.pop();
            }
            ActiveField::EvDate => {
                self.event_draft.date_str.pop();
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
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _w, cx| this.dispatch_cmd(cmd, cx)),
                )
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::GoPrev, cx)),
                    )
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::GoToday, cx)),
                    )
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::GoNext, cx)),
                    )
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

        let search_focused = self.active_field == ActiveField::Search;
        let search_box = div()
            .id("cal-search")
            .w(px(s(168.0)))
            .h(px(s(28.0)))
            .px(px(s(8.0)))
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
                img(cal_icon_image(CalIcon::Search, s(13.0) as u32, muted))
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
                        self.tr("Search events…").to_string()
                    } else {
                        self.search_query.clone()
                    }),
            );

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
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _w, cx| {
                                    this.dispatch_cmd(CalCmd::NewEvent, cx);
                                }),
                            )
                            .child(self.tr("+ New Event").to_string()),
                    ),
            );

        // 3. Left Sidebar: Mini Month Calendar + Account Sections + Footer (+ Add Account... / Synced)
        let sidebar = self.render_sidebar(bg_sidebar, bg_card, border, hairline, fg, muted, accent, font_sz, small_sz, xs_sz, s, cx);

        // 4. Center Main Canvas (Week / Day / Month / Year)
        let center = match self.view_mode {
            CalendarViewMode::Week => self.render_week_view(bg_canvas, bg_toolbar, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx),
            CalendarViewMode::Day => self.render_day_view(bg_canvas, border, hairline, fg, muted, accent, dark, font_sz, small_sz, s, cx),
            CalendarViewMode::Month => self.render_month_view(bg_canvas, bg_toolbar, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx),
            CalendarViewMode::Year => self.render_year_view(bg_canvas, bg_card, border, fg, muted, accent, font_sz, small_sz, xs_sz, s, cx),
        };

        // 5. Right Inspector Panel
        let inspector = self.render_inspector(bg_inspector, bg_card, border, hairline, fg, muted, accent, danger, dark, font_sz, small_sz, xs_sz, s, cx);

        let mut root = div()
            .id("cal-root")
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

        // Toast notification pill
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

        // Context menu backdrop & popup
        if let Some(ref popup) = self.context_menu {
            let x = popup.x;
            let y = popup.y;
            let uid = popup.event_uid.clone();
            let items = vec![
                MenuItem::action(self.tr("Edit Event")).with_shortcut("Alt+E"),
                MenuItem::action(self.tr("Copy Title")).with_shortcut("Alt+C"),
                MenuItem::action(self.tr("Copy Details")),
                MenuItem::Separator,
                MenuItem::action(self.tr("Delete")),
            ];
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
                    div().absolute().left(px(x)).top(px(y)).child(
                        renku_popup_menu_items(&self.theme, &items, None, s(190.0), move |idx, _ev, _w, cx| {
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
                        }),
                    ),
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

        // Active modal overlay (Add Account / New or Edit Event)
        if self.modal != ActiveModal::None {
            root = root.child(self.render_modal(bg_card, bg_inspector, border, hairline, fg, muted, accent, dark, font_sz, small_sz, xs_sz, s, cx));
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

        for row in 0..6 {
            let mut week_row = div().flex().justify_between();
            for col in 0..7 {
                let d = grid[row * 7 + col];
                let in_month = d.month == self.mini_month;
                let is_today = d == self.today;
                let is_focus = d == self.focus_date;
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
                        .when(is_today, |el| {
                            el.bg(rgb(accent))
                                .text_color(rgb(0xFFFFFF))
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!is_today && is_focus, |el| {
                            el.bg(rgb(bg_card))
                                .border_1()
                                .border_color(rgb(accent))
                                .text_color(rgb(fg))
                        })
                        .when(!is_today && !is_focus, |el| {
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
            mini_cal = mini_cal.child(week_row);
        }

        // Grouped Account Calendars
        let providers = [
            AccountProvider::Local,
            AccountProvider::GoogleCalendar,
            AccountProvider::AppleIcloud,
            AccountProvider::CalDav,
            AccountProvider::IcsSubscription,
        ];
        let mut cal_list = div()
            .flex_1()
            .min_h(px(0.0))
            .overflow_hidden()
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
            let mut section = div()
                .flex()
                .flex_col()
                .gap(px(s(5.0)))
                .child(
                    div()
                        .text_size(px(xs_sz))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(muted))
                        .child(self.tr(provider.section_title_key()).to_string()),
                );

            for (idx, cal) in matching_cals.iter().enumerate() {
                let cal_id = cal.id.clone();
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
                                this.persist_if_writable();
                                cx.notify();
                            }),
                        )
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
                                .overflow_hidden()
                                .text_size(px(small_sz))
                                .text_color(rgb(if visible { fg } else { muted }))
                                .child(cal.name.clone()),
                        ),
                );
            }
            cal_list = cal_list.child(section);
        }

        let has_remote = self
            .workspace
            .accounts
            .iter()
            .any(|a| a.provider != AccountProvider::Local);
        let sync_label = if self.syncing {
            self.tr("Syncing…")
        } else if has_remote {
            self.tr("Synced")
        } else {
            self.tr("Local Only")
        };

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
                    .id("cal-add-acc-btn")
                    .text_size(px(small_sz))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(fg))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| {
                            this.dispatch_cmd(CalCmd::OpenAddAccount, cx);
                        }),
                    )
                    .child(self.tr("+ Add Account…").to_string()),
            )
            .child(
                div()
                    .id("cal-sync-pill")
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _w, cx| this.dispatch_cmd(CalCmd::SyncAll, cx)),
                    )
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded(px(4.0))
                            .bg(rgb(if has_remote { 0x2EA056 } else { muted })),
                    )
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .text_color(rgb(muted))
                            .child(sync_label.to_string()),
                    ),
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

        let axis_w = s(46.0);
        let hour_h = s(40.0);
        let start_hour: u16 = 8;
        let end_hour: u16 = 18;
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
            let wd = self.tr(CivilDate::weekday_short_key(d.weekday_mon0()));
            day_hdr = day_hdr.child(
                div()
                    .flex_1()
                    .h_full()
                    .when(is_today, |el| el.bg(rgb(today_wash)))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(xs_sz))
                            .text_color(rgb(if is_today { accent } else { muted }))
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
        let mut all_day_row = div()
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
            );
        for i in 0..7 {
            let d = mon.add_days(i);
            let mut cell = div()
                .flex_1()
                .h_full()
                .px(px(2.0))
                .border_l_1()
                .border_color(rgb(hairline))
                .flex()
                .items_center()
                .overflow_hidden();
            if let Some((occ, ev)) = all_day_events.iter().find(|(o, _)| {
                let end_d = o.occurrence_date.add_days(i64::from(o.span_days) - 1);
                d >= o.occurrence_date && d <= end_d
            }) {
                let color = self
                    .workspace
                    .calendar_by_id(&ev.calendar_id)
                    .map_or(accent, |c| c.color_rgb);
                let fill = soft_tint_rgb(color, bg_canvas, dark);
                let uid = ev.uid.clone();
                let is_start = d == occ.occurrence_date || i == 0;
                cell = cell.child(
                    div()
                        .id(("allday", (i as usize) * 100))
                        .w_full()
                        .h(px(s(19.0)))
                        .px(px(s(5.0)))
                        .rounded(px(4.0))
                        .bg(rgb(fill))
                        .border_l_2()
                        .border_color(rgb(color))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.selected_event_uid = Some(uid.clone());
                                this.rebuild_menus();
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .text_size(px(xs_sz))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(fg))
                                .child(if is_start { ev.title.clone() } else { String::new() }),
                        ),
                );
            }
            all_day_row = all_day_row.child(cell);
        }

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

        let now_dt = now_civil_utc();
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

        let mut cols = div().flex_1().h(px(grid_h)).relative().flex();
        for i in 0..7 {
            let d = mon.add_days(i);
            let is_today = d == self.today;
            let mut col = div()
                .flex_1()
                .h_full()
                .relative()
                .border_l_1()
                .border_color(rgb(hairline))
                .when(is_today, |el| el.bg(rgb(today_wash)));

            // Hour lines
            for h_idx in 0..total_hours {
                col = col.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px((h_idx as f32) * hour_h))
                        .h(px(1.0))
                        .bg(rgb(hairline)),
                );
            }

            // Events on day `d`
            let day_events: Vec<_> = occs
                .iter()
                .filter(|o| o.occurrence_date == d)
                .filter_map(|o| {
                    let ev = self.workspace.event_by_uid(&o.event_uid)?;
                    (!ev.all_day).then_some(ev)
                })
                .collect();

            for (ev_idx, ev) in day_events.iter().enumerate() {
                let start_m = ev
                    .start_time
                    .minutes_since_midnight()
                    .clamp(start_hour * 60, end_hour * 60);
                let dur_m = ev.duration_minutes().clamp(30, 10 * 60);
                let top_px = (f32::from(start_m - start_hour * 60) / 60.0) * hour_h + 1.0;
                let h_px = ((f32::from(dur_m) / 60.0) * hour_h - 3.0).max(s(24.0));
                let color = self
                    .workspace
                    .calendar_by_id(&ev.calendar_id)
                    .map_or(accent, |c| c.color_rgb);
                let fill = soft_tint_rgb(color, bg_canvas, dark);
                let selected = self.selected_event_uid.as_deref() == Some(ev.uid.as_str());
                let uid_l = ev.uid.clone();
                let uid_r = ev.uid.clone();

                let sub_line = if !ev.location.is_empty() && dur_m >= 90 {
                    ev.location.clone()
                } else {
                    format!("{} – {}", ev.start_time, ev.end_time)
                };

                col = col.child(
                    div()
                        .id(("wk-ev", (i as usize) * 100 + ev_idx))
                        .absolute()
                        .left(px(2.0))
                        .right(px(2.0))
                        .top(px(top_px))
                        .h(px(h_px))
                        .rounded(px(5.0))
                        .bg(rgb(fill))
                        .when_else(
                            selected,
                            |el| el.border_2().border_color(rgb(accent)),
                            |el| el.border_1().border_color(rgb(lerp_rgb(color, bg_canvas, 0.55))),
                        )
                        .overflow_hidden()
                        .flex()
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.selected_event_uid = Some(uid_l.clone());
                                this.active_field = ActiveField::None;
                                this.context_menu = None;
                                this.rebuild_menus();
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev_mouse: &gpui::MouseDownEvent, _w, cx| {
                                let x: f32 = ev_mouse.position.x.into();
                                let y: f32 = ev_mouse.position.y.into();
                                if x.is_finite() && y.is_finite() {
                                    this.selected_event_uid = Some(uid_r.clone());
                                    this.context_menu = Some(ContextMenuPopup {
                                        x: x.max(8.0),
                                        y: y.max(8.0),
                                        event_uid: uid_r.clone(),
                                    });
                                    this.rebuild_menus();
                                    cx.notify();
                                }
                            }),
                        )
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
                                        .child(ev.title.clone()),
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
                        ),
                );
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
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .child(time_axis)
                    .child(cols),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_day_view(
        &self,
        bg_canvas: u32,
        border: u32,
        hairline: u32,
        fg: u32,
        muted: u32,
        accent: u32,
        dark: bool,
        font_sz: f32,
        small_sz: f32,
        s: impl Fn(f32) -> f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let occs = self
            .workspace
            .occurrences_in_range(self.focus_date, self.focus_date, &self.search_query);
        let mut list = div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(bg_canvas))
            .p(px(s(16.0)))
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                div()
                    .pb(px(s(8.0)))
                    .border_b_1()
                    .border_color(rgb(border))
                    .text_size(px((font_sz * 1.3).round()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(fg))
                    .child(self.catalog.format_date_long(self.focus_date)),
            );

        if occs.is_empty() {
            list = list.child(
                div()
                    .py(px(s(24.0)))
                    .text_size(px(font_sz))
                    .text_color(rgb(muted))
                    .child(self.tr("No events scheduled.").to_string()),
            );
        } else {
            for (idx, o) in occs.iter().enumerate() {
                let Some(ev) = self.workspace.event_by_uid(&o.event_uid) else {
                    continue;
                };
                let color = self
                    .workspace
                    .calendar_by_id(&ev.calendar_id)
                    .map_or(accent, |c| c.color_rgb);
                let fill = soft_tint_rgb(color, bg_canvas, dark);
                let selected = self.selected_event_uid.as_deref() == Some(ev.uid.as_str());
                let uid = ev.uid.clone();
                let when = if ev.all_day {
                    self.tr("All-day").to_string()
                } else {
                    format!("{} – {}", ev.start_time, ev.end_time)
                };
                list = list.child(
                    div()
                        .id(("day-ev", idx))
                        .p(px(s(12.0)))
                        .rounded(px(7.0))
                        .bg(rgb(fill))
                        .border_l_2()
                        .border_color(rgb(if selected { accent } else { color }))
                        .when(selected, |el| el.border_1().border_color(rgb(accent)))
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _ev, _w, cx| {
                                this.selected_event_uid = Some(uid.clone());
                                this.rebuild_menus();
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(font_sz))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(fg))
                                        .child(ev.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(small_sz))
                                        .text_color(rgb(muted))
                                        .child(when),
                                ),
                        )
                        .when(!ev.location.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(small_sz))
                                    .text_color(rgb(muted))
                                    .child(ev.location.clone()),
                            )
                        }),
                );
            }
        }
        let _ = hairline;
        list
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

        let mut rows = div().flex_1().min_h(px(0.0)).flex().flex_col();
        for r in 0..6 {
            let mut row = div().flex_1().min_h(px(0.0)).flex();
            for c in 0..7 {
                let d = grid[r * 7 + c];
                let in_month = d.month == self.focus_date.month;
                let is_today = d == self.today;
                let mut cell = div()
                    .id(("mo-cell", r * 7 + c))
                    .flex_1()
                    .min_w(px(0.0))
                    .p(px(s(4.0)))
                    .border_b_1()
                    .border_r_1()
                    .border_color(rgb(hairline))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .overflow_hidden()
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _w, cx| {
                            this.focus_date = d;
                            cx.notify();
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
                        let fill = soft_tint_rgb(color, bg_canvas, dark);
                        let uid = ev.uid.clone();
                        cell = cell.child(
                            div()
                                .id(("mo-ev", (r * 7 + c) * 10 + ei))
                                .px(px(4.0))
                                .py(px(1.0))
                                .rounded(px(3.0))
                                .bg(rgb(fill))
                                .border_l_2()
                                .border_color(rgb(color))
                                .text_size(px((small_sz * 0.88).round()))
                                .text_color(rgb(fg))
                                .overflow_hidden()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _ev, _w, cx| {
                                        this.selected_event_uid = Some(uid.clone());
                                        this.rebuild_menus();
                                        cx.notify();
                                    }),
                                )
                                .child(ev.title.clone()),
                        );
                    }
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
            .w(px(s(258.0)))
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
        let cal_name = cal.map_or("Personal", |c| c.name.as_str()).to_string();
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
            format!("{} – {}", ev.start_time, ev.end_time)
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
            Some(m) => self.tr_fmt("{mins} min before", &[("{mins}", &m.to_string())]),
            None => self.tr("None").to_string(),
        };

        let meta_row = |label: String, value: String, with_top: bool| {
            div()
                .px(px(s(10.0)))
                .py(px(s(7.0)))
                .when(with_top, |el| el.border_t_1().border_color(rgb(hairline)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .text_size(px(xs_sz))
                        .text_color(rgb(muted))
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(xs_sz))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(fg))
                        .child(value),
                )
        };

        panel = panel
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .text_size(px((font_sz * 1.18).round()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(fg))
                            .child(ev.title.clone()),
                    )
                    .child(
                        div().flex().child(
                            div()
                                .px(px(s(8.0)))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(rgb(badge_bg))
                                .text_size(px(xs_sz))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(cal_color))
                                .child(cal_name),
                        ),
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
                        self.catalog.format_date_long(ev.start_date),
                        false,
                    ))
                    .child(meta_row(self.tr("Time").to_string(), time_str, true))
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

        if !ev.notes.is_empty() {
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
                            .child(ev.notes.clone()),
                    ),
            );
        }

        // Bidirectional Linked Task chip (shared workspace with RenkuTasks)
        if let Some(ref tid) = ev.linked_task_id
            && let Some(task) = self.workspace.task_by_uid(tid)
        {
            let chip_bg = soft_tint_rgb(accent, bg_card, dark);
            panel = panel.child(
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

        panel.child(
            div()
                .mt_auto()
                .flex()
                .items_center()
                .gap(px(s(12.0)))
                .child(
                    div()
                        .id("cal-insp-edit")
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
                                this.dispatch_cmd(CalCmd::EditSelected, cx);
                            }),
                        )
                        .child(self.tr("Edit Event").to_string()),
                )
                .child(
                    div()
                        .id("cal-insp-del")
                        .text_size(px(small_sz))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(danger))
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _w, cx| {
                                this.dispatch_cmd(CalCmd::DeleteSelected, cx);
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
        bg_inset: u32,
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
            ActiveModal::AddAccount => {
                let providers = [
                    (
                        AccountProvider::GoogleCalendar,
                        CalIcon::GoogleBadge,
                        "Google Calendar",
                        "Sign in with Google (OAuth 2.0) for events & calendars",
                    ),
                    (
                        AccountProvider::AppleIcloud,
                        CalIcon::AppleBadge,
                        "Apple iCloud Calendar",
                        "Connect via iCloud CalDAV with an app-specific password",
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
                        "Read-only webcal:// or https:// .ics feed URL",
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
                let sync_checked = self.account_draft.sync_tasks;

                div()
                    .w(px(s(490.0)))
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
                            .child(input_row(
                                "acc-in-url",
                                self.tr("Server URL").to_string(),
                                self.account_draft.server_url.clone(),
                                ActiveField::AccUrl,
                                cx,
                            ))
                            .child(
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
                                self.tr("Password / Access Token").to_string(),
                                masked_secret,
                                ActiveField::AccSecret,
                                cx,
                            ))
                            .child(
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
                                                self.tr("Also sync Tasks (VTODO) with Tasks app")
                                                    .to_string(),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px((xs_sz * 0.92).round()))
                                    .text_color(rgb(muted))
                                    .child(
                                        self.tr("Credentials are stored privately on this computer.")
                                            .to_string(),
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
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.commit_add_account(cx);
                                        }),
                                    )
                                    .child(self.tr("Connect Account").to_string()),
                            ),
                    )
            }
            ActiveModal::EditEvent { editing_uid } => {
                let heading = if editing_uid.is_some() {
                    self.tr("Edit Event")
                } else {
                    self.tr("New Event")
                };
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
                            .child(heading.to_string()),
                    )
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
                            .child(div().flex_1().child(input_row(
                                "ev-in-date",
                                self.tr("Date").to_string(),
                                self.event_draft.date_str.clone(),
                                ActiveField::EvDate,
                                cx,
                            )))
                            .child(div().w(px(s(86.0))).child(input_row(
                                "ev-in-start",
                                self.tr("Start").to_string(),
                                self.event_draft.start_str.clone(),
                                ActiveField::EvStart,
                                cx,
                            )))
                            .child(div().w(px(s(86.0))).child(input_row(
                                "ev-in-end",
                                self.tr("End").to_string(),
                                self.event_draft.end_str.clone(),
                                ActiveField::EvEnd,
                                cx,
                            ))),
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
                    .child(
                        div()
                            .pt(px(s(6.0)))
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
                                    .id("ev-save")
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
                                            this.commit_event_draft(cx);
                                        }),
                                    )
                                    .child(self.tr("Save").to_string()),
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
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .child(content),
            )
    }
}
