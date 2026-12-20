//! Several connected servers: the open dialog lists every server's sessions, and opening one switches to its server.

use crate::support::{self, Fake, Harness, Log};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use opencode_api::client::Client;
use opencode_tui::servers::{Server, Status};
use opencode_tui::{Deps, Route};
use serde_json::json;

const ALPHA: &str = "/alpha";
const BETA: &str = "/beta";

/// A server in `directory` with one root session `id` titled `title`, in a project named after the directory. With
/// `signed_out`, it answers 401 to the directory read, and until `ready` is set it answers 503 to it.
fn fake(
    id: &'static str,
    title: &'static str,
    directory: &'static str,
    signed_out: bool,
    ready: Arc<AtomicBool>,
) -> Fake {
    let project = format!("proj_{}", &directory[1..]);
    let session = support::merge(
        support::session(id, title),
        json!({ "projectID": project, "location": { "directory": directory } }),
    );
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
            ("GET", "/api/session") => (200, json!({ "data": [session.clone()], "cursor": {} })),
            ("GET", p) if p == format!("/api/session/{id}") => (200, json!({ "data": session.clone() })),
            ("GET", p) if p == format!("/api/session/{id}/message") => (200, json!({ "data": [], "cursor": {} })),
            ("GET", p) if p == format!("/api/session/{id}/inbox") => (200, json!({ "data": [] })),
            _ => support::base(seen, directory),
        }
    })
}

/// Home on the alpha server, with a beta server that answers its directory read once `beta_ready` is set. Returns the
/// harness and the logs of alpha and beta.
fn mount_beta(beta_signed_out: bool, beta_ready: Arc<AtomicBool>) -> (Harness, Log, Log) {
    let alpha = fake("ses_alpha", "Alpha work", ALPHA, false, Arc::new(AtomicBool::new(true)));
    let beta = fake("ses_beta", "Beta work", BETA, beta_signed_out, beta_ready);
    let (alpha_log, beta_log) = (alpha.log(), beta.log());
    let beta_client = Client::with_transport("http://beta.local:1", Arc::new(beta)).unwrap();
    let deps = Deps {
        directory: ALPHA.into(),
        route: Route::Home,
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

/// The open dialog lists the sessions of every connected server, under its server's label and project.
#[test]
fn open_lists_every_servers_sessions_by_server_and_project() {
    let (h, _, _) = mounted(false);
    h.app.press("ctrl+o");
    h.wait_for_all(&["Alpha work", "Beta work", "beta.local:1 ·"]);
}

/// Choosing another server's session makes that server active in place, and choosing the first one switches back.
#[test]
fn choosing_another_servers_session_opens_it_in_place() {
    let (h, alpha_log, beta_log) = mounted(false);
    let on = |id: &str| matches!(h.tui.route().as_ref(), Route::Session { id: current } if current.0 == id);

    h.app.press("ctrl+o");
    h.wait_for("Beta work");
    h.app.type_text("Beta");
    h.wait_gone("Alpha work");
    h.app.press("return");
    h.wait("the beta server never became active", || h.tui.servers.active() == 1 && on("ses_beta"));
    h.wait("beta never received the session request", || {
        beta_log.lock().unwrap().iter().any(|seen| seen.path.contains("ses_beta"))
    });
    assert!(!alpha_log.lock().unwrap().iter().any(|seen| seen.path.contains("ses_beta")));

    h.app.press("ctrl+o");
    h.wait_for("Alpha work");
    h.app.type_text("Alpha");
    // Filtering for "Alpha" drops beta's row; the one "Beta work" left is the title behind the dialog.
    h.wait("the filter kept beta's row", || h.app.text().matches("Beta work").count() == 1);
    h.app.press("return");
    h.wait("the alpha server never became active again", || h.tui.servers.active() == 0 && on("ses_alpha"));
}

/// A server that answers 401 shows a signed-out row under its label, and the other servers still list their sessions.
#[test]
fn a_signed_out_server_shows_a_placeholder() {
    let (h, _, _) = mounted(true);
    h.app.press("ctrl+o");
    h.wait_for_all(&["Alpha work", "beta.local:1", "Signed out"]);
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
    h.wait_for("Offline");
    beta_ready.store(true, Ordering::SeqCst);
    // The retry waits out the reconnect delay on the manual clock, which only `advance` moves.
    h.app.advance(Duration::from_secs(2));
    h.wait_for("Beta work");
}
