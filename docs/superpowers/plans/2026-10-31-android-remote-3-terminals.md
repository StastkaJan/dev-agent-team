# Android remote, Plan 3: host terminals

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Persistent shell sessions on the main host, held by tmux. The phone (over Noise) and the desktop app (over a local unix socket) can list, open, attach to, type into, resize and close them, and both can be attached to the same session at once. The desktop also gets Settings → Remote: pair a phone with a QR code, list devices and revoke them.

**Architecture:**
- `dat-remote`'s server gains `term` (a tmux wrapper on a private socket, plus a cwd allowlist) and `pty` (one PTY per attachment, running `tmux attach`).
- Terminal calls are per-connection, because attachments belong to a connection. The connection loop handles them before it falls through to the stateless `dispatch`.
- PTY output goes to the client as `Frame::Term { session: <attachment channel> }`, and input comes back the same way.
- A `FrameIo` trait abstracts "send or receive a Frame". It's implemented by Noise's `Secure<L>` and by a new `Plain<L>`, which uses the same wire parts without encryption. The server's device loop and the client's run loop are made generic over it.
- The server also listens on `data/remote/local.sock`: length-prefixed messages, `Plain`, and trusted, because it's mode 0600 in a 0700 dir.
- The desktop connects there with `Client::connect_local` and exposes Tauri commands with the same names the phone will forward (Plan 4). That way one `Terminals.tsx` serves both.

**Tech Stack:** tmux ≥ 2.9, portable-pty, tokio, the dat-remote client, xterm.js (`@xterm/xterm`, `@xterm/addon-fit`, `@xterm/addon-web-links`), React 19.

**Spec:** `docs/superpowers/specs/2026-10-31-android-remote-design.md` §5 and §6 (desktop part), phase 3 in §8.

## Global Constraints

- **tmux:** run as `tmux -L <socket> -f <remote_dir>/tmux.conf`. The production socket is `dat`. Tests use `dat-test-<pid>-<n>` and kill their own server at the end. A test must never touch the `dat` socket. Remove `TMUX` and `TMUX_PANE` from the environment of every tmux invocation.
- **`tmux.conf` content, exactly:**
  ```
  set -g status off
  set -g prefix None
  unbind-key -a
  set -g history-limit 20000
  set -g window-size latest
  set -g mouse on
  ```
- **Session ids:** `dat-<n>`, where n = 1 + the highest n that exists. User options `@title`, `@cwd` and `@created` (unix seconds). An id that doesn't match `^dat-[0-9]+$` gives `unknown terminal`.
- **cwd allowlist.** The roots are `$HOME`, each repo's `source` from the profile (when set and existing), and `<root>/data/worktrees`, all canonicalized at startup. A `cwd` must canonicalize to an existing directory under one of them; otherwise the error is `cwd is outside the allowed folders`.
- **Limit:** `max_terminals` sessions in total (profile `remote.max_terminals`, default 8). Past that, `term_new` fails with `too many terminals (max N)`. One connection holds at most `2 × max_terminals` attachments; past that, `term_attach` fails with `too many attached terminals`.
- **Terminal calls** (`TERM_COMMANDS`):

  | call | args | result |
  |---|---|---|
  | `term_roots` | none | `[path]` |
  | `term_list` | none | `[{id, title, cwd, created, attached}]` |
  | `term_new` | `{cwd, command?, title?}` | `{id}` |
  | `term_kill` | `{id}` | null |
  | `term_attach` | `{id, cols, rows}` | `{session}` (u32, unique per server run) |
  | `term_resize` | `{session, cols, rows}` | null |
  | `term_detach` | `{session}` | null |

  Input is a client `Frame::Term { session, data }`. Unknown sessions are ignored. `cols` and `rows` are clamped to 1..=1000.
- **Output:** PTY reads are at most 32 KiB each. An attachment may have at most 64 output chunks queued that haven't been sent. Past that, the PTY reader blocks until the loop has sent enough (backpressure; tmux stops writing to a slow client and redraws later), so the attachment stays. Input past 64 chunks not yet written to the PTY drops the attachment with the event `term-detached {session, reason: "lagging"}`. When `tmux attach` exits (the session was killed or ended), the event is `term-detached {session, reason: "exited"}`. When a connection closes, all of its attachments are dropped: that kills the attach client, not the session.
- **Errors:** with no terminal config, every `term_*` call fails with `terminals are not enabled on this host`. When tmux is missing or older than 2.9, the error is `tmux is not installed on the host`.
- **Local socket:** `<remote_dir>/local.sock`. A stale file is removed at bind; one that answers a `connect` is left alone (`another dat remote serve is running on <path>`), and `serve` warns and keeps serving phones without the socket. It's mode 0600, in a 0700 dir, and carries `REMOTE_COMMANDS` and `TERM_COMMANDS`. It has no device key, so there's no revocation or `touch_device`. Each message has a 4-byte big-endian length prefix, then the plaintext wire part (≤ `MAX_PLAIN`). A bigger length is a fatal connection error.
- **Commits:** conventional subject, message written to a file, `git commit -F`, Co-Authored-By trailer.
- **Verification:**
  - `cargo test`;
  - `cargo clippy -p dat-remote --all-features -p dat -p dat-app -- -D warnings`;
  - `cd app && pnpm check && pnpm build`.

## File structure

| File | Responsibility |
|---|---|
| `crates/remote/src/frames.rs` | `FrameIo` trait; `Plain<L>` (unencrypted wire parts over a `Link`); `impl FrameIo for Secure<L>` |
| `crates/remote/src/local.rs` | `UnixLink` (length-prefixed `Link` over `UnixStream`) and `Client::connect_local` (cfg unix) |
| `crates/remote/src/server/term.rs` | `Tmux`, `TermInfo`, `TermRoots`, `TermConfig` |
| `crates/remote/src/server/pty.rs` | `Attachment`: PTY + `tmux attach`, reader thread, lag accounting |
| `crates/remote/src/server/mod.rs` | per-connection terminal handling; `Server::terminals(cfg)`, `Server::local_socket(path)` |
| `crates/remote/src/client.rs` | `TermStream`, `Client::{term_attach, term_input}` |
| `crates/remote/src/remote.rs` | `Remote::{term_attach, term_input}` forwarding |
| `crates/dat/src/remote_cli.rs` | `serve` passes `TermConfig` and the local socket; `pair --json` adds `svg` |
| `crates/dat/src/settings.rs` | doctor: tmux check |
| `crates/api/src/cli.rs` | `remote_devices`, `remote_pair`, `remote_revoke` (via the dat CLI) |
| `app/src-tauri/src/main.rs` | Tauri terminal commands over the local socket; remote settings commands |
| `app/src/Terminals.tsx` | session tabs, New terminal, xterm view (shared with Plan 4) |
| `app/src/RemoteSettings.tsx` | Settings → Remote: devices, revoke, pair QR |

---

### Task 1: `FrameIo` and the local socket link

**Interfaces:**

```rust
// frames.rs
pub trait FrameIo: Send {
    /// Not cancel-safe (see Secure::send).
    fn send(&mut self, f: &Frame) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Cancel-safe between parts. None: the peer closed.
    fn recv(&mut self) -> impl Future<Output = anyhow::Result<Option<Frame>>> + Send;
}
impl<L: Link> FrameIo for Secure<L> { … }                 // delegates
pub struct Plain<L: Link> { link: L, re: Reassembler, dead: bool }
impl<L: Link> Plain<L> { pub fn new(link: L) -> Plain<L> }
impl<L: Link> FrameIo for Plain<L> { … }                  // encode → parts → link.send; same dead-after-error rule as Secure

// local.rs (cfg(unix))
pub struct UnixLink { s: tokio::net::UnixStream }
impl Link for UnixLink { … }                              // u32 BE length + bytes; len > MAX_NOISE → error "local message too big"
impl Client { pub async fn connect_local(path: &Path) -> anyhow::Result<Client>; }
```

Make `client::run` and the server's device loop generic over `FrameIo`. The device loop takes `key: Option<Vec<u8>>`, where `None` means local: no touch and no revocation watch. Then:
- `Server::local_socket(path)` binds a `UnixListener` (removing a stale file first, then 0600 and its dir 0700);
- `run` accepts on it as well;
- local connections skip Noise and go straight into the device loop with `Plain` and `key = None`;
- the pre-auth semaphore doesn't apply to them.

**Tests:**
- `Plain` round-trips a 200 KB JSON and a `Term` frame over the in-memory `Mem` link from noise.rs tests. Move `Mem` to a `#[cfg(test)] pub(crate) mod testlink`.
- `UnixLink` refuses a declared length of `MAX_NOISE + 1`.
- e2e (tests/remote.rs):
  - with `local_socket` set, `Client::connect_local` gets `inbox` → `[]` and the `inbox-changed` events;
  - the socket file has mode 0600;
  - a second `Server::bind` on the same path replaces the stale socket.

Commit: `feat: frame transport trait and a local unix socket for the remote server`.

---

### Task 2: tmux wrapper and the cwd allowlist (`server/term.rs`)

**Interfaces:**

```rust
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TermInfo { pub id: String, pub title: String, pub cwd: String, pub created: i64, pub attached: u32 }
pub struct Tmux { socket: String, conf: PathBuf }
impl Tmux {
    /// Writes <dir>/tmux.conf (the exact lines in Global Constraints).
    pub fn new(socket: &str, dir: &Path) -> anyhow::Result<Tmux>;
    /// tmux on PATH and ≥ 2.9.
    pub fn available() -> bool;
    pub fn list(&self) -> Result<Vec<TermInfo>, String>;          // no server running → []
    pub fn create(&self, cwd: &Path, command: Option<&str>, title: Option<&str>) -> Result<String, String>;
    pub fn kill(&self, id: &str) -> Result<(), String>;           // missing → "unknown terminal"
    /// argv for `tmux -L s -f conf attach-session -t id` (for pty.rs).
    pub fn attach_argv(&self, id: &str) -> Result<Vec<String>, String>;
    pub fn kill_server(&self);                                    // tests
}
pub struct TermRoots(Vec<PathBuf>);
impl TermRoots {
    pub fn new(candidates: impl IntoIterator<Item = PathBuf>) -> TermRoots;   // canonicalize, drop missing, dedupe
    pub fn paths(&self) -> Vec<String>;
    pub fn check(&self, cwd: &str) -> Result<PathBuf, String>;
}
pub struct TermConfig { pub socket: String, pub roots: TermRoots, pub max: usize }
```

Rules:
- `create`:
  - Run `new-session -d -s dat-<n> -c <cwd> -x 80 -y 24 [shell command]`.
  - With a `command`, the shell command is `"$SHELL" -lc '<command>; exec "$SHELL" -l'` when `$SHELL` is POSIX-ish (sh, bash, zsh, dash, ksh), else `/bin/sh -lc '<command>; exec "$SHELL" -l'` (`/bin/sh` when unset), passed as one argv item. `$SHELL` is serve's, resolved and single-quoted when the item is built, so the tmux server's environment doesn't matter. A login shell gives the user's PATH for `claude`/`codex` under systemd.
  - tmux expands formats in `-c`, so `#` in the cwd is passed as `##`. A trailing `;` in any user value placed in a tmux argv (cwd, title) is passed as `\;`.
  - Then set `@title` (default: `command`, else the cwd's file name), `@cwd` and `@created`.
- `list` uses `list-sessions -F '#{session_name}\t#{@title}\t#{@cwd}\t#{@created}\t#{session_attached}'` and keeps only `dat-` ids.
- No-server stderr (`no server running` or `error connecting`) → an empty list.

**Tests** (skip with a printed note when `!Tmux::available()`; each uses a unique socket and `kill_server` in a guard's Drop):
- `TermRoots`: these cwds are rejected: a path outside, a path that goes outside through `..`, a symlink pointing out, a file that isn't a dir, a missing path. A subdir is accepted.
- The `tmux.conf` content is exactly the six lines.
- create → list shows the id, title, cwd and attached=0; a second create gets `dat-2`; kill → gone; killing it again → `unknown terminal`; `attach_argv("x; rm")` → `unknown terminal`.
- A command preset: `create(cwd, Some("echo hi"), None)` gives title "echo hi", and the session survives the command exiting (because the shell is exec'd).

Commit: `feat: tmux-backed terminal sessions with a cwd allowlist`.

---

### Task 3: PTY attachments (`server/pty.rs`)

`cargo add -p dat-remote portable-pty --optional`, and put it under the `server` feature.

**Interfaces:**

```rust
pub enum TermOut { Data(u32, Vec<u8>), Ended(u32, &'static str /* "exited" */) }
pub struct Attachment { /* master, writer, child, queued: Arc<AtomicUsize>, reader JoinHandle */ }
impl Attachment {
    /// Spawns argv in a PTY of cols×rows. The reader thread sends Data(session, ≤32 KiB) to `out`,
    /// incrementing `queued`; at MAX_QUEUED (64) it waits (Condvar) until `sent_one` (backpressure).
    /// (Revised in Task 4 fix round 2; it used to end with Ended(session, "lagging").)
    /// EOF/exit → Ended(session, "exited").
    pub fn spawn(argv: &[String], cols: u16, rows: u16, session: u32, out: tokio::sync::mpsc::UnboundedSender<TermOut>) -> anyhow::Result<Attachment>;
    pub fn write(&mut self, data: &[u8]) -> anyhow::Result<()>;
    pub fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()>;
    /// Called by the connection loop after it has sent one Data chunk.
    pub fn sent_one(&self);
}
impl Drop for Attachment { /* kill + wait the child; the reader ends on EOF */ }
```

**Tests** (tmux needed, unique socket):
- Attach to a new session running `sh`, write `echo hi-$((1+1))\n`, and read Data until `hi-2` shows up (within 5 s).
- Resize to 100×30, then run `stty size` and see `30 100`.
- `tmux kill-session` the target → `Ended(_, "exited")`.
- Never calling `sent_one` while the session prints a lot (`yes`) → the reader stalls at 64 chunks with no `Ended`; after `sent_one` calls, output resumes; dropping during a stall returns within 3 s.
- Dropping the attachment leaves the session in `list()` with attached=0.

Commit: `feat: PTY attachments to tmux sessions`.

---

### Task 4: terminals in the connection loop, client and Remote

Changes:
- `lib.rs`:
  - `pub const TERM_COMMANDS: &[&str] = &["term_roots", "term_list", "term_new", "term_kill", "term_attach", "term_resize", "term_detach"];`
  - `pub fn allowed(call: &str) -> bool` (`REMOTE_COMMANDS` or `TERM_COMMANDS`).
- `Server::terminals(cfg: TermConfig) -> Server`.
- **The device loop:**
  - It keeps `attachments: HashMap<u32, Attachment>`, the server-wide session counter, and one `UnboundedReceiver<TermOut>` as a new select arm (after `allowed`, before calls).
  - `TERM_COMMANDS` calls are handled inline or in `spawn_blocking`:
    - `term_roots`, `term_list`, `term_new` and `term_kill` go through `spawn_blocking`;
    - `term_attach` spawns an `Attachment` (blocking work in `spawn_blocking`) and stores it;
    - `term_resize` and `term_detach` act directly.
  - Answers use the same `Msg::Ok`/`Err` path, never out of band.
  - `Frame::Term` from the client → `attachments[session].write`.
  - `TermOut::Data` → send `Frame::Term`, then `sent_one`.
  - `TermOut::Ended` → remove the attachment and send `Msg::Event { "term-detached", {session, reason} }`.
  - `term_new` checks `list().len() < max`.
- **The client:**
  - Its outbound queue carries `enum Out { Msg(Msg), Term(u32, Vec<u8>) }`.
  - It keeps `terms: Mutex<HashMap<u32, UnboundedSender<Vec<u8>>>>`.
  - Incoming `Frame::Term` goes to the session's sender.
  - The `term-detached` event drops the sender, and is still broadcast.
  - API:
    ```rust
    pub struct TermStream { pub session: u32, pub output: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>> }
    impl Client {
        pub async fn term_attach(&self, id: &str, cols: u16, rows: u16) -> Result<TermStream, String>;
        pub fn term_input(&self, session: u32, data: Vec<u8>) -> Result<(), String>;   // "disconnected"
        pub async fn term_resize(&self, session: u32, cols: u16, rows: u16) -> Result<(), String>;
        pub async fn term_detach(&self, session: u32) -> Result<(), String>;
    }
    ```
  - `term_input`, `term_resize` and `term_detach` refuse a session the client's own stream map doesn't hold, with `disconnected`.
- `Remote` forwards them to the current client. After a reconnect, the old streams end, and the UI reattaches when the status turns `Connected`. An old session number is `disconnected` on the new client, so it never reaches the new connection.
- Session numbers come from one server-wide counter, so they never repeat within a server run.

**Loop rework (carry-overs from the Plan 2 final review):**
- The server's `send` helper takes a `Frame`, not a `Msg`.
- At the in-flight cap (32), the loop keeps reading. Extra calls get an immediate `Msg::Err { err: "busy" }`, so pongs and Term input are never starved and the idle check stays truthful. Test that the 33rd concurrent call gets "busy".
- Select order: `allowed` (biased first), then client recv, then Term output, then call results, then events, then the ping tick. Term output is drained up to 16 chunks per wake, so a chatty PTY can't starve events.
- Add the Plan 2 Task 1 deferred wire edge-case tests here, because Term frames now interleave with large JSON:
  - a Term part between JSON fragments;
  - an empty Term;
  - a Term bigger than one part, split and reassembled;
  - the `MAX_PLAIN - 1` and `MAX_PLAIN` JSON boundaries.
- Plan 2 fix-wave residuals:
  - `Status::Refused(reason)` maps the 4401 close reason onto a fixed set: `unknown device`, `replayed handshake`, else `refused`. Never show peer text verbatim.
  - A JSON message that fails to parse as `Msg` but has a numeric `id` gets `Msg::Err { id, err: "bad message" }` instead of silence.
  - Newest-wins bumps the generation inside `Ctx::check`, in stamp order, not later in `device()`.
- Newest-wins per device already exists (Plan 2 I5). Attachments live with the connection, so a replaced connection drops its attachments, and the phone reattaches on the new one.

**e2e tests** (tmux needed, unique socket via `TermConfig { socket: "dat-test-…" }`):
- Over Noise: `term_new` in a tempdir root, `term_attach`, input `echo ok-$((2+3))\n`, and output contains `ok-5`.
- `term_list` shows attached=1.
- Disconnect the client → the session still exists with attached=0. Reconnect and reattach → the screen redraw contains `ok-5`.
- Two clients attached to one session both see the same output.
- `term_kill` while attached → the `term-detached` event with reason "exited", and the stream ends.
- `term_new` with cwd `/` → `cwd is outside the allowed folders`.
- `max` = 1: a second `term_new` → `too many terminals (max 1)`.
- A server without `terminals()` → `terminals are not enabled on this host`.
- Over the local socket: the same attach/echo flow.

Commit: `feat: host terminals over the remote protocol`.

---

### Task 5: `dat remote serve` terminals, doctor, pairing SVG

- **`remote_cli::serve`:**
  - It builds `TermConfig { socket: "dat", roots: TermRoots::new([home, each profile repo source, root/data/worktrees]), max: profile.remote.max_terminals }` and calls `Server::local_socket(remote_dir/local.sock)`.
  - When `Tmux::available()` is false, it prints `tmux not found: host terminals are off` and serves without `terminals()`.
  - It serves even when `remote.listen` is empty, because the local socket is used by the desktop.
- **`settings::doctor`:** a "tmux" check.
  - ok: `tmux <version>`;
  - warn when missing: `install tmux for host terminals (desktop and phone)`;
  - fail when older than 2.9.
- **`dat remote pair --json`** adds `"svg"`, the QR code as SVG (`qrcode` with the `svg` feature, `render::<svg::Color>()`, min dimensions 240×240).
- **Tests:**
  - `serve`'s roots: a fake profile with a repo source and a non-existent source → the roots contain HOME, the existing source and `data/worktrees` (create it).
  - The pair JSON has an `svg` starting with `<?xml` or `<svg`.
  - The doctor tmux row is present.

Commit: `feat: dat remote serve offers host terminals and the local socket`.

---

### Task 6: desktop: Terminals tab and Settings → Remote

- **dat-api `cli.rs`:**
  - `remote_devices()` → `dat_json(["remote", "devices", "--json"])`;
  - `remote_pair()` → `dat_json(["remote", "pair", "--json"])`;
  - `remote_revoke(name)` → `dat(["remote", "devices", "rm", "--", name])`.
  - Tests: exact argv with the fake dat (`TestHost::fake_dat_argv`-style helper from Plan 1 round 1).
- **app/src-tauri:**
  - Add `dat-remote = { path = "../../crates/remote" }` (no server feature).
  - Add a `Terms` state, `tokio::sync::Mutex<Option<Arc<dat_remote::client::Client>>>`. It connects lazily to `<root>/data/remote/local.sock`, and connects again when the client is closed. A connect failure gives `the remote server isn't running: run \`dat remote serve --systemd\``.
  - Commands, with the same names and args as `TERM_COMMANDS`:
    - `term_roots`, `term_list`, `term_new(cwd, command, title)` and `term_kill(id)` forward through `client.call`;
    - `term_attach(id, cols, rows, on_data: Channel<Value>)` returns the `session`. Shape ruling: the protocol-level `term_attach` answers `{session}`, while this Tauri command returns the bare `session` number, on the desktop and on the phone (Plan 4) alike. It spawns a task that forwards each output chunk as `{"data": "<base64>"}`. When the stream ends, it sends `{"closed": "<reason or 'disconnected'>"}`, taking the reason from the matching `term-detached` event, else "disconnected";
    - `term_input(session, data: String)` sends UTF-8 bytes; `term_input_bytes(session, bytes: Vec<u8>)` sends raw bytes (xterm `onBinary`);
    - `term_resize(session, cols, rows)` and `term_detach(session)` (via `Client::term_detach`, which ends the stream; the pump then sends `{"closed": "detached"}`). These three fail with `disconnected` when there is no live client instead of reconnecting.
    - The pump stops when `Channel::send` fails (the webview that asked is gone) and detaches that session.
    - `term_reset` (Tauri only) detaches every session this app process attached on its current connection. `Terminals.tsx` calls it once on mount, before it attaches, so a page reload doesn't leave old attachments. The phone (Plan 4) registers it too.
  - Also `remote_devices`, `remote_pair` and `remote_revoke` wrappers.
  - **Tauri commands vs protocol calls.** The names overlap but the shapes don't all match:

    | Tauri command (desktop, and the phone in Plan 4) | Protocol (`TERM_COMMANDS`, `Frame::Term`) |
    |---|---|
    | `term_roots`, `term_list`, `term_new`, `term_kill` | the call of the same name, same args |
    | `term_attach(id, cols, rows, on_data: Channel)` → bare `u32` session | `term_attach {id, cols, rows}` → `{session}`; output as `Frame::Term` |
    | `term_input(session, data)`, `term_input_bytes(session, bytes)` | `Frame::Term { session, data }` input, not a call |
    | `term_resize(session, cols, rows)`, `term_detach(session)` | the call of the same name |
    | `term_reset()` | none: Tauri only, sends `term_detach` for each of this app's sessions |

    The phone (Plan 4) registers every command in the left column, `term_reset` included.
- **Frontend:**
  - Run `pnpm add @xterm/xterm @xterm/addon-fit @xterm/addon-web-links`.
  - **`Terminals.tsx`:**
    - It shows session tabs from `term_list`, refreshed every 5 s and after actions, and a "New terminal" form with a cwd select from `term_roots` (free text allowed) and presets: Shell, `claude`, `codex`, `dat status`. Each tab has a "Close" (kill) button with a confirm.
    - The active tab mounts an xterm with fit. On mount it calls `term_attach` with the fitted cols and rows, writes base64-decoded data, sends `onData` → `term_input`, and on resize does fit → `term_resize`. On unmount it calls `term_detach`.
    - On `closed` it shows "Detached (reason)" with a Reattach button.
    - Props: `{ compact?: boolean }` (Plan 4 uses compact).
  - **`RemoteSettings.tsx`** is a new Settings section, "Remote":
    - a devices table (name, fingerprint, paired, last seen) with Revoke and a confirm;
    - a "Pair a phone" button that shows the SVG (render it with `<img src="data:image/svg+xml;base64,…">`, never as innerHTML), the `dat-pair:` text with a copy button, and a 5-minute countdown;
    - a short note: "Phones reach this host on `remote.listen` (config/local/<profile>/profile.yaml)", plus the existing "Open config file" button.
  - **`App.tsx`:** a "Terminals" tab, always shown on the desktop.
- **UI check:** use the project skill `dat-ui-screenshot`. Mock `term_list` with 2 sessions, `term_roots`, `term_attach` (Channel messages with base64 of `"$ echo hi\r\nhi\r\n"`), `remote_devices` and `remote_pair` (a small SVG). Screenshot both the Terminals and Settings → Remote, in dark and light themes. Look at the PNGs and fix any obvious layout problems.
- **Manual (real host):** with `dat remote serve` running on a temp root, use the worktree's `pnpm tauri dev` with `DAT_ROOT` set to that temp root. Open a terminal in the Terminals tab, run `echo hi`, close the app, reopen it, and check the session is still there.

Commit: `feat: desktop Terminals tab and remote device settings`.

---

## Self-review notes
- Spec §5: everything in it, including the extra key row, which is Plan 4 (mobile only).
- Spec §6, desktop part: the Terminals tab and Settings → Remote.
- Spec §8, phase 3.
- Plan 2 carry-overs:
  - Terminal output uses the same write timeout and `biased` loop.
  - The in-flight cap counts terminal calls too.
  - The idle-close false-positive noted in Plan 2 (32 busy calls) gets more likely with long attaches, which aren't calls. Attachments aren't in `calls`, so the cap isn't affected.
