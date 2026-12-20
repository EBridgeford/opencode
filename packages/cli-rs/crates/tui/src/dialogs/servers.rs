//! The servers the TUI is connected to (the `servers` flag): rename, remove, retry and sign in.

use opencode_tui_ui::select::{FooterHint, Group, Select, SelectAction};

use super::open;
use super::session_list::dialog_theme;
use crate::prelude::*;
use crate::servers::Status;

thread_local! {
    static SERVERS: RefCell<Weak<Servers>> = const { RefCell::new(Weak::new()) };
}

pub fn install(tui: &Rc<Tui>) {
    if !crate::servers::enabled(tui) {
        return;
    }
    let command = TuiCommand::new("servers.list", bind!(tui, |tui, _: Option<&str>, _| show(&tui)))
        .bind(Bind::Off)
        .title("Servers")
        .group("System")
        .palette()
        .slash("servers");
    tui.keymap.install(
        "servers",
        [KeymapLayer::global(vec![command]), KeymapLayer::global(Vec::new()).bindings(["servers.list"])],
    );
}

pub(crate) fn show(tui: &Tui) {
    show_row(tui, None);
}

/// Repaints the dialog while it is open.
pub(crate) fn refresh() {
    let Some(servers) = SERVERS.with(|slot| slot.borrow().upgrade()) else { return };
    servers.refresh();
}

/// Opens the dialog with `server`'s row selected, when it is given.
fn show_row(tui: &Tui, initial: Option<usize>) {
    let servers = Rc::new(Servers { tui: tui.weak(), select: RefCell::new(None) });
    SERVERS.with(|slot| *slot.borrow_mut() = Rc::downgrade(&servers));
    let built = servers.clone();
    tui.dialogs.replace(
        move |cx| {
            let servers = built.clone();
            let weak = Rc::downgrade(&servers);
            let mut props = SelectProps::new("Servers", servers.options(&cx.theme));
            props.search_in_title = true;
            props.title_placeholder = Some("Search servers".to_owned());
            props.preserve_selection = true;
            props.on_select =
                Some(Rc::new(bind!(weak, |servers, option: &SelectOption<usize>| servers.open(option.value))));
            props.actions = vec![
                SelectAction {
                    bind: Some("ctrl+r".into()),
                    hidden_when: Some(Rc::new(bind!(weak, |servers, option: Option<&SelectOption<usize>>| {
                        servers.unsaved(option)
                    }, else true))),
                    ..SelectAction::new(
                        "dialog.servers.rename",
                        "rename",
                        bind!(weak, |servers, option: &SelectOption<usize>| servers.rename(option.value)),
                    )
                },
                SelectAction {
                    bind: Some("ctrl+d".into()),
                    hidden_when: Some(Rc::new(bind!(weak, |servers, option: Option<&SelectOption<usize>>| {
                        servers.unsaved(option)
                    }, else true))),
                    ..SelectAction::new(
                        "dialog.servers.remove",
                        "remove",
                        bind!(weak, |servers, option: &SelectOption<usize>| servers.remove(option.value)),
                    )
                },
            ];
            props.dynamic_hints = Some(Rc::new(bind!(weak, |servers| servers.hints())));
            let (view, handle) = select::select(cx, props);
            if let Some(server) = initial.filter(|_| !cx.rebuilt()) {
                handle.move_to(&server);
            }
            *servers.select.borrow_mut() = Some(handle);
            // The dialog owns the list; handlers hold weak references.
            cx.on_close(Disposer::new(move || {
                servers.select.borrow_mut().take();
            }));
            view
        },
        None,
        DialogOptions::default(),
    );
}

struct Servers {
    tui: Weak<Tui>,
    select: RefCell<Option<Select<usize>>>,
}

impl Servers {
    fn refresh(&self) {
        let Some(tui) = self.tui.upgrade() else { return };
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            select.set_options(self.options(&dialog_theme(&tui)));
        }
    }

    fn options(&self, theme: &Theme) -> Vec<SelectOption<usize>> {
        let Some(tui) = self.tui.upgrade() else { return Vec::new() };
        let active = tui.servers.active();
        tui.servers
            .ids()
            .into_iter()
            .map(|server| {
                let label = tui.servers.label(server);
                let status = tui.servers.status(server);
                let (glyph, color) = status_mark(theme, &status);
                let mut option = SelectOption::new(label.clone(), server);
                option.description = Some(description(&tui, server, &label, &status));
                option.footer = (server == active).then(|| "current".to_owned());
                option.gutter = Some(Rc::new(move |app: &App, _: Color| Text::new(app, glyph).fg(color).as_any()));
                option
            })
            .collect()
    }

    fn selected(&self) -> Option<(usize, Status)> {
        let tui = self.tui.upgrade()?;
        let option = self.select.borrow().as_ref()?.selected()?;
        Some((option.value, tui.servers.status(option.value)))
    }

    fn unsaved(&self, option: Option<&SelectOption<usize>>) -> bool {
        let Some(tui) = self.tui.upgrade() else { return true };
        !option.is_some_and(|option| tui.servers.saved(option.value))
    }

    fn hints(&self) -> Vec<FooterHint> {
        let Some(tui) = self.tui.upgrade() else { return Vec::new() };
        let Some((server, status)) = self.selected().filter(|(server, _)| *server != tui.servers.active()) else {
            return Vec::new();
        };
        let title = match status {
            Status::Connected => "open",
            Status::Connecting | Status::Offline => "retry",
            Status::SignedOut if tui.servers.saved(server) => "sign in",
            Status::SignedOut => return Vec::new(),
        };
        vec![FooterHint { title: title.into(), label: "enter".into(), group: Some(Group::Primary) }]
    }

    /// Enter: the current server closes the dialog, a connected one opens its machine tab, a parked one is tried
    /// again, and a signed-out one asks for its password.
    fn open(&self, server: usize) {
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.servers.active() == server {
            return tui.dialogs.clear();
        }
        match tui.servers.status(server) {
            Status::Connected => {
                tui.dialogs.clear();
                tui.app.defer(bind!(tui, |tui, _| open::show_machine(&tui, Some(server))));
            }
            Status::Connecting | Status::Offline => crate::servers::retry(&tui, server),
            Status::SignedOut if tui.servers.saved(server) => sign_in(&tui, server),
            Status::SignedOut => {}
        }
    }

    fn rename(&self, server: usize) {
        let Some(tui) = self.tui.upgrade() else { return };
        rename(&tui, server);
    }

    fn remove(&self, server: usize) {
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.servers.active() == server {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Switch to another server before removing this one"));
            return;
        }
        remove(&tui, server);
    }
}

/// Shows the dialog again with `server`'s row selected, after the prompt or confirm that replaced it has closed.
fn back(tui: &Tui, server: usize) {
    let weak = tui.weak();
    tui.app.defer(bind!(weak, |tui, _| show_row(&tui, Some(server))));
}

fn rename(tui: &Tui, server: usize) {
    let label = tui.servers.label(server);
    let address = tui.servers.address(server);
    let value = (label != address).then_some(label);
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let (weak, back_weak) = (weak.clone(), weak.clone());
            let (view, _) = opencode_tui_ui::prompt::prompt(
                cx,
                opencode_tui_ui::prompt::PromptProps {
                    title: "Rename server".into(),
                    placeholder: Some(address.clone()),
                    value: value.clone(),
                    on_confirm: Some(Rc::new(move |name: &str| {
                        let Some(tui) = weak.upgrade() else { return };
                        crate::servers::rename(&tui, server, Some(name.to_owned()));
                        back(&tui, server);
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = back_weak.upgrade() {
                            back(&tui, server);
                        }
                    })),
                    ..opencode_tui_ui::prompt::PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn remove(tui: &Tui, server: usize) {
    let label = tui.servers.label(server);
    let weak = tui.weak();
    let closed = tui.weak();
    // Closing the confirm (Remove, Cancel or escape) comes back to the list. The confirm's buttons clear the dialogs
    // after their callback, so the list is shown from the close handler, deferred, once that clear is done.
    tui.dialogs.replace(
        move |cx| {
            let confirmed = weak.clone();
            opencode_tui_ui::confirm::confirm(
                cx,
                opencode_tui_ui::confirm::ConfirmProps {
                    title: format!("Remove {label}?"),
                    message: "It leaves your server list. Its projects and sessions stay on the server, and you can add it again by its address.".into(),
                    on_confirm: Some(Rc::new(move || {
                        let Some(tui) = confirmed.upgrade() else { return };
                        crate::servers::remove(&tui, server);
                    })),
                    confirm_label: Some("Remove".into()),
                    cancel_label: Some("Cancel".into()),
                    cancel_first: true,
                    ..opencode_tui_ui::confirm::ConfirmProps::default()
                },
            )
        },
        Some(Box::new(move || {
            let Some(tui) = closed.upgrade() else { return };
            back(&tui, server);
        })),
        DialogOptions::default(),
    );
}

fn sign_in(tui: &Tui, server: usize) {
    let label = tui.servers.label(server);
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let (confirmed, cancelled) = (weak.clone(), weak.clone());
            let (view, _) = opencode_tui_ui::prompt::prompt(
                cx,
                opencode_tui_ui::prompt::PromptProps {
                    title: format!("Sign in to {label}"),
                    placeholder: Some("Password".into()),
                    on_confirm: Some(Rc::new(move |password: &str| {
                        if password.trim().is_empty() {
                            return;
                        }
                        let Some(tui) = confirmed.upgrade() else { return };
                        crate::servers::sign_in(&tui, server, password.to_owned());
                        back(&tui, server);
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = cancelled.upgrade() {
                            back(&tui, server);
                        }
                    })),
                    ..opencode_tui_ui::prompt::PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

/// The glyph and colour of a server's status, on its row and on its machine tab: ● for connected, ◌ for a server
/// that is not connected, in the warning colour when it needs a password.
pub(crate) fn status_mark(theme: &Theme, status: &Status) -> (&'static str, Color) {
    match status {
        Status::Connected => ("●", theme.text.feedback.success.base),
        Status::SignedOut => ("◌", theme.text.feedback.warning.base),
        Status::Connecting | Status::Offline => ("◌", theme.text.muted),
    }
}

/// The address (unless the title already shows it), the status, then the version or "ready" for a connected server
/// whose version is unknown.
fn description(tui: &Tui, server: usize, label: &str, status: &Status) -> String {
    let address = tui.servers.address(server);
    [
        (address != label).then_some(address),
        match status {
            Status::Connected => None,
            Status::Connecting => Some("connecting".to_owned()),
            Status::Offline => Some("offline".to_owned()),
            Status::SignedOut => Some("signed out".to_owned()),
        },
        tui.servers.version(server).or_else(|| matches!(status, Status::Connected).then(|| "ready".to_owned())),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}
