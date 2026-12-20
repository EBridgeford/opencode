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
signed-out saved server asks for its password; an unsaved one does nothing.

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

**Reason.** Desktop already manages several saved servers, so the native TUI gets the same list, rename, remove and
sign-in. It stays behind the flag, so the TypeScript TUI's behaviour is the default until it is ready.
