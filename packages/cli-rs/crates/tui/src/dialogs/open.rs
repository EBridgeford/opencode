//! Open a recent session or worktree.

use opencode_api::generated::{
    ProjectID, SessionGetInput, SessionInfo, SessionListInput, SessionListInputOrder, WorktreeCreateInput,
    WorktreeListInput, WorktreeRefreshInput,
};
use opencode_tui_ui::dialog::DIALOG_LIST_INSET;
use opencode_tui_ui::locale::{string_width, truncate_width};
use opencode_tui_ui::motion::Spinner;
use opencode_tui_ui::path::abbreviate_home;
use opencode_tui_ui::prompt::{Prompt, PromptProps, prompt};
use opencode_tui_ui::select::{FooterHint, Gutter, Select};
use std::collections::{HashMap, HashSet};
use unicode_width::UnicodeWidthStr;

use super::servers::status_mark;
use super::session_list::{
    attention, basename, dialog_theme, now_ms, project_name, running, session_label, status_gutter, title,
};
use crate::features::events::Handled;
use crate::prelude::*;
use crate::routes::session::form::quiet;
use crate::servers::Status;

pub const KEY: &str = "open";
const RECENT_LIMIT: usize = 8;

thread_local! {
    /// The last recent-session result of each server, shown immediately on reopen.
    static RECENT: RefCell<HashMap<usize, Vec<SessionInfo>>> = RefCell::new(HashMap::new());
    static OPEN: RefCell<Weak<Open>> = const { RefCell::new(Weak::new()) };
}

pub(crate) fn event(event: &Handled) {
    let Handled::WorktreeUpdated(event) = event else { return };
    let Some(open) = OPEN.with(|open| open.borrow().upgrade()) else { return };
    let Some(tui) = open.tui() else { return };
    let server = tui.servers.active();
    if open.select.borrow().is_some() && open.worktree_project() == Some((server, event.data.project_id.clone())) {
        open.load_worktrees(server, event.data.project_id.clone());
    }
}

/// Shows a change in another server's status or sessions while the dialog is open, and reads the servers that
/// have connected since the last read.
pub(crate) fn servers_changed() {
    let Some(open) = OPEN.with(|open| open.borrow().upgrade()) else { return };
    let Some(tui) = open.tui() else { return };
    let unread: Vec<usize> = tui
        .servers
        .ids()
        .into_iter()
        .filter(|server| *server != tui.servers.active())
        .filter(|server| !open.state.borrow().others_read.contains_key(server))
        .collect();
    for server in unread {
        open.load_server(&tui, server);
    }
    open.refresh();
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Session(SessionID),
    /// A session of another connected server, or that server itself while none of its sessions is listed.
    Server {
        server: usize,
        session: Option<SessionID>,
    },
    Project {
        server: usize,
        directory: String,
        project_id: Option<ProjectID>,
    },
}

/// A session row with its attention mark and last update, which sort the rows of several servers together.
type SessionRow = (bool, f64, SelectOption<Target>);

#[derive(Clone, Debug, PartialEq)]
enum OpenView {
    Projects,
    Worktrees(usize, ProjectID),
}

#[derive(Clone)]
struct Selection {
    view: OpenView,
    filter: String,
    selected: Option<Target>,
}

/// Opens the dialog (`open.menu`), unless it is open already.
pub fn show(tui: &Tui) {
    show_machine(tui, None);
}

/// Opens the dialog with the machine tab `machine` selected, unless it is open already.
pub(crate) fn show_machine(tui: &Tui, machine: Option<usize>) {
    if tui.dialogs.key().as_deref() == Some(KEY) {
        return;
    }
    let open = Rc::new(Open {
        tui: tui.weak(),
        state: RefCell::new(State {
            view: OpenView::Projects,
            filter: String::new(),
            moved: false,
            machine,
            sessions: RECENT.with(|recent| recent.borrow().get(&tui.servers.active()).cloned().unwrap_or_default()),
            others_read: HashMap::new(),
            recent: None,
            projects: None,
            matched: None,
            worktrees: None,
            refreshed: HashSet::new(),
            back: None,
        }),
        select: RefCell::new(None),
        prompt: RefCell::new(None),
        footer: View::new(&tui.app),
        machines: View::new(&tui.app).row().margin_edge(Edge::Left, -1),
        tabs: RefCell::new(Vec::new()),
    });
    OPEN.with(|slot| *slot.borrow_mut() = Rc::downgrade(&open));
    open.build(Selection { view: OpenView::Projects, filter: String::new(), selected: None });
    open.sync_attention();
    open.load();
}

struct Open {
    tui: Weak<Tui>,
    state: RefCell<State>,
    select: RefCell<Option<Select<Target>>>,
    prompt: RefCell<Option<Prompt>>,
    footer: View,
    /// The machine tabs, drawn as the dialog's header.
    machines: View,
    /// Each tab's view, status glyph and label, built once and repainted by `render_machines`.
    tabs: RefCell<Vec<(View, Text, Text)>>,
}

struct State {
    view: OpenView,
    filter: String,
    moved: bool,
    /// The machine tab shown; `None` is All. Not part of the selection, so it survives builds and backs.
    machine: Option<usize>,
    /// `props.sessions`: the recent read.
    sessions: Vec<SessionInfo>,
    /// Each other server's recent read: absent until requested, `None` while loading, then whether it succeeded.
    others_read: HashMap<usize, Option<bool>>,
    /// The recent read: `None` while loading, then whether it succeeded.
    recent: Option<bool>,
    /// The store's project read: `None` while loading, then whether it succeeded.
    projects: Option<bool>,
    matched: Option<SessionInfo>,
    /// The worktree directories of the open project; `None` while loading.
    worktrees: Option<Vec<String>>,
    refreshed: HashSet<(usize, ProjectID)>,
    back: Option<Selection>,
}

impl Open {
    fn tui(&self) -> Option<Rc<Tui>> {
        self.tui.upgrade()
    }

    /// Builds the select for `selection.view` and restores the filter and the selection.
    fn build(self: &Rc<Self>, selection: Selection) {
        let Some(tui) = self.tui() else { return };
        {
            let mut state = self.state.borrow_mut();
            state.view = selection.view.clone();
            state.moved = false;
            state.filter = selection.filter.clone();
        }
        let worktrees = match &selection.view {
            OpenView::Worktrees(server, id) => Some((*server, id.clone())),
            OpenView::Projects => None,
        };
        let tabs = self.tabs_shown(&tui);
        let open = self.clone();
        let current = tui.data.read(|state| match &*tui.route() {
            Route::Session { id } => Some(Target::Session(state.root(&id).into())),
            _ => None,
        });
        tui.dialogs.replace(
            move |cx| {
                let weak = Rc::downgrade(&open);
                let mut props = SelectProps::dynamic(
                    match &worktrees {
                        Some((server, id)) => format!("{} / Worktrees", open.project_title(*server, id)),
                        None => "Open".into(),
                    },
                    Rc::new(bind!(weak, |open, filter: &str| {
                        open.state.borrow_mut().filter = filter.to_owned();
                        open.options()
                    })),
                );
                props.placeholder = Some(
                    if worktrees.is_some() { "Search worktrees…" } else { "Search sessions and projects…" }.into(),
                );
                props.current = current.clone();
                props.focus_current = selection.selected.is_some();
                props.section_navigation = true;
                props.on_move =
                    Some(Rc::new(bind!(weak, |open, _: &SelectOption<Target>| open.state.borrow_mut().moved = true)));
                props.on_filter = Some(Rc::new(bind!(weak, |open, filter: &str| open.find_exact(filter.trim()))));
                props.on_select =
                    Some(Rc::new(bind!(weak, |open, option: &SelectOption<Target>| open.choose(option.value.clone()))));
                let back = bind!(weak, |open| open.back());
                if worktrees.is_some() {
                    props.on_cancel = Some(Rc::new(back.clone()));
                    props.bindings = vec![
                        TuiCommand::inline("left", move |_, _| back()).title("Return to projects").group("Dialog"),
                        TuiCommand::inline("ctrl+n", bind!(weak, |open, _, _| open.new_worktree()))
                            .title("New worktree")
                            .group("Dialog"),
                    ];
                    props.footer_hints =
                        vec![FooterHint { title: "new worktree".into(), label: "ctrl+n".into(), group: None }];
                } else {
                    props.bindings = vec![
                        TuiCommand::inline("right", bind!(weak, |open, _, _| open.show_worktrees()))
                            .title("Show project worktrees")
                            .group("Dialog"),
                    ];
                }
                if tabs {
                    props.bindings.extend(machine_commands(weak.clone()));
                    props.dynamic_hints = Some(Rc::new(bind!(weak, |open| open.hints())));
                    props.header = Some(open.machines.as_any());
                }
                let app = cx.app.clone();
                let theme = cx.theme.clone();
                props.empty_view = Some(Rc::new({
                    let weak = weak.clone();
                    let app = app.clone();
                    let theme = theme.clone();
                    move || {
                        let loading = weak.upgrade().is_none_or(|open| {
                            let state = open.state.borrow();
                            state.recent.is_none() || state.projects.is_none()
                        });
                        let row = View::new(&app).padding_x(DIALOG_LIST_INSET);
                        if !loading {
                            row.add(&Text::new(&app, "No recent sessions or projects").fg(theme.text.muted));
                        }
                        row.as_any()
                    }
                }));
                props.no_match_view = Some(Rc::new({
                    let weak = weak.clone();
                    move || {
                        let message = weak.upgrade().map(|open| open.no_match()).unwrap_or_default();
                        View::new(&app)
                            .padding_x(DIALOG_LIST_INSET)
                            .child(&Text::new(&app, message).fg(theme.text.muted))
                            .as_any()
                    }
                }));
                props.footer = Some(open.footer.as_any());
                let (view, select) = select::select(cx, props);
                if !selection.filter.is_empty() && !cx.rebuilt() {
                    select.set_filter(&selection.filter);
                }
                if let Some(target) = selection.selected.as_ref().filter(|_| !cx.rebuilt()) {
                    select.move_to(target);
                }

                *open.select.borrow_mut() = Some(select);
                open.render_footer();
                open.render_machines();
                if let Some(tui) = open.tui() {
                    // Repaints after each store flush that touched the projects or the active location.
                    cx.on_close(tui.follow(&open, |open, tui, changes| {
                        if changes.projects() || changes.location(&crate::features::location::active(tui)) {
                            open.refresh();
                        }
                    }));
                }
                let owner = open.clone();
                cx.on_close(opentui::keymap::Disposer::new(move || {
                    owner.select.borrow_mut().take();
                }));
                view
            },
            None,
            DialogOptions::new(DialogSize::Large).key(KEY),
        );
        if let Some((server, id)) = self.worktree_project() {
            self.load_worktrees(server, id);
        }
    }

    fn worktree_project(&self) -> Option<(usize, ProjectID)> {
        match &self.state.borrow().view {
            OpenView::Worktrees(server, id) => Some((*server, id.clone())),
            OpenView::Projects => None,
        }
    }

    fn project_title(&self, server: usize, id: &ProjectID) -> String {
        let Some(tui) = self.tui() else { return "Project".into() };
        let Some(data) = tui.servers.store(server) else { return "Project".into() };
        data.read(|store| project_name(store.project(id))).unwrap_or_else(|| "Project".into())
    }

    /// The recent read, and the projects and the active location's info into the store. The dialog follows the
    /// store's projects and location info while it is open.
    fn load(self: &Rc<Self>) {
        let Some(tui) = self.tui() else { return };
        let client = tui.data.client().clone();
        crate::routes::session::form::quiet(
            &tui,
            tui.data.location_sync_info(Some(&crate::features::location::active(&tui))),
        );
        let projects = tui.data.project_sync();
        let active_server = tui.servers.active();
        tui.app.spawn(
            async move { futures_util::future::join(client.session_list(&recent_input()), projects).await },
            bind!(self, |open, _, (recent, projects)| {
                let Some(tui) = open.tui() else { return };
                {
                    let mut state = open.state.borrow_mut();
                    state.recent = Some(recent.is_ok());
                    if let Ok(response) = recent {
                        // Do not resurrect sessions deleted during the read.
                        let sessions: Vec<SessionInfo> = tui.data.read(|store| {
                            response.data.into_iter().filter(|session| !store.is_missing(&session.id)).collect()
                        });
                        RECENT.with(|recent| recent.borrow_mut().insert(active_server, sessions.clone()));
                        state.sessions = sessions;
                    }
                    state.projects = Some(projects.is_ok());
                }
                open.sync_attention();
                open.refresh();
            }),
        );
        for server in tui.servers.ids().into_iter().filter(|server| *server != active_server) {
            self.load_server(&tui, server);
        }
    }

    /// Reads the recent sessions of another server once its store exists. A server still connecting is read by
    /// `servers_changed` when it connects.
    fn load_server(self: &Rc<Self>, tui: &Tui, server: usize) {
        let Some(store) = tui.servers.store(server) else { return };
        quiet(tui, store.project_sync());
        self.state.borrow_mut().others_read.insert(server, None);
        let data = store.clone();
        let client = tui.servers.client(server);
        tui.app.spawn(
            async move { client.session_list(&recent_input()).await },
            bind!(self, |open, _, result| {
                let sessions = result.map(|response| {
                    // Do not resurrect sessions deleted during the read.
                    data.read(|store| {
                        response
                            .data
                            .into_iter()
                            .filter(|session| !store.is_missing(&session.id))
                            .collect::<Vec<SessionInfo>>()
                    })
                });
                {
                    let mut state = open.state.borrow_mut();
                    match sessions {
                        Ok(sessions) => {
                            RECENT.with(|recent| recent.borrow_mut().insert(server, sessions));
                            state.others_read.insert(server, Some(true));
                        }
                        Err(_) => {
                            state.others_read.insert(server, Some(false));
                        }
                    }
                }
                open.refresh();
            }),
        );
    }

    /// Read pending requests so sessions needing attention appear in priority order.
    fn sync_attention(&self) {
        let Some(tui) = self.tui() else { return };
        let state = self.state.borrow();
        let known: HashSet<&SessionID> = state.sessions.iter().map(|session| &session.id).collect();
        let (active, roots) = tui.data.read(|store| {
            let active: Vec<SessionID> = store.active_sessions().into_iter().cloned().collect();
            let recent = if state.recent == Some(true) { active.as_slice() } else { &[] };
            let roots: HashSet<SessionID> = store
                .permission_sessions()
                .chain(store.form_sessions())
                .chain(recent.iter().map(SessionID::as_str))
                .map(|id| SessionID::from(store.root(id)))
                .filter(|root| !known.contains(root) && store.session(root).is_none())
                .collect();
            (active, roots)
        });
        // A running session's info says where its requests wait.
        let infos: Vec<_> = active.iter().map(|id| tui.data.session_sync(id, false)).collect();
        tui.app.spawn(
            futures_util::future::join_all(infos),
            bind!(tui, |tui, _, _| {
                for location in tui.data.read(|store| store.session_locations(&active)) {
                    quiet(&tui, tui.data.permission_sync(&location));
                    quiet(&tui, tui.data.form_sync(&location));
                }
            }),
        );
        for root in roots {
            quiet(&tui, tui.data.session_sync(&root, false));
        }
    }

    fn find_exact(self: &Rc<Self>, value: &str) {
        let Some(tui) = self.tui() else { return };
        let Some(id) = crate::features::session_links::parse_id(value) else {
            self.state.borrow_mut().matched = None;
            return;
        };
        let client = tui.data.client().clone();
        let id = SessionID(id.to_owned());
        let query = id.clone();
        tui.app.spawn(
            async move {
                client
                    .session_get(&SessionGetInput { session_id: query.clone() })
                    .await
                    .ok()
                    .filter(|session| session.id == query)
            },
            bind!(self, |open, _, session| {
                if crate::features::session_links::parse_id(&open.state.borrow().filter) != Some(id.as_str()) {
                    return;
                }
                open.state.borrow_mut().matched = session;
                open.refresh();
            }),
        );
    }

    fn load_worktrees(self: &Rc<Self>, server: usize, id: ProjectID) {
        let Some(tui) = self.tui() else { return };
        self.state.borrow_mut().worktrees = None;
        let client = tui.servers.client(server);
        let input = WorktreeListInput { project_id: id.clone() };
        tui.app.spawn(
            async move { client.worktree_list(&input).await },
            bind!(self, |open, _, result| {
                let Some(tui) = open.tui() else { return };
                if open.worktree_project() != Some((server, id.clone())) {
                    return;
                }
                let directories = match result {
                    Ok(list) => list.into_iter().map(|worktree| worktree.directory.0).collect(),
                    Err(error) => {
                        tui.toasts.show(
                            ToastOptions::new(Variant::Error, error.to_string()).title("Loading worktrees failed"),
                        );
                        Vec::new()
                    }
                };
                let refresh = {
                    let mut state = open.state.borrow_mut();
                    state.worktrees = Some(directories);
                    state.refreshed.insert((server, id.clone()))
                };
                // Once per project, ask the server to look for new worktrees.
                if refresh {
                    let client = tui.servers.client(server);
                    tui.app.runtime().spawn(async move {
                        let input = WorktreeRefreshInput { project_id: id };
                        let _ = client.worktree_refresh(&input).await;
                    });
                }
                open.refresh();
            }),
        );
    }

    fn refresh(&self) {
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            let previous = self.state.borrow().moved.then(|| select.selected());
            select.set_options(self.options());
            // `preserveSelection` once the user moved.
            if let Some(Some(previous)) = previous
                && select.selected().map(|option| option.value) != Some(previous.value.clone())
            {
                select.move_to(&previous.value);
            }
        }
        self.render_machines();
        self.render_footer();
    }

    fn render_footer(&self) {
        let Some(tui) = self.tui() else { return };
        let theme = dialog_theme(&tui);
        let app = &tui.app;
        self.footer.clear();
        let state = self.state.borrow();
        let line: Option<AnyWidget> = match state.view {
            OpenView::Worktrees(..) => state
                .worktrees
                .is_none()
                .then(|| Spinner::new(app).color(theme.text.muted).label("Loading worktrees…").as_any()),
            OpenView::Projects => {
                if state.recent.is_none() || state.projects.is_none() {
                    Some(Spinner::new(app).color(theme.text.muted).label("Refreshing sessions and projects…").as_any())
                } else {
                    let what = match (state.recent == Some(false), state.projects == Some(false)) {
                        (true, true) => Some("sessions and projects"),
                        (true, false) => Some("sessions"),
                        (false, true) => Some("projects"),
                        (false, false) => None,
                    };
                    what.map(|what| {
                        Text::new(app, format!("Could not refresh {what}.")).fg(theme.text.feedback.error.base).as_any()
                    })
                }
            }
        };
        drop(state);
        self.footer.visible(line.is_some());
        if let Some(line) = line {
            self.footer.add(&line);
        }
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            select.refresh_footer();
        }
    }

    fn render_machines(&self) {
        let Some(tui) = self.tui() else { return };
        if !self.tabs_shown(&tui) {
            return;
        }
        let theme = dialog_theme(&tui);
        let app = &tui.app;
        let current = self.state.borrow().machine;
        let weak = OPEN.with(|open| open.borrow().clone());
        let machines = machine_tabs(&tui);
        // Built once, so a refresh only repaints. A refresh that replaced the tabs would drop the widget a click
        // is pressed on, and the release would then find no tab.
        let mut tabs = self.tabs.borrow_mut();
        if tabs.is_empty() {
            for &machine in &machines {
                let glyph = Text::new(app, "").wrap(WrapMode::None).shrink(0.0);
                let label = Text::new(app, "").wrap(WrapMode::None);
                let tab = View::new(app).row().padding_x(1).shrink(0.0).child(&glyph).child(&label);
                tab.mouse_pointer(MousePointer::POINTER).on_mouse(bind!(weak, |open, _, event| {
                    if let MouseEventKind::Up(MouseButton::Left) = event.kind {
                        let again = open.clone();
                        open.defer(move || again.select_machine(machine));
                    }
                }));
                self.machines.add(&tab);
                tabs.push((tab, glyph, label));
            }
        }
        // The row starts one cell left of the content (`margin_edge` Left -1), so it is one cell wider than it.
        let dialog = u32::from(tui.app.size().0).saturating_sub(2).min(DialogSize::Large.width());
        let room = select::content_width(dialog) as usize + 1;
        let marks: Vec<Option<(&'static str, Color)>> =
            machines.iter().map(|&machine| machine_mark(&tui, &theme, machine)).collect();
        let labels: Vec<String> = machines
            .iter()
            .map(|&machine| machine.map_or_else(|| "All".into(), |server| tui.servers.label(server)))
            .collect();
        // Each tab's padding, then its glyph and the space after it.
        let fixed: Vec<usize> =
            marks.iter().map(|mark| 2 + mark.map_or(0, |(glyph, _)| string_width(glyph) + 1)).collect();
        let active = machines.iter().position(|&machine| machine == current).unwrap_or(0);
        let shown = fit_labels(&labels, &fixed, active, room);
        for (((&machine, mark), text), (tab, glyph, label)) in machines.iter().zip(marks).zip(shown).zip(tabs.iter()) {
            let (fg, bg) = if machine == current {
                (theme.text.action.primary.focused, theme.background.action.primary.focused)
            } else {
                (theme.text.muted, Color::TRANSPARENT)
            };
            tab.bg(bg);
            glyph.set_text(mark.map_or(String::new(), |(symbol, _)| format!("{symbol} ")));
            glyph.fg(mark.map_or(fg, |(_, color)| color));
            label.set_text(text).fg(fg);
        }
    }

    fn select_machine(self: &Rc<Self>, machine: Option<usize>) {
        {
            let mut state = self.state.borrow_mut();
            state.machine = machine;
            state.moved = false;
        }
        self.refresh();
    }

    fn step_machine(self: &Rc<Self>, delta: i64) {
        let Some(tui) = self.tui() else { return };
        let tabs = machine_tabs(&tui);
        let current = self.state.borrow().machine;
        let at = tabs.iter().position(|tab| *tab == current).unwrap_or(0);
        self.select_machine(tabs[select::move_wrap(at, tabs.len(), delta)]);
    }

    fn jump_machine(self: &Rc<Self>, number: usize) {
        let Some(tui) = self.tui() else { return };
        if let Some(&machine) = machine_tabs(&tui).get(number - 1) {
            self.select_machine(machine);
        }
    }

    /// The machine tabs show in the Projects view, not a worktree view, when there is more than one server.
    fn tabs_shown(&self, tui: &Tui) -> bool {
        tui.servers.ids().len() > 1 && self.worktree_project().is_none()
    }

    fn hints(&self) -> Vec<FooterHint> {
        vec![
            FooterHint { title: "machines".into(), label: "tab".into(), group: None },
            FooterHint { title: "jump".into(), label: "alt+1-9".into(), group: None },
            FooterHint { title: "servers".into(), label: "ctrl+s".into(), group: None },
        ]
    }

    fn no_match(&self) -> String {
        let Some(tui) = self.tui() else { return String::new() };
        let state = self.state.borrow();
        if let OpenView::Worktrees(..) = state.view {
            return if state.worktrees.is_none() { "Loading worktrees…" } else { "No matching worktrees" }.into();
        }
        if state.recent.is_none() || state.projects.is_none() {
            return "Searching sessions and projects…".into();
        }
        match tui.keymap.shortcut("session.list") {
            Some(key) => format!("No matches · search all sessions with {key}"),
            None => "No matches".into(),
        }
    }

    fn options(&self) -> Vec<SelectOption<Target>> {
        if let Some((server, id)) = self.worktree_project() {
            return self.worktree_options(server, &id);
        }
        let Some(tui) = self.tui() else { return Vec::new() };
        if tui.servers.ids().len() <= 1 {
            let (sessions, projects) = self.server_rows(&tui, tui.servers.active(), false);
            return sessions.into_iter().map(|row| row.2).chain(projects).collect();
        }
        let machine = self.state.borrow().machine;
        let Some(server) = machine else {
            let mut sessions = Vec::new();
            let mut projects = Vec::new();
            for server in tui.servers.ids() {
                let (rows, server_projects) = self.server_rows(&tui, server, true);
                sessions.extend(rows);
                projects.extend(server_projects);
            }
            // Attention first, then the most recently updated.
            sessions.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)));
            return sessions.into_iter().map(|row| row.2).chain(projects).collect();
        };
        let (rows, projects) = self.server_rows(&tui, server, false);
        let mut options: Vec<SelectOption<Target>> = rows.into_iter().map(|row| row.2).collect();
        let filtering = !self.state.borrow().filter.trim().is_empty();
        if options.is_empty() && !filtering && server != tui.servers.active() {
            let state = self.state.borrow();
            let failed = state.others_read.get(&server) == Some(&Some(false));
            let message = match (tui.servers.status(server), failed) {
                (Status::SignedOut, _) => "Signed out",
                (Status::Offline, _) | (_, true) => "Offline",
                (Status::Connecting, false) => "Connecting…",
                (Status::Connected, false) => "No recent sessions",
            };
            options.push(
                SelectOption::new(message, Target::Server { server, session: None })
                    .category("Sessions")
                    .footer(String::new()),
            );
        }
        options.extend(projects);
        options
    }

    /// One server's rows as the single-server dialog lists them: its sessions, attention first, then its projects.
    /// `labelled` adds the server's label to the session footers and search text and to the project footers (the All tab).
    fn server_rows(&self, tui: &Tui, server: usize, labelled: bool) -> (Vec<SessionRow>, Vec<SelectOption<Target>>) {
        let theme = dialog_theme(tui);
        let state = self.state.borrow();
        let now = now_ms();
        let active = server == tui.servers.active();
        let tabs: HashSet<String> = if active { tui.tabs.open_ids(tui).into_iter().collect() } else { HashSet::new() };
        let current = if active { tui.tabs.current(tui) } else { None };
        let cached;
        let recent: &[SessionInfo] = if active {
            &state.sessions
        } else {
            cached = RECENT.with(|recent| recent.borrow().get(&server).cloned().unwrap_or_default());
            &cached
        };
        let matched = state.matched.as_ref().filter(|matched| {
            active && crate::features::session_links::parse_id(&state.filter) == Some(matched.id.as_str())
        });
        let filtering = !state.filter.trim().is_empty();
        let label = labelled.then(|| tui.servers.label(server));
        let tag = label.as_deref();
        let rows = tui
            .servers
            .store(server)
            .map(|data| {
                data.read(|store| {
                    let mut seen = HashSet::new();
                    let mut sessions: Vec<&SessionInfo> = store
                        .sessions()
                        .into_iter()
                        .chain(recent.iter())
                        .chain(matched)
                        .filter(|session| {
                            let exact = Some(&session.id) == matched.map(|matched| &matched.id);
                            if (session.parent_id.is_some() && !exact) || seen.contains(&session.id) {
                                return false;
                            }
                            if session.time.archived.is_some() && !exact {
                                return false;
                            }
                            seen.insert(session.id.clone());
                            true
                        })
                        .collect();
                    // Each mark walks the session's whole family, so it is read once per session, not per comparison.
                    let marks: HashMap<&SessionID, Option<char>> =
                        sessions.iter().map(|session| (&session.id, attention(store, &session.id))).collect();
                    sessions.sort_by(|a, b| {
                        let (x, y) = (marks[&a.id].is_some(), marks[&b.id].is_some());
                        y.cmp(&x).then(b.time.updated.total_cmp(&a.time.updated))
                    });
                    // With an empty query the recents leave out open tabs, which the strip shows, unless a
                    // background tab awaits input; typing searches every session.
                    let candidates: Vec<&SessionInfo> = sessions
                        .iter()
                        .copied()
                        .filter(|session| {
                            !tabs.contains(&session.id.0)
                                || (marks[&session.id].is_some() && current.as_deref() != Some(session.id.0.as_str()))
                        })
                        .collect();
                    let attention_count = candidates.iter().filter(|session| marks[&session.id].is_some()).count();
                    let listed: Vec<&SessionInfo> = if filtering {
                        sessions
                    } else {
                        candidates.into_iter().take(RECENT_LIMIT.max(attention_count)).collect()
                    };
                    listed
                        .into_iter()
                        .map(|session| {
                            let mark = marks[&session.id];
                            let target = if active {
                                Target::Session(session.id.clone())
                            } else {
                                Target::Server { server, session: Some(session.id.clone()) }
                            };
                            let option =
                                session_option(&theme, store, session, target, tag, tabs.contains(&session.id.0), now);
                            (mark.is_some(), session.time.updated, option)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default();
        (rows, project_rows(tui, server, labelled))
    }

    fn worktree_options(&self, server: usize, id: &ProjectID) -> Vec<SelectOption<Target>> {
        let Some(tui) = self.tui() else { return Vec::new() };
        let theme = dialog_theme(&tui);
        let state = self.state.borrow();
        let Some(data) = tui.servers.store(server) else { return Vec::new() };
        let Some(project) = data.read(|store| store.project(id).cloned()) else { return Vec::new() };
        let canonical = project.canonical.as_str();
        let location = current_location(&tui, server, data);
        let current = location.directory.as_str();
        let home = home();
        let mut directories: Vec<&str> = vec![canonical];
        directories.extend(state.worktrees.iter().flatten().map(String::as_str));
        let title = |directory: &str| {
            if directory == canonical {
                project_name(Some(&project)).unwrap_or_else(|| basename(directory).into())
            } else {
                basename(directory).to_owned()
            }
        };
        let dialog = u32::from(tui.app.size().0).saturating_sub(2).min(DialogSize::Large.width());
        let widest = directories.iter().map(|directory| title(directory).width()).max().unwrap_or(0);
        let width = (select::content_width(dialog) as i64 - widest as i64).max(0);
        let mut seen = HashSet::new();
        directories.retain(|directory| seen.insert(*directory));
        // Stable: the project root first, then the current directory.
        directories.sort_by_key(|directory| {
            if *directory == canonical {
                0
            } else if *directory == current {
                1
            } else {
                2
            }
        });
        directories
            .into_iter()
            .map(|directory| {
                let footer = truncate_file_path(&abbreviate_home(directory, &home), width);
                let pad = (width as usize).saturating_sub(footer.width());
                let mut option = SelectOption::new(
                    title(directory),
                    Target::Project { server, directory: directory.to_owned(), project_id: None },
                )
                .footer(format!("{footer}{}", " ".repeat(pad)));
                if directory == current {
                    option.gutter = Some(selected_mark(theme.text.formfield.selected));
                }
                option
            })
            .collect()
    }

    fn snapshot(&self) -> Selection {
        let select = self.select.borrow().clone();
        Selection {
            view: self.state.borrow().view.clone(),
            filter: select.as_ref().map(Select::filter).unwrap_or_default(),
            selected: select.and_then(|select| select.selected()).map(|option| option.value),
        }
    }

    /// `right` on a project with worktrees opens its drill-down.
    fn show_worktrees(self: &Rc<Self>) {
        let selected = self.select.borrow().as_ref().and_then(Select::selected).map(|option| option.value);
        let Some(Target::Project { server, directory, project_id: Some(id) }) = selected else { return };
        let back = self.snapshot();
        self.state.borrow_mut().back = Some(back);
        let open = self.clone();
        self.defer(move || {
            open.build(Selection {
                view: OpenView::Worktrees(server, id),
                filter: String::new(),
                selected: Some(Target::Project { server, directory, project_id: None }),
            })
        });
    }

    fn back(self: &Rc<Self>) {
        let Some(selection) = self.state.borrow_mut().back.clone() else { return };
        let open = self.clone();
        self.defer(move || open.build(selection));
    }

    fn new_worktree(self: &Rc<Self>) {
        let Some((server, id)) = self.worktree_project() else { return };
        let previous = self.snapshot();
        let title = format!("{} / New worktree", self.project_title(server, &id));
        let open = self.clone();
        self.defer(move || {
            let Some(tui) = open.tui() else { return };
            let weak = Rc::downgrade(&open);
            let cancel = {
                let previous = previous.clone();
                bind!(weak, |open| {
                    let previous = previous.clone();
                    let reopen = open.clone();
                    open.defer(move || reopen.build(previous));
                })
            };
            let built = open.clone();
            tui.dialogs.replace(
                move |cx| {
                    let (weak, id) = (weak.clone(), id.clone());
                    let (view, handle) = prompt(
                        cx,
                        PromptProps {
                            title: title.clone(),
                            size: DialogSize::Large,
                            placeholder: Some("Worktree name (optional)".into()),
                            description: Some(Rc::new(move |cx| {
                                Text::new(&cx.app, "Leave blank for a random name.").fg(cx.theme.text.muted).as_any()
                            })),
                            busy_text: Some("Creating worktree…".into()),
                            on_cancel: Some(Rc::new(cancel.clone())),

                            on_confirm: Some(Rc::new(bind!(weak, |open, value: &str| open.create_worktree(
                                server,
                                id.clone(),
                                value.trim().to_owned()
                            )))),
                            ..PromptProps::default()
                        },
                    );
                    *built.prompt.borrow_mut() = Some(handle);
                    let owner = built.clone();
                    cx.on_close(opentui::keymap::Disposer::new(move || {
                        owner.prompt.borrow_mut().take();
                    }));
                    view
                },
                None,
                DialogOptions::new(DialogSize::Large).key(KEY),
            );
        });
    }

    fn create_worktree(self: &Rc<Self>, server: usize, id: ProjectID, name: String) {
        let Some(tui) = self.tui() else { return };
        let Some(prompt) = self.prompt.borrow().clone() else { return };
        prompt.set_busy(true);
        let client = tui.servers.client(server);
        let input = WorktreeCreateInput {
            project_id: id,
            name: (!name.is_empty()).then_some(name),
            ..WorktreeCreateInput::default()
        };
        tui.app.spawn(
            async move { client.worktree_create(&input).await },
            bind!(self, |open, _, result| {
                let Some(tui) = open.tui() else { return };
                // Ignore a completion for a prompt that no longer exists.
                let Some(current) = open.prompt.borrow().clone() else { return };
                match result {
                    Ok(created) => {
                        tui.dialogs.clear();
                        open_directory(&tui, server, created.directory.0);
                    }
                    Err(error) => {
                        current.set_busy(false);
                        tui.toasts.show(
                            ToastOptions::new(Variant::Error, error.to_string()).title("Creating worktree failed"),
                        );
                    }
                }
            }),
        );
    }

    /// Closes this dialog and opens `/servers`.
    fn servers(self: &Rc<Self>) {
        let Some(tui) = self.tui() else { return };
        tui.app.defer(bind!(tui, |tui, _| {
            tui.dialogs.clear();
            crate::dialogs::servers::show(&tui);
        }));
    }

    fn choose(self: &Rc<Self>, target: Target) {
        let Some(tui) = self.tui() else { return };
        tui.app.defer(bind!(tui, |tui, _| {
            tui.dialogs.clear();
            match target {
                Target::Session(id) => tui.show_session(id),
                Target::Server { server, session } => {
                    crate::servers::switch(&tui, server, session.map_or(Route::Home, |id| Route::Session { id }))
                }
                Target::Project { server, directory, .. } => open_directory(&tui, server, directory),
            }
        }));
    }

    /// Runs `run` after the current key or select handler returns.
    fn defer(&self, run: impl FnOnce() + 'static) {
        if let Some(tui) = self.tui() {
            tui.app.defer(move |_| run());
        }
    }
}

/// The machine tabs in order: All, then each server by index.
fn machine_tabs(tui: &Tui) -> Vec<Option<usize>> {
    std::iter::once(None).chain(tui.servers.ids().into_iter().map(Some)).collect()
}

/// The status glyph and colour a machine tab shows before its label. A connected server shows none.
/// A connected parked server shows its sessions' attention in the session rows' colour.
fn machine_mark(tui: &Tui, theme: &Theme, machine: Option<usize>) -> Option<(&'static str, Color)> {
    let server = machine?;
    match tui.servers.status(server) {
        Status::Connected => parked_attention(tui, server).map(|mark| (mark, theme.text.feedback.warning.base)),
        status => Some(status_mark(theme, &status)),
    }
}

/// `!` while a session of the parked `server` waits on a permission, else `?` for a question.
fn parked_attention(tui: &Tui, server: usize) -> Option<&'static str> {
    if server == tui.servers.active() {
        return None;
    }
    let data = tui.servers.store(server)?;
    let mark = data.read(|state| state.sessions().into_iter().filter_map(|info| attention(state, &info.id)).min())?;
    // `!` sorts before `?`, so a permission wins.
    Some(if mark == '!' { "!" } else { "?" })
}

/// The label each tab shows in `room` cells, where `fixed` is each tab's width besides its label. When the tabs fit,
/// each shows its full label. Otherwise the active tab keeps its full label, and the room left over is split evenly
/// among the other tabs, each label cut with `…` to its share.
fn fit_labels(labels: &[String], fixed: &[usize], active: usize, room: usize) -> Vec<String> {
    let widths: Vec<usize> = labels.iter().map(|label| string_width(label)).collect();
    let total: usize = fixed.iter().zip(&widths).map(|(cost, width)| cost + width).sum();
    if total <= room {
        return labels.to_vec();
    }
    let others: usize = fixed.iter().enumerate().filter(|(index, _)| *index != active).map(|(_, cost)| cost).sum();
    let share = room.saturating_sub(fixed[active] + widths[active] + others) / (labels.len() - 1);
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| if index == active { label.clone() } else { truncate_width(label, share.max(1)) })
        .collect()
}

/// Tab and shift+tab (or ctrl+pagedown and ctrl+pageup) step through the machine tabs, alt+1 to alt+9 jump to one.
fn machine_commands(weak: Weak<Open>) -> Vec<TuiCommand> {
    let mut commands = vec![
        TuiCommand::inline("tab", bind!(weak, |open, _, _| open.step_machine(1))).title("Next machine").group("Dialog"),
        TuiCommand::inline("ctrl+pagedown", bind!(weak, |open, _, _| open.step_machine(1)))
            .title("Next machine")
            .group("Dialog"),
        TuiCommand::inline("shift+tab", bind!(weak, |open, _, _| open.step_machine(-1)))
            .title("Previous machine")
            .group("Dialog"),
        TuiCommand::inline("ctrl+pageup", bind!(weak, |open, _, _| open.step_machine(-1)))
            .title("Previous machine")
            .group("Dialog"),
    ];
    commands.extend((1..=9).map(|number| {
        TuiCommand::inline(format!("alt+{number}"), bind!(weak, |open, _, _| open.jump_machine(number)))
            .title(format!("Machine {number}"))
            .group("Dialog")
    }));
    commands
        .push(TuiCommand::inline("ctrl+s", bind!(weak, |open, _, _| open.servers())).title("Servers").group("Dialog"));
    commands
}

/// The projects of the store of `server`, each opening its directory, or its worktrees when it is a git project.
/// `labelled` prefixes each footer with the server's label (the All tab).
fn project_rows(tui: &Tui, server: usize, labelled: bool) -> Vec<SelectOption<Target>> {
    let Some(data) = tui.servers.store(server) else { return Vec::new() };
    let theme = dialog_theme(tui);
    let home = home();
    let width = u32::from(tui.app.size().0).saturating_sub(2).min(DialogSize::Large.width());
    let content = select::content_width(width) as i64;
    let location = current_location(tui, server, data);
    let current = location.directory.as_str();
    let (projects, current_project) = data.read(|store| {
        let info = store.location(Some(&location)).and_then(|data| data.info.as_ref());
        let projects: Vec<_> = store.projects().into_iter().cloned().collect();
        (projects, info.map(|info| info.project.canonical.0.clone()))
    });
    let current_project = current_project.as_deref();
    let prefix = if labelled { format!("{} · ", tui.servers.label(server)) } else { String::new() };
    let mut canonicals = HashSet::new();
    let mut options = Vec::new();
    for project in projects
        .iter()
        .filter(|project| project.canonical.as_str() != "/")
        .filter(|project| canonicals.insert(project.canonical.0.clone()))
    {
        let directory = project.canonical.as_str();
        let title = project_name(Some(project)).unwrap_or_else(|| basename(directory).into());
        let footer = abbreviate_home(directory, &home);
        let git = project.vcs.as_ref().is_some_and(|vcs| vcs.as_str() == "git");
        let width = content - title.width() as i64 - prefix.width() as i64 - if git { 2 } else { 0 };
        let mut option = SelectOption::new(
            title,
            Target::Project { server, directory: directory.to_owned(), project_id: git.then(|| project.id.clone()) },
        )
        .footer(format!("{prefix}{}{}", truncate_file_path(&footer, width), if git { " →" } else { "" }))
        .search_text(format!("{footer} {}", project_name(Some(project)).unwrap_or_default()))
        .category("Projects");
        if directory == current || Some(directory) == current_project {
            option.gutter = Some(selected_mark(theme.text.formfield.selected));
        }
        options.push(option);
    }
    options
}

/// Opens `directory` on `server`, switching to that server first when it is not the active one.
fn open_directory(tui: &Tui, server: usize, directory: String) {
    if server != tui.servers.active() {
        crate::servers::switch(tui, server, Route::Home);
    }
    if tui.servers.active() == server {
        crate::features::location::navigate_home(tui, Some(opencode_store::Location::new(directory)));
    }
}

fn recent_input() -> SessionListInput {
    SessionListInput {
        limit: Some(50),
        order: Some(SessionListInputOrder::Desc),
        parent_id: Some(None),
        archived: Some(false),
        ..SessionListInput::default()
    }
}

fn selected_mark(color: Color) -> Gutter {
    Rc::new(move |app: &App, _: Color| Text::new(app, "●").fg(color).as_any())
}

fn home() -> String {
    opencode_local::paths::home()
}

/// The location a server's rows are listed for: the active server's current one, or a parked server's default.
fn current_location(tui: &Tui, server: usize, data: &opencode_store::Data) -> opencode_store::Location {
    if server == tui.servers.active() {
        return crate::features::location::active(tui);
    }
    data.read(|store| store.default_location().clone())
}

/// One session row of the Projects view and of the machine tabs. `server`, the All tab's label, prefixes the footer and
/// joins the search text.
fn session_option(
    theme: &Theme,
    store: &opencode_store::state::State,
    session: &SessionInfo,
    target: Target,
    server: Option<&str>,
    in_tab: bool,
    now: f64,
) -> SelectOption<Target> {
    let mark = attention(store, &session.id);
    let label = session_label(session, store.project(&session.project_id));
    let label = if label.is_empty() { String::new() } else { format!("{} · ", select::truncate(&label, 30)) };
    let footer_server = server.map(|server| format!("{server} · ")).unwrap_or_default();
    let footer = format!("{footer_server}{label}{}", time_ago(now, session.time.updated));
    let search_suffix = server.map(|server| format!(" {server}")).unwrap_or_default();
    let search = format!("{} {}{search_suffix}", session.id.0, session.location.directory.0);
    let accent = theme.accent().step(200);
    let tab: Option<Gutter> =
        in_tab.then(|| Rc::new(move |app: &App, _: Color| Text::new(app, "▪").fg(accent).as_any()) as Gutter);
    let mut option = SelectOption::new(title(session), target).search_text(search).category("Sessions").footer(footer);
    option.gutter = status_gutter(theme, mark, mark.is_none() && running(store, &session.id), tab);
    option
}

fn time_ago(now: f64, timestamp: f64) -> String {
    let minutes = ((now - timestamp) / 60_000.0).floor() as i64;
    if minutes < 1 {
        return "now".into();
    }
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h");
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{days}d");
    }
    let months = days / 30;
    if months < 12 {
        return format!("{months}mo");
    }
    format!("{}y", days / 365)
}

/// `truncateFilePath`: keeps the root (`/`, `C:\`, `\\server\share\`) and the basename, then as many parents as
/// fit, with `…` for the rest. Windows paths are told by their shape, on any platform.
pub(crate) fn truncate_file_path(value: &str, max: i64) -> String {
    if max <= 0 {
        return String::new();
    }
    let max = max as usize;
    if value.width() <= max {
        return value.to_owned();
    }
    let is_sep = |c: char| c == '/' || c == '\\';
    let bytes = value.as_bytes();
    let drive =
        (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && is_sep(char::from(bytes[2])))
            .then(|| char::from(bytes[2]));
    let unc = unc_root(value);
    let windows = drive.is_some() || unc.is_some() || (!value.contains('/') && value.contains('\\'));
    let separator = match (drive, unc) {
        (Some(separator), _) => separator,
        (None, Some(("//", ..))) => '/',
        _ if windows => '\\',
        _ => '/',
    };
    let (root, source) = match (drive, unc) {
        (Some(_), _) => (format!("{}{separator}", &value[..2]), &value[3..]),
        (None, Some((lead, server, share, end))) => {
            (format!("{lead}{server}{separator}{share}{separator}"), &value[end..])
        }
        _ if value.starts_with('/') => ("/".to_owned(), &value[1..]),
        _ => (String::new(), value),
    };
    let root = root.as_str();
    let segments: Vec<&str> = source
        .split(|c: char| if windows { is_sep(c) } else { c == separator })
        .filter(|segment| !segment.is_empty())
        .collect();
    let base = segments.last().copied().unwrap_or(value);
    if segments.len() < 2 {
        if root.width() >= max {
            return take_start(root, max);
        }
        return format!("{root}{}", truncate_basename(base, max - root.width()));
    }
    let prefix = format!("{root}…{separator}");
    let Some(base_width) = max.checked_sub(prefix.width()).filter(|width| *width > 0) else {
        return take_start(&prefix, max);
    };
    let compact = truncate_basename(base, base_width);
    if compact != base {
        return prefix + &compact;
    }
    let mut selected = vec![base.to_owned()];
    let mut width = prefix.width() + base.width();
    for segment in segments[..segments.len() - 1].iter().rev() {
        let next = segment.width() + 1;
        if width + next > max {
            let available = max as i64 - width as i64 - 1;
            if available > 1 {
                selected.insert(0, take_start(segment, available as usize - 1) + "…");
            }
            break;
        }
        selected.insert(0, (*segment).to_owned());
        width += next;
    }
    prefix + &selected.join(&separator.to_string())
}

fn unc_root(value: &str) -> Option<(&str, &str, &str, usize)> {
    let lead = ["\\\\", "//"].into_iter().find(|lead| value.starts_with(lead))?;
    let is_sep = |c: char| c == '/' || c == '\\';
    let rest = &value[2..];
    let server = rest.find(is_sep).filter(|end| *end > 0)?;
    let after = &rest[server + 1..];
    let share = after.find(is_sep).unwrap_or(after.len());
    if share == 0 {
        return None;
    }
    let end = 2 + server + 1 + share + usize::from(share < after.len());
    Some((lead, &rest[..server], &after[..share], end))
}

fn truncate_basename(value: &str, max: usize) -> String {
    if value.width() <= max {
        return value.to_owned();
    }
    if max <= 1 {
        return take_start("…", max);
    }
    let dot = value.rfind('.').filter(|dot| *dot > 0);
    let extension = dot.map_or("", |dot| &value[dot..]);
    if extension.width() >= max {
        return format!("…{}", take_end(extension, max - 1));
    }
    let stem = dot.map_or(value, |dot| &value[..dot]);
    format!("{}…{extension}", take_start(stem, max - extension.width() - 1))
}

fn take_start(value: &str, max: usize) -> String {
    let mut width = 0;
    value
        .chars()
        .take_while(|c| {
            width += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
            width <= max
        })
        .collect()
}

fn take_end(value: &str, max: usize) -> String {
    let reversed: String = value.chars().rev().collect();
    take_start(&reversed, max).chars().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Windows paths, which no test on another system draws: `\` and drive and UNC roots.
    #[test]
    fn windows_file_paths_truncate_as_typescript_does() {
        for (path, max, expected) in [
            ("packages\\tui\\src\\ui\\dialog-select.tsx", 22, "…\\ui\\dialog-select.tsx"),
            ("dir/file\\name.ts", 14, "…/file\\name.ts"),
            ("C:\\file.ts", 9, "C:\\fi….ts"),
            ("C:\\Users\\kit\\src\\file.ts", 16, "C:\\…\\src\\file.ts"),
            ("C:/Users/kit/src/file.ts", 16, "C:/…/src/file.ts"),
            ("C:\\Users\\kit/src/file.ts", 16, "C:\\…\\src\\file.ts"),
            ("\\\\server\\share\\src\\file.ts", 25, "\\\\server\\share\\…\\file.ts"),
        ] {
            assert_eq!(truncate_file_path(path, max), expected, "{path}");
        }
    }
}
