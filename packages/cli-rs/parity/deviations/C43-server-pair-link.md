# C43: `--server` takes a pairing link from `opencode pair`

**TypeScript.** `--server` takes any http(s) URL as the server's base URL (`packages/cli/src/services/service-urls.ts:14-22`).
It has no pairing-link handling, so a link that `opencode pair` prints (`<origin>/auth/connect/<code>`) fails: its path is
used as a base path.

**Rust.** `opencode-native` recognizes `<origin>/auth/connect/<code>` in `--server` on the default command (the TUI). It
redeems the code with `GET /auth/connect/<code>` (`Accept: application/json`) and connects to the origin with the session
token as the password, as `OPENCODE_PASSWORD` would. With the `servers` flag on, the remembered record is the origin and the
token. Other commands are unchanged.

**Reason.** Pairing links are how `opencode pair` shares a server, and desktop accepts them in its add-server form. Issue #59651.
