//! Several connected servers: the open dialog shows a tab per server, and opening one switches to its server.

use crate::support::{self, Fake, Harness, Log, Reply, Seen, deref_harness};

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use opencode_api::client::Client;
use opencode_api::memory::Memory;
use opencode_api::transport::{BoxFuture, Request, Response, Transport};
use opencode_local::servers::Saved;
use opencode_local::storage::Storage;
use opencode_tui::dialogs::working_directory;
use opencode_tui::features::epilogue;
use opencode_tui::servers::{Server, Status};
use opencode_tui::{Args, Deps, Route};
use opentui::testing::TestApp;
use serde_json::{Value, json};

const ALPHA: &str = "/alpha";
const BETA: &str = "/beta";

/// A server in `directory` with the root sessions `sessions` (id and title), of which the ids in `running` are busy. It
/// has a second agent, so Tab in the prompt would have something to cycle to. With `signed_out`, it answers 401 to the
/// directory read, and until `ready` is set it answers 503 to it.
fn fake(
    sessions: &[(&'static str, &'static str)],
    running: &[&'static str],
    directory: &'static str,
    signed_out: bool,
    ready: Arc<AtomicBool>,
    hostname: Option<&'static str>,
) -> Fake {
    Fake::new(route(sessions, running, directory, signed_out, ready, hostname))
}

/// The routes of [`fake`], as the handler of a [`Fake`] or of a server that guards them.
fn route(
    sessions: &[(&'static str, &'static str)],
    running: &[&'static str],
    directory: &'static str,
    signed_out: bool,
    ready: Arc<AtomicBool>,
    hostname: Option<&'static str>,
) -> impl Fn(&Seen) -> Reply + Send + Sync + 'static {
    let project = format!("proj_{}", &directory[1..]);
    // Each session is updated at its own time, so the order of the rows does not depend on the store's order of ties.
    let sessions: Vec<Value> = sessions
        .iter()
        .enumerate()
        .map(|(index, (id, title))| {
            support::merge(
                support::session(id, title),
                json!({
                    "projectID": project,
                    "location": { "directory": directory },
                    "time": { "created": 1, "updated": index + 1 },
                }),
            )
        })
        .collect();
    let active: serde_json::Map<String, Value> =
        running.iter().map(|id| ((*id).to_owned(), json!({ "type": "running" }))).collect();
    move |seen: &Seen| {
        let path = seen.path.as_str();
        let authorized =
            seen.headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("authorization") && value == BETA_AUTH);
        if signed_out && path == "/api/location" && !authorized {
            return (401, json!({}));
        }
        if path == "/api/location" && !ready.load(Ordering::SeqCst) {
            return (503, json!({}));
        }
        match (seen.method.as_str(), path) {
            ("GET", "/api/info") => (
                200,
                json!({ "version": "1.4.2", "pid": 1, "hostname": hostname, "urls": [], "paths": { "tmp": "/tmp" } }),
            ),
            ("GET", "/api/location") => (200, support::location(directory)),
            ("GET", "/api/project") => (
                200,
                json!([{
                    "id": project, "canonical": directory, "name": &directory[1..], "vcs": "git",
                    "time": { "created": 1, "updated": 2, "active": 2 }, "sandboxes": [],
                }]),
            ),
            ("GET", "/api/session") => (200, json!({ "data": sessions, "cursor": {} })),
            ("GET", "/api/session/active") => (200, json!({ "data": active })),
            ("GET", "/api/worktree") => (200, json!([{ "directory": format!("{directory}-feature") }])),
            ("POST", "/api/worktree/refresh") => (204, Value::Null),
            ("GET", "/api/agent") => (
                200,
                support::list(
                    directory,
                    json!([support::agent("build", "primary", false), support::agent("plan", "primary", false)]),
                ),
            ),
            ("GET", p) if p.starts_with("/api/session/") => {
                let rest = &p["/api/session/".len()..];
                let (id, tail) = rest.split_once('/').unwrap_or((rest, ""));
                match (tail, sessions.iter().find(|session| session["id"] == id)) {
                    ("", Some(session)) => (200, json!({ "data": session })),
                    ("message", Some(_)) => (200, json!({ "data": [], "cursor": {} })),
                    ("inbox", Some(_)) => (200, json!({ "data": [] })),
                    _ => support::base(seen, directory),
                }
            }
            _ => support::base(seen, directory),
        }
    }
}

/// A [`Fake`] with the event stream a live server has. The server's status and its busy sessions come from that
/// stream, so a server without one never reads as connected.
struct Served {
    fake: Fake,
    events: Memory,
}

impl Served {
    fn new(fake: Fake) -> Self {
        Self { fake, events: Memory::new(Vec::new()) }
    }
}

impl Transport for Served {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
        match request.method == "GET" && request.url.path() == "/api/event" {
            true => self.events.send(request),
            false => self.fake.send(request),
        }
    }
}

/// Alpha, the launch server: an idle session and a busy one.
fn alpha_fake(hostname: Option<&'static str>) -> Fake {
    fake(
        &[("ses_alpha", "Alpha work"), ("ses_alpha_run", "Alpha running")],
        &["ses_alpha_run"],
        ALPHA,
        false,
        Arc::new(AtomicBool::new(true)),
        hostname,
    )
}

/// Beta, a saved server: an idle session and a busy one.
fn beta_fake(signed_out: bool, ready: Arc<AtomicBool>) -> Fake {
    fake(
        &[("ses_beta", "Beta work"), ("ses_beta_run", "Beta running")],
        &["ses_beta_run"],
        BETA,
        signed_out,
        ready,
        None,
    )
}

/// Home on the alpha server, with a beta server that answers its directory read once `beta_ready` is set. Returns the
/// harness and the logs of alpha and beta.
fn mount_beta(beta_signed_out: bool, beta_ready: Arc<AtomicBool>) -> (Harness, Log, Log) {
    let alpha = Served::new(alpha_fake(None));
    let beta = Served::new(beta_fake(beta_signed_out, beta_ready));
    let (alpha_log, beta_log) = (alpha.fake.log(), beta.fake.log());
    let beta_client = Client::with_transport("http://beta.local:1", Arc::new(beta)).unwrap();
    let deps = Deps {
        directory: ALPHA.into(),
        route: Route::Home,
        events: true,
        servers: vec![Server {
            address: "beta.local:1".into(),
            saved: None,
            name: None,
            client: beta_client,
            storage_key: Some("beta".into()),
            local: false,
        }],
        ..support::deps(Arc::new(alpha))
    };
    (support::mount(100, 34, deps), alpha_log, beta_log)
}

/// Home on the alpha server, with a beta server connected as well. Returns the logs of alpha and beta.
fn mounted(beta_signed_out: bool) -> (Harness, Log, Log) {
    let (h, alpha_log, beta_log) = mount_beta(beta_signed_out, Arc::new(AtomicBool::new(true)));
    // Wait until beta has connected before the caller opens the dialog.
    h.wait("beta never connected", || matches!(h.tui.servers.status(1), Status::Connected | Status::SignedOut));
    (h, alpha_log, beta_log)
}

/// Home on the alpha server alone, with no other server configured.
fn mount_alone() -> Harness {
    let alpha = Served::new(alpha_fake(None));
    let deps = Deps { directory: ALPHA.into(), route: Route::Home, events: true, ..support::deps(Arc::new(alpha)) };
    support::mount(100, 34, deps)
}

/// The open dialog shows the All tab and one tab per server, and the All tab lists every server's sessions.
#[test]
fn open_shows_an_all_tab_and_a_tab_per_server() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for_all(&["All", "beta.local:1", "Alpha work", "Beta work"]);
}

/// With one server there is no tab row: the dialog has no "All" tab.
#[test]
fn a_single_server_dialog_has_no_tab_row() {
    let h = mount_alone();
    h.app.press("ctrl+o");
    let screen = h.wait_for("Alpha running");
    assert!(!screen.contains("All"), "{screen}");
}

/// Tab moves to the next tab and shift+tab to the previous one, wrapping at both ends. ctrl+pagedown and ctrl+pageup
/// move between the tabs the same way.
#[test]
fn tab_and_shift_tab_cycle_through_the_tabs() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for_all(&["Alpha running", "Beta running"]);
    h.app.press("tab");
    wait_swap(&h, "Alpha running", "Beta running");
    h.app.press("tab");
    wait_swap(&h, "Beta running", "Alpha running");
    h.app.press("tab");
    h.wait_for_all(&["Alpha running", "Beta running"]);
    h.app.press("shift+tab");
    wait_swap(&h, "Beta running", "Alpha running");
    h.app.press("ctrl+pagedown");
    h.wait_for_all(&["Alpha running", "Beta running"]);
    h.app.press("ctrl+pagedown");
    wait_swap(&h, "Alpha running", "Beta running");
    h.app.press("ctrl+pageup");
    h.wait_for_all(&["Alpha running", "Beta running"]);
    h.app.press("ctrl+pageup");
    wait_swap(&h, "Beta running", "Alpha running");
}

/// alt+3 jumps to beta's tab, which lists only beta's rows, and alt+2 jumps back to the launch server's tab.
#[test]
fn alt_digit_jumps_to_that_tab() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.press("alt+3");
    wait_swap(&h, "Beta running", "Alpha running");
    h.app.press("alt+2");
    wait_swap(&h, "Alpha running", "Beta running");
}

/// alt+9 names a tab that does not exist, so it leaves the dialog on the tab it was on.
#[test]
fn alt_nine_without_a_tab_does_nothing() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.press("alt+9");
    let screen = h.wait_for_all(&["Alpha running", "Beta running"]);
    assert!(screen.contains("All"), "{screen}");
}

/// The filter text survives a tab switch, and it keeps filtering on the new tab.
#[test]
fn the_filter_stays_when_switching_tabs() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.type_text("alpha run");
    h.wait_for("Alpha running");
    h.app.press("tab");
    h.app.press("tab");
    h.wait_gone("Alpha running");
    let screen = h.app.text();
    assert!(screen.contains("alpha run"), "{screen}");
    assert!(!screen.contains("Beta running"), "{screen}");
}

/// A machine tab lists what the single-server dialog lists for that server: the same session and project rows, in
/// the same order, with the same footers.
#[test]
fn a_machine_tab_lists_what_the_single_server_dialog_lists() {
    let alone = mount_alone();
    alone.app.press("ctrl+o");
    alone.wait_for_all(&["Alpha work", "Alpha running", "/alpha →"]);
    alone.wait("alpha's running session never spun", || spins(&alone.app.text()));
    let one = alone.app.text();
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.press("tab");
    h.wait_for_all(&["Alpha work", "Alpha running", "/alpha →"]);
    h.wait("alpha's running session never spun", || spins(&h.app.text()));
    let two = h.app.text();
    assert!(!two.contains("Beta"), "{two}");
    assert!(list_rows(&one) == list_rows(&two), "single:\n{one}\n\nmachine tab:\n{two}");
}

/// Whether the screen shows alpha's running session with its spinner, which the server's events set.
fn spins(screen: &str) -> bool {
    screen.lines().any(|line| line.contains("Alpha running") && line.chars().any(is_spinner))
}

fn is_spinner(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c)
}

/// The rows of a dialog screen, from the search input through the last project row. The footer below them differs
/// between a machine tab and the single-server dialog, so it is left out. Spinner frames differ by time, so they are
/// blanked.
fn list_rows(screen: &str) -> Vec<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let start = lines.iter().position(|line| line.contains("Search sessions and projects")).unwrap();
    let end = lines.iter().rposition(|line| line.contains("→")).unwrap();
    lines[start..=end]
        .iter()
        .map(|line| line.chars().map(|c| if is_spinner(c) { ' ' } else { c }).collect::<String>().trim_end().to_owned())
        .collect()
}

/// On the All tab every row names its machine: each session and project row shows its server's label in the footer.
#[test]
fn the_all_tab_rows_name_their_machine() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    let screen = h.wait_for_all(&["Alpha work", "Beta work", "beta.local:1 · /beta →"]);
    let row = |title: &str| {
        screen
            .lines()
            .find(|line| line.contains(title))
            .unwrap_or_else(|| panic!("no row for {title}:\n{screen}"))
            .to_owned()
    };
    // The launch server is unsaved and has no hostname here, so its tab label is its address, `opencode.local`.
    assert!(row("Alpha work").contains("opencode.local · "), "{screen}");
    assert!(row("Beta work").contains("beta.local:1 · "), "{screen}");
    assert!(screen.contains("opencode.local · /alpha"), "{screen}");
}

/// On beta's tab, right on beta's git project opens its worktrees, which beta's server lists.
#[test]
fn a_parked_tab_opens_its_project_worktrees_from_its_own_server() {
    let (h, alpha_log, beta_log) = mounted(false);
    alpha_log.lock().unwrap().clear();
    beta_log.lock().unwrap().clear();
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.press("alt+3");
    h.wait_for_all(&["Beta work", "/beta →"]);
    h.app.press("down");
    h.app.press("down");
    h.app.press("right");
    h.wait_for_all(&["beta / Worktrees", "beta-feature"]);
    assert!(
        beta_log.lock().unwrap().iter().any(|seen| seen.path == "/api/worktree"),
        "beta never listed its worktrees"
    );
    assert!(!alpha_log.lock().unwrap().iter().any(|seen| seen.path.starts_with("/api/worktree")));
}

/// A server that is offline has a muted glyph on its tab and no status word, and its tab shows the Offline placeholder.
#[test]
fn an_offline_server_shows_a_muted_glyph_on_its_tab() {
    let (h, _, _) = mount_beta(false, Arc::new(AtomicBool::new(false)));
    h.wait("beta never went offline", || matches!(h.tui.servers.status(1), Status::Offline));
    h.app.press("ctrl+o");
    let screen = h.wait_for("◌ beta.local:1");
    assert!(!screen.contains("(offline)"), "{screen}");
    h.app.press("alt+3");
    h.wait_for("Offline");
}

/// Waits until the screen shows `shown` without `gone`. A tab switch empties the list for a frame, so a `wait_gone`
/// alone can pass before the new tab's rows are there.
fn wait_swap(h: &Harness, shown: &str, gone: &str) {
    h.wait(&format!("{shown:?} never replaced {gone:?}"), || {
        let text = h.app.text();
        text.contains(shown) && !text.contains(gone)
    });
}

/// A left click on a tab's label selects that tab.
#[test]
fn a_click_on_a_tab_selects_it() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    let screen = h.wait_for_all(&["Alpha running", "Beta running", "beta.local:1"]);
    let y = screen
        .lines()
        .position(|line| line.contains("All") && line.contains("beta.local:1"))
        .expect("no tab row on screen");
    let line = screen.lines().nth(y).unwrap();
    let x = line[..line.find("beta.local:1").unwrap()].chars().count();
    h.app.click(x as u16, y as u16);
    wait_swap(&h, "Beta running", "Alpha running");
}

/// Tab and shift+tab in the open dialog move between tabs and do not reach the prompt's agent cycle.
#[test]
fn tab_in_the_dialog_does_not_cycle_the_agent() {
    let (h, _, _) = mounted(false);
    h.wait("both agents loaded", || h.tui.local.agents().len() == 2);
    let before = h.tui.local.agent().map(|agent| agent.id.0);
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.press("tab");
    h.wait_gone("Beta running");
    h.app.press("shift+tab");
    h.wait_for("Beta running");
    h.app.press("escape");
    h.wait_gone("Alpha running");
    assert_eq!(h.tui.local.agent().map(|agent| agent.id.0), before);
}

/// Opening a session from beta's tab makes beta the active server, as choosing it from the All tab does.
#[test]
fn opening_a_session_from_another_servers_tab_makes_it_active() {
    let (h, _, _) = mounted(false);
    let on = |id: &str| matches!(h.tui.route().as_ref(), Route::Session { id: current } if current.0 == id);
    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.press("alt+3");
    h.wait_for("Beta running");
    h.app.type_text("Beta work");
    h.wait_gone("Beta running");
    h.app.press("return");
    h.wait("the beta server never became active", || h.tui.servers.active() == 1 && on("ses_beta"));
}

/// Choosing another server's session makes that server active in place, and choosing the first one switches back.
#[test]
fn choosing_another_servers_session_opens_it_in_place() {
    let (h, alpha_log, beta_log) = mounted(false);
    let on = |id: &str| matches!(h.tui.route().as_ref(), Route::Session { id: current } if current.0 == id);

    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.type_text("Beta work");
    h.wait_gone("Alpha running");
    h.app.press("return");
    h.wait("the beta server never became active", || h.tui.servers.active() == 1 && on("ses_beta"));
    h.wait("beta never received the session request", || {
        beta_log.lock().unwrap().iter().any(|seen| seen.path.contains("ses_beta"))
    });
    assert!(!alpha_log.lock().unwrap().iter().any(|seen| seen.path.contains("ses_beta")));

    h.app.press("ctrl+o");
    h.wait_for("beta.local:1");
    h.app.type_text("Alpha work");
    // Filtering for "Alpha work" drops beta's row; the one "Beta work" left is the title behind the dialog.
    h.wait("the filter kept beta's row", || h.app.text().matches("Beta work").count() == 1);
    h.app.press("return");
    h.wait("the alpha server never became active again", || h.tui.servers.active() == 0 && on("ses_alpha"));
}

/// A server that answers 401 has a warning glyph on its tab and no status word, and its tab shows the Signed out
/// placeholder.
#[test]
fn a_signed_out_server_shows_a_placeholder() {
    let (h, _, _) = mounted(true);
    h.app.press("ctrl+o");
    let screen = h.wait_for_all(&["All", "◌ beta.local:1", "Alpha running"]);
    assert!(!screen.contains("(signed out)"), "{screen}");
    h.app.press("alt+3");
    h.wait_for("Signed out");
}

/// A server that connects while the dialog is open lists its sessions in that dialog, without reopening it.
#[test]
fn a_server_that_connects_while_the_dialog_is_open_lists_its_sessions() {
    let beta_ready = Arc::new(AtomicBool::new(false));
    let (h, _, beta_log) = mount_beta(false, Arc::clone(&beta_ready));
    h.wait("beta was never asked for its directory", || {
        beta_log.lock().unwrap().iter().any(|seen| seen.path == "/api/location")
    });
    h.app.press("ctrl+o");
    h.wait_for("◌ beta.local:1");
    beta_ready.store(true, Ordering::SeqCst);
    // The retry waits out the reconnect delay on the manual clock, which only `advance` moves.
    h.app.advance(Duration::from_secs(2));
    h.wait_for_all(&["Beta running", "Beta work"]);
}

const LAUNCH_URL: &str = "http://opencode.local";
const BETA_URL: &str = "http://beta.local:1";
/// The `Authorization` header of the password `hunter2`, which beta accepts while it is signed out.
const BETA_AUTH: &str = "Basic b3BlbmNvZGU6aHVudGVyMg==";
/// Gamma, a server behind the password `hunter2`, which the add flow saves.
const GAMMA_URL: &str = "http://gamma.local:1";
/// A server that is not reachable: no transport answers its host.
const DOWN_URL: &str = "http://down.local:1";
/// A server that pairs: its link's code is redeemed for `PAIR_TOKEN`, which is its password from then on.
const PAIR_URL: &str = "http://pair.local:1";
const PAIR_LINK: &str = "http://pair.local:1/auth/connect/ABC123";
const PAIR_CONNECT: &str = "/auth/connect/ABC123";
const PAIR_TOKEN: &str = "pairtoken";
/// The `Authorization` header of `opencode:pairtoken`.
const PAIR_AUTH: &str = "Basic b3BlbmNvZGU6cGFpcnRva2Vu";

/// What a test's servers look like. Beta is always a saved server; the launch server is unsaved unless `launch_saved`.
#[derive(Default)]
struct Setup {
    /// The launch server's hostname from its `GET /api/info`.
    hostname: Option<&'static str>,
    /// Beta's `displayName`, when its saved record has one.
    beta_name: Option<&'static str>,
    /// Beta answers 503 to its directory read until the test sets `Kit::ready`.
    beta_offline: bool,
    /// Beta answers 401 until it is sent the password `hunter2`.
    beta_signed_out: bool,
    /// The launch server has a saved record too.
    launch_saved: bool,
    /// The `servers` flag, which is off in a test unless set here.
    flag: bool,
}

/// A harness on the launch server with beta as a saved server. Its TUI storage holds their records in `servers.json`.
struct Kit {
    harness: Harness,
    ready: Arc<AtomicBool>,
    home: opencode_util::temp::TempDir,
    /// Beta's event stream: events sent here reach beta while it is parked or active.
    beta_events: Memory,
}

deref_harness!(Kit);

fn mount_kit(setup: Setup) -> Kit {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::home_paths(home.path());
    let mut beta_record = json!({ "type": "http", "http": { "url": BETA_URL } });
    if let Some(name) = setup.beta_name {
        beta_record["displayName"] = json!(name);
    }
    let mut list = vec![beta_record];
    if setup.launch_saved {
        list.push(json!({ "type": "http", "http": { "url": LAUNCH_URL } }));
    }
    let storage = Storage::new(&paths.state, "test").unwrap();
    fs::write(storage.file("servers").unwrap(), json!({ "list": list }).to_string()).unwrap();

    let ready = Arc::new(AtomicBool::new(!setup.beta_offline));
    let alpha = Served::new(alpha_fake(setup.hostname));
    let beta = Served::new(beta_fake(setup.beta_signed_out, Arc::clone(&ready)));
    let beta_events = beta.events.clone();
    let hosts: Arc<dyn Transport> = Arc::new(Hosts(vec![
        host("opencode.local", alpha),
        host("beta.local", beta),
        host("gamma.local", gamma()),
        host("pair.local", paired()),
    ]));
    let beta_client = Client::with_transport(BETA_URL, Arc::clone(&hosts)).unwrap();
    let deps = Deps {
        directory: ALPHA.into(),
        route: Route::Home,
        events: true,
        roots: support::roots(paths, "test"),
        servers: vec![Server {
            address: "beta.local:1".into(),
            saved: Some(BETA_URL.into()),
            name: setup.beta_name.map(str::to_owned),
            client: beta_client,
            storage_key: Some("beta".into()),
            local: false,
        }],
        ..support::deps(hosts)
    };
    let saved = setup.launch_saved.then(|| Saved { url: LAUNCH_URL.into(), password: None, display_name: None });
    // The launch server is this computer's service, which is what makes it unsaved local.
    let args = Args { local: true, flags: setup.flag.then(|| "servers".to_owned()), saved, ..Args::default() };
    let kit = Kit { harness: support::mount_on(TestApp::new(100, 34), deps, args), ready, home, beta_events };
    kit.wait("beta never settled", || !matches!(kit.tui.servers.status(1), Status::Connecting));
    kit
}

impl Kit {
    /// `servers.json` as it is on disk.
    fn saved_file(&self) -> Value {
        let state = support::home_paths(self.home.path()).state;
        let file = Storage::new(&state, "test").unwrap().file("servers").unwrap();
        serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
    }

    /// The saved record for `url`, when it is still saved.
    fn record(&self, url: &str) -> Option<Value> {
        self.saved_file()["list"].as_array().unwrap().iter().find(|record| record["http"]["url"] == url).cloned()
    }

    /// Opens the servers list with beta's row selected. The launch server's row is first.
    fn open_list_on_beta(&self) {
        self.dispatch("servers.list");
        self.wait_for("Search servers");
        self.app.press("down");
    }
}

/// A saved server is labelled by its display name on its tab and in the servers list, with its address under it.
/// Without one, it is labelled by its address.
#[test]
fn a_saved_server_is_labelled_by_its_display_name_else_its_address() {
    for (beta_name, label) in [(Some("Team lab"), "Team lab"), (None, "beta.local:1")] {
        let kit = mount_kit(Setup { beta_name, flag: true, ..Setup::default() });
        kit.app.press("ctrl+o");
        kit.wait_for_all(&["All", label]);
        kit.app.press("escape");
        kit.dispatch("servers.list");
        kit.wait_for_all(&["Search servers", label, "beta.local:1"]);
    }
}

/// The unsaved launch server is labelled by the hostname from its `/api/info`, and its address is "This computer".
#[test]
fn the_unsaved_launch_server_is_labelled_by_its_hostname() {
    let kit =
        mount_kit(Setup { hostname: Some("work-mbp"), beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.app.press("ctrl+o");
    kit.wait_for_all(&["All", "work-mbp", "Team lab"]);
    kit.app.press("escape");
    kit.dispatch("servers.list");
    kit.wait_for_all(&["Search servers", "work-mbp", "This computer"]);
}

/// The unsaved launch server without a hostname in its `/api/info` is labelled "This computer".
#[test]
fn the_unsaved_launch_server_without_a_hostname_is_this_computer() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.app.press("ctrl+o");
    kit.wait_for_all(&["All", "This computer", "Team lab"]);
}

/// Renaming a saved server in the servers list relabels its tab and All-tab rows without a restart, and saves the name.
#[test]
fn renaming_a_server_relabels_its_tab_and_saves_the_name() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    kit.open_list_on_beta();
    kit.app.press("ctrl+r");
    kit.wait_for("Rename server");
    kit.app.type_text("Team lab");
    kit.app.press("return");
    kit.wait_for_all(&["Search servers", "Team lab"]);
    kit.app.press("escape");
    kit.app.press("ctrl+o");
    let screen = kit.wait_for_all(&["All", "Beta work", "Team lab · ", "Team lab · /beta →"]);
    assert!(!screen.contains("beta.local:1"), "{screen}");
    let record = kit.record(BETA_URL).expect("beta's record is gone");
    assert_eq!(record["displayName"], "Team lab", "{record}");
}

/// A blank rename reverts the server to its address and removes the `displayName` from its record.
#[test]
fn a_blank_rename_reverts_to_the_address_and_removes_the_saved_name() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.open_list_on_beta();
    kit.app.press("ctrl+r");
    kit.wait_for("Rename server");
    for _ in 0..16 {
        kit.app.press("backspace");
    }
    kit.app.press("return");
    kit.wait_gone("Team lab");
    kit.wait_for("Search servers");
    let record = kit.record(BETA_URL).expect("beta's record is gone");
    assert!(record.get("displayName").is_none(), "{record}");
    kit.app.press("escape");
    kit.app.press("ctrl+o");
    kit.wait_for_all(&["All", "beta.local:1"]);
}

/// Removing a parked server asks first; confirming drops its record, its row and its tab.
#[test]
fn removing_a_server_drops_its_record_row_and_tab_after_a_confirm() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.open_list_on_beta();
    kit.app.press("ctrl+d");
    kit.wait_for_all(&["Remove Team lab?", "It leaves your server list"]);
    kit.app.press("right");
    kit.app.press("return");
    kit.wait_gone("Team lab");
    kit.wait_for("Search servers");
    // The server leaves the lists at once; its record is deleted after.
    kit.wait("beta's record is still saved", || kit.record(BETA_URL).is_none());
    kit.app.press("escape");
    kit.app.press("ctrl+o");
    kit.wait_for("Alpha running");
    let screen = kit.app.text();
    assert!(!screen.contains("All") && !screen.contains("beta.local:1"), "{screen}");
}

/// The server the TUI is on cannot be removed: ctrl+d shows a toast, asks nothing, and keeps both records.
#[test]
fn the_current_server_cannot_be_removed() {
    let kit = mount_kit(Setup { launch_saved: true, beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.dispatch("servers.list");
    kit.wait_for("Search servers");
    kit.app.press("ctrl+d");
    kit.wait_for("Switch to another server before removing this one");
    assert!(!kit.app.text().contains("Remove "), "{}", kit.app.text());
    assert!(kit.record(LAUNCH_URL).is_some(), "the current server's record was removed");
    assert!(kit.record(BETA_URL).is_some(), "beta's record was removed");
}

/// The unsaved local server cannot be renamed or removed: its footer has no rename or remove hint, and ctrl+r and
/// ctrl+d do nothing while it is focused. Moving to beta's row shows its hints, which shows the keys were handled.
#[test]
fn the_unsaved_local_server_cannot_be_renamed_or_removed() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.dispatch("servers.list");
    kit.wait_for("Search servers");
    let focused = kit.app.text();
    assert!(!focused.contains("rename") && !focused.contains("remove"), "{focused}");
    kit.app.press("ctrl+r");
    kit.app.press("ctrl+d");
    kit.app.press("down");
    kit.wait_for("rename");
    let screen = kit.app.text();
    assert!(
        screen.contains("Search servers") && !screen.contains("Rename server") && !screen.contains("Remove"),
        "{screen}"
    );
}

/// Enter on an offline server tries it again at once. The reconnect delay runs on the manual clock, which this test
/// never advances, so the connection can only come from the retry.
#[test]
fn retry_connects_an_offline_server_as_soon_as_it_answers() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), beta_offline: true, flag: true, ..Setup::default() });
    kit.wait("beta was not offline", || matches!(kit.tui.servers.status(1), Status::Offline));
    kit.open_list_on_beta();
    kit.wait_for_all(&["offline", "retry"]);
    kit.ready.store(true, Ordering::SeqCst);
    kit.app.press("return");
    kit.wait("beta did not connect on retry", || matches!(kit.tui.servers.status(1), Status::Connected));
}

/// Enter on a signed-out saved server asks for its password; the password is saved and the server connects.
#[test]
fn signing_in_again_saves_the_password_and_connects() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), beta_signed_out: true, flag: true, ..Setup::default() });
    kit.wait("beta was not signed out", || matches!(kit.tui.servers.status(1), Status::SignedOut));
    kit.open_list_on_beta();
    kit.wait_for_all(&["signed out", "sign in"]);
    kit.app.press("return");
    kit.wait_for("Sign in to Team lab");
    kit.app.type_text("hunter2");
    kit.app.press("return");
    kit.wait("beta did not connect after signing in", || matches!(kit.tui.servers.status(1), Status::Connected));
    let record = kit.record(BETA_URL).expect("beta's record is gone");
    assert_eq!(record["http"]["password"], "hunter2", "{record}");
}

/// With the flag on, /servers opens the list from the slash command and from the palette.
#[test]
fn servers_opens_the_list_with_the_servers_flag() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.app.type_text("/servers");
    kit.app.press("return");
    kit.wait_for("Search servers");
    kit.app.press("escape");
    kit.app.press("ctrl+p");
    kit.app.type_text("servers");
    kit.wait_for("Servers");
}

/// With the flag off, /servers is not a command: typing it does not open the list, and the palette does not list it.
#[test]
fn servers_is_not_a_command_without_the_servers_flag() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), ..Setup::default() });
    kit.app.press("ctrl+p");
    kit.app.type_text("servers");
    kit.wait_for("servers");
    assert!(!kit.app.text().contains("Servers"), "{}", kit.app.text());
    kit.app.press("escape");
    kit.app.type_text("/servers");
    kit.app.press("return");
    kit.app.advance(Duration::from_millis(1));
    let screen = kit.app.text();
    assert!(!screen.contains("Search servers") && !screen.contains("Servers"), "{screen}");
}

/// Four more servers for the long tab row, each with one idle session. Each name is its tab's label.
const FLEET: [(&str, &str, &str); 4] = [
    ("/build", "ses_build", "Build server for nightly releases"),
    ("/docs", "ses_docs", "Docs preview deployments"),
    ("/staging", "ses_staging", "Staging cluster in the lab"),
    ("/cache", "ses_cache", "Cache and artifact mirror"),
];

/// Home on the alpha server, with the `FLEET` servers connected as well: five tabs with long labels.
fn mount_fleet() -> Harness {
    let alpha = Served::new(alpha_fake(None));
    let servers = FLEET
        .iter()
        .enumerate()
        .map(|(index, &(directory, session, name))| {
            let fake = fake(&[(session, name)], &[], directory, false, Arc::new(AtomicBool::new(true)), None);
            let url = format!("http://fleet{index}.local:1");
            Server {
                address: format!("fleet{index}.local:1"),
                saved: None,
                name: Some(name.to_owned()),
                client: Client::with_transport(&url, Arc::new(Served::new(fake))).unwrap(),
                storage_key: Some(format!("fleet{index}")),
                local: false,
            }
        })
        .collect();
    let deps =
        Deps { directory: ALPHA.into(), route: Route::Home, events: true, servers, ..support::deps(Arc::new(alpha)) };
    let h = support::mount(100, 34, deps);
    h.wait("the fleet never connected", || {
        (1..=FLEET.len()).all(|server| matches!(h.tui.servers.status(server), Status::Connected))
    });
    h
}

/// The line of an open dialog screen that shows the machine tabs: the one with the All tab.
fn tab_row(screen: &str) -> &str {
    screen.lines().find(|line| line.contains("All")).unwrap_or_else(|| panic!("no tab row:\n{screen}"))
}

/// Labels too long for the dialog are cut with "…", and the tab row stays one line: the search line comes right
/// after it.
#[test]
fn long_tab_labels_are_cut_and_stay_on_one_row() {
    let h = mount_fleet();
    h.app.press("ctrl+o");
    let screen = h.wait_for("All");
    let lines: Vec<&str> = screen.lines().collect();
    let row = lines.iter().position(|line| line.contains("All")).unwrap();
    // The dialog leaves a blank line under the tabs, so the search line is within two lines of them.
    assert!(
        lines[row + 1..=row + 2].iter().any(|line| line.contains("Search sessions")),
        "the tab row wrapped:\n{screen}"
    );
    let under = lines[row + 1];
    for (_, _, name) in FLEET {
        let word = name.split(' ').next().unwrap();
        assert!(!under.contains(word), "{word} wrapped onto the line under the tabs:\n{screen}");
    }
    let tabs = tab_row(&screen);
    assert!(tabs.contains('…'), "{screen}");
    for (_, _, name) in FLEET {
        let word = name.split(' ').next().unwrap();
        assert!(tabs.contains(word), "{word} is not on the tab row:\n{screen}");
    }
}

/// The active tab keeps its full label while the others are cut: alt+6 selects the last tab, and its full name is on
/// the tab row.
#[test]
fn the_active_tab_keeps_its_full_label() {
    let h = mount_fleet();
    h.app.press("ctrl+o");
    h.wait_for("All");
    h.app.press("alt+6");
    let (_, _, name) = FLEET[3];
    h.wait("the cache tab never showed its full label", || tab_row(&h.app.text()).contains(name));
}

/// Routes each request by the host it names, as the network does, so one transport reaches every server. A host that no
/// server has refuses the connection.
struct Hosts(Vec<(&'static str, Box<dyn Transport>)>);

fn host(name: &'static str, transport: impl Transport + 'static) -> (&'static str, Box<dyn Transport>) {
    (name, Box::new(transport))
}

impl Transport for Hosts {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
        let name = request.url.host_str().unwrap_or_default().to_owned();
        match self.0.iter().find(|(host, _)| *host == name) {
            Some((_, transport)) => transport.send(request),
            None => Box::pin(async move { Err(format!("connection refused by {name}")) }),
        }
    }
}

/// `open` answers the requests that carry `auth`; the rest get 401.
fn guard(
    auth: &'static str,
    open: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
) -> impl Fn(&Seen) -> Reply + Send + Sync + 'static {
    move |seen: &Seen| {
        let authorized =
            seen.headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("authorization") && value == auth);
        match authorized {
            true => open(seen),
            false => (401, json!({})),
        }
    }
}

/// Gamma: a server behind the password `hunter2`, with one idle session.
fn gamma() -> Served {
    let open = route(&[("ses_gamma", "Gamma work")], &[], "/gamma", false, Arc::new(AtomicBool::new(true)), None);
    Served::new(Fake::new(guard(BETA_AUTH, open)))
}

/// Pair: a server whose pairing code is redeemed for `PAIR_TOKEN`, which it then takes as the password.
fn paired() -> Served {
    let open = guard(
        PAIR_AUTH,
        route(&[("ses_pair", "Paired work")], &[], "/pair", false, Arc::new(AtomicBool::new(true)), None),
    );
    Served::new(Fake::new(move |seen: &Seen| match seen.path == PAIR_CONNECT {
        true => (200, json!({ "token": PAIR_TOKEN })),
        false => open(seen),
    }))
}

/// Opens the add form from the servers list, with its address prompt up.
fn open_add(kit: &Kit) {
    kit.dispatch("servers.list");
    kit.wait_for("Search servers");
    kit.app.press("ctrl+a");
    kit.wait_for("Add server");
}

/// Types `value` into the prompt on screen, when it is not blank, and presses Enter.
fn answer(kit: &Kit, value: &str) {
    if !value.is_empty() {
        kit.app.type_text(value);
    }
    kit.app.press("return");
}

/// Adds an address through its prompts: the address, then the name and the password, which are optional.
fn add_url(kit: &Kit, address: &str, name: &str, password: &str) {
    open_add(kit);
    answer(kit, address);
    kit.wait_for("Server name (optional)");
    answer(kit, name);
    kit.wait_for("Password (optional)");
    answer(kit, password);
}

/// The number of saved servers in `servers.json`.
fn saved_count(kit: &Kit) -> usize {
    kit.saved_file()["list"].as_array().unwrap().len()
}

/// A name given while adding is the server's display name: its row shows it, and its record saves it.
#[test]
fn adding_a_server_with_a_name_shows_and_saves_the_name() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    add_url(&kit, GAMMA_URL, "Gamma lab", "hunter2");
    kit.wait_for_all(&["Search servers", "Gamma lab"]);
    assert_eq!(
        kit.record(GAMMA_URL),
        Some(json!({
            "type": "http",
            "http": { "url": GAMMA_URL, "password": "hunter2" },
            "displayName": "Gamma lab",
        }))
    );
}

/// A pairing link saves the token its code redeems for as the password, and asks for no password.
#[test]
fn a_pairing_link_saves_its_token_and_asks_for_no_password() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    open_add(&kit);
    answer(&kit, PAIR_LINK);
    kit.wait_for("Server name (optional)");
    answer(&kit, "");
    kit.wait_for_all(&["Search servers", "pair.local:1"]);
    assert!(!kit.app.text().contains("Password (optional)"), "{}", kit.app.text());
    assert_eq!(
        kit.record(PAIR_URL),
        Some(json!({ "type": "http", "http": { "url": PAIR_URL, "password": PAIR_TOKEN } }))
    );
}

/// An address that a server in the list already has is refused at the address prompt, which stays open. The launch
/// server's address is refused the same way, under the label the list shows for it. Nothing is saved.
#[test]
fn an_address_already_in_the_list_is_refused() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    open_add(&kit);
    answer(&kit, BETA_URL);
    kit.wait_for("beta.local:1 is already in your servers");
    assert!(kit.app.text().contains("Add server"), "{}", kit.app.text());
    for _ in 0..BETA_URL.len() {
        kit.app.press("backspace");
    }
    answer(&kit, LAUNCH_URL);
    kit.wait_for("This computer is already in your servers");
    assert!(kit.app.text().contains("Add server"), "{}", kit.app.text());
    assert_eq!(saved_count(&kit), 1);
}

/// A wrong password is refused and nothing is saved. The prompt stays open, so the right password can be tried.
#[test]
fn a_wrong_password_is_refused_and_the_right_one_can_be_retried() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    add_url(&kit, GAMMA_URL, "", "nope");
    kit.wait_for_all(&["Authentication failed.", "a new pairing link."]);
    assert!(kit.record(GAMMA_URL).is_none(), "a refused server was saved");
    assert!(kit.app.text().contains("Password"), "{}", kit.app.text());
    for _ in 0..16 {
        kit.app.press("backspace");
    }
    answer(&kit, "hunter2");
    kit.wait_for_all(&["Search servers", "gamma.local:1"]);
    assert_eq!(
        kit.record(GAMMA_URL),
        Some(json!({ "type": "http", "http": { "url": GAMMA_URL, "password": "hunter2" } }))
    );
}

/// An address that answers nothing is refused with a connection message, and nothing is saved.
#[test]
fn an_unreachable_server_is_refused_and_nothing_is_saved() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    add_url(&kit, DOWN_URL, "", "");
    kit.wait_for("Could not connect to server");
    assert!(kit.app.text().contains("Password"), "{}", kit.app.text());
    assert_eq!(saved_count(&kit), 1);
}

/// A server added from /servers is saved with its password and listed. It is in the open dialog's tabs and in All
/// straight away, and it connects with its event stream.
#[test]
fn an_added_server_shows_in_the_tabs_and_connects() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    add_url(&kit, GAMMA_URL, "", "hunter2");
    kit.wait_for_all(&["Search servers", "gamma.local:1"]);
    assert_eq!(
        kit.record(GAMMA_URL),
        Some(json!({ "type": "http", "http": { "url": GAMMA_URL, "password": "hunter2" } }))
    );
    // Gamma is the third server, after the launch server and beta.
    kit.wait("gamma never connected", || matches!(kit.tui.servers.status(2), Status::Connected));
    kit.app.press("escape");
    kit.app.press("ctrl+o");
    kit.wait_for_all(&["All", "gamma.local:1", "Gamma work", "gamma.local:1 · /gamma →"]);
    kit.app.press("alt+4");
    kit.wait_for("Gamma work");
    assert!(!kit.app.text().contains("Beta work"), "{}", kit.app.text());
}

/// An address that is not http or https is refused at the address prompt, which stays open.
#[test]
fn an_address_that_is_not_http_is_refused() {
    let kit = mount_kit(Setup { flag: true, ..Setup::default() });
    open_add(&kit);
    answer(&kit, "ftp://gamma.local:1");
    kit.wait_for("Enter a valid HTTP or HTTPS server address.");
    assert!(kit.app.text().contains("Add server"), "{}", kit.app.text());
    assert_eq!(saved_count(&kit), 1);
}

/// Renames the launch server, which is saved, from the servers list, then closes the list.
fn rename_launch(kit: &Kit, name: &str) {
    kit.dispatch("servers.list");
    kit.wait_for("Search servers");
    kit.app.press("ctrl+r");
    kit.wait_for("Rename server");
    kit.app.type_text(name);
    kit.app.press("return");
    kit.wait_for_all(&["Search servers", name]);
    kit.app.press("escape");
}

/// Renaming the current server relabels the home location, which keeps the directory after the new name. A saved
/// server without a name is labelled by its address.
#[test]
fn renaming_the_current_server_relabels_the_home_location() {
    let kit = mount_kit(Setup { launch_saved: true, flag: true, ..Setup::default() });
    kit.wait_for("opencode.local · /alpha");
    rename_launch(&kit, "Studio");
    let screen = kit.wait_for("Studio · /alpha");
    assert!(!screen.contains("opencode.local"), "{screen}");
}

/// Choosing another server's session makes it active, and the home location then shows its label.
#[test]
fn switching_to_another_server_shows_its_label_on_the_location() {
    let kit =
        mount_kit(Setup { hostname: Some("work-mbp"), beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.wait_for("work-mbp · /alpha");
    kit.app.press("ctrl+o");
    kit.wait_for("Team lab");
    kit.app.type_text("Beta work");
    kit.wait_gone("Alpha running");
    kit.app.press("return");
    kit.wait("the beta server never became active", || {
        kit.tui.servers.active() == 1 && matches!(kit.tui.route().as_ref(), Route::Session { id } if id.0 == "ses_beta")
    });
    kit.tui.navigate(Route::Home);
    kit.wait_for("Team lab · /beta");
}

/// The sidebar footer shows the active server's label before its path, and a rename updates it.
#[test]
fn the_sidebar_footer_shows_the_servers_label_and_a_rename_updates_it() {
    let kit = mount_kit(Setup { launch_saved: true, beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.app.resize(170, 34);
    kit.tui.navigate(support::session_route("ses_alpha"));
    kit.wait_for("opencode.local · /alpha");
    rename_launch(&kit, "Studio");
    kit.wait_for("Studio · /alpha");
}

/// With one server listed, the home location keeps its directory alone, even with the `servers` flag on.
#[test]
fn one_server_shows_no_label_on_the_location() {
    let alpha = Served::new(alpha_fake(Some("work-mbp")));
    let deps = Deps { directory: ALPHA.into(), route: Route::Home, events: true, ..support::deps(Arc::new(alpha)) };
    let args = Args { flags: Some("servers".to_owned()), ..Args::default() };
    let h = support::mount_on(TestApp::new(100, 34), deps, args);
    let screen = h.wait_for("/alpha");
    assert!(screen.lines().any(|line| line.contains("/alpha") && !line.contains('·')), "{screen}");
    assert!(!screen.contains("work-mbp"), "{screen}");
}

/// With the `servers` flag off, the home location keeps its directory alone even with a second server configured.
#[test]
fn flag_off_shows_no_label_on_the_location() {
    let kit = mount_kit(Setup { hostname: Some("work-mbp"), beta_name: Some("Team lab"), ..Setup::default() });
    let screen = kit.wait_for("/alpha");
    assert!(screen.lines().any(|line| line.contains("/alpha") && !line.contains('·')), "{screen}");
    assert!(!screen.contains("work-mbp"), "{screen}");
}

/// The text of the prompt on screen, when one is mounted.
fn typed(kit: &Kit) -> Option<String> {
    kit.tui.textarea.borrow().as_ref().map(|textarea| textarea.text())
}

/// Opens the open dialog and picks the session `title` of the server at index `server`, and waits until it is active.
/// `other` is the other server's running session, which the filter must hide before Enter picks the row.
fn open_session(kit: &Kit, title: &str, other: &str, server: usize, session_id: &str) {
    kit.app.press("ctrl+o");
    kit.wait_for(title);
    kit.app.type_text(title);
    kit.wait_gone(other);
    kit.app.press("return");
    kit.wait("the session never became active", || {
        kit.tui.servers.active() == server
            && matches!(kit.tui.route().as_ref(), Route::Session { id } if id.0 == session_id)
    });
}

/// A permission on a parked server alerts with its label and its session's title, and marks its tab with `!`. The
/// alert does not switch to the server.
#[test]
fn a_parked_servers_permission_alerts_by_label_and_marks_its_tab() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.beta_events.emit(&json!({
        "id": "evt_beta_asked", "created": 1, "type": "permission.asked",
        "data": { "id": "per_beta", "sessionID": "ses_beta", "action": "shell", "resources": ["ls -la"], "save": [] },
    }));
    kit.wait_for("Team lab: Beta work");
    assert_eq!(kit.tui.servers.active(), 0);
    kit.app.press("ctrl+o");
    let screen = kit.wait_for_all(&["All", "Team lab", "Alpha work"]);
    assert!(tab_row(&screen).contains('!'), "{screen}");
    assert_eq!(kit.tui.servers.active(), 0);
}

/// Each server keeps its own home draft, and a draft comes back on the server it was typed on.
#[test]
fn a_home_draft_stays_with_its_server() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.app.type_text("alpha draft");
    kit.wait("the alpha draft never showed", || typed(&kit).as_deref() == Some("alpha draft"));
    open_session(&kit, "Beta work", "Alpha running", 1, "ses_beta");
    kit.tui.navigate(Route::Home);
    kit.wait("beta's home prompt never mounted", || typed(&kit).is_some());
    assert_eq!(typed(&kit).as_deref(), Some(""), "beta's home shows alpha's draft");
    kit.app.type_text("beta draft");
    kit.wait("the beta draft never showed", || typed(&kit).as_deref() == Some("beta draft"));
    open_session(&kit, "Alpha work", "Beta running", 0, "ses_alpha");
    kit.tui.navigate(Route::Home);
    kit.wait("alpha's home draft did not come back", || typed(&kit).as_deref() == Some("alpha draft"));
}

/// The session prompt's meta line ends with the active server's label when that server is remote. The launch server's
/// prompt names no server.
#[test]
fn the_session_prompt_names_a_remote_active_server() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    open_session(&kit, "Alpha work", "Beta running", 0, "ses_alpha");
    let local = kit.app.text();
    assert!(!local.lines().any(|line| line.contains("· Team lab")), "{local}");
    open_session(&kit, "Beta work", "Alpha running", 1, "ses_beta");
    let remote = kit.wait_for("· Team lab");
    assert!(remote.lines().any(|line| line.contains("· Team lab")), "{remote}");
}

/// `/cd ~` on a remote server is refused, since `~` is this computer's home. The session does not move.
#[test]
fn cd_home_is_refused_on_a_remote_server() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    open_session(&kit, "Beta work", "Alpha running", 1, "ses_beta");
    kit.app.type_text("/cd ~");
    kit.app.press("escape");
    kit.app.press("return");
    kit.wait_for("Use a full path: ~ is this computer's home");
    assert_eq!(kit.tui.servers.active(), 1);
    assert!(matches!(kit.tui.route().as_ref(), Route::Session { id } if id.0 == "ses_beta"));
}

/// The epilogue continues a session only on the launch server, which can reopen it. Another server's session has no
/// id there, so it gets no `Continue` row.
#[test]
fn the_epilogue_continues_only_a_launch_server_session() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    kit.tui.navigate(support::session_route("ses_alpha"));
    let local = epilogue::text(&kit.tui).unwrap_or_default();
    assert!(local.contains("Continue"), "{local}");
    open_session(&kit, "Beta work", "Alpha running", 1, "ses_beta");
    let remote = epilogue::text(&kit.tui).unwrap_or_default();
    assert!(remote.contains("Session") && !remote.contains("Continue"), "{remote}");
}

/// The working-directory menu offers `Reveal folder` on this computer only. A remote server's folder is on another
/// machine, so the menu cannot open it here.
#[test]
fn the_working_directory_menu_reveals_a_folder_on_this_computer_only() {
    let kit = mount_kit(Setup { beta_name: Some("Team lab"), flag: true, ..Setup::default() });
    working_directory::show(&kit.tui, "/alpha");
    let local = kit.wait_for("Reveal folder");
    assert!(local.contains("Copy path"), "{local}");
    kit.app.press("escape");
    kit.wait_gone("Working directory");
    open_session(&kit, "Beta work", "Alpha running", 1, "ses_beta");
    working_directory::show(&kit.tui, "/beta");
    let remote = kit.wait_for("Copy path");
    assert!(!remote.contains("Reveal folder"), "{remote}");
}
