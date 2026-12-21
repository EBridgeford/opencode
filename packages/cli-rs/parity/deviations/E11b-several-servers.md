# E11b: working with several servers

**TypeScript.** The TUI has one server, so nothing here exists in it. Each behavior below is new behavior behind the
`servers` flag, and applies only once more than one server is listed (E11a). With one server, every screen is unchanged.

**Rust.** With several servers listed:

- **Parked-server alerts.** A session on a connected server that is not the active one can alert. Its attention
  notifies and plays a sound as the active server's does. Its toast is titled `<label>: <session title>` (`Session`
  when untitled), shows the attention's message, and has an "Open" action that switches to that server and session. A
  subagent's attention only plays its sound. On ctrl+o, that server's machine tab shows `!` while a session waits on a
  permission, or `?` for a question, in the warning colour.
- **Drops and reconnects.** A parked server that drops shows the warning toast `<label> disconnected`. When it comes
  back, it shows the info toast `<label> reconnected`.
- **Drafts per server.** A prompt draft is kept for each server and session, home included. Another server's draft is
  never restored into this one.
- **Server label.** The session prompt's meta line ends with ` · <label>` on the active server. On a remote active
  server, shell mode's label is `Shell · <label>`.
- **Reconnect banner.** When the active server is lost, the banner says `Connection lost…` and `Reconnecting to
  <label> automatically.` It says `Restarting service…` only while the managed service the TUI launched on is the
  active server. The banner draws below dialogs, so ctrl+o stays usable over a lost server. After a switch it is
  shown again for the new active server.
- **No resume for another server's session.** The exit epilogue has no `Continue … -s <id>` row, and the terminal
  gets no OSC 7577 resume report (N04), when the active server is not the launch server. Those commands would reopen the
  wrong session.
- **`~` on a remote server.** On a remote active server, `/cd ~` shows the error toast `Use a full path: ~ is this
  computer's home, not <label>'s.` It offers no `~` directory suggestions, and recent directories show their full paths.
- **No Reveal folder on a remote server.** The working-directory menu omits "Reveal folder" (`in system file manager`)
  on a remote active server, because that folder is on another machine. "Copy path" stays.

**Reason.** Each difference answers a case that one server cannot have: a server that is not the one on screen can need
attention, drop or be reached by a path this machine does not have. Behind the `servers` flag, the TypeScript TUI's
single-server behavior stays the default until this is ready.
