//! Several connected servers: the open dialog shows a tab per server, and opening one switches to its server.

use crate::support::{self, Fake, Harness, Log};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use opencode_api::client::Client;
use opencode_api::memory::Memory;
use opencode_api::transport::{BoxFuture, Request, Response, Transport};
use opencode_tui::servers::{Server, Status};
use opencode_tui::{Deps, Route};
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
) -> Fake {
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
    Fake::new(move |seen| {
        let path = seen.path.as_str();
        if signed_out && path == "/api/location" {
            return (401, json!({}));
        }
        if path == "/api/location" && !ready.load(Ordering::SeqCst) {
            return (503, json!({}));
        }
        match (seen.method.as_str(), path) {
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
    })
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
fn alpha_fake() -> Fake {
    fake(
        &[("ses_alpha", "Alpha work"), ("ses_alpha_run", "Alpha running")],
        &["ses_alpha_run"],
        ALPHA,
        false,
        Arc::new(AtomicBool::new(true)),
    )
}

/// Beta, a saved server: an idle session and a busy one.
fn beta_fake(signed_out: bool, ready: Arc<AtomicBool>) -> Fake {
    fake(&[("ses_beta", "Beta work"), ("ses_beta_run", "Beta running")], &["ses_beta_run"], BETA, signed_out, ready)
}

/// Home on the alpha server, with a beta server that answers its directory read once `beta_ready` is set. Returns the
/// harness and the logs of alpha and beta.
fn mount_beta(beta_signed_out: bool, beta_ready: Arc<AtomicBool>) -> (Harness, Log, Log) {
    let alpha = Served::new(alpha_fake());
    let beta = Served::new(beta_fake(beta_signed_out, beta_ready));
    let (alpha_log, beta_log) = (alpha.fake.log(), beta.fake.log());
    let beta_client = Client::with_transport("http://beta.local:1", Arc::new(beta)).unwrap();
    let deps = Deps {
        directory: ALPHA.into(),
        route: Route::Home,
        events: true,
        servers: vec![Server {
            label: "beta.local:1".into(),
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
    let alpha = Served::new(alpha_fake());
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

/// Four more servers for the long tab row, each with one idle session. Each name is its tab's label.
const FLEET: [(&str, &str, &str); 4] = [
    ("/build", "ses_build", "Build server for nightly releases"),
    ("/docs", "ses_docs", "Docs preview deployments"),
    ("/staging", "ses_staging", "Staging cluster in the lab"),
    ("/cache", "ses_cache", "Cache and artifact mirror"),
];

/// Home on the alpha server, with the `FLEET` servers connected as well: five tabs with long labels.
fn mount_fleet() -> Harness {
    let alpha = Served::new(alpha_fake());
    let servers = FLEET
        .iter()
        .enumerate()
        .map(|(index, &(directory, session, name))| {
            let fake = fake(&[(session, name)], &[], directory, false, Arc::new(AtomicBool::new(true)));
            let url = format!("http://fleet{index}.local:1");
            Server {
                label: name.to_owned(),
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
