# Worker relay, Plan R3a: the org service `dat-org`

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A new crate `crates/org` (binary `dat-org`, MIT) that implements spec §7.5's contract for the token part:
- orgs created by the operator (`dat-org admin create-org`), each with its §7.3 relay quotas;
- handles and tokens: the `dat_org_<org>_<base32>` format, SHA-256 storage, kinds (`member`, `machine`) and scopes (`store`, `admin`, `relay`), minting (first token of a handle, `tokens/self`, machine tokens at any time), recovery, listing, plain and compromised revocation (with the cascade, the last-admin rule and the `reset-admins` hint), expiry, `last_used_at`;
- the audit log, the relay's admission snapshot and usage endpoints behind the relay service key, the admins' usage view;
- `dat-org serve` and `dat-org admin create-org|reset-admins|delete-org|quotas|list-orgs|relay-key`, and the retention job (usage 13 months, audit 1 year);
- a `testing` feature with an in-process `TestOrg` that R3b, R3c and R3d use in their tests.

**Architecture:**
- One crate, two layers. Without features it is a small library (`wire`, `token`, `day`, `clock`) that `dat-relay` and `dat` depend on with `default-features = false`; the `server` feature (default) adds axum + rusqlite (`db`, `rules`, `audit`, `marks`, `api`, `relay`, `admin`, `retention`) and the binary. This is `dat-remote`'s pattern (`crates/remote/Cargo.toml:6-8`, `server` feature).
- All rules live in `rules.rs` as functions over a `rusqlite::Transaction` and an explicit `now`, so every §7.5/§12 rule is a unit test without HTTP. `api.rs` only authenticates, maps JSON to those functions and their `Refusal`s to `{error: {code, message}}`.
- One SQLite file (WAL, `busy_timeout` 5 s) behind `Arc<Mutex<Connection>>`, used from `spawn_blocking`; the operator's `dat-org admin` opens the same file while `serve` runs.
- Time is injected (`Clock`), so expiry, retention and day boundaries are testable.

**Tech Stack:** Rust 2021, axum 0.8 (already in the lockfile through `crates/mcp-gateway`), tokio, rusqlite 0.37 (workspace, bundled), serde, sha2 0.11, data-encoding 2 (base32), getrandom 0.4, clap 4; reqwest 0.12 (workspace) in tests.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R3a covers:

| Section | Covers |
|---|---|
| §7.5 Service, Orgs | the crate, the binary, `admin create-org`, org deletion within 30 days (`admin delete-org`) |
| §7.5 Token record, Token format | the `tokens` table, `dat_org_<org id>_<base32 of 32 bytes>`, SHA-256 only |
| §7.5 Kinds and scopes | `member` (`store`, optionally `admin`), `machine` (`relay` only); no token holds `relay` and `store` |
| §7.5 Handles | the `handles` table, first-token rule, `tokens/self`, no scope changes, recovery (refused while live, audited, `recovered` list), machine handles any time |
| §7.5 Expiry, Rotation | optional `expires_at` with no default; an expired token fails exactly as a revoked one |
| §7.5 Revocation | plain (admin any, member own handle), `?compromised=true` cascade, already-revoked accepted, actions listed, marks hook, last admin, compromised leaving no admin, break glass |
| §7.5 API | every endpoint except the store's |
| §7.5 Quotas | the relay quotas per org (§7.3 defaults), served in the snapshot |
| §7.5 Data kept | usage 13 months, audit 1 year (the relay's own logs are R3d's deployment) |
| §7.4 Usage (service side) | max per `(relay_id, token_id, room_prefix, day)`; two rooms summed; duplicate and lost posts count once |
| §7.4 snapshot (service side) | `{issued_at, tokens: [{hash, id, org, quotas, expires_at}]}`, live `relay` tokens only |
| §12 Unit "org handles (§7.5)" | every bullet (Tasks 2-4) |
| §12 Unit "usage reporting" | the service half (Task 5); the relay half is R3b |

**Depends on:** nothing of R2. Uses only the workspace.

## Decisions

| # | Decision | Why |
|---|---|---|
| U1 | `crates/org` (binary `dat-org`) lives in this repo, `license = "MIT"` (the repo's `LICENSE`). | User decision (spec §15 Q5). |
| U2 | Hosted deployment is **out of R3**. R3d ships a bare-metal deploy script instead; nothing in any plan runs it against a real host. | User decision. |
| U3 | Quota defaults are spec §7.3's values, stored per org in the service (`orgs.quotas`), adjustable by the operator (`dat-org admin quotas`). | User decision. |
| 1 | Ids: an org id is `o` + 12 lowercase base32 chars, a token id `t` + 12 (60 random bits each); the secret part of a token is 32 random bytes as lowercase RFC 4648 base32 without padding (52 chars). So a token is `dat_org_o…_<52 chars>`, and neither id contains `_`. | The spec fixes the token's shape but not the ids'; `_` separates the parts, so ids must not contain it. Lowercase avoids case confusion when read aloud. |
| 2 | The hash is lowercase hex SHA-256 of the whole token string, used by the service (`tokens.hash`, unique) and the relay snapshot alike. | §7.5 "stores only its SHA-256"; §7.4 "compared by SHA-256". One definition for both. |
| 3 | Handles are `[a-z0-9-]`, 1-64 chars, starting with a letter or digit (spec B §7.1's publisher segment). `machine-` prefixes every machine handle and only those; `admin-reset-` is reserved for `reset-admins` and can't be minted by the API. | Handles become store publishers in spec B; the prefixes keep kinds and break-glass handles unforgeable. |
| 4 | `POST /v1/tokens` for a **member** handle that already exists is refused: `409 handle_live` (listing the live tokens) when it has a live token, else `409 handle_exists` "recover it with `dat org token recover --handle <h>`". A machine handle that exists as a member handle (or the reverse) is `400 invalid`. | §7.5: admins mint only the **first** token of a new member handle; a handle with no live token goes through recovery, which is audited and marks later releases. |
| 5 | "Live" = `revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now)`. Every rule (auth, the last-admin count, recovery, snapshot) uses this one SQL fragment (`rules::LIVE`). | §7.5 "an expired token fails exactly like a revoked one". |
| 6 | `expires_at` must be in the future when given (`400 invalid`). It is unix seconds on the wire; the CLI turns a date into the end of that UTC day (R3d). | No default expiry (§7.5); a past expiry is a typo. |
| 7 | Errors: `401 unauthorized` (no, malformed, unknown, revoked or expired token: one message, "token invalid, expired or revoked"), `403 forbidden` (scope or ownership), `404 not_found`, `409 handle_live`/`handle_exists`/`last_admin`, `400 invalid`. A `handle_live` body carries `live: [{id, created_by, last_used_at}]` next to `code` and `message`. | §7.5's error shape `{error: {code, message}}` with stable codes, as spec B §5.3 uses them; the live list is §7.5's "the refusal lists those tokens' ids, `created_by` and `last_used_at`". |
| 8 | `last_used_at` is written by API authentication when it is older than 60 s, and by `POST /v1/relay/usage` for a machine token whose stored counter grew. | One write per minute per token at most; a machine token never calls the API, and its use is relay bytes. |
| 9 | Audit event kinds (a closed list in `audit::Kind`, stored as text): `org.created`, `token.minted`, `token.self`, `token.revoked`, `token.revoked_compromised`, `handle.recovered`, `admins.reset`, `org.quotas`, and, **reserved for spec B** (never written in R3): `release.published`, `release.verified`, `release.unverified`, `release.yanked`, `release.purged`. `actor` is a token id or `operator`. | §7.5 "Token, recovery, publish, verify, yank and purge events"; spec B adds its writers without a schema change. |
| 10 | The verified-mark clearing of a compromised revoke is a seam: `marks::clear_set_by(tx, org, token_ids) -> Vec<Value>` returns an empty list in R3, and its result goes into the response's `cleared_marks` and the audit event's `detail.cleared_marks`. Plan B3 replaces its body. | Spec B owns marks; R3 must not build store tables, but the cascade's shape (and the "already-revoked token clears marks" path) is R3's. |
| 11 | `whoami` returns `{org_id, org_name, token_id, handle, kind, scopes, expires_at, quotas, used: {relay_bytes_today}}`: `quotas` are the org's relay quotas, and `used` is this token's relay bytes for the current UTC day (0 for a member). | §7.5 "quotas used"; spec B adds its store counts to `used`. |
| 12 | The relay service key is a file holding 32 random bytes as base64url (43 chars); `dat-org serve --relay-key-file` reads it, and the relay sends it as `Authorization: Bearer`. It is compared by SHA-256 equality. Without `--relay-key-file` both relay endpoints answer `404`. `dat-org admin relay-key <path>` writes a new one (0600), refusing to overwrite. | §7.4 names "relay service key" without a format; one shared secret per deployment is enough for one relay instance (§7.4). |
| 13 | `POST /v1/relay/usage` ignores counters for token ids it doesn't know (logged once per post), validates `day` (`YYYY-MM-DD`), `room_prefix` (6 base64url chars) and at most 10 000 counters, and upserts `MAX` per column. `GET /v1/usage?from=&to=` (days, inclusive; default the last 30 days) sums over relays and room prefixes per `(day, token)`. | §7.4: cumulative counters, max per key, a token's two rooms summed. |
| 14 | Operator commands beyond the spec's two: `delete-org <org> --yes` (deletes every row of the org in one transaction; backups are the deployment's, R3d docs), `quotas <org> [--set name=value]…`, `list-orgs`, `relay-key <path>`. They act on the database file directly, like `create-org`. | §7.5 promises deletion within 30 days and per-org quotas; the operator needs a way to do both. |
| 15 | `create-org <name> [--handle <h>]` mints the first admin token under handle `admin` unless `--handle` names another; it prints the token once, with its id, and the org id. Org names are unique, 1-64 chars, `[A-Za-z0-9 ._-]`. | §7.5 "prints its first admin token once". |
| 16 | `reset-admins` handle number: `n` = 1 + the number of existing handles `admin-reset-<yyyymmdd>-*` of that org, computed inside the reset's transaction; the audit event's `detail` holds `{handle, revoked: [ids]}`. | §7.5 "the next free number for that date, allocated in the same transaction and recorded in the reset's audit event". |
| 17 | Retention runs at `serve` start and every 6 h: usage rows whose `day` is before `utc_day(now − 395 days)` and audit rows older than 365 days are deleted. | §7.5 "13 months", "1 year". |
| 18 | `testing::TestOrg` (feature `testing`) runs `serve` on `127.0.0.1:0` in-process with a temp database, a `TestClock`, a relay key, and one org with an admin token; helpers mint, revoke and read through `rules` directly. | R3b, R3c and R3d test against the real service without spawning a binary or touching the network beyond loopback. |
| 19 | The schema is versioned with `PRAGMA user_version` (1 here); spec B's B3 adds version 2. | A single file shared by both specs needs ordered migrations. |
| 20 | **Ruling (grill r1):** minting refuses `kind: machine` with `admin: true` (`400 invalid`) and any token that would hold both `relay` and `store`. `Caller::is_admin()` is `kind == Member && scopes ∋ admin`. `insert_token` refuses (an error, not only a `debug_assert!`) a machine token whose scopes aren't exactly `[relay]`, and a member token holding `relay`. | Spec §7.5 "machine: `relay` only", D17; a machine token is seen by the relay operator, so it must never carry `admin`. |
| 21 | **Ruling (grill r1):** `TestOrg::stop` makes the service really unreachable: `TestOrg` serves with its own accept loop that spawns each connection into a `JoinSet`, and `stop` drops the listener **and** aborts the set, so a client's pooled keep-alive connection fails too. `TestOrg::set_usage_delay(d)` delays `POST /v1/relay/usage` answers (R3b's "a stalled usage route doesn't delay revocation" test). | axum spawns each connection as its own task (`axum-0.8.9/src/serve/mod.rs:389`); aborting `serve` alone leaves warm connections serving, which would make every outage test pass or fail for the wrong reason. |
| 22 | Body limits: 16 KiB on every route except `POST /v1/relay/usage`, which takes up to 2 MiB and 10 000 counters (R3b batches at 1 000 counters per post). Unknown JSON fields are **accepted** (forward compatible with spec B); a body that doesn't parse is `400 invalid`. | Grill r1 (claude-ab I2, codex I7): one day's cumulative report can exceed 16 KiB. |
| 23 | Quotas are validated when set (`admin quotas --set`, and the merged quotas before they are stored) and the defaults at `create-org`: **every quota > 0** (`≥ 1`), `room_burst ≥ 65 536` (one Noise message), every `u32` field within `u32`; anything else is refused naming the field and the bound. `RelayQuotas::zero_field` names a zero field. | The relay drops a snapshot entry whose quotas have a zero field (R3b decision 20), which would cut off every machine token of the org; a zero rate would stall the relay's bucket; a silently truncated value is a surprise. To refuse an org rooms, exhaust a positive limit. |
| 24 | The relay key file is written as 43 chars plus a newline; both `dat-org serve --relay-key-file` and `dat-relay --admission-key-file` trim surrounding whitespace. | One file, two readers. |
| 25 | `admin … <org>` accepts an org id or a name, and `create-org` refuses names of the org-id shape (`o` + 12 base32 chars), so the two never collide. `RESET_HINT` names the org **id** (`dat-org admin reset-admins o…`). | Break glass must never hit the wrong org (grill r1 M5); an id needs no quoting. |
| 26 | A `rusqlite` error becomes `500 internal` with the message "internal error"; the detail goes to stderr only. | No SQL text to clients. |
| 27 | Both binaries (`dat-org`, and R3b's `dat-relay`) answer `--version` (`#[command(version)]`); R3d's installer runs it on the host before restarting. | A binary built against a newer glibc must fail before the units restart. |

## Left to later plans

- **R3b:** the relay's `Admission::Tokens`, fetching this service's snapshot and posting usage.
- **R3c:** the worker side (`relay init|token --token-file`, close codes, the expiry warning) and the end-to-end test.
- **R3d:** `dat org …` on the laptop, the deploy script and the docs (including the privacy note and the relay's 14-day log retention).
- **Spec B, plan B3:** store endpoints, publication records, blobs, store quotas, the access log, `dat org verify|unverify`, and the real body of `marks::clear_set_by`; `release.*` audit writers. **Not built here.**

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands:** `CARGO_HOME=/tmp/ch cargo test -p dat-org` (unit + `tests/`), narrowed with a filter (`… -p dat-org rules::`, `… --test api`). A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real:** databases in `tempfile` dirs; servers on `127.0.0.1:0` in-process; no network beyond loopback, no `systemctl`, no `docker`, no `~/.local/share`, no real SSH host.
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy --workspace --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r3a-clippy-base.txt`; after each task the same into `/tmp/r3a-clippy-now.txt` and `diff /tmp/r3a-clippy-base.txt /tmp/r3a-clippy-now.txt`. Added lines are yours. `crates/org` is new: `CARGO_HOME=/tmp/ch cargo clippy -p dat-org --all-targets --all-features -- -D warnings` must pass.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a fresh, uniquely named file with the Write tool and committed with `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; the message ends with a blank line and `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -af dat-org` shows nothing you started.
- **Secrets never logged:** no token, hash or relay key in a log line, an error message or a `Debug` output (`Minted` and `TokenFile` implement `Debug` by hand, redacting `token`).

---

### Task 1: the crate, the wire types, the token format and days

**Files:**
- Create: `crates/org/Cargo.toml`, `crates/org/src/lib.rs`, `crates/org/src/wire.rs`, `crates/org/src/token.rs`, `crates/org/src/day.rs`, `crates/org/src/clock.rs`
- Modify: `Cargo.toml` (workspace `members` and `default-members`, :3-5: add `"crates/org"`; `[workspace.dependencies]`: add `axum = "0.8"`, `data-encoding = "2"`, `sha2 = "0.11.1"`)

**Interfaces:**
- Produces (used by every later task and by R3b, R3c, R3d):

  ```toml
  # crates/org/Cargo.toml
  [package]
  name = "dat-org"
  version = "0.1.0"
  edition = "2021"
  license = "MIT"

  [features]
  default = ["server"]
  # The service: axum + SQLite, and the binary.
  server = ["dep:axum", "dep:rusqlite", "dep:tokio", "dep:clap"]
  # TestOrg for other crates' tests.
  testing = ["server", "dep:tempfile", "dep:reqwest"]

  [[bin]]
  name = "dat-org"
  path = "src/main.rs"
  required-features = ["server"]

  [dependencies]
  anyhow = { workspace = true }
  serde = { workspace = true }
  serde_json = { workspace = true }
  sha2 = { workspace = true }
  data-encoding = { workspace = true }
  getrandom = { workspace = true }
  axum = { workspace = true, optional = true }
  rusqlite = { workspace = true, optional = true }
  tokio = { workspace = true, optional = true }
  clap = { workspace = true, optional = true }
  tempfile = { workspace = true, optional = true }
  reqwest = { workspace = true, optional = true }

  [dev-dependencies]
  tempfile = { workspace = true }
  reqwest = { workspace = true }
  ```

  ```rust
  // dat_org::wire — the one definition of every JSON body (spec §7.4, §7.5)
  pub const ADMISSION_PATH: &str = "/v1/relay/admission";
  pub const USAGE_PATH: &str = "/v1/relay/usage";

  #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
  #[serde(rename_all = "lowercase")]
  pub enum Kind { Member, Machine }

  #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
  #[serde(rename_all = "lowercase")]
  pub enum Scope { Store, Admin, Relay }

  /// Spec §7.3, per org.
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct RelayQuotas {
      pub rooms_per_token: u32,      // 2
      pub rooms_per_org: u32,        // 20
      pub splices_per_room: u32,     // 16
      pub room_rate: u64,            // 8 MiB/s, bytes per second
      pub room_burst: u64,           // 64 MiB
      pub dials_per_ip_per_min: u32, // 30
      pub pending_per_ip: u32,       // 4
  }
  impl Default for RelayQuotas { /* the values above */ }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct AdmissionToken { pub hash: String, pub id: String, pub org: String, pub quotas: RelayQuotas, pub expires_at: Option<i64> }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Snapshot { pub issued_at: i64, pub tokens: Vec<AdmissionToken> }

  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct UsageCounter { pub token_id: String, pub room_prefix: String, pub bytes_in: u64, pub bytes_out: u64, pub splices: u64 }
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct UsageReport { pub relay_id: String, pub day: String, pub counters: Vec<UsageCounter> }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct LiveToken { pub id: String, pub created_by: String, pub last_used_at: Option<i64> }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct ErrorBody { pub code: String, pub message: String,
                         #[serde(default, skip_serializing_if = "Vec::is_empty")] pub live: Vec<LiveToken> }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct ApiError { pub error: ErrorBody }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Used { pub relay_bytes_today: u64 }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Whoami { pub org_id: String, pub org_name: String, pub token_id: String, pub handle: String, pub kind: Kind,
                      pub scopes: Vec<Scope>, pub expires_at: Option<i64>, pub quotas: RelayQuotas, pub used: Used }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct MintRequest { pub handle: String, pub kind: Kind, #[serde(default)] pub admin: bool, #[serde(default)] pub expires_at: Option<i64> }
  #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
  pub struct SelfRequest { #[serde(default)] pub expires_at: Option<i64> }
  #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
  pub struct RecoverRequest { #[serde(default)] pub admin: bool, #[serde(default)] pub expires_at: Option<i64> }

  /// Returned once at minting; `Debug` redacts `token`.
  #[derive(Clone, PartialEq, Serialize, Deserialize)]
  pub struct Minted { pub id: String, pub token: String, pub org_id: String, pub handle: String, pub kind: Kind,
                      pub scopes: Vec<Scope>, pub expires_at: Option<i64> }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct TokenInfo { pub id: String, pub handle: String, pub kind: Kind, pub scopes: Vec<Scope>, pub created_by: String,
                         pub created_at: i64, pub expires_at: Option<i64>, pub last_used_at: Option<i64>, pub revoked_at: Option<i64> }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct TokenList { pub tokens: Vec<TokenInfo> }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct AuditEvent { pub id: i64, pub at: i64, pub actor: String, pub kind: String, pub subject: String, pub detail: serde_json::Value }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct AuditList { pub events: Vec<AuditEvent> }

  /// A revoke's outcome. `actions`: the audit events whose actor is a revoked token (compromised only).
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Revoked { pub revoked: Vec<String>, pub cleared_marks: Vec<serde_json::Value>, pub actions: Vec<AuditEvent>,
                       pub no_admin_left: bool, #[serde(default)] pub hint: Option<String> }

  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct UsageRow { pub day: String, pub token_id: String, pub handle: String, pub bytes_in: u64, pub bytes_out: u64, pub splices: u64 }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct UsageList { pub days: Vec<UsageRow> }

  /// What `--token-file` reads (R3c, R3d): JSON written by `dat org token … --out`, or a bare token line.
  /// `Debug` redacts `token`.
  #[derive(Clone, PartialEq, Serialize, Deserialize)]
  pub struct TokenFile { pub token: String,
                         #[serde(default, skip_serializing_if = "Option::is_none")] pub id: Option<String>,
                         #[serde(default, skip_serializing_if = "Option::is_none")] pub org_id: Option<String>,
                         #[serde(default, skip_serializing_if = "Option::is_none")] pub handle: Option<String>,
                         #[serde(default, skip_serializing_if = "Option::is_none")] pub expires_at: Option<i64> }
  impl From<&Minted> for TokenFile { /* every field */ }

  // dat_org::token
  pub const PREFIX: &str = "dat_org_";
  /// `o` / `t` + 12 lowercase base32 chars (decision 1).
  pub fn new_id(prefix: char) -> String;
  /// `dat_org_<org_id>_<52 lowercase base32 chars>`.
  pub fn new_token(org_id: &str) -> String;
  /// The org id of a well-formed token; None otherwise.
  pub fn org_of(token: &str) -> Option<&str>;
  /// Lowercase hex SHA-256 of the whole token (decision 2).
  pub fn hash(token: &str) -> String;
  /// A token file: JSON (`TokenFile`) or one line holding only the token; the token must be well formed.
  pub fn read_token_file(text: &str) -> anyhow::Result<TokenFile>;
  /// Handles: decision 3.
  pub fn valid_handle(h: &str) -> bool;

  // dat_org::day
  /// `YYYY-MM-DD` of a unix time, UTC (Howard Hinnant's civil_from_days, as `crates/dat/src/mcp.rs:243-256`).
  pub fn utc_day(unix: i64) -> String;
  /// 00:00:00 UTC of a `YYYY-MM-DD`; Err for anything else.
  pub fn day_start(day: &str) -> anyhow::Result<i64>;
  /// `YYYY-MM-DDTHH:MM:SSZ`.
  pub fn rfc3339(unix: i64) -> String;

  // dat_org::clock
  pub type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;
  pub fn system_clock() -> Clock;
  /// A settable clock for tests.
  #[derive(Clone)] pub struct TestClock(std::sync::Arc<std::sync::atomic::AtomicI64>);
  impl TestClock { pub fn new(now: i64) -> TestClock; pub fn clock(&self) -> Clock; pub fn set(&self, now: i64); pub fn advance(&self, secs: i64); pub fn now(&self) -> i64; }
  ```

  `lib.rs`: `pub mod wire; pub mod token; pub mod day; pub mod clock;` and, behind `#[cfg(feature = "server")]`, the modules later tasks add.

- [ ] **Step 1: Write the failing tests** (in each module's `#[cfg(test)] mod tests`):

  ```rust
  // token.rs
  #[test]
  fn a_token_names_its_org_and_hashes_to_hex() {
      let org = new_id('o');
      assert!(org.starts_with('o') && org.len() == 13 && !org.contains('_'));
      let t = new_token(&org);
      assert!(t.starts_with(&format!("dat_org_{org}_")));
      assert_eq!(t.len(), "dat_org_".len() + 13 + 1 + 52);
      assert_eq!(org_of(&t), Some(org.as_str()));
      assert_ne!(new_token(&org), t, "fresh randomness each time");
      let h = hash(&t);
      assert_eq!(h.len(), 64);
      assert!(h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
  }

  #[test]
  fn malformed_tokens_have_no_org() {
      for t in ["", "dat_org_", "dat_org_oabc_xyz", "dat_org_oAAAAAAAAAAAA_", "xat_org_oaaaaaaaaaaaa_aaaa",
                &format!("dat_org_oaaaaaaaaaaaa_{}", "A".repeat(52)), &format!("dat_org_oaaaaaaaaaaaa_{}", "a".repeat(51))] {
          assert_eq!(org_of(t), None, "{t}");
      }
  }

  #[test]
  fn a_token_file_is_json_or_one_line() {
      let t = new_token("oaaaaaaaaaaaa");
      assert_eq!(read_token_file(&format!("{t}\n")).unwrap().token, t);
      let j = format!(r#"{{"token":"{t}","id":"tbbbbbbbbbbbb","expires_at":1900000000}}"#);
      let f = read_token_file(&j).unwrap();
      assert_eq!((f.id.as_deref(), f.expires_at), (Some("tbbbbbbbbbbbb"), Some(1_900_000_000)));
      assert!(read_token_file("not a token\n").is_err());
      assert!(read_token_file(&format!("{t}\n{t}\n")).is_err(), "one token per file");
      assert!(!format!("{f:?}").contains(&t), "Debug redacts the token");
  }

  #[test]
  fn handles_are_the_publisher_charset() {
      for ok in ["alice", "a", "machine-desk-pc", "x9", &"a".repeat(64)] { assert!(valid_handle(ok), "{ok}"); }
      for bad in ["", "-a", "Alice", "a_b", "a/b", &"a".repeat(65)] { assert!(!valid_handle(bad), "{bad}"); }
  }

  // day.rs
  #[test]
  fn days_round_trip_in_utc() {
      assert_eq!(utc_day(0), "1970-01-01");
      assert_eq!(utc_day(1_762_387_199), "2025-11-05");
      assert_eq!(utc_day(1_762_387_200), "2025-11-06");
      assert_eq!(day_start("2025-11-06").unwrap(), 1_762_387_200);
      assert_eq!(utc_day(day_start("2028-02-29").unwrap()), "2028-02-29");
      for bad in ["2025-13-01", "2025-11-6", "x", "2025-02-30"] { assert!(day_start(bad).is_err(), "{bad}"); }
      assert_eq!(rfc3339(1_762_387_201), "2025-11-06T00:00:01Z");
  }

  // wire.rs
  #[test]
  fn defaults_are_the_spec_quotas_and_kinds_are_lowercase() {
      let q = RelayQuotas::default();
      assert_eq!((q.rooms_per_token, q.rooms_per_org, q.splices_per_room), (2, 20, 16));
      assert_eq!((q.room_rate, q.room_burst), (8 << 20, 64 << 20));
      assert_eq!((q.dials_per_ip_per_min, q.pending_per_ip), (30, 4));
      assert_eq!(serde_json::to_value(Kind::Machine).unwrap(), "machine");
      assert_eq!(serde_json::to_value(Scope::Relay).unwrap(), "relay");
      let m = Minted { id: "t".into(), token: "dat_org_secret".into(), org_id: "o".into(), handle: "h".into(),
                       kind: Kind::Member, scopes: vec![Scope::Store], expires_at: None };
      assert!(!format!("{m:?}").contains("secret"));
  }
  ```

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --no-default-features`
Expected: FAIL (the crate doesn't exist yet: "package ID specification `dat-org` did not match").

- [ ] **Step 3: Implement.** Key parts:

  ```rust
  // token.rs
  use data_encoding::BASE32_NOPAD;
  fn b32(bytes: &[u8]) -> String { BASE32_NOPAD.encode(bytes).to_ascii_lowercase() }
  fn is_b32(s: &str) -> bool { s.bytes().all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b)) }
  fn random<const N: usize>() -> [u8; N] { let mut b = [0u8; N]; getrandom::fill(&mut b).expect("os randomness"); b }
  pub fn new_id(prefix: char) -> String { format!("{prefix}{}", &b32(&random::<8>())[..12]) }
  pub fn new_token(org_id: &str) -> String { format!("{PREFIX}{org_id}_{}", b32(&random::<32>())) }
  pub fn org_of(token: &str) -> Option<&str> {
      let rest = token.strip_prefix(PREFIX)?;
      let (org, secret) = rest.split_once('_')?;
      let org_ok = org.len() == 13 && org.starts_with('o') && is_b32(&org[1..]);
      (org_ok && secret.len() == 52 && is_b32(secret)).then_some(org)
  }
  pub fn hash(token: &str) -> String {
      use sha2::Digest as _;
      sha2::Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
  }
  pub fn read_token_file(text: &str) -> anyhow::Result<TokenFile> {
      let t = text.trim();
      let f = if t.starts_with('{') {
          serde_json::from_str::<TokenFile>(t).map_err(|e| anyhow::anyhow!("token file: {e}"))?
      } else {
          anyhow::ensure!(!t.contains('\n'), "token file: one token per file");
          TokenFile { token: t.to_string(), id: None, org_id: None, handle: None, expires_at: None }
      };
      anyhow::ensure!(org_of(&f.token).is_some(), "token file: not a dat org token (dat_org_<org>_<secret>)");
      Ok(f)
  }
  ```

  `day.rs` copies `time_rfc3339`'s arithmetic (`crates/dat/src/mcp.rs:243-256`) for `utc_day`/`rfc3339`, and `day_start` parses `\d{4}-\d{2}-\d{2}`, converts with days_from_civil, and checks `utc_day(result) == day` (which rejects `2025-02-30`). `clock.rs` is `Arc::new(|| SystemTime::now()…as_secs() as i64)` and an `AtomicI64` wrapper. `Debug` for `Minted`/`TokenFile` prints `token: "<redacted>"`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --no-default-features`
Expected: PASS. Also `CARGO_HOME=/tmp/ch cargo build -p dat-org --no-default-features` builds without axum or rusqlite (`cargo tree -p dat-org --no-default-features -e normal | grep -c 'axum\|rusqlite'` prints 0).

- [ ] **Step 5: Clippy diff, then commit** `feat(org): dat-org crate with the wire types, token format and days`.

---

### Task 2: the database and minting (orgs, handles, tokens, self, recovery, list)

**Files:**
- Create: `crates/org/src/db.rs`, `crates/org/src/rules.rs`, `crates/org/src/audit.rs`, `crates/org/src/marks.rs`, `crates/org/src/test_support.rs`
- Modify: `crates/org/src/lib.rs` (the `server` modules: `#[cfg(feature = "server")] pub mod db; pub mod rules; pub mod audit; pub mod marks;` and `pub use db::Db;`; Tasks 4-6 add `pub mod api; pub mod relay; pub mod admin; pub mod retention;` the same way, and `#[cfg(feature = "testing")] pub mod testing;`. They are public because R3b-R3d tests call `rules`, `admin` and `Db` directly.)

**Interfaces:**
- Consumes: Task 1's `wire`, `token`, `day`, `clock`.
- Produces:

  ```rust
  // db.rs
  pub const SCHEMA_VERSION: i64 = 1;
  #[derive(Clone)] pub struct Db(std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>);
  impl Db {
      /// Opens (creating) the file: WAL, foreign_keys on, busy_timeout 5 s, migrations to SCHEMA_VERSION.
      pub fn open(path: &std::path::Path) -> anyhow::Result<Db>;
      /// Runs `f` in one IMMEDIATE transaction on a blocking thread; commits on Ok.
      pub async fn tx<T: Send + 'static>(&self, f: impl FnOnce(&rusqlite::Transaction) -> Result<T, rules::Refusal> + Send + 'static) -> Result<T, rules::Refusal>;
      /// The same, synchronously (the admin CLI, tests).
      pub fn tx_now<T>(&self, f: impl FnOnce(&rusqlite::Transaction) -> Result<T, rules::Refusal>) -> Result<T, rules::Refusal>;
  }

  // rules.rs
  /// The SQL "live" condition, with `?now` bound by name (decision 5).
  pub const LIVE: &str = "revoked_at IS NULL AND (expires_at IS NULL OR expires_at > :now)";
  #[derive(Debug, Clone, PartialEq)]
  pub struct Refusal { pub status: u16, pub code: &'static str, pub message: String, pub live: Vec<wire::LiveToken> }
  impl From<rusqlite::Error> for Refusal { /* 500 "internal", message "internal error"; the detail to stderr (decision 26) */ }
  /// The authenticated caller (a live token).
  #[derive(Debug, Clone, PartialEq)]
  pub struct Caller { pub token_id: String, pub org: String, pub handle: String, pub kind: wire::Kind, pub scopes: Vec<wire::Scope>, pub expires_at: Option<i64> }
  impl Caller { /// `kind == Member` and `scopes` contains `admin` (decision 20).
                pub fn is_admin(&self) -> bool; }

  pub fn create_org(tx: &Transaction, name: &str, admin_handle: &str, now: i64) -> Result<wire::Minted, Refusal>;
  /// Bearer → Caller: 401 for malformed, unknown, revoked or expired; bumps last_used_at (decision 8).
  pub fn authenticate(tx: &Transaction, bearer: &str, now: i64) -> Result<Caller, Refusal>;
  /// POST /v1/tokens (admin): decision 4.
  pub fn mint(tx: &Transaction, by: &Caller, req: &wire::MintRequest, now: i64) -> Result<wire::Minted, Refusal>;
  /// POST /v1/tokens/self (member): the caller's handle and exactly the caller's scopes.
  pub fn mint_self(tx: &Transaction, by: &Caller, req: &wire::SelfRequest, now: i64) -> Result<wire::Minted, Refusal>;
  /// POST /v1/handles/{h}/recover (admin): a member handle with no live token.
  pub fn recover(tx: &Transaction, by: &Caller, handle: &str, req: &wire::RecoverRequest, now: i64) -> Result<wire::Minted, Refusal>;
  /// GET /v1/tokens: admin all of the org, member its own handle's, machine 403.
  pub fn list(tx: &Transaction, by: &Caller) -> Result<wire::TokenList, Refusal>;
  pub fn whoami(tx: &Transaction, by: &Caller, now: i64) -> Result<wire::Whoami, Refusal>;
  /// The org's relay quotas.
  pub fn quotas(tx: &Transaction, org: &str) -> Result<wire::RelayQuotas, Refusal>;

  // audit.rs
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum Kind { OrgCreated, TokenMinted, TokenSelf, TokenRevoked, TokenRevokedCompromised, HandleRecovered, AdminsReset, OrgQuotas,
                  /* reserved for spec B, never written in R3: */ ReleasePublished, ReleaseVerified, ReleaseUnverified, ReleaseYanked, ReleasePurged }
  impl Kind { pub fn as_str(self) -> &'static str; /* "org.created", … decision 9 */ }
  pub fn write(tx: &Transaction, org: &str, at: i64, actor: &str, kind: Kind, subject: &str, detail: serde_json::Value) -> rusqlite::Result<i64>;
  pub fn since(tx: &Transaction, org: &str, since: i64) -> rusqlite::Result<Vec<wire::AuditEvent>>;
  /// Events whose actor is one of `token_ids`, oldest first.
  pub fn by_actors(tx: &Transaction, org: &str, token_ids: &[String]) -> rusqlite::Result<Vec<wire::AuditEvent>>;

  // marks.rs (decision 10)
  /// Clears every verified mark set by `token_ids` and returns them as {item, release, token}. No marks exist before
  /// spec B (plan B3 replaces this body); R3 returns an empty list.
  pub fn clear_set_by(tx: &Transaction, org: &str, token_ids: &[String]) -> rusqlite::Result<Vec<serde_json::Value>>;
  ```

  Schema (migration 1, in `db.rs`):

  ```sql
  CREATE TABLE orgs (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, quotas TEXT NOT NULL);
  CREATE TABLE handles (org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, handle TEXT NOT NULL, kind TEXT NOT NULL,
                        created_at INTEGER NOT NULL, recovered TEXT NOT NULL DEFAULT '[]', PRIMARY KEY (org, handle));
  CREATE TABLE tokens (id TEXT PRIMARY KEY, org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, handle TEXT NOT NULL,
                       kind TEXT NOT NULL, scopes TEXT NOT NULL, hash TEXT NOT NULL UNIQUE, created_by TEXT NOT NULL,
                       created_at INTEGER NOT NULL, expires_at INTEGER, last_used_at INTEGER, revoked_at INTEGER,
                       FOREIGN KEY (org, handle) REFERENCES handles(org, handle) ON DELETE CASCADE);
  CREATE INDEX tokens_handle ON tokens(org, handle);
  CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
                      at INTEGER NOT NULL, actor TEXT NOT NULL, kind TEXT NOT NULL, subject TEXT NOT NULL, detail TEXT NOT NULL);
  CREATE INDEX audit_org_at ON audit(org, at);
  CREATE TABLE usage (relay_id TEXT NOT NULL, token_id TEXT NOT NULL, room_prefix TEXT NOT NULL, day TEXT NOT NULL,
                      org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, bytes_in INTEGER NOT NULL, bytes_out INTEGER NOT NULL,
                      splices INTEGER NOT NULL, PRIMARY KEY (relay_id, token_id, room_prefix, day));
  CREATE INDEX usage_org_day ON usage(org, day);
  ```

  `scopes` is a JSON array; a member gets `["store"]` or `["store","admin"]`, a machine exactly `["relay"]`; `insert_token`, the one insert function, returns `500 internal` for any other combination (decision 20), so no path can store a machine token with `admin` or any token with `relay` and `store`.

- [ ] **Step 1: Write the failing tests** in `rules.rs` (a `fixture()` opens a `Db` in a tempdir, runs `create_org("acme", "admin", T0)` and returns `(db, org_id, admin: Caller, admin_token)`; `T0 = 1_900_000_000`):

  ```rust
  #[test]
  fn create_org_prints_one_admin_token_and_audits() {
      let (db, org, admin, tok) = fixture();
      assert_eq!(admin.handle, "admin");
      assert_eq!(admin.scopes, vec![Scope::Store, Scope::Admin]);
      assert_eq!(token::org_of(&tok), Some(org.as_str()));
      let stored: String = db.tx_now(|tx| Ok(tx.query_row("SELECT hash FROM tokens", [], |r| r.get(0))?)).unwrap();
      assert_eq!(stored, token::hash(&tok), "only the hash is kept");
      let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
      assert_eq!(ev.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["org.created", "token.minted"]);
      assert!(db.tx_now(|tx| create_org(tx, "acme", "admin", T0)).is_err(), "names are unique");
  }

  #[test]
  fn an_admin_cannot_mint_a_second_token_for_a_live_member_handle_but_can_for_a_machine() {
      let (db, _, admin, _) = fixture();
      let alice = mint_member(&db, &admin, "alice", false);
      let again = db.tx_now(|tx| mint(tx, &admin, &req("alice", Kind::Member), T0)).unwrap_err();
      assert_eq!((again.status, again.code), (409, "handle_live"));
      assert_eq!(again.live.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(), [alice.id.as_str()]);
      let m1 = db.tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0)).unwrap();
      let m2 = db.tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0)).unwrap();
      assert_ne!(m1.id, m2.id);
      assert_eq!(m2.scopes, vec![Scope::Relay]);
      for (h, k) in [("desk", Kind::Machine), ("machine-x", Kind::Member), ("admin-reset-20260101-1", Kind::Member), ("Bad", Kind::Member)] {
          let e = db.tx_now(|tx| mint(tx, &admin, &req(h, k), T0)).unwrap_err();
          assert_eq!(e.status, 400, "{h}");
      }
      // A machine token never gets admin (decision 20).
      let e = db.tx_now(|tx| mint(tx, &admin, &MintRequest { admin: true, ..req("machine-desk", Kind::Machine) }, T0)).unwrap_err();
      assert_eq!((e.status, e.code), (400, "invalid"));
      assert!(!caller_of(&db, &m2).is_admin());
  }

  #[test]
  fn a_member_handle_without_a_live_token_is_recovered_not_minted() {
      let (db, _, admin, _) = fixture();
      let alice = mint_member(&db, &admin, "alice", false);
      revoke_plain(&db, &admin, &alice.id); // Task 3's function; until then: UPDATE tokens SET revoked_at
      let e = db.tx_now(|tx| mint(tx, &admin, &req("alice", Kind::Member), T0)).unwrap_err();
      assert_eq!(e.code, "handle_exists");
      assert!(e.message.contains("dat org token recover --handle alice"));
  }

  #[test]
  fn a_store_member_mints_a_successor_lists_its_own_handle_only() {
      let (db, _, admin, _) = fixture();
      let alice = caller_of(&db, &mint_member(&db, &admin, "alice", false));
      mint_member(&db, &admin, "bob", false);
      let next = db.tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0)).unwrap();
      assert_eq!((next.handle.as_str(), next.scopes.clone()), ("alice", vec![Scope::Store]));
      let listed = db.tx_now(|tx| list(tx, &alice)).unwrap();
      assert_eq!(listed.tokens.len(), 2);
      assert!(listed.tokens.iter().all(|t| t.handle == "alice"));
      assert_eq!(db.tx_now(|tx| list(tx, &admin)).unwrap().tokens.len(), 4, "admin, alice ×2, bob");
      assert_eq!(db.tx_now(|tx| mint(tx, &alice, &req("carol", Kind::Member), T0)).unwrap_err().status, 403);
  }

  #[test]
  fn recovery_is_refused_while_a_token_is_live_then_minted_with_the_scopes_the_admin_picks() {
      let (db, org, admin, _) = fixture();
      let a1 = mint_member(&db, &admin, "alice", true);
      let e = db.tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0)).unwrap_err();
      assert_eq!((e.status, e.code), (409, "handle_live"));
      assert_eq!(e.live[0].id, a1.id);
      assert_eq!(e.live[0].created_by, admin.token_id);
      revoke_plain(&db, &admin, &a1.id);
      let r = db.tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0 + 5)).unwrap();
      assert_eq!(r.scopes, vec![Scope::Store], "never inherited: alice had admin before");
      let recovered: String = db.tx_now(|tx| Ok(tx.query_row("SELECT recovered FROM handles WHERE handle='alice'", [], |r| r.get(0))?)).unwrap();
      assert_eq!(serde_json::from_str::<serde_json::Value>(&recovered).unwrap(), serde_json::json!([{"at": T0 + 5, "by": admin.token_id}]));
      let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
      assert_eq!(ev.last().unwrap().kind, "handle.recovered");
      assert_eq!(db.tx_now(|tx| recover(tx, &admin, "machine-x", &RecoverRequest::default(), T0)).unwrap_err().status, 404);
  }

  #[test]
  fn an_expired_token_is_unauthorized_and_frees_its_handle_for_recovery() {
      let (db, _, admin, _) = fixture();
      let t = db.tx_now(|tx| mint(tx, &admin, &MintRequest { expires_at: Some(T0 + 60), ..req("alice", Kind::Member) }, T0)).unwrap();
      assert!(db.tx_now(|tx| authenticate(tx, &t.token, T0 + 59)).is_ok());
      let e = db.tx_now(|tx| authenticate(tx, &t.token, T0 + 60)).unwrap_err();
      assert_eq!((e.status, e.code), (401, "unauthorized"));
      assert!(db.tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0 + 61)).is_ok());
      let past = db.tx_now(|tx| mint(tx, &admin, &MintRequest { expires_at: Some(T0), ..req("bob", Kind::Member) }, T0)).unwrap_err();
      assert_eq!(past.status, 400);
  }

  #[test]
  fn last_used_is_written_at_most_once_a_minute() {
      let (db, _, _, tok) = fixture();
      let used = |at| { db.tx_now(|tx| authenticate(tx, &tok, at)).unwrap();
                        db.tx_now(|tx| Ok(tx.query_row("SELECT last_used_at FROM tokens WHERE hash=?1", [token::hash(&tok)], |r| r.get::<_, Option<i64>>(0))?)).unwrap() };
      assert_eq!(used(T0 + 1), Some(T0 + 1));
      assert_eq!(used(T0 + 30), Some(T0 + 1));
      assert_eq!(used(T0 + 62), Some(T0 + 62));
  }
  ```

  The helpers live in `crates/org/src/test_support.rs` (`#[cfg(test)] pub(crate) mod test_support;` in `lib.rs`), so `relay.rs` and `retention.rs` tests use them too: `T0`, `fixture() -> (Db, String /*org id*/, Caller /*admin*/, String /*admin token*/)`, `req(h, k)` (a `MintRequest` without admin or expiry), `mint_member(&db, &admin, h, is_admin) -> Minted`, `mint_machine(&db, &admin, handle, expires_at) -> Minted`, `caller_of(&db, &minted) -> Caller` (authenticates it at `T0`), and, until Task 3, `revoke_plain(&db, &admin, id)` (an `UPDATE tokens SET revoked_at`).

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org rules::`
Expected: FAIL (`rules` doesn't exist).

- [ ] **Step 3: Implement** `db.rs` (open, pragmas, `user_version` migration loop, `tx`/`tx_now` with `TransactionBehavior::Immediate`), `audit.rs`, `marks.rs` (the empty body with its doc comment naming plan B3), and `rules.rs`:
  - `insert_token(tx, org, handle, kind, scopes, created_by, now, expires_at) -> Minted`: `token::new_id('t')`, `token::new_token(org)`, stores `token::hash`, never the token.
  - `mint`: `by.is_admin()` else 403; `valid_handle` and the prefix rules (decision 3) else 400; `kind: machine` with `admin: true` → 400 (decision 20); expiry check (decision 6); member: existing handle → `handle_live` (with `live_tokens(tx, org, handle, now)`) or `handle_exists`; machine: existing handle of kind `member` → 400; insert the `handles` row when new; scopes per kind and `admin`; audit `token.minted` with `{handle, kind, scopes, expires_at}`, subject = the new token id.
  - `mint_self`: `by.kind == Member` else 403; scopes = `by.scopes`; audit `token.self`.
  - `recover`: admin; handle must exist with kind `member` else 404 `not_found`; live tokens → `handle_live`; insert; append `{at, by}` to `handles.recovered`; audit `handle.recovered` with `{token, admin: req.admin}`.
  - `authenticate`: `token::org_of` else 401; lookup by hash with `LIVE` and matching `org`; else 401 "token invalid, expired or revoked"; `last_used_at` per decision 8.
  - `whoami`: joins `orgs`; `used.relay_bytes_today` = `SUM(bytes_in + bytes_out)` of `usage` rows for the token and `utc_day(now)` (0 rows → 0).

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org rules::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): orgs, handles and token minting with recovery`.

---

### Task 3: revocation, the compromised cascade, the last admin and break glass

**Files:**
- Modify: `crates/org/src/rules.rs`

**Interfaces:**
- Consumes: Task 2.
- Produces:

  ```rust
  /// DELETE /v1/tokens/{id}[?compromised=true] (spec §7.5 "Revocation").
  pub fn revoke(tx: &Transaction, by: &Caller, id: &str, compromised: bool, now: i64) -> Result<wire::Revoked, Refusal>;
  /// `dat-org admin reset-admins` (operator; no caller). Returns the new admin token.
  pub fn reset_admins(tx: &Transaction, org: &str, now: i64) -> Result<wire::Minted, Refusal>;
  /// Live admin tokens of an org (the last-admin rule, the CLI's y/N preview reads the same through GET /v1/tokens).
  pub fn live_admins(tx: &Transaction, org: &str, now: i64) -> rusqlite::Result<Vec<String>>;
  /// `<org>` is replaced by the org **id** (decision 25).
  pub const RESET_HINT: &str = "ask the operator for `dat-org admin reset-admins <org>`";
  ```

  Rules, in order:
  1. The target token must be in `by.org` (else 404, never 403: no probing of other orgs' ids).
  2. **Plain** (`compromised = false`): an admin may revoke any token of the org; a member only one of its own handle (else 403); a machine caller 403. Already revoked → `Revoked { revoked: [] }` (idempotent, 200). If the target is a live admin token and `live_admins` minus it is empty → `409 last_admin` "this is <org>'s last admin token; mint another admin first", **also when it is the caller's own**. Audit `token.revoked`.
  3. **Compromised:** admin only (403 otherwise). Target member token → every **live** token of its handle plus the target itself (also when already revoked: "accepted on an already-revoked token"); machine token → that token only. Revoke them all with `revoked_at = now`; `cleared_marks = marks::clear_set_by(tx, org, all ids of the handle, revoked or not)` for a member target (the target alone for a machine); `actions = audit::by_actors(tx, org, those ids)`; `no_admin_left = live_admins(after).is_empty()`, with `hint = Some(RESET_HINT with the org's id)` when true. Audit `token.revoked_compromised` with `detail = {revoked, cleared_marks}`. The last-admin rule doesn't apply.
  4. `reset_admins`: revoke every live admin token of the org; handle `admin-reset-<utc_day(now) without dashes>-<n>` (decision 16); insert the handle (member) and a `store`+`admin` token, `created_by = "operator"`; audit `admins.reset` (actor `operator`) with `{handle, revoked}`.

- [ ] **Step 1: Write the failing tests** (§12 "org handles" bullets, one test each):

  ```rust
  #[test]
  fn a_member_revokes_its_own_old_token_but_not_others_nor_compromised() {
      let (db, _, admin, _) = fixture();
      let a1 = mint_member(&db, &admin, "alice", false);
      let alice = caller_of(&db, &a1);
      let a2 = db.tx_now(|tx| mint_self(tx, &alice, &SelfRequest::default(), T0)).unwrap();
      let bob = mint_member(&db, &admin, "bob", false);
      let alice2 = caller_of(&db, &a2);
      assert_eq!(db.tx_now(|tx| revoke(tx, &alice2, &a1.id, false, T0)).unwrap().revoked, vec![a1.id.clone()]);
      assert_eq!(db.tx_now(|tx| revoke(tx, &alice2, &bob.id, false, T0)).unwrap_err().status, 403);
      assert_eq!(db.tx_now(|tx| revoke(tx, &alice2, &a2.id, true, T0)).unwrap_err().status, 403);
  }

  #[test]
  fn compromised_revokes_the_successor_minted_with_tokens_self_then_recovery_succeeds() {
      let (db, _, admin, _) = fixture();
      let a1 = mint_member(&db, &admin, "alice", false);
      let thief = caller_of(&db, &a1);
      let succ = db.tx_now(|tx| mint_self(tx, &thief, &SelfRequest::default(), T0)).unwrap();
      let r = db.tx_now(|tx| revoke(tx, &admin, &a1.id, true, T0 + 1)).unwrap();
      let mut got = r.revoked.clone(); got.sort();
      let mut want = vec![a1.id.clone(), succ.id.clone()]; want.sort();
      assert_eq!(got, want);
      assert_eq!(r.actions.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["token.self"], "the thief's mint is listed");
      assert!(db.tx_now(|tx| recover(tx, &admin, "alice", &RecoverRequest::default(), T0 + 2)).is_ok());
  }

  #[test]
  fn compromised_on_an_already_revoked_token_is_accepted_and_audited() {
      let (db, org, admin, _) = fixture();
      let a1 = mint_member(&db, &admin, "alice", false);
      db.tx_now(|tx| revoke(tx, &admin, &a1.id, false, T0)).unwrap();
      let r = db.tx_now(|tx| revoke(tx, &admin, &a1.id, true, T0 + 1)).unwrap();
      assert_eq!(r.revoked, vec![a1.id.clone()]);
      assert!(r.cleared_marks.is_empty(), "no marks before spec B");
      let last = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap().pop().unwrap();
      assert_eq!(last.kind, "token.revoked_compromised");
      assert_eq!(last.detail["cleared_marks"], serde_json::json!([]));
  }

  #[test]
  fn a_compromised_machine_token_revokes_that_token_only() {
      let (db, _, admin, _) = fixture();
      let m1 = db.tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0)).unwrap();
      let m2 = db.tx_now(|tx| mint(tx, &admin, &req("machine-desk", Kind::Machine), T0)).unwrap();
      assert_eq!(db.tx_now(|tx| revoke(tx, &admin, &m1.id, true, T0)).unwrap().revoked, vec![m1.id.clone()]);
      assert!(db.tx_now(|tx| authenticate(tx, &m2.token, T0)).is_ok());
  }

  #[test]
  fn a_sole_admin_handle_with_two_tokens_compromised_revokes_both_and_hints_reset() {
      let (db, org, admin, _) = fixture();
      let second = db.tx_now(|tx| mint_self(tx, &admin, &SelfRequest::default(), T0)).unwrap();
      let r = db.tx_now(|tx| revoke(tx, &admin, &second.id, true, T0 + 1)).unwrap();
      assert_eq!(r.revoked.len(), 2);
      assert!(r.no_admin_left);
      assert!(r.hint.as_deref().unwrap().contains(&format!("dat-org admin reset-admins {org}")), "the org id (decision 25)");
  }

  #[test]
  fn the_same_handle_plain_revokes_the_first_but_not_the_last_admin_token() {
      let (db, _, admin, _) = fixture();
      let second = db.tx_now(|tx| mint_self(tx, &admin, &SelfRequest::default(), T0)).unwrap();
      assert!(db.tx_now(|tx| revoke(tx, &admin, &admin.token_id, false, T0)).is_ok(), "own first token");
      let me2 = caller_of(&db, &second);
      let e = db.tx_now(|tx| revoke(tx, &me2, &second.id, false, T0)).unwrap_err();
      assert_eq!((e.status, e.code), (409, "last_admin"));
  }

  #[test]
  fn reset_admins_mints_fresh_handles_and_the_new_admin_recovers_with_admin() {
      let (db, org, admin, tok) = fixture();
      let r1 = db.tx_now(|tx| reset_admins(tx, &org, T0)).unwrap();
      let r2 = db.tx_now(|tx| reset_admins(tx, &org, T0 + 10)).unwrap();
      let day = day::utc_day(T0).replace('-', "");
      assert_eq!((r1.handle.clone(), r2.handle.clone()), (format!("admin-reset-{day}-1"), format!("admin-reset-{day}-2")));
      assert!(db.tx_now(|tx| authenticate(tx, &tok, T0)).is_err(), "the old admin is revoked");
      let reset = caller_of(&db, &r2);
      let back = db.tx_now(|tx| recover(tx, &reset, "admin", &RecoverRequest { admin: true, expires_at: None }, T0 + 20)).unwrap();
      assert_eq!(back.scopes, vec![Scope::Store, Scope::Admin]);
      let ev = db.tx_now(|tx| Ok(audit::since(tx, &org, 0)?)).unwrap();
      let reset_ev = ev.iter().find(|e| e.kind == "admins.reset").unwrap();
      assert_eq!((reset_ev.actor.as_str(), reset_ev.detail["handle"].as_str()), ("operator", Some(r1.handle.as_str())));
  }
  ```


- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org rules::`
Expected: FAIL (`revoke`, `reset_admins` not found).

- [ ] **Step 3: Implement** the four rules above; replace Task 2's `revoke_plain` test helper with `revoke(…, false, …)`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org rules::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): plain and compromised revocation, last admin, reset-admins`.

---

### Task 4: the HTTP API (tokens, handles, whoami, audit) and `TestOrg`

**Files:**
- Create: `crates/org/src/api.rs`, `crates/org/src/testing.rs`, `crates/org/tests/api.rs`
- Modify: `crates/org/src/lib.rs`

**Interfaces:**
- Consumes: Tasks 2-3.
- Produces:

  ```rust
  // lib.rs (feature "server")
  pub struct Config { pub db: Db, pub relay_key: Option<String>, pub clock: clock::Clock }
  /// The router (tests and `serve`).
  pub fn app(cfg: Config) -> axum::Router;
  /// Serves `app(cfg)` on `listener` until the future is dropped; runs retention at start and every 6 h (Task 6).
  pub async fn serve(listener: tokio::net::TcpListener, cfg: Config) -> anyhow::Result<()>;

  // testing.rs (feature "testing")
  pub struct TestOrg {
      pub url: String,                 // http://127.0.0.1:<port>
      pub db: Db,
      pub clock: clock::TestClock,     // starts at T0 = 1_900_000_000
      pub org_id: String,
      pub org_name: String,            // "acme"
      pub admin: wire::Minted,         // handle "admin", store+admin
      pub relay_key: String,           // Task 5 serves it
      _dir: tempfile::TempDir,
      /// The accept loop; it owns a JoinSet of connection tasks, aborted with it (decision 21).
      task: tokio::task::JoinHandle<()>,
      usage_delay: std::sync::Arc<std::sync::Mutex<std::time::Duration>>,
  }
  impl TestOrg {
      pub async fn start() -> TestOrg;
      /// A machine token for `machine-<name>` (rules::mint as the admin).
      pub fn mint_machine(&self, name: &str, expires_at: Option<i64>) -> wire::Minted;
      pub fn mint_member(&self, handle: &str, admin: bool) -> wire::Minted;
      /// rules::revoke as the admin.
      pub fn revoke(&self, id: &str, compromised: bool) -> wire::Revoked;
      /// Makes the service unreachable (decision 21): drops the listener and aborts every accepted connection, so a
      /// client's warm keep-alive connection fails too. `restart` serves the same db on the same port again.
      pub async fn stop(&mut self);
      pub async fn restart(&mut self);
      /// Every `POST /v1/relay/usage` answer waits `d` first (`Duration::ZERO`: off).
      pub fn set_usage_delay(&self, d: std::time::Duration);
  }
  impl Drop for TestOrg { /* aborts the task */ }
  ```

  Routes (bearer token in `Authorization`; JSON; `api::Fail(Refusal)` implements `IntoResponse` as `(status, Json(ApiError{…}))`):

  | Route | Handler |
  |---|---|
  | `GET /v1/whoami` | `rules::whoami` |
  | `POST /v1/tokens` | `rules::mint` (body `MintRequest`) → 201 `Minted` |
  | `POST /v1/tokens/self` | `rules::mint_self` → 201 `Minted` |
  | `GET /v1/tokens` | `rules::list` → `TokenList` |
  | `DELETE /v1/tokens/{id}` | `rules::revoke`, `?compromised=true` → `Revoked` |
  | `POST /v1/handles/{handle}/recover` | `rules::recover` → 201 `Minted` |
  | `GET /v1/audit?since=<unix>` | admin only; default `now − 30 days` → `AuditList` |

  Unknown JSON fields are accepted (no `deny_unknown_fields` on the wire types: forward compatible with spec B); a body that doesn't parse → `400 invalid`. Request bodies are capped at 16 KiB (`DefaultBodyLimit`) except `POST /v1/relay/usage` (2 MiB, Task 5; decision 22).

- [ ] **Step 1: Write the failing tests** in `crates/org/tests/api.rs` (each starts `TestOrg::start()` and uses `reqwest::Client`):

  ```rust
  async fn call(o: &TestOrg, tok: &str, m: reqwest::Method, path: &str, body: Option<serde_json::Value>) -> (u16, serde_json::Value) {
      let mut r = reqwest::Client::new().request(m, format!("{}{path}", o.url)).bearer_auth(tok);
      if let Some(b) = body { r = r.json(&b); }
      let resp = r.send().await.unwrap();
      let status = resp.status().as_u16();
      (status, resp.json().await.unwrap_or(serde_json::Value::Null))
  }

  #[tokio::test]
  async fn whoami_names_the_org_handle_scopes_and_quotas() {
      let o = TestOrg::start().await;
      let (s, w) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/whoami", None).await;
      assert_eq!(s, 200);
      let w: Whoami = serde_json::from_value(w).unwrap();
      assert_eq!((w.org_name.as_str(), w.handle.as_str(), w.kind), ("acme", "admin", Kind::Member));
      assert_eq!(w.quotas, RelayQuotas::default());
  }

  #[tokio::test]
  async fn a_bad_revoked_or_expired_token_gets_the_same_401() {
      let o = TestOrg::start().await;
      let m = o.mint_member("alice", false);
      let short = { let (_, v) = call(&o, &o.admin.token, reqwest::Method::POST, "/v1/tokens",
                       Some(json!({"handle": "bob", "kind": "member", "expires_at": o.clock.now() + 60}))).await; v["token"].as_str().unwrap().to_string() };
      o.revoke(&m.id, false);
      o.clock.advance(61);
      for t in ["nope", m.token.as_str(), short.as_str()] {
          let (s, v) = call(&o, t, reqwest::Method::GET, "/v1/whoami", None).await;
          assert_eq!((s, v["error"]["code"].as_str()), (401, Some("unauthorized")), "{t}");
          assert!(!v.to_string().contains(t) || t == "nope", "the token never comes back");
      }
  }

  #[tokio::test]
  async fn mint_list_revoke_round_trip_and_the_live_list_on_refusal() {
      let o = TestOrg::start().await;
      let (s, m) = call(&o, &o.admin.token, reqwest::Method::POST, "/v1/tokens", Some(json!({"handle": "alice", "kind": "member"}))).await;
      assert_eq!(s, 201);
      let (s, e) = call(&o, &o.admin.token, reqwest::Method::POST, "/v1/tokens", Some(json!({"handle": "alice", "kind": "member"}))).await;
      assert_eq!((s, e["error"]["code"].as_str()), (409, Some("handle_live")));
      assert_eq!(e["error"]["live"][0]["id"], m["id"]);
      let (_, l) = call(&o, m["token"].as_str().unwrap(), reqwest::Method::GET, "/v1/tokens", None).await;
      assert_eq!(l["tokens"].as_array().unwrap().len(), 1);
      let (s, r) = call(&o, &o.admin.token, reqwest::Method::DELETE, &format!("/v1/tokens/{}?compromised=true", m["id"].as_str().unwrap()), None).await;
      assert_eq!((s, r["revoked"].as_array().unwrap().len()), (200, 1));
      let (s, _) = call(&o, &o.admin.token, reqwest::Method::POST, "/v1/handles/alice/recover", Some(json!({}))).await;
      assert_eq!(s, 201);
  }

  #[tokio::test]
  async fn audit_is_admin_only_and_lists_events_since() {
      let o = TestOrg::start().await;
      let m = o.mint_member("alice", false);
      let (s, _) = call(&o, &m.token, reqwest::Method::GET, "/v1/audit", None).await;
      assert_eq!(s, 403);
      let (s, a) = call(&o, &o.admin.token, reqwest::Method::GET, &format!("/v1/audit?since={}", o.clock.now() - 1), None).await;
      assert_eq!(s, 200);
      assert!(a["events"].as_array().unwrap().iter().any(|e| e["kind"] == "token.minted"));
  }

  #[tokio::test]
  async fn stop_cuts_warm_connections_and_restart_serves_again() {
      let mut o = TestOrg::start().await;
      let (c, url, tok) = (reqwest::Client::new(), format!("{}/v1/whoami", o.url), o.admin.token.clone());
      assert_eq!(c.get(&url).bearer_auth(&tok).send().await.unwrap().status(), 200); // now pooled
      o.stop().await;
      assert!(c.get(&url).bearer_auth(&tok).send().await.is_err(), "a warm keep-alive connection must fail after stop");
      o.restart().await;
      assert_eq!(c.get(&url).bearer_auth(&tok).send().await.unwrap().status(), 200);
  }

  #[tokio::test]
  async fn other_orgs_are_invisible() {
      let o = TestOrg::start().await;
      let other = o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now())).unwrap();
      let (s, _) = call(&o, &o.admin.token, reqwest::Method::DELETE, &format!("/v1/tokens/{}", other.id), None).await;
      assert_eq!(s, 404);
      let (_, l) = call(&o, &other.token, reqwest::Method::GET, "/v1/tokens", None).await;
      assert!(l["tokens"].as_array().unwrap().iter().all(|t| t["handle"] == "boss"));
  }
  ```

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing --test api`
Expected: FAIL (`dat_org::testing` not found).

- [ ] **Step 3: Implement** `api.rs`: a `Bearer` extractor (missing or non-`Bearer` header → 401), then `db.tx(move |tx| { let c = rules::authenticate(tx, &bearer, now)?; rules::…(tx, &c, …) })` — authentication and the action in **one** transaction, so a revoke between them can't slip through. `testing.rs` as in the Interfaces: its accept loop owns a `JoinSet<()>`; each accepted `TcpStream` is served with `hyper_util::server::conn::auto::Builder` on `TowerToHyperService::new(app(cfg))` inside `conns.spawn(..)`; aborting the loop's task drops the set and aborts every connection (decision 21); `restart` binds the same address again. Add `hyper-util` (features `server-auto`, `tokio`, `service`) and `hyper` 1 as optional dependencies of the `testing` feature (both already in the lockfile through axum). Add `[[test]] name = "api" required-features = ["testing"]` to `Cargo.toml`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): HTTP API for tokens, handles, whoami and audit`.

---

### Task 5: the relay endpoints (admission snapshot, usage) and the admins' usage view

**Files:**
- Create: `crates/org/src/relay.rs`
- Modify: `crates/org/src/api.rs` (routes), `crates/org/src/testing.rs` (serves `relay_key`), `crates/org/tests/api.rs`

**Interfaces:**
- Consumes: Tasks 2-4.
- Produces:

  ```rust
  // relay.rs
  /// Live tokens with the `relay` scope, each with its org's quotas (spec §7.4).
  pub fn snapshot(tx: &Transaction, now: i64) -> rusqlite::Result<wire::Snapshot>;
  /// Upserts MAX per column for each counter of a known token (decision 13); bumps last_used_at when a counter grew (decision 8).
  /// Returns how many counters were stored.
  pub fn record_usage(tx: &Transaction, r: &wire::UsageReport, now: i64) -> Result<usize, Refusal>;
  /// GET /v1/usage (admin): per (day, token), summed over relays and room prefixes, days in [from, to].
  pub fn usage(tx: &Transaction, by: &Caller, from: &str, to: &str) -> Result<wire::UsageList, Refusal>;
  /// The relay service key check (decision 12): SHA-256 equality.
  pub fn key_ok(configured: &str, presented: &str) -> bool;
  ```

  Routes: `GET /v1/relay/admission` and `POST /v1/relay/usage` (bearer = relay key; 401 for a wrong key; 404 when no key is configured; the usage route's body limit is 2 MiB, decision 22, and it honours `TestOrg::set_usage_delay`); `GET /v1/usage?from=YYYY-MM-DD&to=YYYY-MM-DD` (admin; default the last 30 days through today; 400 for a bad day).

  Upsert:

  ```sql
  INSERT INTO usage (relay_id, token_id, room_prefix, day, org, bytes_in, bytes_out, splices)
  VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
  ON CONFLICT (relay_id, token_id, room_prefix, day) DO UPDATE SET
    bytes_in = MAX(bytes_in, excluded.bytes_in), bytes_out = MAX(bytes_out, excluded.bytes_out),
    splices = MAX(splices, excluded.splices);
  ```

- [ ] **Step 1: Write the failing tests** (`relay.rs` unit tests for the rules; `tests/api.rs` for the routes):

  ```rust
  // relay.rs
  #[test]
  fn the_snapshot_holds_live_relay_tokens_only_with_their_org_quotas() {
      let (db, org, admin, _) = fixture();
      let live = mint_machine(&db, &admin, "machine-a", None);
      let gone = mint_machine(&db, &admin, "machine-b", None);
      let soon = mint_machine(&db, &admin, "machine-c", Some(T0 + 10));
      mint_member(&db, &admin, "alice", false);
      db.tx_now(|tx| rules::revoke(tx, &admin, &gone.id, false, T0)).unwrap();
      let s = db.tx_now(|tx| Ok(snapshot(tx, T0)?)).unwrap();
      let ids: Vec<_> = s.tokens.iter().map(|t| t.id.as_str()).collect();
      assert_eq!(ids.len(), 2);
      assert!(ids.contains(&live.id.as_str()) && ids.contains(&soon.id.as_str()));
      let c = s.tokens.iter().find(|t| t.id == soon.id).unwrap();
      assert_eq!((c.org.as_str(), c.expires_at, c.hash.clone()), (org.as_str(), Some(T0 + 10), token::hash(&soon.token)));
      assert!(db.tx_now(|tx| Ok(snapshot(tx, T0 + 10)?)).unwrap().tokens.iter().all(|t| t.id != soon.id), "expired: absent");
  }

  #[test]
  fn a_duplicated_and_a_lost_post_count_once_and_two_rooms_are_summed() {
      let (db, _, admin, _) = fixture();
      let m = mint_machine(&db, &admin, "machine-a", None);
      let day = day::utc_day(T0);
      let post = |prefix: &str, bytes: u64| UsageReport { relay_id: "r1".into(), day: day.clone(),
          counters: vec![UsageCounter { token_id: m.id.clone(), room_prefix: prefix.into(), bytes_in: bytes, bytes_out: bytes, splices: 1 }] };
      for r in [post("AAAAAA", 100), post("AAAAAA", 100), /* a later post, an earlier one lost */ post("AAAAAA", 300), post("BBBBBB", 50)] {
          db.tx_now(|tx| record_usage(tx, &r, T0)).unwrap();
      }
      let rows = db.tx_now(|tx| usage(tx, &admin, &day, &day)).unwrap().days;
      assert_eq!(rows.len(), 1);
      assert_eq!((rows[0].bytes_in, rows[0].bytes_out, rows[0].splices), (350, 350, 2));
      assert_eq!(rows[0].handle, "machine-a");
      // A second relay instance (or a relay that lost its state file) adds its own maxima.
      db.tx_now(|tx| record_usage(tx, &UsageReport { relay_id: "r2".into(), ..post("AAAAAA", 10) }, T0)).unwrap();
      assert_eq!(db.tx_now(|tx| usage(tx, &admin, &day, &day)).unwrap().days[0].bytes_in, 360);
  }

  #[test]
  fn usage_ignores_unknown_tokens_and_refuses_malformed_reports() {
      let (db, _, _, _) = fixture();
      let r = UsageReport { relay_id: "r1".into(), day: day::utc_day(T0),
          counters: vec![UsageCounter { token_id: "tunknown00000".into(), room_prefix: "AAAAAA".into(), bytes_in: 1, bytes_out: 1, splices: 1 }] };
      assert_eq!(db.tx_now(|tx| record_usage(tx, &r, T0)).unwrap(), 0);
      for bad in [UsageReport { day: "2026-1-1".into(), ..r.clone() },
                  UsageReport { counters: vec![UsageCounter { room_prefix: "AAAAAAA".into(), ..r.counters[0].clone() }], ..r.clone() }] {
          assert_eq!(db.tx_now(|tx| record_usage(tx, &bad, T0)).unwrap_err().status, 400);
      }
  }
  ```

  ```rust
  // tests/api.rs
  #[tokio::test]
  async fn the_relay_endpoints_need_the_relay_key() {
      let o = TestOrg::start().await;
      o.mint_machine("desk", None);
      let (s, _) = call(&o, &o.admin.token, reqwest::Method::GET, ADMISSION_PATH, None).await;
      assert_eq!(s, 401, "an org token is not the relay key");
      let (s, snap) = call(&o, &o.relay_key, reqwest::Method::GET, ADMISSION_PATH, None).await;
      assert_eq!(s, 200);
      let snap: Snapshot = serde_json::from_value(snap).unwrap();
      assert_eq!(snap.tokens.len(), 1);
      assert!(!serde_json::to_string(&snap).unwrap().contains("dat_org_"), "hashes only");
  }

  #[tokio::test]
  async fn a_post_of_1000_counters_is_accepted() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let day = dat_org::day::utc_day(o.clock.now());
      let counters: Vec<_> = (0..1000).map(|i| json!({"token_id": m.id, "room_prefix": format!("A{i:05}"), "bytes_in": 1, "bytes_out": 1, "splices": 1})).collect();
      let (s, _) = call(&o, &o.relay_key, reqwest::Method::POST, USAGE_PATH, Some(json!({"relay_id": "r1", "day": day, "counters": counters}))).await;
      assert_eq!(s, 200);
      let (_, u) = call(&o, &o.admin.token, reqwest::Method::GET, &format!("/v1/usage?from={day}&to={day}"), None).await;
      assert_eq!(u["days"][0]["splices"].as_u64(), Some(1000));
  }

  #[tokio::test]
  async fn usage_is_admin_only_and_posts_show_up() {
      let o = TestOrg::start().await;
      let m = o.mint_machine("desk", None);
      let day = dat_org::day::utc_day(o.clock.now());
      let body = json!({"relay_id": "r1", "day": day, "counters": [{"token_id": m.id, "room_prefix": "AAAAAA", "bytes_in": 5, "bytes_out": 7, "splices": 1}]});
      assert_eq!(call(&o, &o.relay_key, reqwest::Method::POST, USAGE_PATH, Some(body)).await.0, 200);
      let (s, u) = call(&o, &o.admin.token, reqwest::Method::GET, &format!("/v1/usage?from={day}&to={day}"), None).await;
      assert_eq!((s, u["days"][0]["bytes_out"].as_u64()), (200, Some(7)));
      let alice = o.mint_member("alice", false);
      assert_eq!(call(&o, &alice.token, reqwest::Method::GET, "/v1/usage", None).await.0, 403);
  }
  ```

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing relay`
Expected: FAIL (`relay::snapshot` not found).

- [ ] **Step 3: Implement** `relay.rs` and the routes. `snapshot` selects `kind = 'machine'` rows with `LIVE`, joins `orgs.quotas`. `record_usage` resolves each `token_id` to its org with one prepared statement; counters for unknown ids are skipped and counted in one `eprintln!` per post ("usage: N counters for unknown tokens ignored"; no ids logged). `TestOrg` now passes `relay_key: Some(..)` to `Config` (a fresh base64url key).

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): relay admission snapshot, usage reports and the usage view`.

---

### Task 6: the `dat-org` binary: `serve`, the operator's `admin` commands, retention

**Files:**
- Create: `crates/org/src/main.rs`, `crates/org/src/admin.rs`, `crates/org/src/retention.rs`, `crates/org/tests/cli.rs`
- Modify: `crates/org/src/lib.rs` (`serve` runs retention)

**Interfaces:**
- Consumes: Tasks 2-5.
- Produces:

  ```text
  dat-org serve --listen <addr> --db <path> [--relay-key-file <path>] [--trusted-proxy <ip>]…   # creates the db when missing
  dat-org admin --db <path> [--create] create-org <name> [--handle <h>]  # prints org id, token id and the token once
  dat-org admin --db <path> reset-admins <org>                         # <org>: id or name; prints the new handle and token once
  dat-org admin --db <path> delete-org <org> --yes
  dat-org admin --db <path> quotas <org> [--set <name>=<value>]…       # prints the quotas as JSON; names are RelayQuotas fields
  dat-org admin --db <path> list-orgs                                  # id, name, created, live tokens
  dat-org admin relay-key <path>                                       # writes a new key (0600); refuses an existing file
  ```

  ```rust
  // admin.rs
  pub fn create_org(db: &Db, name: &str, handle: &str, now: i64) -> anyhow::Result<String>;  // the text printed
  pub fn reset_admins(db: &Db, org: &str, now: i64) -> anyhow::Result<String>;
  pub fn delete_org(db: &Db, org: &str) -> anyhow::Result<String>;
  pub fn quotas(db: &Db, org: &str, set: &[(String, u64)], now: i64) -> anyhow::Result<String>; // audit org.quotas when set
  pub fn list_orgs(db: &Db, now: i64) -> anyhow::Result<String>;
  pub fn relay_key(path: &std::path::Path) -> anyhow::Result<String>;
  // retention.rs
  /// Deletes usage before utc_day(now − 395 d) and audit before now − 365 d; returns (usage rows, audit rows) deleted.
  pub fn run(tx: &Transaction, now: i64) -> rusqlite::Result<(usize, usize)>;
  ```

  Every `admin` command refuses a missing `--db` file, naming the path (a mistyped path must not start a new, empty database); `serve` creates it, and `admin --create` creates it for a first `create-org` before `serve` ever ran. `--trusted-proxy <ip>` (repeatable, none by default): only from such a peer is the client IP for the per-IP request cap the last `X-Forwarded-For` entry. Both binaries' top-level commands have `--version` (decision 27). `--relay-key-file` is trimmed and must hold a key of the generated shape (decision 24). `quotas --set` validates per decision 23. `create-org` refuses an id-shaped name (decision 25).

  `serve` logs one line at start (`dat-org listening on <addr>`), one per retention run that deleted anything, and **no request lines** (no IPs, no tokens). A missing `--relay-key-file` logs "no relay key: /v1/relay/* answers 404".

- [ ] **Step 1: Write the failing tests.** `retention.rs` unit test:

  ```rust
  #[test]
  fn retention_keeps_13_months_of_usage_and_a_year_of_audit() {
      let (db, org, admin, _) = fixture();
      let m = mint_machine(&db, &admin, "machine-a", None);
      let now = T0 + 400 * 86400;
      for (age_days, prefix) in [(394, "AAAAAA"), (396, "BBBBBB")] {
          let r = UsageReport { relay_id: "r".into(), day: day::utc_day(now - age_days * 86400),
              counters: vec![UsageCounter { token_id: m.id.clone(), room_prefix: prefix.into(), bytes_in: 1, bytes_out: 1, splices: 1 }] };
          db.tx_now(|tx| crate::relay::record_usage(tx, &r, now)).unwrap();
      }
      db.tx_now(|tx| Ok(audit::write(tx, &org, now - 366 * 86400, "operator", audit::Kind::OrgQuotas, &org, json!({}))?)).unwrap();
      let (u, a) = db.tx_now(|tx| Ok(run(tx, now)?)).unwrap();
      assert_eq!((u, a), (1, 1 + 2 /* org.created and token.minted at T0, 400 days ago */ + 1 /* machine-a's mint */));
  }
  ```

  `tests/cli.rs` runs the binary (`env!("CARGO_BIN_EXE_dat-org")`) on a tempdir database:
  - `create_org_prints_the_token_once_and_list_orgs_shows_it`: `admin --db D --create create-org acme` exits 0; stdout has `org o…`, `token dat_org_o…`; `list-orgs` lists `acme` with `1` live token and never prints a token.
  - `reset_admins_by_name_prints_a_fresh_handle`: stdout has `admin-reset-` and a new token; the old token is refused by `rules::authenticate` on the same file.
  - `quotas_set_and_show`: `quotas acme --set rooms_per_org=40` prints JSON with `"rooms_per_org": 40`; an unknown name exits non-zero naming the valid ones.
  - `delete_org_needs_yes`: without `--yes` exits non-zero and changes nothing; with it `list-orgs` is empty and the `tokens`, `handles`, `audit`, `usage` tables have no row of that org.
  - `relay_key_is_0600_and_never_overwritten`: mode `0o600`, 43 base64url chars plus a newline; a second call exits non-zero.
  - `quotas_are_validated`: `--set room_rate=0`, `--set room_burst=1000`, `--set rooms_per_org=4294967296` each exit non-zero naming the field; `quotas acme` afterwards shows the defaults.
  - `an_id_shaped_org_name_is_refused`: `create-org oaaaaaaaaaaaa` exits non-zero.
  - `version_is_answered`: `dat-org --version` exits 0.
  - `serve_answers_on_loopback`: spawns `serve --listen 127.0.0.1:0 --relay-key-file <the file relay-key wrote>` … (the binary prints the bound address on stderr's first line; the test reads it), `GET /v1/whoami` with the created token answers 200, and `GET /v1/relay/admission` with the file's trimmed content answers 200 (decision 24); the child is killed and waited on at the end of the test (`kill_on_drop`).

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing --test cli`
Expected: FAIL (no binary target).

- [ ] **Step 3: Implement** `main.rs` with clap (`Serve`, `Admin { db, action }`, `RelayKey` nested under `admin` without `--db`), `admin.rs` and `retention.rs`; `serve` spawns `retention::run` at start and on a 6 h interval through `db.tx`. `relay_key` writes with `OpenOptions::create_new(true).mode(0o600)`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing`
Expected: PASS. `pgrep -af dat-org` shows nothing afterwards.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): dat-org serve and the operator's admin commands`.

---

### Task 7: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing` and `CARGO_HOME=/tmp/ch cargo test -p dat-org --no-default-features` pass; `CARGO_HOME=/tmp/ch cargo test --workspace` still passes (nothing else changed but the workspace lists).
- [ ] `CARGO_HOME=/tmp/ch cargo clippy -p dat-org --all-targets --all-features -- -D warnings` is clean; the workspace clippy diff against `/tmp/r3a-clippy-base.txt` shows no added lines.
- [ ] `grep -rn 'eprintln\|println' crates/org/src` — no line prints a token, a hash or the relay key (read each).
- [ ] `grep -rn 'release\.' crates/org/src` — only `audit::Kind`'s reserved variants; no store table or endpoint exists (`grep -n 'items\|releases\|blobs' crates/org/src/db.rs` finds nothing).
- [ ] Every row of the Spec coverage table below names a test that exists; list the mapping in the PR body.
- [ ] `pgrep -af dat-org` shows nothing you started.

## Spec coverage (self-review)

| Spec item | Task / test |
|---|---|
| §7.5 Service: `crates/org`, `dat-org`, axum + SQLite, MIT | T1 (crate, license), T4 (`app`), T6 (binary) |
| §7.5 Orgs: `admin create-org` prints the first admin token once | T2 `create_org_prints_one_admin_token_and_audits`, T6 `create_org_prints_the_token_once…` |
| §7.5 Orgs: deleting an org removes its data within 30 days | T6 `delete_org_needs_yes` (immediate delete; backups: R3d docs) |
| §7.5 Token record (every field) | T2 schema (`tokens`, `last_used_at`, `revoked_at`) |
| §7.5 Token format, shown once, SHA-256 only, org id in the prefix | T1 `a_token_names_its_org…`, T2 `create_org…` (hash only), T4 `a_bad_revoked_or_expired_token…` (never echoed) |
| §7.5 Kinds and scopes; no token holds `relay` and `store` | T1 enums, T2 `an_admin_cannot_mint_a_second…` (machine `relay` only), `insert_token`'s assertion |
| §7.5 Handles row `{org, handle, kind, created_at, recovered}` | T2 schema, `recovery_is_refused…` (`recovered` list) |
| §7.5 Admins mint only the first token of a member handle | T2 `an_admin_cannot_mint_a_second…`, `a_member_handle_without_a_live_token_is_recovered_not_minted` |
| §7.5 `tokens/self`, scopes at most the caller's; own listing; own plain revoke | T2 `a_store_member_mints_a_successor…`, T3 `a_member_revokes_its_own_old_token…` |
| §7.5 No scope changes in v1 (promotion via revoke + recover `--admin`) | T3 `reset_admins_mints_fresh_handles…` (recover with admin), T2 `recovery_is_refused…` (not inherited) |
| §7.5 Recovery refused while live (lists id, created_by, last_used_at), audited | T2 `recovery_is_refused…`, T4 `mint_list_revoke_round_trip…` (`live` in the body) |
| §7.5 Recovery marks later releases | T2 (`handles.recovered` written); the release field is spec B |
| §7.5 Machine handles: a new token at any time | T2 `an_admin_cannot_mint_a_second…` |
| §7.5 Expiry: optional, no default, fails like revoked | T2 `an_expired_token_is_unauthorized…`, T4 `a_bad_revoked_or_expired_token_gets_the_same_401`, T5 snapshot excludes expired |
| §7.5 Revocation: plain by admin / own member; compromised admin-only | T3 `a_member_revokes_its_own_old_token_but_not_others_nor_compromised` |
| §7.5 Compromised cascade on a member handle incl. `tokens/self` successors | T3 `compromised_revokes_the_successor…` |
| §7.5 Compromised clears marks, lists actions, accepted on revoked tokens | T3 `compromised_on_an_already_revoked_token…` (marks seam empty), `compromised_revokes_the_successor…` (actions) |
| §7.5 Compromised machine token: that token only | T3 `a_compromised_machine_token_revokes_that_token_only` |
| §7.5 Last live admin: plain refused, also own | T3 `the_same_handle_plain_revokes_the_first_but_not_the_last_admin_token` |
| §7.5 Compromised may leave no admin; hint to `reset-admins` | T3 `a_sole_admin_handle_with_two_tokens…` |
| §7.5 Break glass: `reset-admins`, fresh `admin-reset-<yyyymmdd>-<n>`, audit | T3 `reset_admins_mints_fresh_handles…`, T6 `reset_admins_by_name…` |
| §7.5 API table (all non-store rows) | T4 routes and tests, T5 relay/usage routes |
| §7.5 Quotas per org, §7.3 defaults | T1 `defaults_are_the_spec_quotas…`, T5 snapshot quotas, T6 `quotas_set_and_show` |
| §7.5 Data kept: usage 13 months, audit 1 year | T6 `retention_keeps_13_months…` |
| §7.4 Snapshot `{issued_at, tokens:[{hash,id,org,quotas,expires_at}]}`, live relay tokens only | T5 `the_snapshot_holds_live_relay_tokens_only…`, `the_relay_endpoints_need_the_relay_key` |
| §7.4 Usage: max per key, duplicates and lost posts count once, two rooms summed | T5 `a_duplicated_and_a_lost_post_count_once…` |
| §12 "org handles" (each bullet) | T2/T3 tests named above; "logout --forget" is R3d |
| Ruling: machine tokens never `admin`, never `relay`+`store` | T2 `an_admin_cannot_mint_a_second…` (machine+admin 400, `is_admin`), decision 20 |
| Ruling: `TestOrg::stop` cuts warm connections | T4 `stop_cuts_warm_connections_and_restart_serves_again` |
| Usage posts fit the body limit | T5 `a_post_of_1000_counters_is_accepted`, decision 22 |
| Spec B seams: audit kinds, `store` scope, marks hook | T1 `Scope::Store`, T2 `audit::Kind` reserved variants, `marks::clear_set_by` |

## Execution order and parallelism

- Tasks 1 → 2 → 3 → 4 → 5 → 6 → 7, in order (each extends `rules.rs` or the router).
- R3b may start its Task 1 once this plan's Task 1 is merged into the branch (it needs only `dat_org::wire` and `clock`); its fetch and usage tasks need Task 5's `TestOrg` relay key and `set_usage_delay`. R3d's client tasks need Task 5; R3c's end-to-end task needs **Task 6** (`admin::quotas`).
