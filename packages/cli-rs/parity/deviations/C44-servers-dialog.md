# C44: `/servers` manages the saved servers

**TypeScript.** The TypeScript TUI has no server list and no `/servers` command. A search of `packages/tui/src` and
`packages/cli/src` finds neither. It connects to the one server it starts on, as E11a says.

**Rust.** Behind the `servers` flag, `opencode-native` adds a `/servers` dialog. With the flag off there is no command,
no palette entry and no key; nothing else changes.

It opens from `/servers`, from the palette (System group, "Servers"), or with ctrl+s from the ctrl+o dialog while its
machine tabs are shown (E11a).

Each row is one server. Its title is its label (E11a). Its description is its address (left out when it equals the
title), then its status (connecting, offline or signed out; none when connected), then its version, or "ready" when
connected with no version known, joined by " · ". The current server has the footer "current". The status mark is ● in
`text.feedback.success` when the server is connected, otherwise ◌ in the colour E11a gives its state. No emoji.

**Keys.** enter on a connected server that is not current closes the dialog and opens ctrl+o on that server's machine
tab. enter on the current server closes the dialog. enter on an offline or connecting server retries it. enter on a
signed-out saved server asks for its password; an unsaved one does nothing. ctrl+a adds a server (see Add).

ctrl+r renames a saved server. The prompt is titled "Rename server". It starts with the current name when the server has
one; otherwise it is empty, with the address as its placeholder. A blank name clears it, and the server shows its
default label again. ctrl+d removes a saved server. Both keys are the dialog's own defaults; the shared keymap is
unchanged.

**Rename and remove.** Only saved servers can be renamed or removed. The unsaved local service and an unsaved `--server`
launch have neither action, so their rows hide both keys.

Remove asks "Remove {label}?" with the message "It leaves your server list. Its projects and sessions stay on the
server, and you can add it again by its address." The buttons are Cancel (first) and Remove. The current server cannot
be removed: the dialog shows the toast "Switch to another server before removing this one" and no confirm. A removed
server drops its connection and leaves the list.

**Sign in.** A plain prompt titled "Sign in to {label}", with the placeholder "Password". The input is not masked: the
TUI has no masked input, and the API-key prompt is the same. A blank password does nothing. The password is saved to the
server's record in plaintext (E11a).

**Retry.** Enter on an offline or connecting server that is not the current one tries it now, instead of waiting for the
retry delay: a server whose directory is known gets a new connection, and one without a directory reads it again. A
connected server is not retried; enter opens its machine tab.

**Add.** ctrl+a in /servers opens the add flow. It is a footer action, so it works with no row selected, and it is
never hidden. Three prompts run in turn, and escape at any of them returns to /servers. The first is titled "Add
server", with the placeholder "http://localhost:4096" and the subtitle "Server address or pairing link". The second is
"Server name (optional)", whose placeholder is the address without its scheme (for a pairing link, its server's
address); blank means no name. The third, for an address only, is "Password" with the placeholder "Password
(optional)"; blank means no password. The password input is not masked, as in Sign in.

**Validation.** Confirming the first prompt checks its input. The input is trimmed. A pairing link
(`<origin>/auth/connect/<code>`, as C43 describes) is taken first and needs no password prompt: its token becomes the
password. Otherwise the address must be http or https, with a host and no credentials or query. Desktop also rejects `#`
and whitespace (`packages/desktop/crates/opencode-runtime/src/pairing.rs:30`), which this TUI does not. An invalid
address shows the toast "Enter a valid HTTP or HTTPS server address." (desktop's string), and the prompt stays open. An
address or link whose server is already saved is refused with the toast "<label> is already in your servers". Desktop
has no such message: it silently re-pairs, overwriting the saved record for the same URL
(`packages/desktop/apps/desktop/src/workspace/servers/mod.rs:347-359`) and keeping its name when the new one is blank
(`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:421-428`). This TUI refuses instead, so the existing
record and its name stay. Removed servers do not count.

**Probe and outcomes.** Confirming the last prompt runs the add in the background, and the prompt shows "Checking…". A
pairing link is redeemed first with `connect::redeem`, as C43 does. Its failures show the existing pairing messages:
"That link has expired or was already used. Make a new one with `opencode pair`.", "Could not reach server at <origin>:
<cause>", or "Server at <origin> refused the pairing link: <error>". The server is then probed with `GET /api/info` and
the password, within `connect::SERVER_TIMEOUT` (5 s). Desktop waits 30 s for each check
(`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:345` and `:537`) and backs the check with a 75 s timer
(`packages/desktop/crates/opencode-runtime/src/server_machine.rs:16`). A 401 or 403 shows "Authentication failed. Check
the password or paste a new pairing link." (desktop's rune string,
`packages/desktop/crates/opencode-i18n/locales/rune/en.json:858`). Any other error, or a timeout, shows "Could not
connect to server" (desktop's `dialog.server.add.error`,
`packages/desktop/crates/opencode-i18n/locales/official/en.json:428`).

**Failure and success.** A failure saves nothing. Its error is an error toast, the busy state clears, and the prompt
stays open with its values, so enter retries and escape cancels. Desktop keeps its form open the same way, with the
error inline. On success the record goes to TUI storage's `servers.json` in desktop's saved-server shape,
`saved_http_json` (`packages/desktop/crates/opencode-servers/src/registry.rs:215-234`):
`{"type":"http","http":{"url":...,"password":...},"displayName":...}`. `password` is written only when one was given,
and `displayName` only when a name was given, trimmed. Like desktop's add, it writes no username: its form has no
username field (`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:108-114`). The password is plaintext
(E11a). If a live server with the same URL appears during the probe, the add selects it instead of saving a second
record. The new server connects at once as a parked server (connected, not active), so it shows in /servers, in ctrl+o's
tabs and in All (E11a). The dialog returns to /servers with its row selected. Desktop closes its dialog
(`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:450-453`) and selects the server in Settings without
making it the active server (`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:458-462`).

**Form.** Desktop's add form has two modes: a pairing link, the default
(`packages/desktop/crates/opencode-runtime/src/server_machine.rs:205`), and a password, switched by "Use password" and
"Use pairing link" (`server.connect.password.use` and `server.connect.link.use`,
`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:673-676`). Its password field is a masked `SecretInput`
(`packages/desktop/apps/desktop/src/workspace/servers/dialog.rs:113`). The TUI has neither mode: its address prompt
takes a link or an address, and its password is not masked, because no masked input exists.

**Reason.** Desktop already manages several saved servers, so the native TUI gets the same list, rename, remove and
sign-in. It stays behind the flag, so the TypeScript TUI's behaviour is the default until it is ready.
