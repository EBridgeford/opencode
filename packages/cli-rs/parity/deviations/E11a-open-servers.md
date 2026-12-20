# E11a: the open dialog lists saved servers

**TypeScript.** The TUI connects to one server: the one it starts on (the managed service, standalone, or `--server`).
The open dialog (ctrl+o, `packages/tui/src/component/dialog-open.tsx`, parity component `E.11a-sessions.tsx`) lists that
server's recent sessions only.

**Rust.** Behind the `servers` flag, each `--server` launch is remembered in TUI storage
(`<state>/<channel>/tui/servers.json`) in desktop's saved-server record shape, with the password the launch used (from
`OPENCODE_PASSWORD` or `OPENCODE_SERVER_PASSWORD`), in plaintext, as desktop saves it. TUI storage files are written
owner-only (0600) on unix, as desktop's store is. The TUI connects to every saved server at launch.
Without `--server`, a saved record for the registered local service is skipped: that service is the launch server.
While any other server is saved, connected or not, the open dialog groups sessions `server · project` and shows a
placeholder row for a server that is connecting, offline or signed out (401 or 403, not retried). Choosing another
server's session switches to that server in place. With no other saved server the dialog is unchanged.

**Reason.** Desktop already works with several servers; this brings the same to the native TUI. It stays behind the
flag, so the TypeScript TUI's single-server behavior is the default until it is ready.
