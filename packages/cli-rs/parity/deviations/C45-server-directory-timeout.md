# C45: the working-directory read has a timeout

**TypeScript.** The TUI lists the working directory with `api.file.list` on a `noTimeoutFetch` client
(`packages/tui/src/app.tsx:228-235`), so it waits as long as the server takes.

**Rust.** `opencode-native` waits at most `connect::SERVER_TIMEOUT` (5 seconds) for that list, then reads
`/api/location` (`server_directory` in `packages/cli-rs/crates/cli/src/commands/default.rs`).

**Reason.** A server that never lists the working directory would otherwise hold up the TUI's start. A slow one is
answered from `/api/location`, so the directory may be the server's rather than the client's.
