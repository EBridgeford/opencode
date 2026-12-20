//! The servers the TUI is connected to (the `servers` flag). One is active: `tui.data`, `tui.local` and
//! `tui.directory` are its store, selections and directory, and the views show it. The others stay connected, parked,
//! with their stores live, so the open dialog lists their sessions; opening one makes its server the active one in
//! place. This is desktop's server checkout (`apps/desktop/src/workspace/servers/runtime.rs`) for one window.

use std::cell::OnceCell;
use std::ops::Deref;

use opencode_api::client::{Auth, Client};
use opencode_api::error::Error;
use opencode_api::events::{self, Connection};
use opencode_api::generated::LocationGetInput;
use opencode_store::{Data, Dirty, Options};

use crate::local::Local;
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
    slots: Box<[Slot]>,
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
        }
    }

    /// The server runs on this machine and is not saved: it is the one this machine runs.
    fn unsaved_local(&self) -> bool {
        self.local && self.saved.is_none()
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
        let slots = std::iter::once(Slot::new(launch, Some(Checkout { data, directory, local: OnceCell::new() })))
            .chain(others.into_iter().map(|server| Slot::new(server, None)))
            .collect();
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
        (0..self.slots.len()).filter(|&server| !self.slots[server].removed.get()).collect()
    }

    pub fn active(&self) -> usize {
        self.active.get()
    }

    /// What the TUI calls `server`: its display name, else the hostname of the unsaved local service, else its address.
    pub(crate) fn label(&self, server: usize) -> String {
        let slot = &self.slots[server];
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
        let slot = &self.slots[server];
        match slot.unsaved_local() {
            true => "This computer".to_owned(),
            false => slot.address.clone(),
        }
    }

    pub(crate) fn saved(&self, server: usize) -> bool {
        self.slots[server].saved.is_some()
    }

    pub(crate) fn version(&self, server: usize) -> Option<String> {
        self.slots[server].version.borrow().clone()
    }

    pub fn status(&self, server: usize) -> Status {
        self.slots[server].status.borrow().clone()
    }

    pub(crate) fn client(&self, server: usize) -> Client {
        self.slots[server].client.borrow().clone()
    }

    /// The store of `server`, once its directory is known.
    pub(crate) fn store(&self, server: usize) -> Option<&Data> {
        self.slots[server].checkout.get().map(|checkout| &checkout.data)
    }

    /// Whether the active server runs on this machine, so its paths are this machine's.
    pub(crate) fn local(&self) -> bool {
        self.slots[self.active()].local
    }

    /// The active server's `Storage::with_server` key.
    pub(crate) fn storage_key(&self) -> Option<String> {
        self.slots[self.active()].storage_key.clone()
    }

    /// The active server's event connection while it is open.
    pub(crate) fn connection_watch(&self) -> Option<tokio::sync::watch::Receiver<events::State>> {
        self.slots[self.active()].connection.borrow().as_ref().map(Connection::watch)
    }

    pub(crate) fn set_connection(&self, server: usize, connection: Connection) {
        *self.slots[server].connection.borrow_mut() = Some(connection);
    }

    fn checkout(&self, server: usize) -> &Checkout {
        self.slots[server].checkout.get().expect("the active server is checked out")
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
    let slot = &tui.servers.slots[server];
    let attempt = slot.attempt.get() + 1;
    slot.attempt.set(attempt);
    let client = slot.client.borrow().clone();
    tui.app.spawn(
        async move { client.location_get(&LocationGetInput { location: None }).await },
        bind!(tui, |tui, _, result| {
            if !current(&tui, server, attempt) {
                return;
            }
            let slot = &tui.servers.slots[server];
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
    let slot = &tui.servers.slots[server];
    !slot.removed.get() && slot.attempt.get() == attempt && slot.checkout.get().is_none()
}

fn checkout(tui: &Tui, server: usize, directory: String) {
    let slot = &tui.servers.slots[server];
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
    let _ = slot.checkout.set(Checkout { data, directory, local: OnceCell::new() });
    info(tui, server);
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
                let slot = &tui.servers.slots[server];
                *slot.version.borrow_mut() = Some(info.version);
                *slot.hostname.borrow_mut() = info.hostname.filter(|name| !name.is_empty());
                changed();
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
    *tui.servers.slots[server].status.borrow_mut() = status;
    if server == tui.servers.active() {
        crate::features::overlays::connection_changed(tui, state);
        return;
    }
    changed();
}

/// A parked server's store changed: its changes are taken, so its sweep can free them, and the open dialog shows them.
pub(crate) fn parked_changed(tui: &Tui, server: usize) {
    if tui.servers.slots[server].due.replace(true) {
        return;
    }
    tui.app.defer(bind!(tui, |tui, _| {
        let slot = &tui.servers.slots[server];
        slot.due.set(false);
        if server == tui.servers.active() {
            return;
        }
        let Some(checkout) = slot.checkout.get() else { return };
        checkout.data.take_changes(&mut Dirty::default());
        changed();
    }));
}

/// Opens `route` on `server`, which becomes the active server; the one before stays connected, parked.
pub(crate) fn switch(tui: &Tui, server: usize, route: Route) {
    if server == tui.servers.active() {
        return tui.navigate(route);
    }
    let slot = &tui.servers.slots[server];
    let Some(checkout) = slot.checkout.get() else {
        tui.toasts.show(ToastOptions::new(Variant::Error, format!("{} is not connected", tui.servers.label(server))));
        return;
    };
    tui.dialogs.clear();
    tui.tabs.flush();
    tui.servers.active.set(server);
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
    if let Some(watch) = tui.servers.connection_watch() {
        crate::features::overlays::connection_changed(tui, &watch.borrow());
    }
    crate::plugins::host::sync_server_plugins(tui);
    tui.navigate(route);
}

/// Sets the display name of a saved server; a blank name clears it. The name changes once its record is written.
pub(crate) fn rename(tui: &Tui, server: usize, name: Option<String>) {
    let slot = &tui.servers.slots[server];
    let (Some(url), Some(storage)) = (slot.saved.clone(), tui.storage()) else { return };
    let name = name.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    let written = name.clone();
    write(
        tui,
        move || opencode_local::servers::rename(&storage, &url, written.as_deref()),
        move |tui| {
            *tui.servers.slots[server].name.borrow_mut() = name;
            changed();
        },
    );
}

/// Removes a saved server that is not the active one. It leaves every list at once: its slot stays, since indexes are
/// kept, but its connection stops and every list skips it. Then its record is deleted; if that write fails, the error
/// is shown and the record stays on disk, so the server comes back on the next launch.
pub(crate) fn remove(tui: &Tui, server: usize) {
    let slot = &tui.servers.slots[server];
    let (Some(url), Some(storage)) = (slot.saved.clone(), tui.storage()) else { return };
    if server == tui.servers.active() || slot.removed.get() {
        return;
    }
    slot.removed.set(true);
    slot.attempt.set(slot.attempt.get() + 1);
    *slot.connection.borrow_mut() = None;
    changed();
    write(tui, move || opencode_local::servers::remove(&storage, &url), |_| {});
}

/// Tries a parked server again: its directory read when it has none yet, else its connection again.
pub(crate) fn retry(tui: &Tui, server: usize) {
    let slot = &tui.servers.slots[server];
    *slot.status.borrow_mut() = Status::Connecting;
    match slot.checkout.get() {
        Some(checkout) => crate::app::connect(tui, server, &checkout.data),
        None => resolve(tui, server),
    }
    changed();
}

/// Signs in to a saved server that answered 401 or 403: its password is written, then it connects with it.
pub(crate) fn sign_in(tui: &Tui, server: usize, password: String) {
    let slot = &tui.servers.slots[server];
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
            let slot = &tui.servers.slots[server];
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
