# Worker relay, Plan R3b: token admission, quotas and usage in `dat-relay`

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `dat-relay serve --admission-url <org>/v1/relay/admission --admission-key-file <f> --state-dir <d>` runs the hosted mode of spec §7.2-§7.4:
- `Limits::allow` becomes `Admission { Open, Rooms(AllowList), Tokens(Tokens) }`; in `Tokens` mode a room owner's sockets need a live `relay` token (`Authorization: Bearer`), dialers need none;
- the snapshot is fetched every 60 s and written to `admission.json` (0600, hashes only, with its fetch time); for 10 minutes after the last good fetch tokens are still admitted, then new registrations get **4412**; open rooms stay;
- expiry is enforced locally; a token missing from a fresh snapshot, or past `expires_at`, has its rooms closed with **4411**;
- quotas from the snapshot: rooms per token and per org (**4402**), spliced pairs per room (**4429**), dials per room per source IP (**4429**), a per-room token bucket (back-pressure, not a refusal); an authenticated owner's sockets count against its token, not its IP;
- usage counters per token and room prefix, cumulative per relay and UTC day, persisted with the snapshot and posted to `POST <org>/v1/relay/usage` every 60 s;
- for self-hosted relays: `--room-rate` and `--room-bytes-per-day` (off by default), and byte counts in the "pair closed" log line.

**Architecture:**
- `crates/relay/src/lib.rs` keeps routing, the control/dialer/data handlers and the splice. New modules: `admission.rs` (`Admission`, `AllowList` and `parse_rooms` moved here unchanged, `Tokens`, `Pass`), `hosted.rs` (`TokensConfig`, `admission.json`, the fetch-and-report loop), `quota.rs` (`Bucket`, `DialRates`, `Charge`), `usage.rs` (`Usage`). `lib.rs` re-exports every public name it exported before, so `dat` and `dat-remote` compile unchanged except for `Limits { allow: … }` literals.
- One rule decides when an owner's socket ends: `State::dropped(room, pass)` resolves with the owner-side close code (4403 for an allow-list reload, 4411 for a token that is no longer valid) and every waiting point races it, exactly as R0's `disallowed` does today (`lib.rs:225-244`). The splice's `stop` future now yields that code.
- Time comes from `dat_org::clock::Clock`, so the 10-minute window, expiry and UTC days are tested with a `TestClock`; a 1 s sweep task (20 ms in tests) wakes sockets whose token expired.
- Wire types (`Snapshot`, `UsageReport`, `RelayQuotas`) and the token hash are `dat_org`'s (`default-features = false`: no axum, no SQLite). Tests run R3a's in-process `TestOrg` (`dat-org` dev-dependency with `testing`).

**Tech Stack:** Rust 2021, tokio, tokio-tungstenite 0.30, reqwest 0.12 (workspace, rustls), serde/serde_json, `dat-org` (lib), clap 4.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R3b covers:

| Section | Covers |
|---|---|
| §7.2 table | hosted owning (token + secret), dialing without a token, quotas per org and token, revocation → 4411 within one fetch, metering; self-hosted `--room-rate`, `--room-bytes-per-day` |
| §7.3 all | the five limits, socket caps per token, close codes 4402/4411/4412, 4401 never sent by the relay |
| §7.4 all | `Admission`, the snapshot fetch, `admission.json`, 10-minute fail-open then 4412, local expiry, the revocation latency, SHA-256 comparison, one instance, usage posts (cumulative, persisted, room prefix only), payloads opaque |
| §7.1 room-id flood | the per-room per-IP dial rate |
| §12 Unit "relay `Admission`" | snapshot parse, revoked token closing rooms, expired token refused with a stale snapshot, 10-minute fail-open then 4412, restart with a persisted snapshot, quotas (rooms, splices, per-IP dial rate), the token bucket |
| §12 Unit "usage reporting" | the relay half: cumulative per relay and day, a duplicated and a lost post count once, two rooms summed (with R3a's service half) |
| §12 Integration "6 connectors behind one IP on the hosted admission mode" | Task 3 |

**Depends on:** R3a Task 1 (`dat_org::{wire, token, day, clock}`) for Tasks 1, 3, 4; R3a Task 5 (`TestOrg` with the relay key) for Tasks 2 and 5.

## Decisions

| # | Decision | Why |
|---|---|---|
| U1 | `crates/org` (binary `dat-org`) lives in this repo, MIT. | User decision (spec §15 Q5). |
| U2 | Hosted deployment is out of R3; R3d's bare-metal script deploys `dat-relay` with this plan's flags. No test runs it against a real host. | User decision. |
| U3 | Quota defaults are §7.3's, set per org in the service; the relay only enforces what each snapshot entry carries. | User decision. |
| 1 | In `Tokens` mode the owner's **data** sockets (`/v1/room/<id>`, `/v1/host/<id>`) need a token too: `Tokens::check_data(authorization, &room_pass)` accepts exactly the token the room registered with (`hash(bearer) == pass.hash`) while `valid(&pass)` holds (decision 4). It **never** looks at the snapshot's age, so it never answers 4412: anything else is 4411. The connector already sends the same headers on both (`crates/remote/src/room.rs:89-104`). | A data socket is an owner socket and counts against the owner's token (§7.3). Grill r1 C1 / codex I3: running the staleness check on data sockets would leave an open room unable to take any new laptop during an org outage, against §7.4 "Rooms already open stay open". |
| 2 | Admission order for a **control** socket: no snapshot, `fetched_at` in the future, or `now − fetched_at > 600 s` (checked arithmetic) → **4412** `admission unavailable`; no or malformed bearer, unknown hash, or `expires_at ≤ now` → **4411** `token invalid, expired or revoked`; then rooms per token, then per org → **4402** `quota: rooms per token` / `quota: rooms per org`; then today's `max_rooms` → 4429. | §7.4: staleness refuses every new registration; §7.3: quota closes go to the owner. A future fetch time (clock rollback, edited file) must not stretch the window (grill r1 M8, codex I9). |
| 3 | A room takeover (same room, a newer control socket, today's 4409 path) doesn't count as a new room for the token's or org's quota, and is allowed only to a token **of the same org** as the room's current owner; a token of another org is closed with 4409 `room held by another org` and the current owner keeps the room. A same-org takeover installs a fresh `Room` whose `pass` is the **new** socket's, so revoking the old token afterwards (spec §7.5's order: mint, `relay token`, revoke) never closes the rotated room. | §7.3 counts rooms, not sockets; a token rotation (same org) must take over at once, but a holder of a leaked room secret with another org's token must not black-hole the worker (grill r1, claude-cd I4). |
| 4 | A socket's token stays valid while it is in the **current** snapshot and unexpired, whatever the snapshot's age: a stale snapshot never closes rooms; a fresh one without the token does (4411), and expiry does at once (sweep). | §7.4 "Rooms already open stay open", "a room it already holds stays open until the relay fetches a snapshot again", "Expiry is enforced locally". |
| 5 | Room-level quotas (splices, dial rate, rate and burst) are the owner token's at registration; a later snapshot changes them for the next registration. | One room, one owner; re-reading quotas per message buys nothing. |
| 6 | "Spliced pairs per room" is a **reservation** taken when a dialer is admitted and held by a `SpliceSlot` guard until that dialer's task ends (waiting, handoff, splice, or any failure): a dialer is refused 4429 when the room's `reserved ≥ splices_per_room`; the pending cap (`max_pending`, 8) applies as today. The count lives in a shared `Arc<AtomicUsize>` carried over on a takeover, so the guard always decrements the counter it incremented. | Grill r1 codex I4: counting `pending.len()` leaves a gap between the data socket removing the pending entry and the dialer task consuming the handoff; a reservation independent of the pending map has none. |
| 7 | Dials per room per source IP: a 60 s sliding window of dial times (≤ `dials_per_ip_per_min`, 30) and ≤ `pending_per_ip` (4) waiting at once, both → 4429 `busy`; keyed by `ip_key` (IPv4, or the IPv6 /64, `lib.rs:373-387`), on the forwarded IP behind a proxy. Hosted only (needs the room's quotas). | §7.3 last row; §7.1 room-id flood. |
| 8 | An authenticated owner's sockets take a **token slot** instead of an IP slot (the pre-upgrade IP slot is given back once the token is admitted). Cap per token: `rooms_per_token × (1 + max_pending + splices_per_room)` = 2 × 25 = 50 by default; over it 4429. Dialers keep today's per-IP cap (32) and upgrade caps. | §7.3 "Socket caps"; the cap is the most a token's rooms can legitimately hold. |
| 9 | The token bucket is per room, shared by both directions and every pair of the room: before forwarding a message of `n` bytes the pump waits until the bucket holds `min(n, burst)` tokens, then subtracts the **full** `n` (the level may go negative: debt), so every byte is charged and the sustained rate holds for messages larger than the burst. `Bucket::new` honours the configured rate and burst as they are and refuses zero for either (`Option<Bucket>`). Where `None` can come from decides what it means: **self-hosted**, no bucket only when `--room-rate` wasn't given (the flags refuse 0 at parse time, so a configured rate always yields a bucket); **hosted**, a room is never admitted without a bucket, because snapshot entries with a zero quota never reach admission (decision 20). The service's policy bounds (R3a decision 23) stay separate. Early messages a dialer sent before the owner's data socket arrived go through the same charge (rate, usage, daily cap) before they are forwarded. | §7.3 "the relay reads the faster leg more slowly"; grill r1 codex I5, I6: no unmetered path, no rate gap for large messages. |
| 10 | Self-hosted `--room-rate <size>` sets `room_rate` with `room_burst = 8 × room_rate` (§7.3's ratio); `--room-bytes-per-day <size>`: once a room's bytes (both directions) for the UTC day reach the cap, its live pairs close (4429 `busy` to the dialer, 4402 `quota: room bytes per day` to the owner's data socket) and new dialers get 4429 until UTC midnight; the control socket stays. Sizes take `K`/`M`/`G` (binary) suffixes. Both off by default; neither applies in `Tokens` mode (the snapshot's quotas do). | §7.2 names the flags without semantics; v1 caps no bytes on the hosted relay (§7.3), but a self-hosted operator asked for one explicitly. |
| 11 | Usage directions: `bytes_in` = bytes the relay carried **to the room owner** (dialer → worker), `bytes_out` = **from** the room owner; `splices` = pairs spliced. Counted per `(token id, 6-char room prefix)` for the UTC day of the relay's clock. | §7.4 names the fields without directions; the owner (the token holder) is the one billed. |
| 12 | `admission.json` = `{relay_id, fetched_at, snapshot, usage: {day, counters}, unsent: [UsageReport]}`, written atomically with mode 0600 (its directory created 0700 when missing) after every fetch and every report round, under one save mutex. It is loaded **once**, by `load_state` before serving (`main`; tests call it too); `run_tokens` never loads. `relay_id` is 16 random bytes base64url, created once and kept in the file. A file that doesn't parse is renamed `admission.json.broken-<unix>` and logged; the relay then starts with no snapshot (4412 until the first fetch). A restored `fetched_at` in the future counts as no fetch (decision 2). | §7.4: persisted snapshot and day counters. If the file is lost, a fresh `relay_id` starts new counters, which the service sums with the old relay id's maxima (R3a decision 13): nothing is double counted. |
| 13 | When the UTC day changes, the day's final counters move to `unsent`; an unsent day is dropped only after **every** batch of it was stored. Each report is posted in batches of at most 1 000 counters (well under R3a's 2 MiB / 10 000 limit); today's counters are posted every round (cumulative). A failed batch is retried at the next round; `413` halves the batch size for the next round and is logged as a bug; `400` drops that batch with a log line (it can never succeed); `401` keeps it. A `400` batch is **settled**: logged once and counted as stored for the "every batch" gate, so an unsent day with a malformed batch is dropped after that one post, never re-posted forever; in today's report the same counters are rebuilt and re-posted each round (cumulative), each answer logged only when it changes, until the day rolls over and the rule above settles it. Splitting is safe because the service keeps the max per key. | §7.4: duplicates and losses must count once; grill r1 claude-ab I2, codex I7: one oversized post must never stop all usage. |
| 17 | Admission fetching and usage reporting are **two independent tasks**: the fetch runs every `every` (60 s) whatever the reporting does; reporting runs every `every` too, each post bounded by the client's 10 s timeout. Both save `admission.json` through the save mutex. | Grill r1 codex I8: a stalled usage route must not delay the next snapshot, hence revocation. |
| 18 | `Limits` gets a hand-written `Debug` (the clock is printed as `<clock>`). | `Clock` is an `Arc<dyn Fn>` (grill r1 M3). |
| 19 | A self-hosted room's daily byte counters (`State.day_bytes`) drop every entry of an older day whenever one entry rolls over. | Bounded memory on an open relay (grill r1 M10). |
| 20 | **Hosted quota validation (grill r3 codex N2).** Every snapshot entry's quotas are checked whenever a snapshot is installed, both from a fetch and from `admission.json` (`load_state`): every field must be > 0. An entry that fails is **dropped** from the installed snapshot, and a log line names its token id and the field (never the hash); the rest of the snapshot is installed. The dropped token is then unknown to the relay, so its control socket gets **4411** (`token invalid, expired or revoked`) and its open rooms close with 4411 like a revocation. The connector's 4411 text already tells the owner to ask an org admin, and the relay log names the bad quota for the operator. `control` also asserts that a `Tokens`-mode room got a bucket: if `Bucket::new` still returned `None`, the socket is closed with 4411 and nothing is registered. | §7.3 makes the per-room bucket mandatory on the hosted relay; a malformed snapshot must never quietly lift it. 4411 reuses an existing code and connector path rather than inventing one; dropping one entry keeps every other org working. |
| 14 | `--admission-url` must end with `/v1/relay/admission` and be `https://`, or `http://` whose parsed host is `127.0.0.1`, `[::1]` or `localhost` (R3d's deployment talks to `dat-org` on loopback). The usage URL is the same URL with the last path segment `usage`. `--admission-url` requires `--admission-key-file` and `--state-dir`, and excludes `--allow-room`/`--allow-rooms-file`. | The key travels in the request; it must never go over plain HTTP to another host. |
| 15 | Log lines stay one per room event with the 6-character prefix; refusals name the close reason (`refused: quota: rooms per org`), never the token, its hash, or its id. "pair closed" gains `<n> B to owner, <m> B from owner`. Fetch and post failures are logged once per state change ("admission: fetch failed: …", "admission: fetched N tokens"). | §7.2 "One line per room event, no payloads"; self-hosted metering is "counters in the log only". |
| 16 | **Ruling (grill r1):** the relay's HTTP client (it carries the relay key) is built with `.no_proxy()` and `.redirect(reqwest::redirect::Policy::none())`; a 3xx answer is a failed fetch or post, logged. `dat-relay` answers `--version` (R3a decision 27). | Spec §1 non-goal (HTTP proxies); reqwest follows redirects by default and only strips `Authorization` on a host change, so an https → http redirect on the same host would leak the key (codex I2). |

## Left to later plans

- **R3c:** the connector's reactions to 4402/4411/4412 and the token in `relay.json`; the paired-worker end-to-end test through a `Tokens`-mode relay.
- **R3d:** the deploy script and units that run `dat-relay` with these flags; the operator docs for the hosted pair.
- **Follow-ups (spec §14):** monthly byte caps, several relay instances.

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands:** `CARGO_HOME=/tmp/ch cargo test -p dat-relay` (unit and `tests/`), narrowed: `… --test admission`, `… --test relay`, `… quota::`. After Task 1 also `CARGO_HOME=/tmp/ch cargo test -p dat-remote room::` and `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector` (they build relays with `Limits`). A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real:** relays and `TestOrg` on `127.0.0.1:0` in-process; state files in `tempfile` dirs; no network beyond loopback, no `systemctl`, no `~/.local/share`, no real SSH host.
- **Every existing relay test passes unchanged** except the `Limits { allow: … }` literals, which become `admission: Admission::Rooms(…)`.
- **Payloads stay opaque:** no new code reads a binary frame's bytes, only its length.
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat-relay -p dat-remote -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r3b-clippy-base.txt`; after each task the same into `/tmp/r3b-clippy-now.txt` and `diff`. Added lines are yours; `dat-relay` was clean and stays clean (`cargo clippy -p dat-relay --all-targets -- -D warnings`).
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a fresh, uniquely named file with the Write tool and committed with `git commit -F <file>` as its own Bash command; check with `git log -1 --oneline`; the message ends with a blank line and `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -af 'dat-relay|dat-org'` shows nothing you started.

---

### Task 1: `Admission`, `Tokens`, and token checks on owner sockets (4411, 4412, revocation, expiry)

**Files:**
- Create: `crates/relay/src/admission.rs`, `crates/relay/tests/common/mod.rs`, `crates/relay/tests/admission.rs`
- Modify: `crates/relay/src/lib.rs` (module doc :14-16; constants :44-51; `Limits` :70-86 (hand-written `Debug`, decision 18) and `Default` :156-168; `AllowList`/`parse_rooms` :88-154 move to `admission.rs`; `State::allowed`/`disallowed` :219-244; `connection` :403-503; `control` :523-618; `phone` :632-760; `splice` :873-954), `crates/relay/src/main.rs` (:76-115), `crates/relay/Cargo.toml`, `crates/relay/tests/relay.rs` (helpers :19-133 move to `tests/common/mod.rs`; `allowing` :626-631, `the_allow_list_can_change_while_running` :652-663, `start_allowing` :675-684 and `a_reload_that_races_a_handoff_closes_both_legs_with_codes` :795-798 use `Admission::Rooms`), `crates/dat/src/worker/testing.rs` (`run_relay` :739-746 unchanged: `Limits::default()` is `Open`)

**Interfaces:**
- Produces:

  ```toml
  # crates/relay/Cargo.toml additions
  dat-org = { path = "../org", default-features = false }
  serde = { workspace = true }
  serde_json = { workspace = true }
  reqwest = { workspace = true }          # Task 2
  [dev-dependencies]
  dat-org = { path = "../org", features = ["testing"] }
  tempfile = { workspace = true }
  ```

  ```rust
  // lib.rs
  pub const CLOSE_QUOTA: u16 = 4402;
  pub const CLOSE_TOKEN: u16 = 4411;
  pub const CLOSE_ADMISSION: u16 = 4412;
  pub use admission::{parse_rooms, Admission, AllowList, Pass, Refused, Tokens};
  pub use dat_org::clock::{system_clock, Clock};
  pub struct Limits {
      pub max_rooms: usize, pub max_pending: usize, pub max_per_ip: usize,
      pub splice_timeout: Duration, pub idle: Duration, pub trust_forwarded: bool,
      /// Who may own a room (was `allow: Option<AllowList>`).
      pub admission: Admission,
      /// Self-hosted only (decision 10); Task 4.
      pub room_rate: Option<quota::Rate>,
      pub room_bytes_per_day: Option<u64>,
  }

  // admission.rs
  #[derive(Clone, Debug, Default)]
  pub enum Admission { #[default] Open, Rooms(AllowList), Tokens(Tokens) }

  /// An admitted owner token (never its secret).
  #[derive(Clone, Debug, PartialEq)]
  pub struct Pass { pub hash: String, pub id: String, pub org: String, pub quotas: dat_org::wire::RelayQuotas, pub expires_at: Option<i64> }
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub struct Refused { pub code: u16, pub reason: &'static str }

  /// The hosted relay's view of the org service. Cheap to clone; `Debug` prints counts only.
  #[derive(Clone)]
  pub struct Tokens(Arc<Inner>);
  impl Tokens {
      /// Fail-open 600 s, sweep every 1 s.
      pub fn new(clock: Clock) -> Tokens;
      pub fn with_timing(clock: Clock, fail_open: Duration, sweep: Duration) -> Tokens;
      /// A good snapshot fetched at `fetched_at` (unix s); wakes every owner socket to re-check its token. Entries whose
      /// quotas have a zero field are dropped and logged (decision 20); returns how many were dropped. Both the fetch
      /// and `load_state` install through here.
      pub fn install(&self, snapshot: dat_org::wire::Snapshot, fetched_at: i64) -> usize;
      /// The installed snapshot and its fetch time (persisting, Task 2).
      pub fn loaded(&self) -> Option<(dat_org::wire::Snapshot, i64)>;
      /// Decision 2's first two steps for a **control** socket's `Authorization` value.
      pub fn admit(&self, authorization: Option<&str>) -> Result<Pass, Refused>;
      /// Decision 1, for a **data** socket of a room owned with `pass`: Ok only for that same token while
      /// `valid(pass)`; never 4412.
      pub fn check_data(&self, authorization: Option<&str>, pass: &Pass) -> Result<(), Refused>;
      /// Decision 4.
      pub fn valid(&self, pass: &Pass) -> bool;
      pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64>;
      /// Wakes every owner socket when a token's `expires_at` passed since the previous sweep.
      pub fn sweep(&self);
      pub fn sweep_every(&self) -> Duration;
      pub fn now(&self) -> i64;
      pub fn usage(&self) -> &crate::usage::Usage;    // Task 5 (a stub `Usage` until then)
  }
  ```

  In `lib.rs`:

  ```rust
  /// What a socket's slot is counted on (Task 3 adds `Token`).
  enum Guard { Ip(IpGuard) }
  struct Room { gen: u64, control: mpsc::Sender<String>, pending: HashMap<String, oneshot::Sender<Handoff>>,
                /// The owner's token in `Tokens` mode.
                pass: Option<Pass> }
  impl State {
      /// Resolves with the owner-side close code once `room` (with `pass`) may no longer be served: 4403 when an
      /// allow-list reload dropped it, 4411 when `pass` is no longer valid; never in `Open` mode.
      async fn dropped(&self, room: &str, pass: Option<&Pass>) -> u16;
  }
  async fn splice(a: Ws, b: Ws, idle: Duration, early: Vec<Message>, stop: impl Future<Output = u16>) -> &'static str;
  ```

  `connection`'s upgrade callback also captures the `Authorization` header (as it captures `x-forwarded-for`, :430-437). After the upgrade, in `Tokens` mode, `Route::Control` calls `tokens.admit(auth)` and `Route::Data` calls `tokens.check_data(auth, &rooms[room].pass)` (no room: 4404 as today); a refusal closes with its code and reason and logs `room <prefix> refused: <reason>`. A takeover by another org's token is refused per decision 3. `run` spawns `tokens.sweep()` every `sweep_every()` beside the accept loops (inside the same `try_join_all`, so dropping `run` stops it).

  `Waited::Dropped` carries the code `dropped` returned, and a buffered handoff of a dropped room is closed with that code (4403 or 4411), not a hard-coded 4403 (`lib.rs:676-683`). `dropped` replaces `disallowed`; the splice's `dropped()` verdict becomes `(frame(CLOSE_OFFLINE, "host offline"), frame(code, reason_of(code)), "room dropped by reload" | "token no longer valid")`. Dialers of a dropped room keep getting 4404 in both modes, so a dialer never learns why (spec §8, last paragraph). The phone task takes the room's `pass` when it is admitted and passes it to `dropped` while waiting and to the splice.

- [ ] **Step 1: Write the failing tests** in `crates/relay/tests/admission.rs` (`mod common;` gives `start`, `dial`, `dial_with`, `next_msg`, `next_data`, `closed`, `closed_in`, `incoming`, `secret`, `room`, moved from `relay.rs`):

  ```rust
  use dat_org::{clock::TestClock, token, wire::{AdmissionToken, RelayQuotas, Snapshot}};
  use dat_relay::{Admission, Limits, Tokens};

  const T0: i64 = 1_900_000_000;

  fn tok(n: u8) -> String { format!("dat_org_oaaaaaaaaaaaa_{}", std::iter::repeat(char::from(b'a' + n)).take(52).collect::<String>()) }
  fn entry(n: u8, org: &str, expires_at: Option<i64>) -> AdmissionToken {
      AdmissionToken { hash: token::hash(&tok(n)), id: format!("t{n:012}"), org: org.into(), quotas: RelayQuotas::default(), expires_at }
  }
  fn snap(tokens: Vec<AdmissionToken>) -> Snapshot { Snapshot { issued_at: T0, tokens } }

  async fn hosted(tokens: Tokens) -> std::net::SocketAddr {
      start(Limits { admission: Admission::Tokens(tokens), ..limits() }).await.0
  }
  /// An owner control socket for secret `n` with bearer `t`.
  async fn owner_with(addr: std::net::SocketAddr, n: u8, t: &str) -> Client {
      dial_with(addr, "/v1/room", &[("x-dat-relay-secret", &secret(n)), ("authorization", &format!("Bearer {t}"))]).await
  }
  fn tokens(clock: &TestClock) -> Tokens {
      Tokens::with_timing(clock.clock(), Duration::from_secs(600), Duration::from_millis(20))
  }

  #[tokio::test]
  async fn a_live_token_owns_a_room_and_a_dialer_needs_none() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", None)]), T0);
      let addr = hosted(t).await;
      let mut ctl = owner_with(addr, 1, &tok(1)).await;
      assert!(matches!(next_msg(&mut ctl).await, Message::Ping(_)), "registered");
      let _phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
      let id = incoming(&mut ctl).await;
      let _data = dial_with(addr, &format!("/v1/room/{id}"), &[("x-dat-relay-secret", &secret(1)), ("authorization", &format!("Bearer {}", tok(1)))]).await;
      let mut wrong = dial_with(addr, &format!("/v1/room/{id}"), &[("x-dat-relay-secret", &secret(1)), ("authorization", &format!("Bearer {}", tok(2)))]).await;
      assert_eq!(closed(&mut wrong).await, Some(4411), "a data socket needs the room's own token");
  }

  #[tokio::test]
  async fn no_token_an_unknown_token_or_an_expired_one_is_4411() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", Some(T0 - 1))]), T0);
      let addr = hosted(t).await;
      let mut none = dial_with(addr, "/v1/room", &[("x-dat-relay-secret", &secret(1))]).await;
      assert_eq!(closed(&mut none).await, Some(4411));
      for b in [tok(1), tok(2), "garbage".into()] {
          let mut ws = owner_with(addr, 1, &b).await;
          assert_eq!(closed(&mut ws).await, Some(4411), "{b}");
      }
  }

  #[tokio::test]
  async fn no_snapshot_yet_is_4412() {
      let clock = TestClock::new(T0);
      let addr = hosted(tokens(&clock)).await;
      let mut ws = owner_with(addr, 1, &tok(1)).await;
      assert_eq!(closed(&mut ws).await, Some(4412));
  }

  #[tokio::test]
  async fn a_snapshot_without_the_token_closes_its_room_and_pairs_with_4411() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", None)]), T0);
      let addr = hosted(t.clone()).await;
      let mut ctl = owner_with(addr, 1, &tok(1)).await;
      next_msg(&mut ctl).await;
      let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &tok(1)).await;
      t.install(snap(vec![]), T0 + 60);
      assert_eq!(closed_in(&mut ctl, CLOSE_WAIT).await, Some(4411));
      assert_eq!(closed_in(&mut data, CLOSE_WAIT).await, Some(4411));
      assert_eq!(closed_in(&mut phone, CLOSE_WAIT).await, Some(4404), "the dialer learns nothing");
  }

  #[tokio::test]
  async fn an_expired_token_is_refused_and_closed_even_with_a_stale_snapshot() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", Some(T0 + 100))]), T0);
      let addr = hosted(t).await;
      let mut ctl = owner_with(addr, 1, &tok(1)).await;
      next_msg(&mut ctl).await;
      clock.set(T0 + 100); // no new snapshot: the org service is unreachable
      assert_eq!(closed_in(&mut ctl, CLOSE_WAIT).await, Some(4411));
      let mut again = owner_with(addr, 1, &tok(1)).await;
      assert_eq!(closed(&mut again).await, Some(4411));
  }

  #[tokio::test]
  async fn ten_minutes_after_the_last_fetch_new_rooms_get_4412_and_open_rooms_stay() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", None), entry(2, "o1", None)]), T0);
      let addr = hosted(t).await;
      let mut open = owner_with(addr, 1, &tok(1)).await;
      next_msg(&mut open).await;
      clock.set(T0 + 600);
      let mut ok = owner_with(addr, 2, &tok(2)).await;
      assert!(matches!(next_msg(&mut ok).await, Message::Ping(_)), "600 s is still inside the window");
      drop(ok);
      clock.set(T0 + 601);
      let mut late = owner_with(addr, 2, &tok(2)).await;
      assert_eq!(closed(&mut late).await, Some(4412));
      // The open room still takes new dialers end to end: its data socket is not judged by the snapshot's age.
      let (mut phone, mut data) = splice_through(addr, &mut open, 1, &tok(1)).await;
      phone.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
      assert_eq!(next_data(&mut data).await, Message::Binary(vec![1, 2, 3].into()));
      data.send(Message::Binary(vec![4].into())).await.unwrap();
      assert_eq!(next_data(&mut phone).await, Message::Binary(vec![4].into()));
  }

  #[tokio::test]
  async fn a_snapshot_entry_with_a_zero_quota_is_dropped_and_its_token_gets_4411() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      let mut bad = entry(2, "o1", None);
      bad.quotas.room_rate = 0;
      let mut no_burst = entry(3, "o1", None);
      no_burst.quotas.room_burst = 0;
      assert_eq!(t.install(snap(vec![entry(1, "o1", None), bad, no_burst]), T0), 2);
      let addr = hosted(t).await;
      for n in [2u8, 3] {
          let mut ws = owner_with(addr, n, &tok(n)).await;
          assert_eq!(closed(&mut ws).await, Some(4411), "a token with an invalid quota never owns an uncapped room");
      }
      let mut ok = owner_with(addr, 1, &tok(1)).await;
      assert!(matches!(next_msg(&mut ok).await, Message::Ping(_)), "the rest of the snapshot is kept");
  }

  #[tokio::test]
  async fn a_future_fetch_time_counts_as_no_fetch() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", None)]), T0 + 3600);
      let addr = hosted(t).await;
      let mut ws = owner_with(addr, 1, &tok(1)).await;
      assert_eq!(closed(&mut ws).await, Some(4412));
  }

  #[tokio::test]
  async fn another_orgs_token_cannot_take_a_room_over_but_the_same_orgs_can() {
      let clock = TestClock::new(T0);
      let t = tokens(&clock);
      t.install(snap(vec![entry(1, "o1", None), entry(2, "o2", None), entry(3, "o1", None)]), T0);
      let addr = hosted(t.clone()).await;
      let mut first = owner_with(addr, 1, &tok(1)).await;
      next_msg(&mut first).await;
      let mut foreign = owner_with(addr, 1, &tok(2)).await;
      assert_eq!(closed(&mut foreign).await, Some(4409));
      let mut rotated = owner_with(addr, 1, &tok(3)).await;
      assert!(matches!(next_msg(&mut rotated).await, Message::Ping(_)));
      assert_eq!(closed_in(&mut first, CLOSE_WAIT).await, Some(4409));
      // The room now belongs to token 3: revoking token 1 leaves it open.
      t.install(snap(vec![entry(2, "o2", None), entry(3, "o1", None)]), T0 + 1);
      tokio::time::sleep(CLOSE_WAIT).await;
      let _phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
      incoming(&mut rotated).await;
  }

  #[tokio::test]
  async fn the_allow_list_mode_and_the_open_mode_are_unchanged() {
      // Rooms mode: an owner with a token header is judged by the list only; Open: anyone.
      let (addr, _h) = start(Limits { admission: Admission::Rooms(dat_relay::AllowList::new([room(1)])), ..limits() }).await;
      let mut ws = owner_with(addr, 1, "anything").await;
      assert!(matches!(next_msg(&mut ws).await, Message::Ping(_)));
  }
  ```

  (`splice_through(addr, &mut ctl, n, bearer) -> (phone, data)` is a helper in `admission.rs` that dials a dialer, waits for `incoming`, and dials the data socket with the secret and bearer; `CLOSE_WAIT` is 2 s, as in `relay.rs` :670.)

  Unit tests in `admission.rs`: `check_data_ignores_staleness_but_not_revocation` (with a stale snapshot `check_data` is Ok for the room's token, 4411 for another valid token, and 4411 after `install` of a snapshot without it), `admit_orders_staleness_before_the_token` (no snapshot → 4412 for any bearer; stale + unknown → 4412), `bearer_parsing` (`"Bearer x"`, `"bearer x"` accepted; `"Basic x"`, `"Bearer"`, empty → 4411), `debug_never_prints_hashes` (`format!("{t:?}")` holds no 64-hex run).

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay --test admission`
Expected: FAIL (`Admission` not found).

- [ ] **Step 3: Implement.** Move `AllowList` and `parse_rooms` to `admission.rs` (no behaviour change). `Tokens::admit`:

  ```rust
  pub fn admit(&self, authorization: Option<&str>) -> Result<Pass, Refused> {
      let now = self.now();
      let l = self.0.snap.read().unwrap_or_else(|e| e.into_inner());
      // A future fetch time, or one whose age overflows, counts as no fetch (decision 2).
      let fresh = l.fetched_at.is_some_and(|at| at <= now && now.checked_sub(at).is_some_and(|age| age <= self.0.fail_open));
      if !fresh {
          return Err(Refused { code: CLOSE_ADMISSION, reason: "admission unavailable" });
      }
      const BAD: Refused = Refused { code: CLOSE_TOKEN, reason: "token invalid, expired or revoked" };
      let bearer = authorization
          .and_then(|v| v.split_once(' '))
          .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
          .map(|(_, t)| t.trim())
          .filter(|t| dat_org::token::org_of(t).is_some())
          .ok_or(BAD)?;
      let e = l.by_hash.get(&dat_org::token::hash(bearer)).ok_or(BAD)?;
      if e.expires_at.is_some_and(|x| x <= now) {
          return Err(BAD);
      }
      Ok(Pass { hash: e.hash.clone(), id: e.id.clone(), org: e.org.clone(), quotas: e.quotas.clone(), expires_at: e.expires_at })
  }
  pub fn check_data(&self, authorization: Option<&str>, pass: &Pass) -> Result<(), Refused> {
      const BAD: Refused = Refused { code: CLOSE_TOKEN, reason: "token invalid, expired or revoked" };
      let bearer = bearer_of(authorization).ok_or(BAD)?; // the same parsing as `admit`
      (dat_org::token::hash(bearer) == pass.hash && self.valid(pass)).then_some(()).ok_or(BAD)
  }
  pub fn valid(&self, p: &Pass) -> bool {
      let l = self.0.snap.read().unwrap_or_else(|e| e.into_inner());
      l.by_hash.contains_key(&p.hash) && p.expires_at.is_none_or(|x| x > self.now())
  }
  ```

  `State::dropped`:

  ```rust
  async fn dropped(&self, room: &str, pass: Option<&Pass>) -> u16 {
      match (&self.limits.admission, pass) {
          (Admission::Rooms(list), _) => {
              let mut rx = list.subscribe();
              loop {
                  if !list.allows(room) { return CLOSE_FORBIDDEN; }
                  if rx.changed().await.is_err() { return std::future::pending().await; }
              }
          }
          (Admission::Tokens(t), Some(p)) => {
              let mut rx = t.subscribe();
              loop {
                  if !t.valid(p) { return CLOSE_TOKEN; }
                  if rx.changed().await.is_err() { return std::future::pending().await; }
              }
          }
          _ => std::future::pending().await,
      }
  }
  ```

  `main.rs` builds `Admission::Rooms(list)` or `Admission::Open` where it built `allow` (:76-82); the SIGHUP reload is unchanged. Update the module doc (:14-16) for the three modes.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay && CARGO_HOME=/tmp/ch cargo test -p dat-remote room:: && CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector`
Expected: PASS (all R0 allow-list tests included).

- [ ] **Step 5: Clippy diff, then commit** `feat(relay): Admission with token-owned rooms, 4411 and 4412`.

---

### Task 2: the snapshot fetch, `admission.json`, and the hosted flags

**Files:**
- Create: `crates/relay/src/hosted.rs`
- Modify: `crates/relay/src/lib.rs` (`pub mod hosted; pub use hosted::{run_tokens, TokensConfig};`), `crates/relay/src/main.rs`, `crates/relay/tests/admission.rs`

**Interfaces:**
- Consumes: Task 1's `Tokens`; R3a's `TestOrg` (`url`, `relay_key`, `clock`, `mint_machine`, `revoke`, `stop`, `restart`).
- Produces:

  ```rust
  pub struct TokensConfig {
      /// `<org>/v1/relay/admission` (decision 14).
      pub admission_url: String,
      /// The relay service key (the file's content, trimmed).
      pub key: String,
      /// `<state dir>/admission.json`.
      pub state_file: std::path::PathBuf,
      /// 60 s (tests: 100 ms).
      pub every: std::time::Duration,
  }
  impl TokensConfig {
      pub fn check(&self) -> anyhow::Result<()>;
      pub fn usage_url(&self) -> String;
  }
  /// admission.json (decision 12).
  #[derive(Debug, Default, Serialize, Deserialize)]
  pub struct StateFile {
      pub relay_id: String,
      pub fetched_at: Option<i64>,
      pub snapshot: Option<dat_org::wire::Snapshot>,
      #[serde(default)] pub usage: Option<dat_org::wire::UsageReport>,   // today's counters (Task 5)
      #[serde(default)] pub unsent: Vec<dat_org::wire::UsageReport>,     // Task 5
  }
  /// Reads the file into `tokens` (a missing file is fine; a broken one is set aside).
  pub fn load_state(tokens: &Tokens, path: &std::path::Path) -> anyhow::Result<()>;
  /// Writes it atomically, 0600.
  pub fn save_state(tokens: &Tokens, path: &std::path::Path) -> anyhow::Result<()>;
  /// Runs two independent loops forever (decision 17): fetch → install → save every `every`; and (Task 5) post usage →
  /// save every `every`. Both are futures joined **inside** this future (`tokio::join!`), never `tokio::spawn`ed, so
  /// dropping or aborting `run_tokens` stops both. It never loads the file: the caller ran `load_state` once before
  /// (decision 12).
  pub async fn run_tokens(tokens: Tokens, cfg: TokensConfig);
  ```

  Flags (`main.rs`):

  ```text
  --admission-url <URL>        hosted mode (decision 14)
  --admission-key-file <PATH>  the relay service key (dat-org admin relay-key)
  --state-dir <DIR>            where admission.json lives (created 0700)
  ```

  `main` loads the state once (`load_state`) **before** binding the listeners, then runs `dat_relay::run(listeners, limits)` and `run_tokens(tokens, cfg)` together (`tokio::select!`; either ending ends the process). It logs `hosted relay: admission from <url>` (the URL only, never the key).

- [ ] **Step 1: Write the failing tests** (in `tests/admission.rs`, now using `dat_org::testing::TestOrg`):

  ```rust
  /// A Tokens relay fed by `o` every 100 ms; the third value is the fetch-and-report task.
  async fn hosted_by(o: &TestOrg, state: &std::path::Path) -> (std::net::SocketAddr, Tokens, tokio::task::JoinHandle<()>) {
      let t = Tokens::with_timing(o.clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
      let cfg = TokensConfig { admission_url: format!("{}{}", o.url, dat_org::wire::ADMISSION_PATH), key: o.relay_key.clone(),
                               state_file: state.join("relay-state/admission.json"), every: Duration::from_millis(100) };
      dat_relay::hosted::load_state(&t, &cfg.state_file).unwrap(); // once, as main does
      let j = tokio::spawn(run_tokens(t.clone(), cfg));
      wait_until(|| t.loaded().is_some()).await;
      (hosted(t.clone()).await, t, j)
  }

  #[tokio::test]
  async fn a_revoked_token_loses_its_room_at_the_next_fetch() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (addr, _t, _j) = hosted_by(&o, d.path()).await;
      let mut ctl = owner_with(addr, 1, &m.token).await;
      next_msg(&mut ctl).await;
      o.revoke(&m.id, false);
      assert_eq!(closed_in(&mut ctl, Duration::from_secs(3)).await, Some(4411));
  }

  #[tokio::test]
  async fn the_snapshot_is_persisted_0600_with_hashes_only() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      hosted_by(&o, d.path()).await;
      let p = d.path().join("relay-state/admission.json"); // the directory is created 0700 by save_state
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
      assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
      let text = std::fs::read_to_string(&p).unwrap();
      assert!(text.contains(&dat_org::token::hash(&m.token)) && !text.contains(&m.token));
      let f: dat_relay::hosted::StateFile = serde_json::from_str(&text).unwrap();
      assert_eq!(f.fetched_at, Some(o.clock.now()));
  }

  #[tokio::test]
  async fn a_restart_during_a_short_outage_admits_from_the_persisted_snapshot() {
      let mut o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (_, _, j) = hosted_by(&o, d.path()).await;
      j.abort();
      o.stop().await;
      o.clock.advance(120);
      // A new relay process: only the file.
      let t = Tokens::with_timing(o.clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
      dat_relay::hosted::load_state(&t, &d.path().join("relay-state/admission.json")).unwrap();
      let addr = hosted(t).await;
      let mut ctl = owner_with(addr, 1, &m.token).await;
      assert!(matches!(next_msg(&mut ctl).await, Message::Ping(_)));
  }

  #[tokio::test]
  async fn an_unreachable_org_service_keeps_admitting_for_ten_minutes_then_4412() {
      let mut o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (addr, t, _j) = hosted_by(&o, d.path()).await;
      let mut open = owner_with(addr, 1, &m.token).await;
      next_msg(&mut open).await;
      o.stop().await;
      o.clock.advance(601);
      let mut late = owner_with(addr, 2, &m.token).await;
      assert_eq!(closed(&mut late).await, Some(4412));
      // During the outage the open room still splices (decision 1).
      let (mut phone, mut data) = splice_through(addr, &mut open, 1, &m.token).await;
      phone.send(Message::Binary(vec![9].into())).await.unwrap();
      assert_eq!(next_data(&mut data).await, Message::Binary(vec![9].into()));
      o.restart().await;
      wait_until(|| t.loaded().is_some_and(|(_, at)| at == o.clock.now())).await;
      let mut back = owner_with(addr, 2, &m.token).await;
      assert!(matches!(next_msg(&mut back).await, Message::Ping(_)), "fresh again");
      let _phone = dial(addr, &format!("/v1/dial/{}", room(1))).await;
      incoming(&mut open).await; // the room opened before the outage never closed
  }

  #[tokio::test]
  async fn a_stalled_usage_route_does_not_delay_revocation() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      o.set_usage_delay(Duration::from_secs(30)); // every usage post hangs until the client's timeout
      let d = tempfile::tempdir().unwrap();
      let (addr, _t, _j) = hosted_by(&o, d.path()).await;
      let mut ctl = owner_with(addr, 1, &m.token).await;
      next_msg(&mut ctl).await;
      o.revoke(&m.id, false);
      assert_eq!(closed_in(&mut ctl, Duration::from_secs(3)).await, Some(4411));
  }

  #[tokio::test]
  async fn a_redirect_is_never_followed_with_the_key() {
      // A loopback server answering every request `307 Location: http://127.0.0.1:<second port>/…`; the second
      // server records whether any request reached it. After three fetch rounds it saw none, and `loaded()` is None.
      let (first, second_hits) = redirecting_server().await;
      let t = Tokens::new(dat_relay::system_clock());
      let d = tempfile::tempdir().unwrap();
      let cfg = TokensConfig { admission_url: format!("http://{first}/v1/relay/admission"), key: "k".into(),
                               state_file: d.path().join("admission.json"), every: Duration::from_millis(50) };
      let j = tokio::spawn(run_tokens(t.clone(), cfg));
      tokio::time::sleep(Duration::from_millis(300)).await;
      j.abort();
      assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
      assert!(t.loaded().is_none());
  }

  #[test]
  fn admission_urls_must_be_https_or_loopback() {
      let c = |u: &str| TokensConfig { admission_url: u.into(), key: "k".into(), state_file: "/x".into(), every: Duration::from_secs(60) };
      assert!(c("https://org.example/v1/relay/admission").check().is_ok());
      assert!(c("http://127.0.0.1:8788/v1/relay/admission").check().is_ok());
      assert_eq!(c("http://127.0.0.1:8788/v1/relay/admission").usage_url(), "http://127.0.0.1:8788/v1/relay/usage");
      for bad in ["http://org.example/v1/relay/admission", "http://127.0.0.1.evil/v1/relay/admission", "https://org.example/v1/admission"] {
          assert!(c(bad).check().is_err(), "{bad}");
      }
  }

  #[tokio::test]
  async fn a_fetched_snapshot_with_a_zero_quota_drops_only_that_token() {
      // The org service serves an entry with room_rate = 0 (written into org.db directly; the service's own
      // validation, R3a decision 23, would refuse it through `admin quotas`): after the fetch that token gets 4411,
      // another org's token still registers, and admission.json holds only the valid entry.
      let o = TestOrg::start().await;
      let good = o.mint_machine("desk", None);
      let other = o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now())).unwrap();
      let bad = { let boss = o.db.tx_now(|tx| dat_org::rules::authenticate(tx, &other.token, o.clock.now())).unwrap();
                  o.db.tx_now(|tx| dat_org::rules::mint(tx, &boss, &dat_org::wire::MintRequest { handle: "machine-x".into(),
                      kind: dat_org::wire::Kind::Machine, admin: false, expires_at: None }, o.clock.now())).unwrap() };
      o.db.tx_now(|tx| Ok(tx.execute("UPDATE orgs SET quotas = json_set(quotas, '$.room_rate', 0) WHERE id = ?1", [&other.org_id])?)).unwrap();
      let d = tempfile::tempdir().unwrap();
      let (addr, _t, _j) = hosted_by(&o, d.path()).await;
      let mut refused = owner_with(addr, 1, &bad.token).await;
      assert_eq!(closed(&mut refused).await, Some(4411));
      let mut ok = owner_with(addr, 2, &good.token).await;
      assert!(matches!(next_msg(&mut ok).await, Message::Ping(_)));
      let text = std::fs::read_to_string(d.path().join("relay-state/admission.json")).unwrap();
      assert!(!text.contains(&dat_org::token::hash(&bad.token)), "the dropped entry isn't persisted");
  }

  #[test]
  fn a_persisted_snapshot_with_a_zero_quota_is_filtered_on_load() {
      // admission.json written by hand with two entries, one with room_burst = 0: after load_state, loaded() holds
      // only the valid one, and admit() of the other's token is 4411.
      let d = tempfile::tempdir().unwrap();
      let p = d.path().join("admission.json");
      let clock = TestClock::new(T0);
      let mut bad = entry(2, "o1", None);
      bad.quotas.room_burst = 0;
      let f = dat_relay::hosted::StateFile { relay_id: "r".into(), fetched_at: Some(T0), snapshot: Some(snap(vec![entry(1, "o1", None), bad])),
                                             usage: None, unsent: vec![] };
      std::fs::write(&p, serde_json::to_vec(&f).unwrap()).unwrap();
      let t = tokens(&clock);
      dat_relay::hosted::load_state(&t, &p).unwrap();
      assert_eq!(t.loaded().unwrap().0.tokens.len(), 1);
      assert_eq!(t.admit(Some(&format!("Bearer {}", tok(2)))).unwrap_err().code, 4411);
      assert!(t.admit(Some(&format!("Bearer {}", tok(1)))).is_ok());
  }

  #[test]
  fn a_broken_state_file_is_set_aside() {
      let d = tempfile::tempdir().unwrap();
      let p = d.path().join("admission.json");
      std::fs::write(&p, "{not json").unwrap();
      let t = Tokens::new(dat_relay::system_clock());
      dat_relay::hosted::load_state(&t, &p).unwrap();
      assert!(t.loaded().is_none());
      assert!(std::fs::read_dir(d.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("admission.json.broken-")));
  }
  ```

  (`wait_until(f)` polls `f` every 20 ms for up to 5 s and panics after. `redirecting_server()` is two `TcpListener`s on `127.0.0.1:0` answering raw HTTP/1.1: the first `307` to the second, the second `200 {}` while counting hits.) In `main.rs`, a unit test `hosted_flags_exclude_the_allow_list` parses `["serve","--listen","x","--admission-url","…","--allow-room","…"]` with clap and checks the conflict error.

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay --test admission`
Expected: FAIL (`run_tokens` not found).

- [ ] **Step 3: Implement** `hosted.rs`: a `reqwest::Client` with a 10 s timeout, `.no_proxy()` and `.redirect(Policy::none())` (decision 16); GET with `bearer_auth(key)`; `200` → `Snapshot` → `tokens.install(s, tokens.now())`; anything else → keep the old snapshot, log on state change (decision 15). `save_state` writes `<file>.tmp` with `OpenOptionsExt::mode(0o600)`, `sync_all`, then `rename`. `save_state` creates the file's directory with mode 0700 when missing. `Tokens::new`/`with_timing` create a `Usage` with a fresh random `relay_id` (16 bytes, base64url), which `load_state` replaces with the persisted one when the file has it; so a relay that never loaded a file still posts under a non-empty id (Task 5 reads it through `Usage`; until then keep it in `StateFile`). Add `#[command(version)]` to `Cli`. Clap: `admission_url` with `requires_all = ["admission_key_file", "state_dir"]` and `conflicts_with_all = ["allow_room", "allow_rooms_file"]`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(relay): fetch and persist the admission snapshot`.

---

### Task 3: quotas: rooms per token and org, splices per room, dials per IP, per-token sockets

**Files:**
- Create: `crates/relay/src/quota.rs` (`DialRates`; `Rate` and `Bucket` come in Task 4)
- Modify: `crates/relay/src/lib.rs` (`Room` gains `spliced`; `State` gains `tokens_open`, `dials`; `Guard::Token`; `control`'s admitted block :526-550; `phone`'s admit :638-661 and its splice arm :724-730), `crates/relay/tests/admission.rs`

**Interfaces:**
- Consumes: Task 1 (`Pass`, `Guard`, `Room.pass`).
- Produces:

  ```rust
  // quota.rs
  /// Dials per (room, ip_key): a 60 s window of dial instants and the number waiting (decision 7).
  #[derive(Default)]
  pub(crate) struct DialRates { by: HashMap<(String, IpAddr), Window> }
  impl DialRates {
      /// Ok(a guard that frees the pending slot on drop) or Err(()) → 4429.
      pub(crate) fn admit(this: &Arc<Mutex<DialRates>>, room: &str, ip: IpAddr, q: &RelayQuotas, now: tokio::time::Instant) -> Result<DialGuard, ()>;
  }
  pub(crate) struct DialGuard { /* removes the pending count; drops empty windows */ }

  // lib.rs
  enum Guard { Ip(IpGuard), Token(TokenGuard) }
  struct TokenGuard { state: Arc<State>, id: String }
  impl State {
      /// A socket slot for token `id`, under decision 8's cap.
      fn token_slot(self: &Arc<Self>, id: &str, cap: usize) -> Option<TokenGuard>;
  }
  ```

  Behaviour:
  - `control` (`Tokens` mode, `pass` set): inside the `rooms` lock, before inserting, count the **other** rooms whose `pass.id == pass.id` and whose `pass.org == pass.org`: `≥ rooms_per_token` → close 4402 `quota: rooms per token`; `≥ rooms_per_org` → 4402 `quota: rooms per org` (decision 3: the room's own old entry isn't counted).
  - `connection`: for an admitted owner (`Control`/`Data` with a `Pass`), `state.token_slot(&pass.id, cap)` replaces the IP slot (`pre_slot` is dropped after the token slot is taken; behind a proxy no IP slot is taken). Over the cap → 4429.
  - `phone` (room has a `pass`): refuse 4429 when `r.reserved.load() ≥ splices_per_room` (decision 6) or `DialRates::admit` refuses; the dialer's `ip_key` is passed in from `connection`. Admission (inside the `rooms` lock) creates a `SpliceSlot` that increments `r.reserved` (an `Arc<AtomicUsize>` shared with the room and carried over on a takeover) and decrements the same counter on drop; the dialer task holds it until it ends, on every path. The `DialGuard` is held while waiting.

- [ ] **Step 1: Write the failing tests** (in `tests/admission.rs`, with a `quotas(f: impl FnOnce(&mut RelayQuotas))` helper that builds `entry` with modified quotas):

  - `a_third_room_of_one_token_is_4402_but_a_takeover_is_not`: token 1 with defaults registers rooms 1 and 2; room 3 → 4402 with reason `quota: rooms per token`; a second control socket for room 1 (takeover) registers and the first gets 4409.
  - `rooms_per_org_counts_every_token_of_the_org`: `rooms_per_org = 2`, tokens 1 and 2 in org `o1`, token 3 in `o2`: rooms 1 (t1), 2 (t2) register; room 3 (t1) → 4402 `quota: rooms per org`; room 4 (t3) registers.
  - `splices_per_room_count_pending_and_spliced`: `splices_per_room = 2`: two dialers spliced; a third dialer → 4429; after one pair closes a new dialer is offered to the owner.
  - `a_dialer_between_handoff_and_splice_is_still_counted`: `splices_per_room = 1`: dialer A is offered; the owner dials A's data socket (the pending entry is gone, the handoff is in flight) and, before A's first message passes, dialer B dials → 4429. Repeat 20 times (the interleaving test for decision 6).
  - `dials_per_ip_are_rate_limited_per_room`: `dials_per_ip_per_min = 3`, `pending_per_ip = 2`, relay with `trust_forwarded: true`: three dials from `X-Forwarded-For: 198.51.100.7` that the owner never answers (each times out on its own), then a fourth from the same IP → 4429; a dial from `198.51.100.8` → offered; separately, two waiting dialers from one IP and a third → 4429.
  - `six_connectors_behind_one_ip_get_no_per_ip_refusals` (spec §12 integration): `max_per_ip: 4`, `trust_forwarded: true`, six machine tokens in one org (defaults), six control sockets all from `X-Forwarded-For: 203.0.113.5`: all six register (ping), and each takes two dialers' data sockets; a seventh **dialer-only** socket set from that IP beyond 4 open dialers → 4429 (dialers still count per IP).
  - `a_token_over_its_socket_cap_is_4429`: `rooms_per_token = 1`, `splices_per_room = 1`, `max_pending = 1` → cap 3: the control socket and two data sockets are admitted; a fourth owner socket of that token → 4429.

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay --test admission quota`
Expected: FAIL (the third room registers).

- [ ] **Step 3: Implement** as above. Unit tests in `quota.rs` with `tokio::time::pause()`: `the_window_slides` (3 dials allowed, the 4th refused, after advancing 60 s allowed again) and `pending_is_freed_on_drop`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(relay): per-token and per-org room quotas, splice and dial limits`.

---

### Task 4: the per-room token bucket, and `--room-rate` / `--room-bytes-per-day` for self-hosted relays

**Files:**
- Modify: `crates/relay/src/quota.rs` (`Rate`, `Bucket`, `Charge`, `parse_size`), `crates/relay/src/lib.rs` (`Room.bucket`; `State.day_bytes`; `pump` :820-840 takes a `&Charge`; `End::Quota`; `verdict` :853-865; `splice`'s log line :725-729), `crates/relay/src/main.rs` (two flags), `crates/relay/tests/relay.rs`, `crates/relay/tests/admission.rs`

**Interfaces:**
- Produces:

  ```rust
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub struct Rate { pub per_sec: u64, pub burst: u64 }
  /// `512K`, `8M`, `1G`, or plain bytes; binary units.
  pub fn parse_size(s: &str) -> anyhow::Result<u64>;
  /// A token bucket shared by every pair of a room (decision 9).
  pub struct Bucket { /* rate, burst, Mutex<(f64 tokens, tokio::time::Instant)> */ }
  impl Bucket {
      /// Starts full; `None` when `per_sec` or `burst` is 0 (decision 9). Positive values are used as given.
      pub fn new(r: Rate) -> Option<Bucket>;
      /// Waits until `n` bytes may pass.
      pub async fn take(&self, n: usize);
  }
  /// What one pair's bytes are charged to.
  pub(crate) struct Charge {
      pub bucket: Option<Arc<Bucket>>,
      /// Hosted (Task 5): usage counters of (token id, room prefix).
      pub usage: Option<UsageKey>,
      /// Self-hosted: the room's daily cap.
      pub daily: Option<Daily>,
      pub to_owner: AtomicU64,
      pub from_owner: AtomicU64,
  }
  impl Charge {
      /// Waits for the bucket, counts the bytes, Err(()) once the daily cap is reached.
      pub(crate) async fn take(&self, n: usize, to_owner: bool) -> Result<(), ()>;
  }
  ```

  The pump becomes `pump(rx, tx, act, charge, to_owner)`: for a `Binary` message it calls `charge.take(len, to_owner).await` **before** `send_on`; `Err` returns `End::Quota`. `End::Quota` is **not** put through `verdict` (which is source/destination and is reversed for the owner-to-dialer pump, `lib.rs:933-937`): each `select!` arm maps it to the pair-oriented `(to_a: frame(CLOSE_BUSY, "busy"), to_b: frame(CLOSE_QUOTA, "quota: room bytes per day"), "room bytes per day")` whichever direction hit the cap (grill r1 codex M1). `a` (the dialer) → `b` (the owner) is `to_owner = true`. The early messages (`splice`'s `early` loop, :895-903) go through `charge.take(len, true)` too, raced against `stop` as now (decision 9). The bucket comes from the pass's `room_rate`/`room_burst` in `Tokens` mode, else from `Limits::room_rate`; it is created once per room registration and kept across a takeover. `phone` refuses a new dialer with 4429 while the room's day bytes are at the cap. Flags:

  ```text
  --room-rate <SIZE>             per-room rate in bytes/s (burst 8×); self-hosted only
  --room-bytes-per-day <SIZE>    per-room bytes per UTC day; self-hosted only
  ```

  Both conflict with `--admission-url` (the snapshot's quotas apply there).

- [ ] **Step 1: Write the failing tests.**
  - `quota.rs` (`#[tokio::test(start_paused = true)]`): `a_zero_rate_or_burst_gives_no_bucket` (`Bucket::new` of `Rate { per_sec: 0, .. }` or `burst: 0` is `None`; `parse_size("0")` for `--room-rate` is refused by the flag); `a_full_bucket_passes_the_burst_then_paces` (`Rate { per_sec: 1000, burst: 4000 }`: `take(4000)` returns at once; `take(2000)` returns after ≥ 2 s virtual time); `a_message_larger_than_the_burst_is_charged_in_full` (`take(10_000)` on a full 4000 bucket returns at once, and the next `take(1000)` returns after ≥ 7 s virtual time); `sizes_parse` (`"8M"` → 8 MiB, `"512K"`, `"1G"`, `"123"`, and `"8MB"`, `"-1"`, `""` refused).
  - `tests/relay.rs`: `a_room_rate_slows_the_faster_leg` — `room_rate: Some(Rate { per_sec: 32 << 10, burst: 32 << 10 })`: a dialer sends five 32 KiB binary messages; the owner receives all five in order, and the last arrives no sooner than 3.5 s after the first was sent (four refills of 1 s each, with margin); nothing is refused.
  - `tests/relay.rs`: `the_daily_cap_closes_pairs_and_refuses_dialers_until_midnight` — `room_bytes_per_day: Some(100_000)`: two 64 KiB messages **from the dialer** → the pair closes, dialer 4429, owner data socket 4402; a new dialer → 4429; the control socket is still pinged. The same again with the two messages sent **by the owner**: still dialer 4429 and owner 4402 (orientation).
  - `tests/relay.rs`: `oversized_messages_keep_the_sustained_rate` — `Rate { per_sec: 8 << 10, burst: 8 << 10 }`: the dialer sends four 32 KiB messages; the owner receives all four no sooner than 11 s after the first was sent ((4 × 32 KiB − 8 KiB) / 8 KiB/s = 15 s of debt, with margin).
  - `tests/relay.rs`: `early_messages_are_charged` — `room_bytes_per_day: Some(10_000)`: a dialer sends four 4 KiB messages before the owner's data socket arrives (the early buffer allows 16 KiB); once spliced the pair closes at the cap (dialer 4429, owner 4402), and the "pair closed" line counts the early bytes.
  - `tests/relay.rs`: `the_pair_closed_line_names_the_bytes` — unit test of the formatter `closed_line(why, to_owner, from_owner)` → `"pair closed: closed, 3 B to owner, 5 B from owner"`.
  - `tests/admission.rs`: `the_token_quota_sets_the_room_rate` — a token with `room_rate = 32 KiB, room_burst = 32 KiB`: the same pacing as above through a `Tokens` relay.

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay rate`
Expected: FAIL (`Rate` not found).

- [ ] **Step 3: Implement.** `Bucket::take` (decision 9: wait for `min(n, burst)`, charge all of `n`; `Bucket::new(r) -> Option<Bucket>` keeps any positive `per_sec` and `burst` exactly as configured, so the small bursts in the tests above hold, and returns `None` for a zero, so there is never a division by zero; grill r2 codex N1):

  ```rust
  pub async fn take(&self, n: usize) {
      let (n, need) = (n as f64, (n as f64).min(self.burst));
      loop {
          let wait = {
              let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
              let now = tokio::time::Instant::now();
              s.0 = (s.0 + now.duration_since(s.1).as_secs_f64() * self.rate).min(self.burst);
              s.1 = now;
              if s.0 >= need { s.0 -= n; return; } // may go negative: the debt is paid by later waits
              Duration::from_secs_f64((need - s.0) / self.rate)
          };
          tokio::time::sleep(wait).await;
      }
  }
  ```

  The daily counter is `State.day_bytes: Mutex<HashMap<String /*room*/, (String /*day*/, u64)>>`, pruned of older days on every rollover (decision 19), keyed by the UTC day from `Limits`' clock (`system_clock()` unless a test sets one: add `pub clock: Clock` to `Limits`, default `system_clock()`).

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(relay): per-room token bucket and self-hosted rate and daily caps`.

---

### Task 5: usage counters, persisted per UTC day and posted every 60 s

**Files:**
- Create: `crates/relay/src/usage.rs`
- Modify: `crates/relay/src/admission.rs` (`Tokens` owns a `Usage`), `crates/relay/src/hosted.rs` (posting; `StateFile.usage`/`unsent`), `crates/relay/src/lib.rs` (`Charge.usage` set in `Tokens` mode; one `splices` count per splice), `crates/relay/tests/admission.rs`

**Interfaces:**
- Produces:

  ```rust
  // usage.rs
  #[derive(Clone)]
  pub struct Usage(Arc<Mutex<Days>>);
  impl Usage {
      pub fn new(relay_id: String) -> Usage;
      pub fn relay_id(&self) -> String;
      /// Adds to (token, prefix)'s counters for `day`; a new day moves the old day's counters to `unsent` first.
      pub fn add(&self, day: &str, token_id: &str, room_prefix: &str, bytes_in: u64, bytes_out: u64, splices: u64);
      /// The reports to post now: every unsent day, then today's cumulative counters (rolled over to `day` first).
      pub fn reports(&self, day: &str) -> Vec<dat_org::wire::UsageReport>;
      /// A report was stored by the service: an unsent day is dropped; today's stays.
      pub fn sent(&self, r: &dat_org::wire::UsageReport);
      /// For admission.json, and back.
      pub fn to_state(&self) -> (String, Option<dat_org::wire::UsageReport>, Vec<dat_org::wire::UsageReport>);
      pub fn restore(&self, relay_id: String, today: Option<dat_org::wire::UsageReport>, unsent: Vec<dat_org::wire::UsageReport>);
  }
  pub(crate) struct UsageKey { pub usage: Usage, pub clock: Clock, pub token_id: String, pub room_prefix: String }
  ```

  `run_tokens`' reporting loop (independent of the fetch loop, decision 17): for each of `usage.reports(today)`, its counters in batches of at most `batch` (1 000; halved after a `413`) as `POST <usage_url>` with the key; when **every** batch of a report answered `200`, `usage.sent(&r)`; other answers per decision 13; then `save_state`. `Charge::take` calls `usage.add(day, …)` with `bytes_in` for `to_owner` and `bytes_out` otherwise; `phone`'s splice arm adds `splices: 1` when the pair starts. Only the first 6 characters of the room id ever leave the relay.

- [ ] **Step 1: Write the failing tests.**
  - `usage.rs` unit tests: `counters_are_cumulative_per_day_and_token_and_prefix`; `a_report_is_split_into_batches` (`batches(&report, 1000)` of a 2 500-counter report gives 1000/1000/500, and all of a day's batches must be stored before `sent` drops it); `a_day_change_moves_counters_to_unsent_until_sent` (add on day 1, add on day 2 → `reports(day2)` = [day1, day2]; `sent(day1)` → [day2]; `sent(day2)` → still [day2]); `state_round_trips`.
  - `tests/admission.rs` with `TestOrg`:

  ```rust
  #[tokio::test]
  async fn usage_reaches_the_service_once_and_two_rooms_of_a_token_are_summed() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (addr, t, _j) = hosted_by(&o, d.path()).await;
      for n in [1u8, 2] {
          let mut ctl = owner_with(addr, n, &m.token).await;
          next_msg(&mut ctl).await;
          let (mut phone, mut data) = splice_through(addr, &mut ctl, n, &m.token).await;
          phone.send(Message::Binary(vec![0; 1000].into())).await.unwrap();
          next_data(&mut data).await;
          data.send(Message::Binary(vec![0; 10].into())).await.unwrap();
          next_data(&mut phone).await;
      }
      let day = dat_org::day::utc_day(o.clock.now());
      // Several rounds post the same cumulative counters: stored once (max), the two rooms summed.
      wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 2000) }).await;
      tokio::time::sleep(Duration::from_millis(350)).await; // ≥ 3 more rounds
      let r = usage_of(&o, &day).await.unwrap();
      assert_eq!((r.bytes_in, r.bytes_out, r.splices), (2000, 20, 2));
      assert_eq!(t.usage().reports(&day).len(), 1, "nothing unsent");
  }

  #[tokio::test]
  async fn a_lost_post_is_covered_by_the_next_cumulative_one() {
      let mut o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (addr, _t, _j) = hosted_by(&o, d.path()).await;
      o.stop().await;                          // posts fail from here on
      let mut ctl = owner_with(addr, 1, &m.token).await;
      next_msg(&mut ctl).await;
      let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &m.token).await;
      phone.send(Message::Binary(vec![0; 500].into())).await.unwrap();
      next_data(&mut data).await;
      tokio::time::sleep(Duration::from_millis(300)).await;
      o.restart().await;
      let day = dat_org::day::utc_day(o.clock.now());
      wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 500) }).await;
  }

  #[tokio::test]
  async fn many_rooms_are_reported_in_batches() {
      // 1 500 (token, prefix) counters in one day (`t.usage().add(day, &m.id, &format!("P{i:05}"), 1, 1, 1)` for
      // i in 0..1500, the prefixes stand in for rooms); the service ends with `splices == 1500` for the token and day.
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (_addr, t, _j) = hosted_by(&o, d.path()).await;
      let day = dat_org::day::utc_day(o.clock.now());
      for i in 0..1500 { t.usage().add(&day, &m.id, &format!("P{i:05}"), 1, 1, 1); }
      wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.splices == 1500) }).await;
  }

  #[tokio::test]
  async fn the_day_rollover_posts_yesterday_then_today() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let (addr, _t, _j) = hosted_by(&o, d.path()).await;
      let mut ctl = owner_with(addr, 1, &m.token).await;
      next_msg(&mut ctl).await;
      let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &m.token).await;
      phone.send(Message::Binary(vec![0; 100].into())).await.unwrap();
      next_data(&mut data).await;
      let day1 = dat_org::day::utc_day(o.clock.now());
      o.clock.advance(86_400);
      phone.send(Message::Binary(vec![0; 7].into())).await.unwrap();
      next_data(&mut data).await;
      let day2 = dat_org::day::utc_day(o.clock.now());
      wait_until_async(|| async { usage_of(&o, &day2).await.is_some_and(|r| r.bytes_in == 7) }).await;
      assert_eq!(usage_of(&o, &day1).await.unwrap().bytes_in, 100);
  }

  #[tokio::test]
  async fn a_restart_continues_the_days_counters() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let d = tempfile::tempdir().unwrap();
      let day = dat_org::day::utc_day(o.clock.now());
      let (addr, _t, j) = hosted_by(&o, d.path()).await;
      let mut ctl = owner_with(addr, 1, &m.token).await;
      next_msg(&mut ctl).await;
      let (mut phone, mut data) = splice_through(addr, &mut ctl, 1, &m.token).await;
      phone.send(Message::Binary(vec![0; 500].into())).await.unwrap();
      next_data(&mut data).await;
      wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 500) }).await;
      // The post can land before the save that follows it: wait for the file itself (grill r1 I4).
      let file = d.path().join("relay-state/admission.json");
      wait_until(|| std::fs::read(&file).ok()
          .and_then(|b| serde_json::from_slice::<dat_relay::hosted::StateFile>(&b).ok())
          .is_some_and(|f| f.usage.is_some_and(|u| u.counters.first().is_some_and(|c| c.bytes_in == 500)))).await;
      j.abort(); // the old relay's reporting stops; its file has today's counters
      let (addr2, _t2, _j2) = hosted_by(&o, d.path()).await; // load_state restores relay_id and counters
      // The same room (same prefix): without the restored counters the new relay would post 50, which the
      // service's max would hide behind 500.
      let mut ctl2 = owner_with(addr2, 1, &m.token).await;
      next_msg(&mut ctl2).await;
      let (mut phone2, mut data2) = splice_through(addr2, &mut ctl2, 1, &m.token).await;
      phone2.send(Message::Binary(vec![0; 50].into())).await.unwrap();
      next_data(&mut data2).await;
      // 550: the restored 500 plus 50 under the same relay id (the old relay's last post said 500).
      wait_until_async(|| async { usage_of(&o, &day).await.is_some_and(|r| r.bytes_in == 550) }).await;
  }
  ```

  (`usage_of(&o, day)` calls `GET /v1/usage?from=day&to=day` with the admin token and returns the first row; `wait_until_async` is `wait_until` for an async predicate.)

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay usage`
Expected: FAIL (`Usage` has no `add`).

- [ ] **Step 3: Implement** `usage.rs` and the posting.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-relay`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(relay): usage counters per token and day, posted to the org service`.

---

### Task 6: `docs/relay.md` and the final check

**Files:**
- Modify: `docs/relay.md` (the flags table :32-42; a new section "Hosted mode (token admission)" after "Worker connectors" :98-100; the close codes; the "pair closed" line in the logging paragraph :69-71)

- [ ] **Step 1:** Write the docs:
  - flags table: `--admission-url`, `--admission-key-file`, `--state-dir`, `--room-rate`, `--room-bytes-per-day`, with decision 14's and 10's rules;
  - "Hosted mode": owners need a `relay` machine token (`Authorization: Bearer`, sent by `dat worker connector` from `relay.json`), dialers none; the 60 s snapshot, `admission.json` (0600, hashes only), the 10-minute window then 4412, local expiry, revocation within 60 s (and the outage bound, quoted from spec §7.4), the quotas table (§7.3) and which close code each gives, per-token socket counting, usage reporting (cumulative, per UTC day, room prefix only), one instance only;
  - close codes: 4402 `quota exceeded`, 4411 `token invalid, expired or revoked`, 4412 `admission unavailable`; 4401 is never the relay's;
  - self-hosted: `--room-rate`, `--room-bytes-per-day`, and the byte counts in "pair closed".
- [ ] **Step 2: Final check.**
  - `CARGO_HOME=/tmp/ch cargo test -p dat-relay`, `-p dat-remote`, `-p dat --bin dat worker::` pass; loop the admission tests 10 times: `for i in $(seq 10); do CARGO_HOME=/tmp/ch cargo test -p dat-relay --test admission -q || break; done`.
  - `CARGO_HOME=/tmp/ch cargo clippy -p dat-relay --all-targets -- -D warnings` is clean; the clippy diff against `/tmp/r3b-clippy-base.txt` shows no added lines.
  - `grep -n 'Binary(b)' crates/relay/src/*.rs`: no new code reads `b`'s bytes (only `len()`).
  - `grep -rn 'eprintln' crates/relay/src` — no line prints a token, hash, token id or the key.
  - Every row of the Spec coverage table maps to a test that exists; list the mapping in the PR body.
  - `pgrep -af 'dat-relay|dat-org'` shows nothing you started.
- [ ] **Step 3: Commit** `docs(relay): hosted token admission, quotas and usage`.

## Spec coverage (self-review)

| Spec item | Task / test |
|---|---|
| §7.4 `Limits::allow` → `Admission { Open, Rooms, Tokens }` | T1 (type), `the_allow_list_mode_and_the_open_mode_are_unchanged`, every R0 test |
| §7.4 `--admission-url`, `--admission-key-file` | T2 flags, `admission_urls_must_be_https_or_loopback`, `hosted_flags_exclude_the_allow_list` |
| §7.4 snapshot every 60 s; live `relay` tokens only | T2 `run_tokens` (60 s default), R3a T5 snapshot |
| §7.4 `admission.json`, 0600, hashes only, fetch time | T2 `the_snapshot_is_persisted_0600_with_hashes_only` |
| §7.4 restart during an outage | T2 `a_restart_during_a_short_outage_admits_from_the_persisted_snapshot` |
| §7.4 open rooms keep taking new pairs during an outage (grill r1 C1) | T1 `ten_minutes_after_the_last_fetch…` (full splice after the window), T2 `an_unreachable_org_service…`, `check_data_ignores_staleness…` |
| Future `fetched_at` never stretches the window | T1 `a_future_fetch_time_counts_as_no_fetch` |
| §7.3 per-room bucket never lifted by a malformed snapshot (decision 20) | T1 `a_snapshot_entry_with_a_zero_quota_is_dropped…`, T2 `a_fetched_snapshot_with_a_zero_quota_drops_only_that_token`, `a_persisted_snapshot_with_a_zero_quota_is_filtered_on_load` |
| Takeover only within the room owner's org; the rotated room survives the old token's revocation | T1 `another_orgs_token_cannot_take_a_room_over…` |
| Ruling: credential-bearing client follows no redirect, ignores env proxy | T2 `a_redirect_is_never_followed_with_the_key`, decision 16 |
| Revocation latency independent of usage posts | T2 `a_stalled_usage_route_does_not_delay_revocation` |
| §7.4 10 minutes then 4412; open rooms stay | T1 `ten_minutes_after_the_last_fetch…`, T2 `an_unreachable_org_service…` |
| §7.4 expiry enforced locally, also with a stale snapshot | T1 `an_expired_token_is_refused_and_closed_even_with_a_stale_snapshot` |
| §7.4 revocation within one fetch; rooms closed 4411 | T1 `a_snapshot_without_the_token_closes…`, T2 `a_revoked_token_loses_its_room_at_the_next_fetch` |
| §7.4 SHA-256 comparison, never stored | T1 `Tokens::admit`, T2 persisted file test |
| §7.4 one instance | decision 12 (relay id), docs (T6) |
| §7.4 usage posts: cumulative per relay and UTC day, max per key, room prefix only, persisted, batched | T5 `many_rooms_are_reported_in_batches`, `usage_reaches_the_service_once…`, `a_lost_post…`, `the_day_rollover…`, `a_restart_continues…` |
| §7.3 rooms per token 2 / per org 20 → 4402 | T3 `a_third_room_of_one_token…`, `rooms_per_org_counts…` |
| §7.3 spliced pairs per room 16 → 4429 | T3 `splices_per_room_count_pending_and_spliced`, `a_dialer_between_handoff_and_splice_is_still_counted` |
| §7.3 rate per room, token bucket, back-pressure, every byte charged | T4 `a_full_bucket…`, `a_message_larger_than_the_burst_is_charged_in_full`, `oversized_messages_keep_the_sustained_rate`, `early_messages_are_charged`, `the_token_quota_sets_the_room_rate` |
| §7.3 dials per room per IP 30/min, 4 pending → 4429 | T3 `dials_per_ip_are_rate_limited_per_room` |
| §7.3 byte volume recorded, not capped (hosted) | T5 (recorded); T4 (no cap in `Tokens` mode, decision 10) |
| §7.3 socket caps: per-IP for unauthenticated, per-token for owners | T3 `six_connectors_behind_one_ip…`, `a_token_over_its_socket_cap_is_4429` |
| §7.3 close codes 4402/4411/4412; 4401 never sent by the relay | T1 constants and tests; `grep 4401 crates/relay/src` finds nothing (T6) |
| §7.2 self-hosted `--room-rate`, `--room-bytes-per-day`, counters in the log | T4 `a_room_rate_slows_the_faster_leg`, `the_daily_cap…`, `the_pair_closed_line…` |
| §7.2 dialing needs no token | T1 `a_live_token_owns_a_room_and_a_dialer_needs_none` |
| §7.1 room-id flood bounded by the dial rate | T3 `dials_per_ip_are_rate_limited_per_room` |
| §12 Unit "relay Admission" (each item) | T1, T2, T3, T4 tests above |
| §12 Unit "usage reporting" (relay half) | T5 |
| §12 Integration "6 connectors behind one IP" | T3 `six_connectors_behind_one_ip_get_no_per_ip_refusals` |

## Execution order and parallelism

- Task 1 first (it changes `Limits` for every caller). Tasks 2 and 3 both edit `lib.rs`/`tests/admission.rs` and run in order 2 → 3; Task 4 after 3 (`pump` and `Room`); Task 5 after 2 and 4 (`hosted.rs`, `Charge`); Task 6 last.
- R3c's Task 1 (the connector's close codes) needs only this plan's Task 1 constants; R3c's end-to-end task needs Tasks 2 and 5.
