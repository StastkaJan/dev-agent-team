# Android remote, Plan 4: the Android app

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The same `app/` Tauri crate builds an Android APK that pairs with the host by QR code and shows Inbox, Reviews, Workflows (with their drill-downs) and host Terminals. The React screens call the same `invoke()` names on both platforms.

**Architecture: share everything that can be shared.**
- **`commands.rs` (all targets):** one macro defines a `#[tauri::command]` for every remote-allowlisted command (`REMOTE_COMMANDS` except `log_ui_error`), each forwarding `(name, args)` to an `AppBackend`.
  - On the desktop, `AppBackend::Local` calls `dat_remote::server::dispatch::dispatch(host, name, args)`, the exact table the server uses.
  - On the phone, `AppBackend::Remote` calls `PhoneCore::call`, which goes over `dat_remote::remote::Remote`.
  - So the argument names are identical on both platforms by construction.
  - Desktop-only commands (settings, usage, chat, workers, tickets, open_config, …) stay as typed wrappers in `desktop.rs`.
- **`terms.rs` (all targets):** made generic over a `TermConn` trait.
  - On the desktop it's implemented by the lazy local-socket `Client`.
  - On the phone it's implemented by `PhoneCore`'s `Remote`.
  - The pump, the Channel protocol (`{data}`/`{closed}`) and the Tauri `term_*` commands, including `term_input_bytes`, are written once.
- **`phone_core.rs` (all targets, tested on the desktop):**
  - the phone key and `host.json`;
  - pair and forget;
  - the `Remote` lifecycle;
  - status → `remote-status` payload;
  - the synthetic `inbox-changed` on Connected;
  - the notification decision.
  It's pure Rust plus dat-remote, with no Tauri types.
- **`phone.rs` (`cfg(target_os = "android")`):** wiring only. Managed state, `open_url` (phone), `remote_status`/`remote_pair`/`remote_forget`, the event bridge, the notifications and `Resumed` → kick.
- **`desktop.rs` (`cfg(not(target_os = "android"))`):** today's desktop-only code (tray, watcher, typed desktop-only wrappers, `log_ui_error`, `open_url`, `open_config`).
- **`lib.rs`:** `#[cfg_attr(mobile, tauri::mobile_entry_point)] pub fn run()` builds the right handler list. `main.rs` only calls `dat_app_lib::run()`.
- **The frontend** builds with `VITE_MOBILE=1` for Android: the connection/pairing screen, a bottom tab bar (Inbox · Reviews · Workflows · Terminals), single-column narrow layouts, and the Terminals extra key row.

**Tech Stack:** Tauri 2.12 (Android), NDK 30.0.16248370 and Rust targets aarch64- and x86_64-linux-android (both installed on this machine), `tauri-plugin-barcode-scanner`, `tauri-plugin-notification`, `tauri-plugin-opener`, dat-remote, React 19, xterm.js.

**Spec:** `docs/superpowers/specs/2026-10-31-android-remote-design.md` §3.3, §6, §7, phase 4 in §8.

## Global Constraints

- **Dependency gating.** The Android build must not compile `dat-api`, `rusqlite`, `dat-core`, `portable-pty`, the tray, `tauri-plugin-autostart` or dat-remote's `server` feature. Put them under `[target.'cfg(not(target_os = "android"))'.dependencies]`, with the code behind `#[cfg(not(target_os = "android"))]`.
  - Both builds: `dat-remote` (default features), `tauri-plugin-notification` and `tauri-plugin-opener`.
  - Android only: `tauri-plugin-barcode-scanner`.
  - Desktop only: `dat-remote` with `features = ["server"]` (for `dispatch`).
- **Unchanged desktop behaviour.** The command names, argument names and JSON results the frontend sees stay the same.
  - Commands moved to the shared macro return `serde_json::Value` with the same JSON as before, because dispatch serializes the same dat-api types.
  - `log_ui_error` stays desktop-typed (the remote prefix `[remote] ` is for phones only).
- **Phone state**, in `app.path().app_data_dir()`:
  - `phone.key` (`Keypair::load_or_create`, 0600);
  - `host.json` = `{addr, host_pubkey (b64), host_name, device_name}`, written atomically, 0600.
  
  Nothing else: no DB and no tokens.
- **Commands registered on the phone:**
  - the shared macro set;
  - `log_ui_error` (forwarded);
  - `term_roots`, `term_list`, `term_new`, `term_kill`, `term_attach`, `term_input`, `term_input_bytes`, `term_resize`, `term_detach`, `term_reset` (shared `terms.rs`);
  - `open_url`: https opens in the browser; `local://` errors with `open this link on the host`;
  - `remote_status`, `remote_pair(code, name)`, `remote_forget`.
  
  Nothing else.
- **Events emitted on the phone:**
  - host events are re-emitted under their own name;
  - `remote-status` = `{state: "unpaired"|"connecting"|"connected"|"reconnecting"|"refused"|"incompatible", detail?, host_name?}`;
  - a synthetic `inbox-changed` on every transition to Connected.
- **Lifecycle:** `RunEvent::Resumed` → `kick()`. Calls are never queued or replayed.
- **Notifications:** an `inbox-changed` count higher than the last count seen while the app is alive triggers a local notification "N item(s) waiting for you". There's no push.
- **Mobile UI:**
  - The tabs are Inbox, Reviews, Workflows and Terminals, in a bottom bar.
  - The connection screen shows while unpaired, or after more than 3 s of not being connected.
  - Below 700 px: a single column, a unified diff and a comment bottom sheet.
  - The Terminals key row has Esc, Tab, Ctrl (sticky for one key), ←↑↓→, `|` and `~`.
- **Builds:**
  - `gen/android` is committed, minus build outputs and `local.properties` (add them to .gitignore).
  - The debug APK comes from `pnpm tauri android build --debug --apk --target aarch64`.
  - The release keystore lives at `~/.config/dat/android/release.jks`, with the password in env `DAT_ANDROID_KEYSTORE_PASSWORD`. It's never in the repo. If it's missing, the build script prints the `keytool` command and stops.
  - Env: `ANDROID_HOME=$HOME/Android/Sdk`, `NDK_HOME=$ANDROID_HOME/ndk/30.0.16248370`, and `JAVA_HOME` set to a JDK 21+ (with javac).
- **Commits:** conventional subject, the message written to a file, `git commit -F`, the Co-Authored-By trailer, and verify the commit exists.
- **Verification (per task as relevant):**
  - `cargo test --workspace --exclude dat`;
  - `cargo build -p dat-app`;
  - `cargo clippy -p dat-app -- -D warnings`;
  - `cargo check -p dat-app --target aarch64-linux-android` (from Task 3);
  - `cd app && pnpm check && pnpm build && pnpm build:mobile`;
  - the APK build (from Task 4).

---

### Task 1: lib/bin split, the shared command macro, generic terms

**Interfaces:**

```rust
// lib.rs
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run();

// commands.rs
pub enum AppBackend {
    #[cfg(not(target_os = "android"))] Local(std::sync::Arc<dat_api::Host>),
    Remote(std::sync::Arc<crate::phone_core::PhoneCore>),   // phone (Task 2 provides PhoneCore; Task 1 stubs it behind cfg)
}
impl AppBackend { pub async fn call(&self, name: &str, args: serde_json::Value) -> Result<serde_json::Value, String>; }
// macro: remote_commands! { inbox(); answer(id: String, text: String); issues(); creds(); issue_detail(key: String);
//   job(id: String, from: usize); review(key: String); submit_review(key: String, verdict: String, summary: String, comments: Value);
//   findings(key: Option<String>); review_requests(); start_review(repo: String, id: u64, package: Option<String>,
//   subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>); stop_action(key: String);
//   packages(); app_packages(); cached(name: String) }
// → one #[tauri::command] async fn per entry: (backend: State<'_, AppBackend>, <args>) -> Result<Value, String>,
//   building json!({"<arg>": <arg>, …}) and calling backend.call("<name>", …).
pub const SHARED: &[&str];   // names the macro generated (for a test against REMOTE_COMMANDS)

// terms.rs
pub trait TermConn: Send + Sync + 'static {
    fn call(&self, name: &str, args: Value) -> impl Future<Output = Result<Value, String>> + Send;
    fn attach(&self, id: &str, cols: u16, rows: u16) -> impl Future<Output = Result<TermStream, String>> + Send;
    fn input(&self, session: u32, data: Vec<u8>) -> impl Future<Output = Result<(), String>> + Send;
    fn resize(&self, session: u32, cols: u16, rows: u16) -> impl Future<Output = Result<(), String>> + Send;
    fn detach(&self, session: u32) -> impl Future<Output = Result<(), String>> + Send;
    fn events(&self) -> impl Future<Output = Result<broadcast::Receiver<(String, Value)>, String>> + Send;
}
pub struct Terms<C: TermConn> { … }   // today's pump/Channel logic, unchanged in behaviour
// desktop: LocalConn (lazy Client over local.sock, today's behaviour incl. "no silent reconnect for session calls")
```

The Tauri `term_*` commands become generic-free wrappers over a type alias `AppTerms` (desktop: `Terms<LocalConn>`; phone: `Terms<RemoteConn>` in Task 3).

**Carry-overs from Plan 3** (do these in this task):
- `client.rs`: when a Term frame's stream receiver is gone, the connection task sends `term_detach {session}` to the host itself, before forgetting the stream. This closes the failed-send detach race. Test it: drop a `TermStream` without calling detach, and the host shows attached 0 within 2 s.
- Spec §5: `term_resize {session, cols, rows}` and `term_detach {session}`, not `{id}`.
- docs/MANUAL.md: drop the stale "terminals arrive with the next release" wording.

**Tests:**
- `SHARED` ∪ {`log_ui_error`} == `REMOTE_COMMANDS` as sets.
- The desktop `AppBackend::Local` returns the same JSON as the old typed wrapper for `inbox`, `answer` errors and `findings`, using a `TestHost` (dat-api testing feature as a dev-dependency).
- The existing terms.rs tests still pass on `Terms<LocalConn>`.

**Manual:** the dev app still works: Inbox, issue detail, a job transcript, Reviews, Terminals.

Commit: `refactor: app commands shared between desktop and phone`.

---

### Task 2: `phone_core.rs` (all targets, tested on desktop)

**Interfaces:**

```rust
pub struct PhoneCore { dir: PathBuf, key: Keypair, remote: Mutex<Option<Remote>>, host: Mutex<Option<PairedHost>>, status: watch::Sender<PhoneStatus>, events: broadcast::Sender<(String, Value)> }
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)] pub struct PairedHost { pub addr: String, pub host_pubkey: String, pub host_name: String, pub device_name: String }
#[derive(Clone, Serialize, PartialEq, Debug)] pub struct PhoneStatus { pub state: &'static str, pub detail: Option<String>, pub host_name: Option<String> }
impl PhoneCore {
    pub fn open(dir: &Path) -> anyhow::Result<Arc<PhoneCore>>;          // loads key + host.json; starts Remote if paired
    pub async fn pair(self: &Arc<Self>, code: &str, name: &str) -> Result<PhoneStatus, String>;  // decode, client::pair, write host.json, start Remote
    pub fn forget(&self) -> Result<(), String>;                          // stop Remote, delete host.json (keeps phone.key)
    pub fn status(&self) -> watch::Receiver<PhoneStatus>;
    pub fn events(&self) -> broadcast::Receiver<(String, Value)>;        // host events + synthetic inbox-changed on Connected
    pub async fn call(&self, name: &str, args: Value) -> Result<Value, String>;   // "not paired" when unpaired
    pub fn remote(&self) -> Option<Remote>;                              // for RemoteConn (clone-able handle or Arc)
    pub fn kick(&self);
}
/// Pure: whether an inbox-changed payload should notify, given the last count seen.
pub fn should_notify(last: Option<u64>, payload: &Value) -> (bool, Option<u64>);
```

Status mapping:

| `Remote` status | `state` |
|---|---|
| none paired | `unpaired` |
| `Connecting` | `connecting` |
| `Connected` | `connected` |
| `Reconnecting` | `reconnecting` (detail: attempt) |
| `Refused(r)` | `refused` (detail r) |
| `Incompatible(m)` | `incompatible` (detail m) |

**Tests** (desktop, in-process `dat_remote::server::Server` with a `TestHost`, tests in `app/src-tauri/tests/phone_core.rs` or a `#[cfg(test)]` module, behind a dev-dependency on dat-remote server and dat-api testing):
- pair with a fresh code → `connected`, `host.json` written 0600 with the right fields; `call("inbox")` works;
- reopening `PhoneCore` from the same dir → connected without pairing again (same key);
- a bad code text → `not a dat pairing code`; an expired code → error and still `unpaired`;
- `forget` → `unpaired`, `host.json` gone, and `call` → `not paired`;
- revoking on the host → `refused` (detail `unknown device`);
- a synthetic `inbox-changed` arrives on Connected;
- `should_notify` table: None→2 notifies; 2→2 doesn't; 2→1 doesn't (and updates the last count); 1→3 notifies; a non-number payload doesn't.

Commit: `feat: phone pairing and connection core`.

---

### Task 3: phone wiring (`phone.rs`, Android only) and the Android compile check

- `phone.rs`:
  - The setup creates `PhoneCore::open(app_data_dir)` and manages `AppBackend::Remote(core)` and `Terms<RemoteConn>`.
  - It spawns a task that forwards `core.events()` to `app.emit(name, payload)`, plus notifications via `should_notify` and the notification plugin.
  - A second task forwards `core.status()` to `app.emit("remote-status", status)`.
  - `RunEvent::Resumed` → `core.kick()`.
  - Commands: `open_url` (phone rule), `remote_status`, `remote_pair` and `remote_forget`; `log_ui_error` forwards to the host via `core.call` and never fails the UI.
- `RemoteConn` implements `TermConn` over `core.remote()`: `call`/`attach`/`input`/`resize`/`detach`/`events`. With no Remote, everything returns `not paired`.
- `lib.rs` registers the phone handler list under `cfg(target_os = "android")`.
- **Compile check:** `cargo check -p dat-app --target aarch64-linux-android` passes (no linker needed for check). Also `cargo tree -p dat-app --target aarch64-linux-android -e normal | grep -E "rusqlite|dat-api|portable-pty|autostart"` is empty. Put both in a `scripts/android-check.sh`.
- **Tests:** `RemoteConn` against an in-process server with terminals (unique tmux socket), compiled on desktop with `RemoteConn` not cfg-gated (only its registration is). Attach, echo and detach through `Terms<RemoteConn>` give the same Channel messages as the desktop test.

Commit: `feat: phone commands forward to the host`.

---

### Task 4: the Android project and the APK build

- Run `cd app && pnpm tauri android init` (with the env from Global Constraints).
  - Set the app id `io.github.stastkajan.dat` (from tauri.conf.json `identifier`).
  - The manifest gets the INTERNET permission (and CAMERA via the barcode-scanner plugin's setup).
  - Plain-text WebSocket: `android:usesCleartextTraffic="true"` is needed for `ws://`. This is acceptable because Noise encrypts above it; add a comment saying so.
- Run `pnpm tauri add barcode-scanner` (or the manual equivalent), mobile-only.
- `tauri.android.conf.json`: `build.beforeBuildCommand = "pnpm build:mobile"` and `build.beforeDevCommand = "pnpm dev:mobile"`. In package.json: `"build:mobile": "VITE_MOBILE=1 tsc && VITE_MOBILE=1 vite build"` and `"dev:mobile": "VITE_MOBILE=1 vite"`.
- Capabilities: an Android capability file that allows `core:default`, `notification:default`, `opener:default` and `barcode-scanner:default` for the main window.
- `scripts/android-build.sh [debug|release]`:
  - It sets the env and checks for the NDK.
  - debug → `pnpm tauri android build --debug --apk --target aarch64`.
  - release → checks the keystore and password as in Global Constraints, then signs.
  - It prints the APK path.
- .gitignore: `app/src-tauri/gen/android/**/build`, `.gradle`, `local.properties`, `*.jks`.
- **Verify:** the debug APK builds. Record its path and size in the report. `scripts/android-check.sh` passes.

Commit: `build: Android project and APK build script`.

---

### Task 5: mobile UI

- **`App.tsx`:**
  - With `import.meta.env.VITE_MOBILE`, render `MobileApp`: the connection gate, then a bottom tab bar with Inbox, Reviews, Workflows and Terminals, reusing the existing components and the IssueDetail/JobView/ReviewView drill-downs.
  - The desktop is unchanged.
- **`Connect.tsx`:**
  - It shows the status from `remote_status` plus the `remote-status` event.
  - "Scan QR" uses `@tauri-apps/plugin-barcode-scanner` `scan({ formats: [Format.QRCode] })`. There's also a "Paste code" textarea, and a device name prefilled with "Android phone".
  - Pairing calls `remote_pair`.
  - When paired, it shows the host name and state, "Forget host" (with a confirm), and the detail for refused/incompatible: "This phone isn't paired any more — pair again" and "Update the app".
  - It's shown while `unpaired`, or when not connected for more than 3 s. Otherwise a slim status banner shows while reconnecting.
- **CSS:**
  - Under 700 px: single column, a bottom bar fixed with safe-area insets, larger tap targets (44 px).
  - ReviewView on narrow screens: a unified diff only, and comments in a bottom sheet.
- **Terminals:** with `compact`, show the key row above the keyboard. Ctrl is sticky for one key and maps a letter to its control char. The arrows send `\x1b[A`, etc. Tapping a key keeps xterm focused.
- **Screenshots** (dat-ui-screenshot skill, `VITE_MOBILE=1 vite`, 390×844, dark and light): connection (unpaired), pairing done, Inbox with 2 items, ReviewView narrow with a bottom sheet open, Workflows, and Terminals with the key row. Fix obvious layout problems.
- `pnpm build:mobile` and `pnpm build` both pass. Rebuild the debug APK.

Commit: `feat: mobile UI for the Android app`.

---

### Task 6: on-device acceptance (needs the user's phone over adb)

The controller runs this with the user:
- `adb install -r <apk>`;
- `dat remote serve` on the host with `remote.listen` = the tailnet IP;
- pair by QR from Settings → Remote;
- answer an inbox item from the phone;
- open a terminal and run `claude`; switch Wi-Fi to LTE in the middle and check it reattaches;
- the desktop Terminals tab attaches to the same session;
- revoke from the desktop and see "refused" on the phone.

Fixes found here get their own commits.
