//! The servers the TUI is connected to (the `servers` flag). One is active: `tui.data`, `tui.local` and
//! `tui.directory` are its store, selections and directory, and the views show it. The others stay connected, parked,
//! with their stores live, so the open dialog lists their sessions; opening one makes its server the active one in
//! place. This is desktop's server checkout (`apps/desktop/src/workspace/servers/runtime.rs`) for one window.

use std::cell::OnceCell;
use std::ops::Deref;
use std::sync::Arc;

use opencode_api::client::{Auth, Client};
use opencode_api::error::Error;
use opencode_api::events::{self, Connection};
use opencode_api::generated::{LocationGetInput, V2Event};
use opencode_api::kinds::EventKinds;
use opencode_api::transport::Transport;
use opencode_plugin::abi::{Attention, SoundName};
use opencode_store::{Data, Dirty, Listening, Options};

use crate::local::Local;
use crate::plugins::notifications::{self, Sessions};
use crate::prelude::*;

/// A server the TUI is connected to: the constructor input, moved into its slot.
pub struct Server {
    /// Its address: the URL without its scheme.
    pub address: String,
    /// The URL of its record in the saved servers, when it is saved: only a saved server is renamed or removed.
    pub saved: Option<String>,
    /// The saved record's `displayName`.
    pub name: Option<String>,
    pub client: Client,
    /// Stores its tabs and terminal selections apart (`Storage::with_server`).
    pub storage_key: Option<String>,
    /// It runs on this machine, so its paths are this machine's.
    pub local: bool,
}

/// Where a server's connection stands, as the open dialog shows it.
#[derive(Clone, Debug)]
pub enum Status {
    /// Not connected yet.
    Connecting,
    /// The last attempt failed; it is tried again.
    Offline,
    Connected,
    /// It answered 401 or 403, so it is not tried again.
    SignedOut,
}

pub struct Servers {
    slots: Chain,
    active: Cell<usize>,
    /// Whether the servers open their event streams, as `connect` was told.
    events: Cell<bool>,
}

struct Slot {
    address: String,
    saved: Option<String>,
    local: bool,
    storage_key: Option<String>,
    /// What rename sets.
    name: RefCell<Option<String>>,
    /// What sign-in replaces.
    client: RefCell<Client>,
    /// `/api/info`, read when the server connects.
    version: RefCell<Option<String>>,
    hostname: RefCell<Option<String>>,
    status: RefCell<Status>,
    /// Set once the server's directory is known.
    checkout: OnceCell<Checkout>,
    connection: RefCell<Option<Connection>>,
    due: Cell<bool>,
    /// Removed from the saved servers: every list skips it, and its connection is gone.
    removed: Cell<bool>,
    /// Counts the directory reads; a read or timer that is not the latest one does nothing.
    attempt: Cell<u32>,
    /// Its alerts while it is parked, and the listening that feeds them.
    parked: RefCell<Parked>,
    /// It dropped while parked, so its reconnection is told once.
    disconnected: Cell<bool>,
}

impl Slot {
    fn new(server: Server, checkout: Option<Checkout>) -> Self {
        Self {
            address: server.address,
            saved: server.saved,
            local: server.local,
            storage_key: server.storage_key,
            name: RefCell::new(server.name),
            client: RefCell::new(server.client),
            version: RefCell::default(),
            hostname: RefCell::default(),
            status: RefCell::new(Status::Connecting),
            checkout: checkout.map(OnceCell::from).unwrap_or_default(),
            connection: RefCell::default(),
            due: Cell::new(false),
            removed: Cell::new(false),
            attempt: Cell::new(0),
            parked: RefCell::default(),
            disconnected: Cell::new(false),
        }
    }

    /// The server runs on this machine and is not saved: it is the one this machine runs.
    fn unsaved_local(&self) -> bool {
        self.local && self.saved.is_none()
    }
}

/// The slots in the order they were added. A slot is never moved or dropped: each node is boxed, and `push` links the
/// new one through the last node's `OnceCell`, so a `&Slot` taken before a push stays valid while the chain grows.
struct Chain {
    slot: Slot,
    next: OnceCell<Box<Chain>>,
}

impl Chain {
    fn new(slot: Slot) -> Self {
        Self { slot, next: OnceCell::new() }
    }

    fn nodes(&self) -> impl Iterator<Item = &Chain> {
        std::iter::successors(Some(self), |&chain| chain.next.get().map(Box::as_ref))
    }

    fn iter(&self) -> impl Iterator<Item = &Slot> {
        self.nodes().map(|chain| &chain.slot)
    }

    fn len(&self) -> usize {
        self.iter().count()
    }

    /// Appends `slot` after the last one and returns its index.
    fn push(&self, slot: Slot) -> usize {
        let (index, last) = self.nodes().enumerate().last().expect("a chain has a first slot");
        assert!(last.next.set(Box::new(Chain::new(slot))).is_ok(), "the last slot has no next");
        index + 1
    }
}

struct Checkout {
    data: Data,
    directory: String,
    /// Made when the server is first active.
    local: OnceCell<Rc<Local>>,
}

/// A per-server field of [`Tui`]: it derefs to the active server's value.
pub struct Active<T> {
    servers: Rc<Servers>,
    field: fn(&Checkout) -> &T,
}

impl<T> Deref for Active<T> {
    type Target = T;

    fn deref(&self) -> &T {
        (self.field)(self.servers.checkout(self.servers.active()))
    }
}

impl Servers {
    /// The server the TUI starts on, active, with its store, directory and selections, then `others`.
    pub(crate) fn new(launch: Server, data: Data, directory: String, others: Vec<Server>) -> Rc<Self> {
        let slots = Chain::new(Slot::new(launch, Some(Checkout { data, directory, local: OnceCell::new() })));
        others.into_iter().for_each(|server| {
            slots.push(Slot::new(server, None));
        });
        Rc::new(Self { slots, active: Cell::new(0), events: Cell::new(false) })
    }

    pub(crate) fn data(self: &Rc<Self>) -> Active<Data> {
        Active { servers: self.clone(), field: |checkout| &checkout.data }
    }

    pub(crate) fn directory(self: &Rc<Self>) -> Active<String> {
        Active { servers: self.clone(), field: |checkout| &checkout.directory }
    }

    pub(crate) fn selections(self: &Rc<Self>, launch: Rc<Local>) -> Active<Rc<Local>> {
        let _ = self.checkout(0).local.set(launch);
        Active {
            servers: self.clone(),
            field: |checkout| checkout.local.get().expect("the active server has its selections"),
        }
    }

    /// The servers that are not removed, in order.
    pub(crate) fn ids(&self) -> Vec<usize> {
        self.slots.iter().enumerate().filter(|(_, slot)| !slot.removed.get()).map(|(server, _)| server).collect()
    }

    fn slot(&self, server: usize) -> &Slot {
        self.slots.iter().nth(server).expect("every server has a slot")
    }

    /// Appends `server` as the last slot and returns its index.
    fn append(&self, server: Server) -> usize {
        self.slots.push(Slot::new(server, None))
    }

    pub fn active(&self) -> usize {
        self.active.get()
    }

    /// What the TUI calls `server`: its display name, else the hostname of the unsaved local service, else its address.
    pub(crate) fn label(&self, server: usize) -> String {
        let slot = self.slot(server);
        if let Some(name) = slot.name.borrow().clone() {
            return name;
        }
        if !slot.unsaved_local() {
            return slot.address.clone();
        }
        slot.hostname.borrow().clone().unwrap_or_else(|| "This computer".to_owned())
    }

    /// The address of `server` as its row shows it: "This computer" for the unsaved local service.
    pub(crate) fn address(&self, server: usize) -> String {
        let slot = self.slot(server);
        match slot.unsaved_local() {
            true => "This computer".to_owned(),
            false => slot.address.clone(),
        }
    }

    pub(crate) fn saved(&self, server: usize) -> bool {
        self.slot(server).saved.is_some()
    }

    pub(crate) fn version(&self, server: usize) -> Option<String> {
        self.slot(server).version.borrow().clone()
    }

    pub fn status(&self, server: usize) -> Status {
        self.slot(server).status.borrow().clone()
    }

    pub(crate) fn client(&self, server: usize) -> Client {
        self.slot(server).client.borrow().clone()
    }

    /// The store of `server`, once its directory is known.
    pub(crate) fn store(&self, server: usize) -> Option<&Data> {
        self.slot(server).checkout.get().map(|checkout| &checkout.data)
    }

    /// Whether the active server runs on this machine, so its paths are this machine's.
    pub(crate) fn local(&self) -> bool {
        self.slot(self.active()).local
    }

    /// The active server's `Storage::with_server` key.
    pub(crate) fn storage_key(&self) -> Option<String> {
        self.slot(self.active()).storage_key.clone()
    }

    /// The active server's event connection while it is open.
    pub(crate) fn connection_watch(&self) -> Option<tokio::sync::watch::Receiver<events::State>> {
        self.slot(self.active()).connection.borrow().as_ref().map(Connection::watch)
    }

    pub(crate) fn set_connection(&self, server: usize, connection: Connection) {
        *self.slot(server).connection.borrow_mut() = Some(connection);
    }

    fn checkout(&self, server: usize) -> &Checkout {
        self.slot(server).checkout.get().expect("the active server is checked out")
    }
}

/// Reads the launch server's version and hostname, then connects the other servers in the background, each once its
/// directory is known; with `events`, also their event streams.
pub(crate) fn connect(tui: &Tui, events: bool) {
    tui.servers.events.set(events);
    // Flag off, the launch server's `/api/info` is not read: the TUI shows no server label then.
    if enabled(tui) {
        info(tui, 0);
    }
    for server in 1..tui.servers.slots.len() {
        resolve(tui, server);
    }
}

/// Reads the server's directory, again after a failure, except a 401 or 403. A read or timer that is no longer the
/// latest one for its server does nothing.
fn resolve(tui: &Tui, server: usize) {
    let slot = tui.servers.slot(server);
    let attempt = slot.attempt.get() + 1;
    slot.attempt.set(attempt);
    let client = slot.client.borrow().clone();
    tui.app.spawn(
        async move { client.location_get(&LocationGetInput { location: None }).await },
        bind!(tui, |tui, _, result| {
            if !current(&tui, server, attempt) {
                return;
            }
            let slot = tui.servers.slot(server);
            match result {
                Ok(info) => checkout(&tui, server, info.directory.0),
                Err(error) if signed_out(&error) => *slot.status.borrow_mut() = Status::SignedOut,
                Err(_) => {
                    *slot.status.borrow_mut() = Status::Offline;
                    tui.app.set_timeout(
                        events::Options::default().reconnect_delay,
                        bind!(tui, |tui, _| if current(&tui, server, attempt) {
                            resolve(&tui, server)
                        }),
                    );
                }
            }
            changed();
        }),
    );
}

/// Whether a read that started as `attempt` still decides `server`: it is the latest read, the server is not removed,
/// and it is not checked out yet.
fn current(tui: &Tui, server: usize, attempt: u32) -> bool {
    let slot = tui.servers.slot(server);
    !slot.removed.get() && slot.attempt.get() == attempt && slot.checkout.get().is_none()
}

fn checkout(tui: &Tui, server: usize, directory: String) {
    let slot = tui.servers.slot(server);
    let data = crate::app::store(
        &tui.app,
        server,
        slot.client.borrow().clone(),
        Options {
            directory: directory.clone(),
            omit_tool_file_data: !crate::media::transcript_media(&tui.config().info, tui.rich_media()),
            ..Options::default()
        },
    );
    crate::app::watch_store(tui, server, &data);
    match tui.servers.events.get() {
        true => crate::app::connect(tui, server, &data),
        false => *slot.status.borrow_mut() = Status::Connected,
    }
    slot.parked.borrow_mut().park(&data);
    let _ = slot.checkout.set(Checkout { data, directory, local: OnceCell::new() });
    info(tui, server);
}

/// The active server's label, shown before the location when the `servers` flag is on and more than one server is
/// listed.
pub(crate) fn shown_label(tui: &Tui) -> Option<String> {
    (enabled(tui) && tui.servers.ids().len() > 1).then(|| tui.servers.label(tui.servers.active()))
}

/// Repaints what shows the active server's label: the home location and the sidebar footer.
fn relabel(tui: &Tui) {
    crate::plugins::host::local_changed(tui);
    if let Some(prompt) = tui.prompt.current.borrow().upgrade() {
        prompt.refresh(tui);
    }
}

/// Whether the `servers` flag is on.
pub(crate) fn enabled(tui: &Tui) -> bool {
    opencode_local::flag::enabled(
        "servers",
        tui.config().info.experimental.as_ref(),
        tui.flag_channel(),
        tui.flag_overrides(),
    )
}

/// Reads `server`'s version and hostname for its label and row. A failure is logged and ignored: the label keeps its
/// fallback.
fn info(tui: &Tui, server: usize) {
    let client = tui.servers.client(server);
    tui.app.spawn(
        async move { client.server_info().await },
        bind!(tui, |tui, _, result| match result {
            Ok(info) => {
                let slot = tui.servers.slot(server);
                *slot.version.borrow_mut() = Some(info.version);
                *slot.hostname.borrow_mut() = info.hostname.filter(|name| !name.is_empty());
                changed();
                relabel(&tui);
            }
            Err(error) => log::debug!("failed to read the server's info: {}", error.error_message()),
        }),
    );
}

fn signed_out(error: &Error) -> bool {
    error.declared().is_some_and(|error| matches!(error.status, 401 | 403))
}

/// Repaints what shows the servers: the open dialog and the servers dialog.
pub(crate) fn changed() {
    crate::dialogs::open::servers_changed();
    crate::dialogs::servers::refresh();
}

/// Records `server`'s connection status, and shows the active server's.
pub(crate) fn status_changed(tui: &Tui, server: usize, state: &events::State) {
    let status = match state.status {
        events::Status::Connected => Status::Connected,
        _ if state.error.is_some() => Status::Offline,
        _ => Status::Connecting,
    };
    let slot = tui.servers.slot(server);
    let lost = matches!((&*slot.status.borrow(), &status), (Status::Connected, Status::Offline));
    let regained = matches!(status, Status::Connected);
    *slot.status.borrow_mut() = status;
    let reconnected = regained && slot.disconnected.replace(false);
    if server == tui.servers.active() {
        crate::features::overlays::connection_changed(tui, state);
        return;
    }
    if !slot.removed.get() {
        if lost {
            slot.disconnected.set(true);
            tui.toasts.show(ToastOptions::new(Variant::Warning, format!("{} disconnected", tui.servers.label(server))));
        }
        if reconnected {
            tui.toasts.show(ToastOptions::new(Variant::Info, format!("{} reconnected", tui.servers.label(server))));
        }
    }
    changed();
}

/// A parked server's store changed: its changes are taken, so its sweep can free them, and the open dialog shows them.
pub(crate) fn parked_changed(tui: &Tui, server: usize) {
    if tui.servers.slot(server).due.replace(true) {
        return;
    }
    tui.app.defer(bind!(tui, |tui, _| {
        let slot = tui.servers.slot(server);
        slot.due.set(false);
        if server == tui.servers.active() {
            return;
        }
        let Some(checkout) = slot.checkout.get() else { return };
        checkout.data.take_changes(&mut Dirty::default());
        parked(&tui, server, &checkout.data, &slot.parked);
        changed();
    }));
}

/// A parked server's alerts: its tracker, and the listening that keeps its store's signals coming while it is parked.
#[derive(Default)]
pub(crate) struct Parked {
    tracker: notifications::Tracker,
    listening: Option<Listening>,
}

impl Parked {
    pub(crate) fn park(&mut self, data: &Data) {
        self.listening = Some(data.listen(EventKinds::named(notifications::EVENTS)));
    }

    pub(crate) fn unpark(&mut self) {
        self.listening = None;
    }
}

/// Runs the signals a parked server's store took through its tracker. Its attention goes out as the active server's
/// does; a toast names the server and opens the session. A session the store does not have is read first.
pub(crate) fn parked(tui: &Tui, server: usize, data: &Data, cell: &RefCell<Parked>) {
    let mut events = Vec::new();
    data.take_signals(&mut events);
    let alerts: Vec<(Attention, Option<&str>)> = data.read(|state| {
        let mut parked = cell.borrow_mut();
        events
            .iter()
            .flat_map(|event| {
                let session = session_of(event);
                parked.tracker.event(event, state).into_iter().filter_map(move |action| match action {
                    notifications::Action::Notify(attention) => Some((attention, session)),
                    notifications::Action::Toast { .. } => None,
                })
            })
            .collect()
    });
    for (attention, session) in alerts {
        crate::plugins::host::show_attention(tui, &attention);
        let Some(session) = session else { continue };
        if data.read(|state| state.session(session).is_some()) {
            toast(tui, server, data, &attention, session);
            continue;
        }
        let (store, session) = (data.clone(), session.to_owned());
        tui.app.spawn(
            data.session_sync(&SessionID::from(session.as_str()), false),
            bind!(tui, |tui, _, _| toast(&tui, server, &store, &attention, &session)),
        );
    }
}

/// Shows a parked alert's toast, which names the server and opens the session. A subagent's alert has none.
fn toast(tui: &Tui, server: usize, data: &Data, attention: &Attention, session: &str) {
    let (title, subagent) = data.read(|state| (state.title(session), state.parent(session).is_some()));
    if subagent {
        return;
    }
    let variant = match attention.sound.as_ref().map(|sound| sound.name) {
        Some(SoundName::Error) => Variant::Error,
        Some(SoundName::Permission | SoundName::Question) => Variant::Warning,
        _ => Variant::Info,
    };
    let route = Route::Session { id: SessionID::from(session) };
    let title = format!("{}: {}", tui.servers.label(server), title.unwrap_or_else(|| "Session".to_owned()));
    let weak = tui.weak();
    let open = bind!(weak, |tui| crate::servers::switch(&tui, server, route.clone()));
    tui.toasts.show(ToastOptions::new(variant, attention.message.clone()).title(title).action("Open", open));
}

/// The session an event that alerts is about.
fn session_of(event: &V2Event) -> Option<&str> {
    match event {
        V2Event::FormCreated(event) => Some(&event.data.form.session_id),
        V2Event::PermissionAsked(event) => Some(&event.data.session_id.0),
        V2Event::SessionExecutionSucceeded(event) => Some(&event.data.session_id.0),
        V2Event::SessionExecutionInterrupted(event) => Some(&event.data.session_id.0),
        V2Event::SessionExecutionFailed(event) => Some(&event.data.session_id.0),
        _ => None,
    }
}

/// Opens `route` on `server`, which becomes the active server; the one before stays connected, parked.
pub(crate) fn switch(tui: &Tui, server: usize, route: Route) {
    if server == tui.servers.active() {
        return tui.navigate(route);
    }
    let slot = tui.servers.slot(server);
    let Some(checkout) = slot.checkout.get() else {
        tui.toasts.show(ToastOptions::new(Variant::Error, format!("{} is not connected", tui.servers.label(server))));
        return;
    };
    tui.dialogs.clear();
    tui.tabs.flush();
    let old = tui.servers.active();
    tui.servers.slot(old).parked.borrow_mut().park(&tui.data);
    parked_changed(tui, old);
    tui.servers.active.set(server);
    slot.parked.borrow_mut().unpark();
    tui.media.checks.borrow_mut().clear();
    checkout.local.get_or_init(|| {
        let files = tui.state_dir().map(|state| crate::local::Files { state, storage: tui.storage() });
        let local =
            Local::new(&tui.app, checkout.data.clone(), tui.dialogs.clone(), tui.toasts.clone(), files, tui.weak());
        crate::dialogs::model::attach(&local);
        local
    });
    tui.server_switched();
    crate::features::location::reset(tui);
    crate::tabs::server_switched(tui);
    crate::terminal::server_switched(tui);
    tui.pending_actions.borrow_mut().clear();
    crate::features::overlays::hide_reconnecting(tui);
    if let Some(watch) = tui.servers.connection_watch() {
        crate::features::overlays::connection_changed(tui, &watch.borrow());
    }
    crate::plugins::host::sync_server_plugins(tui);
    relabel(tui);
    tui.navigate(route);
}

/// Sets the display name of a saved server; a blank name clears it. The name changes once its record is written.
pub(crate) fn rename(tui: &Tui, server: usize, name: Option<String>) {
    let slot = tui.servers.slot(server);
    let (Some(url), Some(storage)) = (slot.saved.clone(), tui.storage()) else { return };
    let name = name.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    let written = name.clone();
    write(
        tui,
        move || opencode_local::servers::rename(&storage, &url, written.as_deref()),
        move |tui| {
            *tui.servers.slot(server).name.borrow_mut() = name;
            changed();
            relabel(tui);
        },
    );
}

/// Removes a saved server that is not the active one. It leaves every list at once: its slot stays, since indexes are
/// kept, but its connection stops and every list skips it. Then its record is deleted; if that write fails, the error
/// is shown and the record stays on disk, so the server comes back on the next launch.
pub(crate) fn remove(tui: &Tui, server: usize) {
    let slot = tui.servers.slot(server);
    let (Some(url), Some(storage)) = (slot.saved.clone(), tui.storage()) else { return };
    if server == tui.servers.active() || slot.removed.get() {
        return;
    }
    slot.removed.set(true);
    slot.parked.borrow_mut().unpark();
    slot.attempt.set(slot.attempt.get() + 1);
    *slot.connection.borrow_mut() = None;
    changed();
    relabel(tui);
    write(tui, move || opencode_local::servers::remove(&storage, &url), |_| {});
}

/// Tries a parked server again: its directory read when it has none yet, else its connection again.
pub(crate) fn retry(tui: &Tui, server: usize) {
    let slot = tui.servers.slot(server);
    *slot.status.borrow_mut() = Status::Connecting;
    match slot.checkout.get() {
        Some(checkout) => crate::app::connect(tui, server, &checkout.data),
        None => resolve(tui, server),
    }
    changed();
}

/// Signs in to a saved server that answered 401 or 403: its password is written, then it connects with it.
pub(crate) fn sign_in(tui: &Tui, server: usize, password: String) {
    let slot = tui.servers.slot(server);
    let signed_out = matches!(*slot.status.borrow(), Status::SignedOut);
    let (Some(url), Some(storage)) = (slot.saved.clone(), tui.storage()) else { return };
    if !signed_out || slot.removed.get() {
        return;
    }
    let written = password.clone();
    write(
        tui,
        move || opencode_local::servers::remember(&storage, &url, Some(password.as_str())),
        move |tui| {
            let slot = tui.servers.slot(server);
            if slot.removed.get() {
                return;
            }
            let client = slot.client.borrow().clone().auth(Auth::password(written));
            *slot.client.borrow_mut() = client;
            *slot.status.borrow_mut() = Status::Connecting;
            changed();
            resolve(tui, server);
        },
    );
}

/// Runs a saved-server write on a blocking thread, then `done` on the UI thread once it is written.
fn write<E: std::fmt::Display + Send + 'static>(
    tui: &Tui,
    job: impl FnOnce() -> Result<(), E> + Send + 'static,
    done: impl FnOnce(&Tui) + 'static,
) {
    tui.request(
        async move {
            tokio::task::spawn_blocking(job)
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())
        },
        move |tui, ()| done(tui),
    );
}

/// An address the add form accepted: a server's normalized URL, or a pairing link to redeem.
#[derive(Clone)]
pub(crate) enum Address {
    Url(String),
    Link(opencode_service::connect::PairLink),
}

/// Checks what the add form's address prompt got: a pairing link, or an http(s) address that no live server has.
/// Err is the message to show.
pub(crate) fn check_address(tui: &Tui, input: &str) -> Result<Address, String> {
    if let Some(link) = opencode_service::connect::pair_link(input.trim()) {
        check_unused(tui, &link.server)?;
        return Ok(Address::Link(link));
    }
    let url = web_url(input).ok_or_else(|| "Enter a valid HTTP or HTTPS server address.".to_owned())?;
    check_unused(tui, &url)?;
    Ok(Address::Url(url))
}

/// The normalized URL of an http(s) address without credentials or a query. A scheme other than http(s) is refused
/// before normalizing, which would otherwise read `ftp://host` as `http://ftp://host`.
fn web_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let other_scheme = trimmed
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https"));
    if other_scheme {
        return None;
    }
    let url = opencode_api::js::parse_url(&opencode_local::servers::normalize(trimmed)?).ok()?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none();
    plain.then(|| opencode_local::servers::normalize(url.as_str())).flatten()
}

fn check_unused(tui: &Tui, url: &str) -> Result<(), String> {
    let Some(server) = existing(tui, url) else { return Ok(()) };
    Err(format!("{} is already in your servers", tui.servers.label(server)))
}

/// The live server whose normalized URL is `url`'s.
fn existing(tui: &Tui, url: &str) -> Option<usize> {
    let url = opencode_local::servers::normalize(url)?;
    tui.servers.ids().into_iter().find(|&server| {
        let client = tui.servers.client(server);
        opencode_local::servers::normalize(client.base_url().as_str()).as_deref() == Some(url.as_str())
    })
}

/// Probes the server, then saves and connects it; `done` gets its slot or the message to show. Nothing is saved unless
/// the probe answers, and a failure leaves the prompt open so it can be retried. The duplicate check runs again on the UI
/// thread after the probe, so a live server with the URL is selected and nothing is written.
pub(crate) fn add(
    tui: &Tui,
    address: Address,
    name: Option<String>,
    password: Option<String>,
    done: impl FnOnce(&Tui, Result<usize, String>) + 'static,
) {
    let Some(storage) = tui.storage() else { return done(tui, Err("Could not save the server".to_owned())) };
    let name = name.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    let transport = tui.servers.client(0).transport().clone();
    tui.app.spawn(
        probe(transport, address, password),
        bind!(tui, |tui, _, result: Result<(String, Option<String>, Client), String>| {
            let (url, password, client) = match result {
                Ok(probed) => probed,
                Err(message) => return done(&tui, Err(message)),
            };
            if let Some(server) = existing(&tui, &url) {
                return done(&tui, Ok(server));
            }
            let (saved, written) = (url.clone(), name.clone());
            tui.app.spawn(
                async move {
                    tokio::task::spawn_blocking(move || -> Result<(), opencode_local::storage::Error> {
                        opencode_local::servers::remember(&storage, &saved, password.as_deref())?;
                        written.map_or(Ok(()), |name| opencode_local::servers::rename(&storage, &saved, Some(&name)))
                    })
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string())
                },
                bind!(tui, |tui, _, result: Result<(), String>| match result {
                    Ok(()) => done(&tui, Ok(append(&tui, url, client, name))),
                    Err(message) => done(&tui, Err(message)),
                }),
            );
        }),
    );
}

/// Redeems a pairing link for its token, or takes the URL with its password, then checks that the server answers with
/// them. Ok is the URL, its password and the client that reached it.
async fn probe(
    transport: Arc<dyn Transport>,
    address: Address,
    password: Option<String>,
) -> Result<(String, Option<String>, Client), String> {
    let (url, password) = match address {
        Address::Url(url) => (url, password),
        Address::Link(link) => {
            let token =
                opencode_service::connect::redeem(transport.clone(), &link).await.map_err(|error| error.to_string())?;
            (link.server, Some(token))
        }
    };
    let client = Client::with_transport(&url, transport).map_err(|error| error.to_string())?;
    let client = match &password {
        Some(password) => client.auth(Auth::password(password)),
        None => client,
    };
    match tokio::time::timeout(opencode_service::connect::SERVER_TIMEOUT, client.server_info()).await {
        Ok(Ok(_)) => Ok((url, password, client)),
        Ok(Err(error)) if signed_out(&error) => {
            Err("Authentication failed. Check the password or paste a new pairing link.".to_owned())
        }
        _ => Err("Could not connect to server".to_owned()),
    }
}

/// Appends the saved server once its record is written, unless a live server has its URL already: then that one.
fn append(tui: &Tui, url: String, client: Client, name: Option<String>) -> usize {
    if let Some(server) = existing(tui, &url) {
        return server;
    }
    let storage_key =
        tui.state_dir().and_then(|state| opencode_service::connect::storage_key(&state, tui.flag_channel(), &url));
    let server = tui.servers.append(Server {
        address: opencode_local::servers::address(&url).to_owned(),
        saved: Some(url),
        name,
        client,
        storage_key,
        local: false,
    });
    resolve(tui, server);
    changed();
    relabel(tui);
    server
}
