//! The servers the TUI is connected to (the `servers` flag). One is active: `tui.data`, `tui.local` and
//! `tui.directory` are its store, selections and directory, and the views show it. The others stay connected, parked,
//! with their stores live, so the open dialog lists their sessions; opening one makes its server the active one in
//! place. This is desktop's server checkout (`apps/desktop/src/workspace/servers/runtime.rs`) for one window.

use std::cell::OnceCell;
use std::ops::Deref;

use opencode_api::client::Client;
use opencode_api::error::Error;
use opencode_api::events::{self, Connection};
use opencode_api::generated::LocationGetInput;
use opencode_store::{Data, Dirty, Options};

use crate::local::Local;
use crate::prelude::*;

/// A server the TUI is connected to.
pub struct Server {
    /// What the open dialog calls it.
    pub label: String,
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
}

struct Slot {
    server: Server,
    status: RefCell<Status>,
    /// Set once the server's directory is known.
    checkout: OnceCell<Checkout>,
    connection: RefCell<Option<Connection>>,
    due: Cell<bool>,
}

impl Slot {
    fn new(server: Server, checkout: Option<Checkout>) -> Self {
        Self {
            server,
            status: RefCell::new(Status::Connecting),
            checkout: checkout.map(OnceCell::from).unwrap_or_default(),
            connection: RefCell::default(),
            due: Cell::new(false),
        }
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
        Rc::new(Self { slots, active: Cell::new(0) })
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

    /// How many servers the TUI is connected to, or connecting to.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn active(&self) -> usize {
        self.active.get()
    }

    pub(crate) fn label(&self, server: usize) -> &str {
        &self.slots[server].server.label
    }

    pub fn status(&self, server: usize) -> Status {
        self.slots[server].status.borrow().clone()
    }

    pub(crate) fn client(&self, server: usize) -> &Client {
        &self.slots[server].server.client
    }

    /// The store of `server`, once its directory is known.
    pub(crate) fn store(&self, server: usize) -> Option<&Data> {
        self.slots[server].checkout.get().map(|checkout| &checkout.data)
    }

    /// Whether the active server runs on this machine, so its paths are this machine's.
    pub(crate) fn local(&self) -> bool {
        self.slots[self.active()].server.local
    }

    /// The active server's `Storage::with_server` key.
    pub(crate) fn storage_key(&self) -> Option<String> {
        self.slots[self.active()].server.storage_key.clone()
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

/// Connects the other servers in the background, each once its directory is known; with `events`, also their event
/// streams.
pub(crate) fn connect(tui: &Tui, events: bool) {
    for server in 1..tui.servers.len() {
        resolve(tui, server, events);
    }
}

/// Reads the server's directory, again after a failure, except a 401 or 403.
fn resolve(tui: &Tui, server: usize, events: bool) {
    let client = tui.servers.client(server).clone();
    tui.app.spawn(
        async move { client.location_get(&LocationGetInput { location: None }).await },
        bind!(tui, |tui, _, result| {
            let slot = &tui.servers.slots[server];
            match result {
                Ok(info) => checkout(&tui, server, info.directory.0, events),
                Err(error) if signed_out(&error) => *slot.status.borrow_mut() = Status::SignedOut,
                Err(_) => {
                    *slot.status.borrow_mut() = Status::Offline;
                    tui.app.set_timeout(
                        events::Options::default().reconnect_delay,
                        bind!(tui, |tui, _| resolve(&tui, server, events)),
                    );
                }
            }
            crate::dialogs::open::servers_changed();
        }),
    );
}

fn checkout(tui: &Tui, server: usize, directory: String, events: bool) {
    let slot = &tui.servers.slots[server];
    let data = crate::app::store(
        &tui.app,
        server,
        slot.server.client.clone(),
        Options {
            directory: directory.clone(),
            omit_tool_file_data: !crate::media::transcript_media(&tui.config().info, tui.rich_media()),
            ..Options::default()
        },
    );
    crate::app::watch_store(tui, server, &data);
    match events {
        true => crate::app::connect(tui, server, &data),
        false => *slot.status.borrow_mut() = Status::Connected,
    }
    let _ = slot.checkout.set(Checkout { data, directory, local: OnceCell::new() });
}

fn signed_out(error: &Error) -> bool {
    error.declared().is_some_and(|error| matches!(error.status, 401 | 403))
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
    crate::dialogs::open::servers_changed();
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
        crate::dialogs::open::servers_changed();
    }));
}

/// Opens `route` on `server`, which becomes the active server; the one before stays connected, parked.
pub(crate) fn switch(tui: &Tui, server: usize, route: Route) {
    if server == tui.servers.active() {
        return tui.navigate(route);
    }
    let slot = &tui.servers.slots[server];
    let Some(checkout) = slot.checkout.get() else {
        tui.toasts.show(ToastOptions::new(Variant::Error, format!("{} is not connected", slot.server.label)));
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
