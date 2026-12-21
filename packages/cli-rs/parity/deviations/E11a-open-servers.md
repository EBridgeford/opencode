# E11a: the open dialog lists saved servers

**TypeScript.** The TUI connects to one server: the one it starts on (the managed service, standalone, or `--server`).
The open dialog (ctrl+o, `packages/tui/src/component/dialog-open.tsx`, parity component `E.11a-sessions.tsx`) lists that
server's recent sessions only.

**Rust.** Behind the `servers` flag, each `--server` launch is remembered in TUI storage
(`<state>/<channel>/tui/servers.json`) in desktop's saved-server record shape, with the password the launch used (from
`OPENCODE_PASSWORD` or `OPENCODE_SERVER_PASSWORD`), in plaintext, as desktop saves it. TUI storage files are written
owner-only (0600) on unix, as desktop's store is. The TUI connects to every saved server at launch.
Without `--server`, a saved record for the registered local service is skipped: that service is the launch server.
A server added from /servers (C44) is saved the same way, with the password typed there, and connects at once.
While any other server is saved, connected or not, the open dialog shows machine tabs: All, then this server, then the
saved servers. A server that is not connected has ◌ before its label, muted while connecting or offline and in the
warning colour when signed out, as /servers marks it. The tab row stays one line: when the tabs don't fit, labels are
cut with "…", except the selected tab's. Each tab is labelled by its server: the saved display name, else the address.
The local service, when it is not saved, is labelled by the hostname from `/api/info`, or "This computer" when that is
not known. A rename shows at once. Tab, Shift+Tab (and
Ctrl+PgDn/Ctrl+PgUp) cycle them, Alt+1–9 jump to one, and a click selects one; the filter is kept across tabs. Each
server's tab lists its sessions and projects as the single-server dialog does, with → into a git project's worktrees.
The All tab lists every server's sessions, attention first then most recent, then every server's projects, each row
showing its server's label. A server tab with no sessions shows a placeholder row for a server that is connecting,
offline or signed out (401 or 403, not retried). Choosing another server's session or project switches to that server
in place. With no other saved server the dialog is unchanged.
While more than one server is listed, the home location line and the session sidebar footer start with the current
server's label and " · ", as in `Laptop · ~/code/website:main`; only the path is shortened to fit.
What else changes with several servers listed (alerts, drafts, labels, the banner, `~`) is in E11b.

**Reason.** Desktop already works with several servers; this brings the same to the native TUI. It stays behind the
flag, so the TypeScript TUI's single-server behavior is the default until it is ready.
