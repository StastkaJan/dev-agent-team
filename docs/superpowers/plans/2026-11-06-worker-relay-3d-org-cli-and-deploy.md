# Worker relay, Plan R3d: `dat org` on the laptop, the bare-metal deploy, and the docs

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:**
- `dat org login|logout [--forget]|whoami`, `dat org token create|self|recover|list|revoke [--compromised]`, `dat org usage`, `dat org audit`: the one CLI of spec §7.5, storing the link in `data/org/org.json` and the token in `data/org/token` (0600), never in profile YAML, `.env` or `config/`;
- `scripts/deploy-org-relay.sh`: builds release binaries of `dat-org` and `dat-relay` and installs them, their configuration (systemd units, the relay service key, a journald retention drop-in and a Caddy TLS-proxy example) on a host over SSH, then restarts the units. Host, domains and paths are arguments or a config file; `--dry-run` prints every command and runs none;
- the docs: `docs/org.md` (operating `dat-org`, the data it keeps, and the privacy note), `docs/relay.md` (the hosted pair), `docs/features/workers.md` and `docs/MANUAL.md` (the token steps for a worker, `dat org`), and an opt-in hosted mode of `scripts/worker-relay-e2e.sh`.

**Architecture:**
- `crates/dat/src/org/`: `files.rs` (client storage and the spec B seam for `--forget`), `client.rs` (`OrgClient`: reqwest against the §7.5 API, R3a's `wire` types, errors as `OrgError`), `cli.rs` (each command as a function returning its text, with injectable confirmation). `main.rs` dispatches `dat org` before the state DB opens, as it does `dat remote` (`main.rs:741-760`): no profile, no DB.
- Token files are R3a's `TokenFile` (JSON, 0600); `--out` writes one, and both `dat org login --token-file` and the worker's `relay init|token --token-file` (R3c) read them.
- The deploy script renders templates from `deploy/org-relay/` into a local staging dir, ships it with `scp`, and runs one generated `install.sh` with `sudo` on the host. Every action that leaves the staging dir goes through one `run` function, which `--dry-run` turns into an `echo`.

**Tech Stack:** Rust 2021, tokio, reqwest 0.12 (workspace), clap 4, `dat-org` (lib; `testing` in dev-dependencies); bash, OpenSSH (`ssh`, `scp`), systemd ≥ 247 (`LoadCredential`, `LogNamespace`), Caddy 2 (example only).

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R3d covers:

| Section | Covers |
|---|---|
| §7.5 Client storage, Laptop | `dat org login --url --token-file` → `whoami` → `org.json` + `token` (0600); another org refused ("this install is linked to org X"); `logout` keeps `org.json`; `logout --forget` refused while store items from that org are installed (seam) |
| §7.5 CLI | every command but `verify|unverify` (spec B) |
| §7.5 Revocation (CLI side) | `--compromised` lists the tokens and asks `y/N`; "this leaves <org> with no admin token"; the `reset-admins` hint; the audit actions |
| §7.5 Rotation (laptop) | `token self`, `login` with the new one, `token list`, `token revoke <old>` |
| §7.5 Data kept, privacy note | `docs/org.md`; the relay's 14-day logs in the deployment (journald retention, the proxy's log roll) |
| §7.2 hosted relay URL, TLS proxy | the deploy script and the Caddy example; `docs/relay.md` |
| §14 R3 "hosted deployment" | replaced by the bare-metal script (user decision U2) |
| §12 Unit "`logout --forget` is refused while store items from that org are installed" | Task 1 |
| §12 Acceptance 7 (manual) | the steps in `docs/features/workers.md`; automated in R3c Task 4 and in the opt-in script |
| §11 "Not in the app in v1: org token administration" | nothing in the app; CLI only |

**Depends on:** R3a (all; `TestOrg` in tests), R3b (the relay flags the units use), R3c Task 2 (the worker commands the docs describe). Tasks 1-2 need only R3a.

## Decisions

| # | Decision | Why |
|---|---|---|
| U1 | `crates/org` (binary `dat-org`) lives in this repo, MIT. | User decision (spec §15 Q5). |
| U2 | Hosted deployment is **out of R3**. Instead, `scripts/deploy-org-relay.sh` builds `dat-org` and `dat-relay` in release mode and copies them, the relay service key, systemd units, a journald drop-in and a TLS-proxy example to an SSH host, then restarts the units. Domain, host and paths are arguments or config, never hard-coded. **Nothing in any test or task runs it against a real host**: its test runs `--dry-run` with stub `ssh`/`scp`/`cargo`/`sudo` that fail if called. | User decision. |
| U3 | Quota defaults are §7.3's, set per org in the service (`dat-org admin quotas` to change them). | User decision. |
| 1 | `--expires <YYYY-MM-DD>` means "valid through that UTC day": `expires_at = day_start(date) + 86 400`. A date that isn't in the future is refused before any call. | People name the last day a token works; the service takes unix seconds (R3a decision 6). |
| 2 | Without `--out`, a minted token is printed once, on its own line (`token dat_org_…`), with its id, handle, scopes and expiry, and "shown once: store it now". With `--out <file>` it is written as a JSON `TokenFile` (mode 0600, `create_new`: an existing file is refused, checked before the API call so nothing is minted) and only the id is printed. | §7.5 "shown once at creation"; a file is what `--token-file` reads, and keeping the token out of the terminal keeps it out of scrollback. |
| 3 | `token create --machine --handle desk-pc` mints for `machine-desk-pc` (the prefix is added when missing); `--admin` and `--machine` exclude each other. | §7.5 "Handle: `machine-<name>`". |
| 4 | `revoke --compromised` previews before the call: it lists the tokens it will revoke (the target, plus every live token of its handle for a member), and when no other live admin token would remain says "this leaves <org> with no admin token". It asks `[y/N]` on a terminal, and without a terminal requires `--yes`. After the call it prints the revoked ids, the cleared marks (none until spec B), the revoked tokens' audit actions (kind, time, subject), and the service's hint. | §7.5: "the CLI lists them and asks `y/N` first", "The CLI's `y/N` list says so". The preview is computed from `GET /v1/tokens` (an admin sees all). |
| 5 | `logout --forget` asks `files::bound_items(root, org_id)`; R3's body reads `data/installed.json` when it exists (spec B §7.7: entries whose `source.store.org_id` equals the linked org) and returns their ids, and returns nothing for resumable runs (spec B §9 pins); plan B3 extends it. With items the refusal lists them, each with `dat store remove <id>`. | §12 asks for the refusal; the store doesn't exist in R3, but the seam and its test do. |
| 6 | `login` refuses, before any network call: a token whose org prefix differs from a linked `org.json` ("this install is linked to org <name> (<id>); `dat org logout --forget` first"); then, after `whoami`: a `machine` token ("a machine token belongs on a worker: `dat worker connector relay token --token-file <f>` there"), and a `whoami.org_id` that differs from the token's prefix. | §7.5; D17 (laptops never hold `relay`). |
| 7 | The org URL must be `https://`, or `http://` on `127.0.0.1`, `[::1]` or `localhost` (tests, and an operator on the host). **Ruling (grill r1):** `OrgClient`'s reqwest client is built with `.no_proxy()` and `.redirect(Policy::none())`; a 3xx answer is an error naming the status. | The bearer token must not cross the network in clear, and reqwest would otherwise follow an https → http redirect on the same host with the `Authorization` header, or route loopback test calls through a developer's proxy (codex I2, claude-cd M9). |
| 8 | `dat org` output is text by default; `whoami`, `token list`, `usage`, `audit` take `--json` (the wire types as they are). Errors print the service's `code` and `message` ("handle_live: … live tokens: t… (created by t…, last used …)"). | Consistent with `dat worker … --json`; the codes are stable (R3a decision 7). |
| 9 | **Ruling (grill r1):** the deploy runs the two services as **separate unprivileged system users**, `dat-org` and `dat-relay` (created by `install.sh` when missing, no login shell, no home), with `StateDirectory=dat-org` / `dat-relay` (so `/var/lib/dat-org/org.db` owned by `dat-org` and `/var/lib/dat-relay/admission.json` owned by `dat-relay`), `InaccessiblePaths=/var/lib/dat-org` on `dat-relay.service`, the key through `LoadCredential=relay.key:<etc>/relay.key` (root-owned 0600 on disk), `dat-relay` → `dat-org` over `http://127.0.0.1:<org port>`, and `LogNamespace=dat` with `/etc/systemd/journald@dat.conf` `MaxRetentionSec=14day`. The operator runs `sudo -u dat-org <prefix>/bin/dat-org admin --db /var/lib/dat-org/org.db …`. The Caddy example logs each site to its own file, kept 14 days (`roll_keep_for 336h`), and **never logs `X-Dat-Relay-Secret` or `Authorization`** (a `format filter` deleting both request headers on both sites). | Spec §7.2 and §7.5: relay logs 14 days, IPs included (the proxy's access log has the IPs; the relay logs none). The relay parses untrusted traffic: a compromise of it must not reach `org.db` (claude-cd I3, codex). Room secrets and tokens must not sit in log files (claude-cd I4). |
| 10 | The script never installs or reloads the TLS proxy: it copies `Caddyfile.example` to `<etc>` and prints how to use it. | A host may already run a proxy for other sites; replacing its config is not ours to do. |
| 12 | Login, logout and every read of the link take the store lock of `data/org/` (`dat_remote::server::store::lock`, `store.rs:58-69`). `login` checks the binding before the network call (fast refusal) **and again under the lock** when it commits, and writes `org.json` and `token` inside that one lock; `OrgClient::from_root` reads both under the lock and refuses a stored token whose org prefix differs from `org.json`'s. | Two concurrent logins for different orgs must never both bind, nor leave `org.json` of one org with the token of another (codex I10). |
| 13 | **Ruling (grill r1), the remote installer:** `install.sh` starts with `set -eu`, resolves its own directory (`S=$(cd "$(dirname "$0")" && pwd)`) and uses only absolute source paths under `$S`; before anything else it checks for the marker file `$S/.dat-deploy-stage` (written by the stage step) and exits 1 "not a dat deploy staging dir" without removing anything when it is missing; then a `trap 'rm -rf "$S"' EXIT` always removes the staging dir with the key copy, on success and failure; the remote staging dir is created under the deploying user's home (`~/.dat-deploy.XXXXXX`), not `/tmp`, so a `noexec` `/tmp` doesn't stop the `--version` check; the remote command adds `rc=$?; rm -rf "$REMOTE"; exit $rc` in case `sudo` itself fails. Before any restart it runs `"$S/bin/dat-org" --version` and `"$S/bin/dat-relay" --version` and aborts when either fails (a glibc mismatch). | claude-cd I2, M7; codex I11. |
| 14 | Inputs are validated against a safe grammar instead of escaped: `PREFIX`/`ETC` match `^/[A-Za-z0-9._/-]+$` (no spaces, no shell or sed metacharacters), `HOST` matches `^[A-Za-z0-9][A-Za-z0-9._@:-]*$` (never starting with `-`), domains as before, ports 1-65535. `--config` is parsed line by line (`KEY=value`, only the listed keys, `#` comments), never `source`d. Every `ssh`/`scp` call puts `--` before the host. The script has `--help`. The build doesn't set `CARGO_HOME`, and binaries are taken from `${CARGO_TARGET_DIR:-target}/release`. A dry run always stages a placeholder key, never a copy of an existing key file. | codex I12; claude-cd M6, M7, M8. |
| 11 | The hosted variant of `scripts/worker-relay-e2e.sh` (`RELAY_TOKENS=1`) starts `dat-org` and `dat-relay --admission-url` on loopback, creates an org, logs the laptop root in, mints a machine token with `dat org token create --machine --out`, and runs the existing faults; it is opt-in like the script itself (`DAT_WORKER_E2E=1`, Haiku credentials). | §12's integration rows through real binaries; the in-process test (R3c Task 4) covers the same without credentials. |
| 15 | **Ruling (final review):** `--compromised` never reads the whole inventory (the client refuses an answer over 1 MiB). The service adds `GET /v1/tokens/{id}` (admin; the token plus `admins_left`, the count of live admin tokens a compromised revoke of it leaves, never a list: a stolen admin token can mint thousands of admins) and `GET /v1/tokens?handle=<h>&live=true` (each optional; a member may name only its own handle); the preview reads the target and `?handle=<its handle>&live=true`, and warns "no admin token" when `admins_left` is 0. `dat org token list` shows live tokens (`?live=true`) unless `--all`. `tokens/self` refuses a 21st live token of a handle (`409 too_many`, naming `dat org token list` and `revoke`), and a compromised revoke returns the newest 500 actions with `actions_omitted` for the rest. A non-id `<id>` (not `t` + 12 base32) is refused locally, never sent. | A stolen member token, or long rotation history, must not be able to stop the incident command. |

## Left to later plans

- **Spec B, plan B3:** `dat org verify|unverify`, Settings → Organization, the store's items in `bound_items`, resumable-run pins.
- **Follow-up:** a managed hosted deployment (domain and region, spec §15 Q1), backups of `org.db` (the docs state the 30-day rule they must follow).

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands** (one filter; `dat` has no lib target): `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat org::`, `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli org`, `CARGO_HOME=/tmp/ch cargo test -p dat-org --features testing --test deploy`. A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real:** laptop roots in `tempfile` dirs; `TestOrg` in-process on loopback; the deploy test runs `--dry-run` with stub commands that record their argv and exit 1, and asserts nothing was called. No network beyond loopback, no `systemctl`, no `~/.local/share`, **no real SSH host**. The deploy script is never run without `--dry-run` by an implementer.
- **No secret in argv, logs or errors:** tokens come from files or stdin; no output except `token create|self|recover` without `--out` prints a token.
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat -p dat-org --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r3d-clippy-base.txt`; after each task the same into `/tmp/r3d-clippy-now.txt` and `diff`. Added lines are yours. `shellcheck scripts/deploy-org-relay.sh` is clean when `shellcheck` is installed (say so in the PR when it isn't).
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a fresh, uniquely named file with the Write tool and committed with `git commit -F <file>` as its own Bash command; check with `git log -1 --oneline`; the message ends with a blank line and `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -af 'dat-org|dat-relay|deploy-org-relay'` shows nothing you started.

---

### Task 1: the laptop's org link: `files`, `OrgClient`, `login`, `logout [--forget]`, `whoami`

**Files:**
- Create: `crates/dat/src/org/mod.rs`, `crates/dat/src/org/files.rs`, `crates/dat/src/org/client.rs`, `crates/dat/src/org/cli.rs`
- Modify: `crates/dat/src/main.rs` (`mod org;` beside the module list :1-27; `Cmd` :50-234 gains `Org`; dispatch before `db::open` :760), `crates/dat/Cargo.toml` (if R3c Task 2 hasn't: `dat-org = { path = "../org", default-features = false }`, dev `dat-org = { path = "../org", features = ["testing"] }`)

**Interfaces:**
- Consumes: R3a's `dat_org::{wire::*, token::{org_of, read_token_file}, day}`, `dat_org::testing::TestOrg`.
- Produces:

  ```rust
  // org::files
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Linked { pub url: String, pub org_id: String, pub org_name: String, pub handle: String }
  pub fn dir(root: &Path) -> PathBuf;                       // <root>/data/org (0700)
  pub fn linked(root: &Path) -> Result<Option<Linked>>;     // org.json
  pub fn token(root: &Path) -> Result<Option<String>>;      // data/org/token
  /// org.json and token, each written atomically with mode 0600, both inside one store lock; refused when a
  /// different org is linked by then (decision 12).
  pub fn save(root: &Path, l: &Linked, token: &str) -> Result<()>;
  /// Deletes the token only; Ok(false) when there was none.
  pub fn forget_token(root: &Path) -> Result<bool>;
  /// Deletes token and org.json.
  pub fn forget_all(root: &Path) -> Result<()>;
  /// Decision 5: installed items (and, from spec B on, resumable runs) bound to `org_id`.
  pub fn bound_items(root: &Path, org_id: &str) -> Result<Vec<String>>;

  // org::client
  #[derive(Debug)]
  pub struct OrgError { pub status: u16, pub body: dat_org::wire::ErrorBody }   // Display: "<code>: <message>[ live tokens: …]"
  impl std::error::Error for OrgError {}
  /// `http` is built with `.no_proxy()` and `.redirect(Policy::none())` (decision 7).
  pub struct OrgClient { url: String, token: String, http: reqwest::Client }
  impl OrgClient {
      /// Decision 7's URL check; trailing `/` trimmed.
      pub fn new(url: &str, token: &str) -> Result<OrgClient>;
      /// From org.json and the stored token, read under the store lock (decision 12), with the "not linked" /
      /// "logged out" texts; a token of another org than org.json's is an error.
      pub fn from_root(root: &Path) -> Result<OrgClient>;
      pub async fn whoami(&self) -> Result<Whoami>;
      pub async fn mint(&self, r: &MintRequest) -> Result<Minted>;
      pub async fn mint_self(&self, r: &SelfRequest) -> Result<Minted>;
      pub async fn recover(&self, handle: &str, r: &RecoverRequest) -> Result<Minted>;
      pub async fn list(&self) -> Result<TokenList>;
      pub async fn revoke(&self, id: &str, compromised: bool) -> Result<Revoked>;
      pub async fn usage(&self, from: &str, to: &str) -> Result<UsageList>;
      pub async fn audit(&self, since: i64) -> Result<AuditList>;
  }

  // org::cli
  pub async fn login(root: &Path, url: &str, token_file: &Path) -> Result<String>;  // `-`: stdin
  pub fn logout(root: &Path, forget: bool) -> Result<String>;
  pub async fn whoami(root: &Path, json: bool) -> Result<String>;
  ```

  `main.rs`:

  ```rust
  /// The org service: link this install and manage tokens (relay spec §7.5).
  Org { #[command(subcommand)] action: OrgCmd },

  #[derive(Subcommand)]
  enum OrgCmd {
      /// Link this install to an org with a member token file (`-`: stdin).
      Login { #[arg(long)] url: String, #[arg(long, value_name = "FILE")] token_file: PathBuf },
      /// Delete the token; `--forget` also unlinks the org.
      Logout { #[arg(long)] forget: bool },
      /// The org, handle, scopes, expiry and quotas of this install's token.
      Whoami { #[arg(long)] json: bool },
      /// Mint, list and revoke tokens (Task 2).
      Token { #[command(subcommand)] action: OrgTokenCmd },
      /// Relay bytes and splices per token per day (admin; Task 2).
      Usage { #[arg(long)] from: Option<String>, #[arg(long)] to: Option<String>, #[arg(long)] json: bool },
      /// Token and recovery events (admin; Task 2).
      Audit { #[arg(long)] since: Option<String>, #[arg(long)] json: bool },
  }
  ```

  Texts: login prints `linked to <org name> (<org id>) as <handle> [<scopes>]`; whoami prints `org`, `handle`, `kind`, `scopes`, `token`, `expires` (or `no expiry`), `relay quotas: rooms 2/token, 20/org, …`, `relay bytes today`; logout prints `logged out of <org>; org.json kept (installed store items name it)`; `--forget` prints `unlinked from <org>`.

- [ ] **Step 1: Write the failing tests** in `org/cli.rs` and `org/files.rs` (each with a `tempfile` laptop root and `TestOrg::start()`):

  ```rust
  async fn member_file(o: &TestOrg, handle: &str, dir: &Path) -> PathBuf {
      let m = o.mint_member(handle, false);
      let p = dir.join(format!("{handle}.token"));
      std::fs::write(&p, serde_json::to_vec(&dat_org::wire::TokenFile::from(&m)).unwrap()).unwrap();
      p
  }

  #[tokio::test]
  async fn login_writes_org_json_and_a_0600_token_and_whoami_reads_them() {
      let o = TestOrg::start().await;
      let root = tempfile::tempdir().unwrap();
      let f = member_file(&o, "alice", root.path()).await;
      let out = login(root.path(), &o.url, &f).await.unwrap();
      assert!(out.contains("linked to acme") && out.contains("as alice"), "{out}");
      let l = files::linked(root.path()).unwrap().unwrap();
      assert_eq!((l.org_name.as_str(), l.handle.as_str(), l.org_id.as_str()), ("acme", "alice", o.org_id.as_str()));
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(std::fs::metadata(files::dir(root.path()).join("token")).unwrap().permissions().mode() & 0o777, 0o600);
      assert!(!std::fs::read_to_string(files::dir(root.path()).join("org.json")).unwrap().contains("dat_org_"));
      assert!(whoami(root.path(), false).await.unwrap().contains("handle alice"));
  }

  #[tokio::test]
  async fn a_token_of_another_org_is_refused_before_any_call() {
      let o = TestOrg::start().await;
      let root = tempfile::tempdir().unwrap();
      login(root.path(), &o.url, &member_file(&o, "alice", root.path()).await).await.unwrap();
      let other = o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now())).unwrap();
      let p = root.path().join("other.token");
      std::fs::write(&p, &other.token).unwrap();
      let e = login(root.path(), "http://127.0.0.1:9", &p).await.unwrap_err().to_string(); // port 9: nothing listens
      assert!(e.contains("this install is linked to org acme"), "{e}");
  }

  #[tokio::test]
  async fn a_machine_token_is_refused_on_a_laptop() {
      let o = TestOrg::start().await;
      let root = tempfile::tempdir().unwrap();
      let m = o.mint_machine("desk", None);
      let p = root.path().join("m.token");
      std::fs::write(&p, &m.token).unwrap();
      let e = login(root.path(), &o.url, &p).await.unwrap_err().to_string();
      assert!(e.contains("relay token --token-file"), "{e}");
      assert!(files::linked(root.path()).unwrap().is_none());
  }

  #[tokio::test]
  async fn logout_keeps_the_binding_and_forget_drops_it() {
      let o = TestOrg::start().await;
      let root = tempfile::tempdir().unwrap();
      login(root.path(), &o.url, &member_file(&o, "alice", root.path()).await).await.unwrap();
      logout(root.path(), false).unwrap();
      assert!(files::token(root.path()).unwrap().is_none());
      assert!(files::linked(root.path()).unwrap().is_some());
      assert!(whoami(root.path(), false).await.unwrap_err().to_string().contains("dat org login"));
      logout(root.path(), true).unwrap();
      assert!(files::linked(root.path()).unwrap().is_none());
  }

  // files.rs
  #[test]
  fn forget_is_refused_while_store_items_from_that_org_are_installed() {
      let root = tempfile::tempdir().unwrap();
      std::fs::create_dir_all(root.path().join("data")).unwrap();
      std::fs::write(root.path().join("data/installed.json"), serde_json::to_vec(&serde_json::json!({
          "alice/pdf-forms": {"kind": "skill", "source": {"store": {"org_id": "oaaaaaaaaaaaa"}}},
          "git:host/x": {"kind": "package", "source": {"git": {"url": "https://host/x", "ref": "main", "subdir": ""}}},
          "bob/other": {"kind": "skill", "source": {"store": {"org_id": "obbbbbbbbbbbb"}}}
      })).unwrap()).unwrap();
      assert_eq!(bound_items(root.path(), "oaaaaaaaaaaaa").unwrap(), ["alice/pdf-forms"]);
      save(root.path(), &Linked { url: "https://org.example".into(), org_id: "oaaaaaaaaaaaa".into(), org_name: "acme".into(), handle: "alice".into() },
           &dat_org::token::new_token("oaaaaaaaaaaaa")).unwrap();
      let e = super::super::cli::logout(root.path(), true).unwrap_err().to_string();
      assert!(e.contains("alice/pdf-forms") && e.contains("dat store remove alice/pdf-forms"), "{e}");
      assert!(linked(root.path()).unwrap().is_some(), "nothing changed");
      std::fs::remove_file(root.path().join("data/installed.json")).unwrap();
      assert!(bound_items(root.path(), "oaaaaaaaaaaaa").unwrap().is_empty(), "no file: nothing installed");
  }

  #[tokio::test]
  async fn two_concurrent_logins_for_different_orgs_bind_once() {
      let o = TestOrg::start().await;
      let other = o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now())).unwrap();
      let root = tempfile::tempdir().unwrap();
      let a = member_file(&o, "alice", root.path()).await;
      let b = root.path().join("b.token");
      std::fs::write(&b, serde_json::to_vec(&dat_org::wire::TokenFile::from(&other)).unwrap()).unwrap();
      for _ in 0..10 {
          let _ = logout(root.path(), true);
          let (ra, rb) = tokio::join!(login(root.path(), &o.url, &a), login(root.path(), &o.url, &b));
          assert!(ra.is_ok() != rb.is_ok(), "exactly one binds: {ra:?} {rb:?}");
          let l = files::linked(root.path()).unwrap().unwrap();
          let t = files::token(root.path()).unwrap().unwrap();
          assert_eq!(dat_org::token::org_of(&t), Some(l.org_id.as_str()), "org.json and token agree");
      }
  }

  // client.rs
  #[tokio::test]
  async fn a_redirect_is_not_followed_with_the_token() {
      // A loopback server answering `307 Location: http://127.0.0.1:<second>/v1/whoami`; the second counts hits.
      let (first, second_hits) = redirecting_server().await;
      let e = OrgClient::new(&format!("http://{first}"), "dat_org_x").unwrap().whoami().await.unwrap_err();
      assert!(e.to_string().contains("307"), "{e:#}");
      assert_eq!(second_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
  }

  #[test]
  fn org_urls_must_be_https_or_loopback() {
      for ok in ["https://org.example", "http://127.0.0.1:8788/", "http://[::1]:1", "http://localhost:2"] { assert!(OrgClient::new(ok, "t").is_ok(), "{ok}"); }
      for bad in ["http://org.example", "ftp://x", "org.example"] { assert!(OrgClient::new(bad, "t").is_err(), "{bad}"); }
  }
  ```

  And in `tests/worker_cli.rs`: `org_help_lists_the_commands` — `dat org --help` lists `login`, `logout`, `whoami`, `token`, `usage`, `audit`, and `dat org login --help` mentions `--token-file` (no `--token`).

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat org::`
Expected: FAIL (module `org` not found).

- [ ] **Step 3: Implement.** (`redirecting_server()` in the test module: two `TcpListener`s on `127.0.0.1:0` answering raw HTTP/1.1, as R3b Task 2's helper.) Storage uses `dat_remote::server::store::{ensure_dir, lock, write_atomic}` under one lock per mutation (decision 12), (0600 files in a 0700 dir, as the worker's files do, `worker/connector/files.rs:63-66`). `OrgClient` maps a non-2xx answer's `ApiError` body to `OrgError` (a body that doesn't parse becomes `OrgError { status, body: { code: "http", message: <status text> } }`). `main.rs` dispatches `Cmd::Org` right after the `Cmd::Remote` block, printing each function's text.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat org:: && CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli org`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): dat org login, logout and whoami`.

---

### Task 2: `dat org token …`, `usage`, `audit`

**Files:**
- Modify: `crates/dat/src/org/cli.rs`, `crates/dat/src/main.rs` (`OrgTokenCmd`, dispatch)

**Interfaces:**
- Consumes: Task 1.
- Produces:

  ```rust
  // main.rs
  #[derive(Subcommand)]
  enum OrgTokenCmd {
      /// Mint the first token of a new handle, or a token for a machine handle (admin).
      Create { #[arg(long)] handle: String,
               #[arg(long, conflicts_with = "machine")] admin: bool,
               /// A worker's relay token: handle `machine-<handle>`.
               #[arg(long)] machine: bool,
               /// The last UTC day the token works (YYYY-MM-DD).
               #[arg(long)] expires: Option<String>,
               /// Write a token file (0600) instead of printing the token.
               #[arg(long)] out: Option<PathBuf> },
      /// Another token for your own handle (another laptop, or a successor before an expiry).
      #[command(name = "self")]
      SelfToken { #[arg(long)] expires: Option<String>, #[arg(long)] out: Option<PathBuf> },
      /// Mint a token for a member handle with no live token (admin).
      Recover { #[arg(long)] handle: String, #[arg(long)] admin: bool, #[arg(long)] expires: Option<String>, #[arg(long)] out: Option<PathBuf> },
      /// Tokens of the org (admin) or of your handle.
      List { #[arg(long)] json: bool },
      /// Revoke a token; --compromised (admin) revokes every live token of its handle.
      Revoke { id: String, #[arg(long)] compromised: bool, #[arg(long)] yes: bool },
  }

  // org::cli
  /// Decision 1: the end of that UTC day; refused unless after `now`.
  pub fn parse_expires(date: &str, now: i64) -> Result<i64>;
  pub enum Mint<'a> { Create { handle: &'a str, admin: bool, machine: bool }, SelfToken, Recover { handle: &'a str, admin: bool } }
  pub async fn token_mint(root: &Path, m: Mint<'_>, expires: Option<&str>, out: Option<&Path>) -> Result<String>;
  pub async fn token_list(root: &Path, json: bool) -> Result<String>;
  /// `confirm(question)` answers the y/N (decision 4); main passes a terminal prompt, or `|_| yes` with `--yes`,
  /// and refuses without a terminal and without `--yes`.
  pub async fn token_revoke(root: &Path, id: &str, compromised: bool, confirm: &mut dyn FnMut(&str) -> bool) -> Result<String>;
  pub async fn usage(root: &Path, from: Option<&str>, to: Option<&str>, json: bool) -> Result<String>;
  pub async fn audit(root: &Path, since: Option<&str>, json: bool) -> Result<String>;
  ```

  `token list` prints one row per token: `id  handle  kind  scopes  created  expires  last used  revoked`, with "(this token)" on the caller's own row (matched by `whoami.token_id`). `usage` prints `day  handle  token  in  out  splices`, sizes in KiB/MiB/GiB; defaults to the last 30 days; with no rows it prints `no relay usage from <from> to <to>`. `audit` prints `time  actor  kind  subject  detail`; `--since <YYYY-MM-DD>` (default 30 days ago).

- [ ] **Step 1: Write the failing tests** (`org/cli.rs`; a helper `linked_as(o, handle, admin) -> TempDir` logs a fresh root in):

  ```rust
  #[tokio::test]
  async fn create_prints_the_token_once_or_writes_a_0600_file() {
      let o = TestOrg::start().await;
      let admin = linked_as_admin(&o).await; // logs in with o.admin's token file
      let out = token_mint(admin.path(), Mint::Create { handle: "bob", admin: false, machine: false }, None, None).await.unwrap();
      assert!(out.lines().any(|l| l.starts_with("token dat_org_")) && out.contains("shown once"), "{out}");
      let f = admin.path().join("desk.token");
      let out = token_mint(admin.path(), Mint::Create { handle: "desk-pc", admin: false, machine: true }, Some("2099-12-31"), Some(&f)).await.unwrap();
      assert!(!out.contains("dat_org_"), "{out}");
      let tf = dat_org::token::read_token_file(&std::fs::read_to_string(&f).unwrap()).unwrap();
      assert_eq!(tf.handle.as_deref(), Some("machine-desk-pc"));
      assert_eq!(tf.expires_at, Some(dat_org::day::day_start("2099-12-31").unwrap() + 86_400));
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
      assert!(token_mint(admin.path(), Mint::Create { handle: "x", admin: false, machine: true }, None, Some(&f)).await.is_err(), "never overwrites");
  }

  #[tokio::test]
  async fn a_member_rotates_alone_self_login_list_revoke() {
      let o = TestOrg::start().await;
      let laptop = linked_as(&o, "alice", false).await;
      let old_id = me(laptop.path()).await.token_id;
      let f = laptop.path().join("next.token");
      token_mint(laptop.path(), Mint::SelfToken, None, Some(&f)).await.unwrap();
      login(laptop.path(), &o.url, &f).await.unwrap();
      let new_id = me(laptop.path()).await.token_id;
      assert_ne!(old_id, new_id);
      let tokens: dat_org::wire::TokenList = serde_json::from_str(&token_list(laptop.path(), true).await.unwrap()).unwrap();
      let mut ids: Vec<_> = tokens.tokens.iter().map(|t| t.id.clone()).collect();
      ids.sort();
      let mut want = vec![old_id.clone(), new_id.clone()];
      want.sort();
      assert_eq!(ids, want, "its own handle's tokens only");
      let out = token_revoke(laptop.path(), &old_id, false, &mut |_| unreachable!("plain revoke asks nothing")).await.unwrap();
      assert!(out.contains(&old_id));
      let e = token_revoke(laptop.path(), &old_id, true, &mut |_| true).await.unwrap_err().to_string();
      assert!(e.contains("forbidden"), "{e}");
  }

  #[tokio::test]
  async fn compromised_lists_the_handles_tokens_asks_and_says_when_no_admin_is_left() {
      let o = TestOrg::start().await;
      let admin = linked_as_admin(&o).await;
      // The org's only admin handle holds two tokens.
      let f = admin.path().join("second.token");
      token_mint(admin.path(), Mint::SelfToken, None, Some(&f)).await.unwrap();
      let second = dat_org::token::read_token_file(&std::fs::read_to_string(&f).unwrap()).unwrap();
      let mut asked = String::new();
      let e = token_revoke(admin.path(), second.id.as_deref().unwrap(), true, &mut |q| { asked = q.to_string(); false }).await.unwrap_err();
      assert!(e.to_string().contains("not revoked"));
      assert!(asked.contains(&o.admin.id) && asked.contains(second.id.as_deref().unwrap()), "{asked}");
      assert!(asked.contains("this leaves acme with no admin token"), "{asked}");
      let out = token_revoke(admin.path(), second.id.as_deref().unwrap(), true, &mut |_| true).await.unwrap();
      assert!(out.contains("dat-org admin reset-admins"), "{out}");
  }

  #[tokio::test]
  async fn recover_and_usage_and_audit_as_admin() {
      let o = TestOrg::start().await;
      let admin = linked_as_admin(&o).await;
      let alice = o.mint_member("alice", false);
      let e = token_mint(admin.path(), Mint::Recover { handle: "alice", admin: false }, None, None).await.unwrap_err().to_string();
      assert!(e.contains("handle_live") && e.contains(&alice.id), "{e}");
      o.revoke(&alice.id, false);
      assert!(token_mint(admin.path(), Mint::Recover { handle: "alice", admin: true }, None, None).await.unwrap().contains("admin"));
      assert!(audit(admin.path(), None, false).await.unwrap().contains("handle.recovered"));
      assert!(usage(admin.path(), None, None, false).await.unwrap().contains("no relay usage"));
  }

  #[test]
  fn expiry_dates_are_the_end_of_that_utc_day_and_in_the_future() {
      let now = dat_org::day::day_start("2026-11-06").unwrap() + 3600;
      assert_eq!(parse_expires("2026-11-06", now).unwrap(), dat_org::day::day_start("2026-11-07").unwrap());
      assert!(parse_expires("2026-11-05", now).is_err());
      assert!(parse_expires("tomorrow", now).is_err());
  }
  ```

  Helpers in the test module: `linked_as(o, handle, admin) -> TempDir` mints a member with `o.mint_member`, writes its `TokenFile` and calls `login` in a fresh root; `linked_as_admin(o)` does the same with `TokenFile::from(&o.admin)`; `me(root) -> Whoami` is `OrgClient::from_root(root)?.whoami()`.

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat org::`
Expected: FAIL (`token_mint` not found).

- [ ] **Step 3: Implement.** In `main.rs`, `--compromised` without `--yes` on a non-terminal stdin fails with "--compromised asks y/N: run it in a terminal, or pass --yes"; on a terminal, `confirm` prints the question and reads one line (`y`/`yes`, case-insensitive). `token_revoke`'s preview (decision 4) uses `client.list()` and `client.whoami()`; when the caller isn't an admin and `compromised` is set, it calls the API anyway so the service's `forbidden` is what the user sees.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat org::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(org): dat org token create, self, recover, list, revoke, usage and audit`.

---

### Task 3: `scripts/deploy-org-relay.sh` and its templates

**Files:**
- Create: `scripts/deploy-org-relay.sh` (mode 0755), `deploy/org-relay/dat-org.service.in`, `deploy/org-relay/dat-relay.service.in`, `deploy/org-relay/Caddyfile.example.in`, `deploy/org-relay/journald@dat.conf`, `deploy/org-relay/deploy.env.example`, `crates/org/tests/deploy.rs`

**Interfaces:**
- Produces:

  ```text
  scripts/deploy-org-relay.sh [--config <file>] [--host <ssh target>] [--relay-domain <name>] [--org-domain <name>]
                              [--key-file <local path>] [--prefix /opt/dat] [--etc /etc/dat]
                              [--org-port 8788] [--relay-port 8787] [--no-build] [--dry-run] [--help]
  ```

  `--config` reads `KEY=value` lines (`HOST`, `RELAY_DOMAIN`, `ORG_DOMAIN`, `KEY_FILE`, `PREFIX`, `ETC`, `ORG_PORT`, `RELAY_PORT`) with `while IFS='=' read -r k v`, refusing any other key; it is never `source`d. Flags override it. `HOST`, both domains and `KEY_FILE` are required; validation per decision 14 (domains `^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$`). `--help` prints the usage and exits 0.

  Steps, each printed as `== <step>`:
  1. **build** (skipped with `--no-build`): `run cargo build --release -p dat-org -p dat-relay` (the caller's `CARGO_HOME` and `CARGO_TARGET_DIR` as they are; binaries from `${CARGO_TARGET_DIR:-target}/release`).
  2. **key**: when `KEY_FILE` doesn't exist, `run "$TARGET/release/dat-org" admin relay-key "$KEY_FILE"`. In `--dry-run` the staged key is **always** a placeholder `relay.key` holding `dry-run`, whether or not `KEY_FILE` exists (decision 14).
  3. **stage** (always runs, locally, into `mktemp -d`): `bin/dat-org`, `bin/dat-relay` (in `--dry-run` with `--no-build` and no binaries: placeholder scripts that print a version), the two units and `Caddyfile.example` rendered with `sed` from the `.in` templates (placeholders `@PREFIX@`, `@ETC@`, `@ORG_PORT@`, `@RELAY_PORT@`, `@RELAY_DOMAIN@`, `@ORG_DOMAIN@`), `journald@dat.conf`, `relay.key`, the empty marker `.dat-deploy-stage`, and a generated `install.sh`.
  4. **ship**: `run ssh -- "$HOST" 'umask 077 && mktemp -d "$HOME/.dat-deploy.XXXXXX"'` (its output is the remote dir, checked against `^/[A-Za-z0-9._/-]*/\.dat-deploy\.[A-Za-z0-9]+$`; `~/.dat-deploy.DRYRUN` in `--dry-run`; under the home, not `/tmp`, for hosts that mount `/tmp` `noexec`), `run scp -rq -- "$STAGE/." "$HOST:$REMOTE/"`.
  5. **install**: `run ssh -t -- "$HOST" "sudo sh '$REMOTE/install.sh'; rc=\$?; rm -rf '$REMOTE'; exit \$rc"` (decision 13: the staging dir and its key copy go whatever happens).
  6. **next steps** (printed): put `Caddyfile.example` into the host's Caddy (decision 10); create an org with `ssh -- $HOST sudo -u dat-org $PREFIX/bin/dat-org admin --db /var/lib/dat-org/org.db create-org <name>`; read logs with `journalctl --namespace=dat -u dat-relay`.

  `--dry-run` prints `+ <command>` for every `run` and `staged: <dir>` at the end, and keeps the staging dir; otherwise the staging dir is removed on exit (trap).

  `install.sh` (generated, runs as root on the host; decision 13; `PREFIX`/`ETC` are written into it as validated literals, decision 14, and every expansion is quoted):

  ```sh
  #!/bin/sh
  set -eu
  S=$(cd "$(dirname "$0")" && pwd)
  [ -f "$S/.dat-deploy-stage" ] || { echo "not a dat deploy staging dir: $S" >&2; exit 1; }
  trap 'rm -rf "$S"' EXIT
  "$S/bin/dat-org" --version >/dev/null
  "$S/bin/dat-relay" --version >/dev/null
  for u in dat-org dat-relay; do
    id "$u" >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin "$u"
  done
  install -d -m 0755 '@PREFIX@/bin' '@ETC@'
  install -m 0755 "$S/bin/dat-org" "$S/bin/dat-relay" '@PREFIX@/bin/'
  install -m 0600 -o root -g root "$S/relay.key" '@ETC@/relay.key'
  install -m 0644 "$S/dat-org.service" "$S/dat-relay.service" /etc/systemd/system/
  install -m 0644 "$S/journald@dat.conf" /etc/systemd/journald@dat.conf
  install -m 0644 "$S/Caddyfile.example" '@ETC@/'
  systemctl daemon-reload
  systemctl enable dat-org.service dat-relay.service
  systemctl restart dat-org.service
  systemctl restart dat-relay.service
  systemctl is-active dat-org.service dat-relay.service
  ```

  `dat-relay.service.in` (decision 9):

  ```ini
  [Unit]
  Description=dat-relay (hosted, token admission)
  After=network-online.target dat-org.service
  Wants=network-online.target dat-org.service

  [Service]
  User=dat-relay
  ExecStart=@PREFIX@/bin/dat-relay serve --listen 127.0.0.1:@RELAY_PORT@ --trust-forwarded --admission-url http://127.0.0.1:@ORG_PORT@/v1/relay/admission --admission-key-file ${CREDENTIALS_DIRECTORY}/relay.key --state-dir /var/lib/dat-relay
  LoadCredential=relay.key:@ETC@/relay.key
  StateDirectory=dat-relay
  StateDirectoryMode=0700
  InaccessiblePaths=/var/lib/dat-org
  LogNamespace=dat
  Restart=always
  RestartSec=2
  NoNewPrivileges=yes
  ProtectSystem=strict
  ProtectHome=yes
  PrivateTmp=yes
  LimitNOFILE=65536

  [Install]
  WantedBy=multi-user.target
  ```

  `dat-org.service.in` is the same shape with `ExecStart=@PREFIX@/bin/dat-org serve --listen 127.0.0.1:@ORG_PORT@ --db /var/lib/dat-org/org.db --relay-key-file ${CREDENTIALS_DIRECTORY}/relay.key --trusted-proxy 127.0.0.1` (Caddy is the only peer besides the relay; its `X-Forwarded-For` gives `dat-org`'s per-IP request cap the client's IP instead of one cap for all users), `User=dat-org`, `StateDirectory=dat-org`, no `InaccessiblePaths`, and no `After=dat-org.service`. `journald@dat.conf`: `[Journal]` `MaxRetentionSec=14day`. `Caddyfile.example.in`:

  ```
  # Merge into the host's global options: a request body must arrive within 10 s (slow bodies never reach dat-org).
  {
      servers {
          timeouts {
              read_body 10s
          }
      }
  }

  @RELAY_DOMAIN@ {
      reverse_proxy 127.0.0.1:@RELAY_PORT@
      log {
          output file /var/log/caddy/dat-relay.log {
              roll_keep_for 336h
          }
          # Never on disk: room secrets and tokens (decision 9).
          format filter {
              wrap json
              fields {
                  request>headers>X-Dat-Relay-Secret delete
                  request>headers>Authorization delete
              }
          }
      }
  }

  @ORG_DOMAIN@ {
      # dat-org's largest body is the relay's 2 MiB usage report, which never comes through here.
      request_body {
          max_size 64KB
      }
      reverse_proxy 127.0.0.1:@ORG_PORT@ {
          # Whole bodies only: a trickled body is held here, not in one of dat-org's request slots.
          request_buffers 64KB
          # Exactly the client's IP, the entry dat-org --trusted-proxy 127.0.0.1 reads.
          header_up X-Forwarded-For {remote_host}
      }
      log {
          output file /var/log/caddy/dat-org.log {
              roll_keep_for 336h
          }
          format filter {
              wrap json
              fields {
                  request>headers>Authorization delete
              }
          }
      }
  }
  ```

- [ ] **Step 1: Write the failing tests** in `crates/org/tests/deploy.rs` (no feature needed; it runs `bash`):

  ```rust
  use std::path::{Path, PathBuf};
  use std::process::Command;

  fn repo() -> PathBuf { Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap() }

  /// A PATH whose ssh, scp, cargo, sudo, systemctl and rsync record their argv in `calls` and fail.
  fn stubs(dir: &Path) -> (String, PathBuf) {
      let bin = dir.join("bin");
      std::fs::create_dir_all(&bin).unwrap();
      let calls = dir.join("calls");
      for c in ["ssh", "scp", "cargo", "sudo", "systemctl", "rsync"] {
          let p = bin.join(c);
          std::fs::write(&p, format!("#!/bin/sh\necho \"{c} $*\" >> '{}'\nexit 1\n", calls.display())).unwrap();
          use std::os::unix::fs::PermissionsExt;
          std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
      }
      (format!("{}:/usr/bin:/bin", bin.display()), calls)
  }

  fn deploy(dir: &Path, args: &[&str]) -> std::process::Output {
      let (path, _) = stubs(dir);
      Command::new("bash").arg(repo().join("scripts/deploy-org-relay.sh")).args(args)
          .env_clear().env("PATH", path).env("HOME", dir).current_dir(repo()).output().unwrap()
  }

  #[test]
  fn a_dry_run_renders_everything_and_calls_nothing() {
      let d = tempfile::tempdir().unwrap();
      let key = d.path().join("relay.key");
      let out = deploy(d.path(), &["--dry-run", "--no-build", "--host", "deploy@host.test", "--relay-domain", "relay.example.test",
                                   "--org-domain", "org.example.test", "--key-file", key.to_str().unwrap(), "--prefix", "/opt/x", "--etc", "/etc/x"]);
      let text = String::from_utf8_lossy(&out.stdout);
      assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
      assert!(!d.path().join("calls").exists(), "a stub was called: {:?}", std::fs::read_to_string(d.path().join("calls")));
      assert!(text.contains("+ ssh -- deploy@host.test") && text.contains("+ scp -rq --"), "{text}");
      assert!(text.contains("admin relay-key"), "the key would be created: {text}");
      assert!(!key.exists(), "a dry run writes no key");
      let staged = PathBuf::from(text.lines().find_map(|l| l.strip_prefix("staged: ")).unwrap());
      let relay = std::fs::read_to_string(staged.join("dat-relay.service")).unwrap();
      assert!(relay.contains("ExecStart=/opt/x/bin/dat-relay serve --listen 127.0.0.1:8787 --trust-forwarded --admission-url http://127.0.0.1:8788/v1/relay/admission"), "{relay}");
      assert!(relay.contains("LoadCredential=relay.key:/etc/x/relay.key"));
      assert!(relay.contains("User=dat-relay") && relay.contains("InaccessiblePaths=/var/lib/dat-org"), "{relay}");
      let org_unit = std::fs::read_to_string(staged.join("dat-org.service")).unwrap();
      assert!(org_unit.contains("User=dat-org") && org_unit.contains("--trusted-proxy 127.0.0.1"), "{org_unit}");
      let caddy = std::fs::read_to_string(staged.join("Caddyfile.example")).unwrap();
      assert!(caddy.contains("read_body 10s") && caddy.contains("request_buffers") && caddy.contains("max_size"), "{caddy}");
      assert!(caddy.contains("header_up X-Forwarded-For {remote_host}"), "{caddy}");
      assert!(caddy.contains("relay.example.test {") && caddy.contains("org.example.test {"));
      assert!(caddy.contains("request>headers>X-Dat-Relay-Secret delete") && caddy.matches("request>headers>Authorization delete").count() == 2);
      let install = std::fs::read_to_string(staged.join("install.sh")).unwrap();
      assert!(!install.contains("@PREFIX@") && !install.contains("@ETC@"), "every placeholder rendered");
      assert!(install.contains("set -eu") && install.contains("trap 'rm -rf \"$S\"' EXIT"));
      assert_eq!(std::fs::read_to_string(staged.join("relay.key")).unwrap().trim(), "dry-run", "never a real key in a dry run");
      std::fs::remove_dir_all(staged).unwrap();
  }

  #[test]
  fn a_copied_installer_outside_a_staging_dir_deletes_nothing() {
      // install.sh copied alone into an unrelated dir (no `.dat-deploy-stage`): exits 1, the dir and its other files
      // stay, and no stub was called.
      let d = tempfile::tempdir().unwrap();
      let staged = stage_dry_run(d.path());
      let elsewhere = d.path().join("elsewhere");
      std::fs::create_dir(&elsewhere).unwrap();
      std::fs::write(elsewhere.join("keep"), "x").unwrap();
      std::fs::copy(staged.join("install.sh"), elsewhere.join("install.sh")).unwrap();
      let (path, calls) = installer_stubs(d.path(), false);
      let out = Command::new("sh").arg(elsewhere.join("install.sh")).env_clear().env("PATH", path).output().unwrap();
      assert!(!out.status.success());
      assert!(elsewhere.join("keep").exists() && !calls.exists());
      std::fs::remove_dir_all(staged).unwrap();
  }

  #[test]
  fn the_installer_uses_its_own_dir_and_always_removes_it() {
      // Stage with a dry run, then run the staged install.sh from an unrelated cwd with stub id/useradd/install/
      // systemctl that record their argv (and `install` exits 0, `systemctl` exits 0): every `install` source operand
      // is an absolute path inside the staged dir, and the staged dir (with its key) is gone afterwards. A second run
      // whose `systemctl` stub exits 1 fails and still leaves no staged dir.
      let d = tempfile::tempdir().unwrap();
      for fail in [false, true] {
          let staged = stage_dry_run(d.path());
          let (path, calls) = installer_stubs(d.path(), fail);
          let out = Command::new("sh").arg(staged.join("install.sh")).env_clear().env("PATH", path)
              .current_dir(d.path()).output().unwrap();
          assert_eq!(out.status.success(), !fail);
          let log = std::fs::read_to_string(&calls).unwrap();
          for line in log.lines().filter(|l| l.starts_with("install ") && !l.starts_with("install -d")) {
              let srcs: Vec<_> = line.split(' ').filter(|w| w.starts_with('/') && !w.starts_with("/opt/x") && !w.starts_with("/etc")).collect();
              assert!(srcs.iter().all(|s| s.starts_with(staged.to_str().unwrap())), "{line}");
          }
          assert!(!staged.exists(), "the staging dir and its key are removed (fail={fail})");
          std::fs::remove_file(calls).unwrap();
      }
  }

  #[test]
  fn unsafe_paths_and_hosts_are_refused() {
      let d = tempfile::tempdir().unwrap();
      for (flag, v) in [("--prefix", "/opt/dat release"), ("--prefix", "/opt/$(id)"), ("--etc", "relative"), ("--host", "-oProxyCommand=x")] {
          let mut a = vec!["--dry-run", "--no-build", "--host", "h.test", "--relay-domain", "r.test", "--org-domain", "o.test", "--key-file", "/tmp/k"];
          a.extend([flag, v]);
          let out = deploy(d.path(), &a);
          assert!(!out.status.success(), "{flag} {v}");
      }
      assert!(!d.path().join("calls").exists());
      let help = deploy(d.path(), &["--help"]);
      assert!(help.status.success() && String::from_utf8_lossy(&help.stdout).contains("--relay-domain"));
  }

  #[test]
  fn missing_arguments_and_bad_domains_are_refused_before_anything_runs() {
      let d = tempfile::tempdir().unwrap();
      let out = deploy(d.path(), &["--dry-run", "--no-build"]);
      assert!(!out.status.success());
      assert!(String::from_utf8_lossy(&out.stderr).contains("--host"));
      let out = deploy(d.path(), &["--dry-run", "--no-build", "--host", "h", "--relay-domain", "bad domain", "--org-domain", "o.test", "--key-file", "/tmp/k"]);
      assert!(!out.status.success());
      assert!(!d.path().join("calls").exists());
  }

  #[test]
  fn a_config_file_works_and_flags_override_it() {
      let d = tempfile::tempdir().unwrap();
      let cfg = d.path().join("deploy.env");
      std::fs::write(&cfg, format!("HOST=cfg@host.test\nRELAY_DOMAIN=r.test\nORG_DOMAIN=o.test\nKEY_FILE={}/k\nRELAY_PORT=9000\n", d.path().display())).unwrap();
      let out = deploy(d.path(), &["--dry-run", "--no-build", "--config", cfg.to_str().unwrap(), "--host", "flag@host.test"]);
      let text = String::from_utf8_lossy(&out.stdout);
      assert!(out.status.success() && text.contains("+ ssh -- flag@host.test") && !text.contains("cfg@host.test"), "{text}");
      // A config file is data: an unknown key, or a command, is refused and never run.
      std::fs::write(&cfg, format!("HOST=h.test\nRELAY_DOMAIN=r.test\nORG_DOMAIN=o.test\nKEY_FILE=/tmp/k\ntouch {}/pwned\n", d.path().display())).unwrap();
      assert!(!deploy(d.path(), &["--dry-run", "--no-build", "--config", cfg.to_str().unwrap()]).status.success());
      assert!(!d.path().join("pwned").exists());
      let staged = PathBuf::from(text.lines().find_map(|l| l.strip_prefix("staged: ")).unwrap());
      assert!(std::fs::read_to_string(staged.join("dat-relay.service")).unwrap().contains("127.0.0.1:9000"));
      std::fs::remove_dir_all(staged).unwrap();
  }

  #[test]
  fn nothing_names_a_real_domain_or_host() {
      for f in ["scripts/deploy-org-relay.sh", "deploy/org-relay/dat-org.service.in", "deploy/org-relay/dat-relay.service.in",
                "deploy/org-relay/Caddyfile.example.in", "deploy/org-relay/deploy.env.example"] {
          let t = std::fs::read_to_string(repo().join(f)).unwrap();
          for bad in [".com", ".io", ".net", ".org ", ".dev"] { assert!(!t.contains(bad), "{f} contains {bad:?}"); }
      }
  }
  ```

  (`deploy.env.example` uses `example.test` names only. `HOME` points at the tempdir so `ssh` config can't leak in, and the stubs make any real call impossible. `stage_dry_run(dir)` runs the dry run above and returns the `staged:` path; `installer_stubs(dir, fail)` writes `id` (exit 1: users missing), `useradd`, `install`, `systemctl` (exit 1 when `fail`) stubs recording argv to `<dir>/calls`, and returns `(PATH, calls)` with `/usr/bin:/bin` after the stubs for `sh`, `dirname`, `rm`.)

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --test deploy`
Expected: FAIL (the script doesn't exist).

- [ ] **Step 3: Implement** the script (`set -euo pipefail`; one `run() { if [ "$DRY" = 1 ]; then printf '+ %s\n' "$*"; else "$@"; fi; }`; argument parsing; decision 14's validation before anything else; the steps above) and the templates; `sed` substitutes only values that passed validation, so no escaping is needed. `chmod 0755 scripts/deploy-org-relay.sh` (commit the mode).

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-org --test deploy` and, when installed, `shellcheck scripts/deploy-org-relay.sh`.
Expected: PASS; no `calls` file anywhere; `ls /tmp | grep dat-deploy` shows nothing left by the tests.

- [ ] **Step 5: Clippy diff, then commit** `feat(deploy): bare-metal deploy of dat-org and dat-relay over SSH`.

---

### Task 4: the docs, and the opt-in hosted mode of the relay e2e script

**Files:**
- Create: `docs/org.md`
- Modify: `docs/relay.md` (a section "Running the hosted pair" after R3b's "Hosted mode"), `docs/features/workers.md` ("Paired workers (no SSH)" :28-56: the hosted relay steps; the flowchart node :34), `docs/MANUAL.md` (§8 "Paired workers (no SSH)" :599: `relay init --token-file`, `relay token`, `relay show`; a new subsection "Org tokens (`dat org`)" at the end of §8, before §9 :777), `docs/features/README.md` (link `org.md`), `scripts/worker-relay-e2e.sh` (`RELAY_TOKENS=1`: header :1-28, build :140, `relay init` :200, `relay_up` :202-210, cleanup :88-89)

- [ ] **Step 1: Write `docs/org.md`:**
  - **What `dat-org` is**: the org service of spec §7.5 (orgs, handles, member and machine tokens, scopes, expiry, revocation, the audit log, the relay's admission and usage). No web UI; the CLI is its client.
  - **Running it**: `scripts/deploy-org-relay.sh` (the remote staging dir lives in the deploying user's home, `~/.dat-deploy.*`, because hardened hosts mount `/tmp` `noexec`; every flag, the config file, `--dry-run`, what lands where on the host: `/var/lib/dat-org/org.db` (user `dat-org`), `/var/lib/dat-relay/admission.json` (user `dat-relay`, which can't read `/var/lib/dat-org`), `<etc>/relay.key`, the units, the journald namespace), the Caddy example and why its log filter deletes `X-Dat-Relay-Secret` and `Authorization`, and the operator commands (`dat-org admin create-org|reset-admins|delete-org|quotas|list-orgs|relay-key`) run as `sudo -u dat-org … --db /var/lib/dat-org/org.db`.
  - **Tokens for people**: `dat org login`, rotation (`token self`, `login`, `token list`, `token revoke <old>`), recovery, `--compromised` and break glass.
  - **Tokens for workers**: `dat org token create --handle desk-pc --machine --out desk.token` → copy to the worker → `dat worker connector relay init <relay url> --token-file desk.token`; replacing it with `relay token`.
  - **Data kept and privacy** (spec §7.5 "Data kept", §7.1 "What any relay operator sees"): org names, handles and token metadata (no emails or names unless chosen as handles); relay usage per token per day for 13 months; the audit log for 1 year; relay and proxy logs for 14 days, with IP addresses; that this is personal data by IP only; that payloads are never visible to the relay; what the relay operator can see (both ends' IPs, room ids, the token and room secret in headers, timings and sizes). Deleting an org (`delete-org`) removes its rows at once; **backups of `org.db` must be rotated within 30 days**, so deleted data is gone from them too.
- [ ] **Step 2: Update `docs/relay.md`, `docs/features/workers.md`, `docs/MANUAL.md`:** the worker's hosted steps (an admin mints a machine token; `relay init <url> --token-file <f>`; no `--allow-room`); `relay show` and what 4402/4411/4412 mean for the owner; the laptop's "worker offline" for all of them (spec §8); the expiry warning in Settings → Workers and `dat worker status`; acceptance 7 as a manual check (revoke, wait 60 s, see "worker offline" and the connector's log, `relay token`, back on the same room, pairing untouched). `MANUAL.md` "Org tokens": every `dat org` command with one example each.
- [ ] **Step 3: `scripts/worker-relay-e2e.sh` hosted mode** (decision 11): with `RELAY_TOKENS=1`, build `dat-org` too; start `dat-org serve --listen 127.0.0.1:$OPORT --db $T/org.db --relay-key-file $T/relay.key` (key from `dat-org admin relay-key`), `dat-org admin --db $T/org.db --create create-org e2e --handle admin` (its token into `$T/admin.token`, mode 0600; `--create` because `serve` may not have opened the db yet, and the script then waits for `$OPORT` to answer before `org login`), `dat --root $L org login --url http://127.0.0.1:$OPORT --token-file $T/admin.token`, `dat --root $L org token create --handle w --machine --out $T/w.token`; `relay init … --token-file $T/w.token`; `relay_up` runs `dat-relay serve --listen 127.0.0.1:$PORT --admission-url http://127.0.0.1:$OPORT/v1/relay/admission --admission-key-file $T/relay.key --state-dir $T/relay-state`; the cleanup kills `dat-org` by its pid file as it does the relay. After the existing faults, the hosted mode adds acceptance 7: `dat --root $L org token revoke <id>`, wait ≤ 90 s for `dat --root $W worker connector relay show` to print `closed 4411`, mint a new machine token, `relay token --token-file`, restart the connector process, and `dat worker status w --json` says `"via":"relay"` again. Document the variable in the header.
- [ ] **Step 4: Check the docs against the code:** every command and flag named in the changed docs exists (`dat org --help`, `dat worker connector relay --help`, `dat-relay serve --help`, `dat-org --help`, `scripts/deploy-org-relay.sh --help`); `bash -n scripts/worker-relay-e2e.sh`; the script is **not** run (it spends credentials) unless the user asks — say so in the PR body.
- [ ] **Step 5: Commit** `docs(org): operating dat-org and the hosted relay, worker tokens, privacy`.

---

### Task 5: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat`, `-p dat-org --features testing` pass in full.
- [ ] `grep -rn 'dat_org_' crates/dat/src/org` — no format string prints a stored token except `token_mint`'s no-`--out` line.
- [ ] `git ls-files -s scripts/deploy-org-relay.sh` shows mode `100755`.
- [ ] The clippy diff against `/tmp/r3d-clippy-base.txt` shows no added lines.
- [ ] Every row of the Spec coverage table maps to a test or a doc section that exists; list the mapping in the PR body, and state that the deploy script was only run with `--dry-run` and the e2e script not at all.
- [ ] `pgrep -af 'dat-org|dat-relay|deploy-org-relay'` shows nothing you started; `ls /tmp | grep dat-deploy` is empty.

## Spec coverage (self-review)

| Spec item | Task / test |
|---|---|
| §7.5 Laptop: `login --url --token-file` → `whoami` → `org.json` + `token` (0600) | T1 `login_writes_org_json_and_a_0600_token…` |
| §7.5 never in profile YAML, `.env` or `config/` | T1 (only `data/org/` is written; `org.json` holds no token) |
| §7.5 "this install is linked to org X" | T1 `a_token_of_another_org_is_refused_before_any_call` |
| §7.5 / D17: laptops never hold `relay` | T1 `a_machine_token_is_refused_on_a_laptop` |
| §7.5 `logout` keeps `org.json`; `--forget` drops it | T1 `logout_keeps_the_binding_and_forget_drops_it` |
| §7.5 `--forget` refused while store items are installed; lists `dat store remove` | T1 `forget_is_refused_while_store_items…` (§12 unit) |
| §7.5 CLI `token create [--admin|--machine] [--expires]` | T2 `create_prints_the_token_once_or_writes_a_0600_file`, `expiry_dates…` |
| §7.5 `token self`, member rotation alone | T2 `a_member_rotates_alone_self_login_list_revoke` |
| §7.5 `token recover --handle [--admin]` | T2 `recover_and_usage_and_audit_as_admin` |
| §7.5 `token list` (member: own handle) | T2 `a_member_rotates_alone…` |
| §7.5 `token revoke <id> [--compromised]`, member without `--compromised` | T2 `a_member_rotates_alone…` (forbidden), `compromised_lists_the_handles_tokens_asks…` |
| §7.5 compromised `y/N` list, "no admin token", reset-admins hint | T2 `compromised_lists_the_handles_tokens_asks_and_says_when_no_admin_is_left` |
| §7.5 `dat org usage`, `dat org audit [--since]` | T2 `recover_and_usage_and_audit_as_admin` |
| §7.5 `verify|unverify` | spec B (not built; decision table "Left to later plans") |
| §7.5 Data kept, privacy note | T4 `docs/org.md` |
| §7.2 relay logs 14 days; TLS proxy | T3 `journald@dat.conf`, Caddy example (`roll_keep_for 336h`); T4 docs |
| §14 R3 "hosted deployment" → bare-metal script (U2) | T3 all tests |
| Ruling: separate users, absolute-path installer that always removes the key copy, no secrets in proxy logs | T3 `a_dry_run_renders_everything…`, `the_installer_uses_its_own_dir_and_always_removes_it`, `a_copied_installer_outside_a_staging_dir_deletes_nothing`, decisions 9, 13 |
| Unsafe deploy inputs refused; config never executed | T3 `unsafe_paths_and_hosts_are_refused`, `a_config_file_works…` |
| Ruling: credential clients follow no redirect, ignore env proxy | T1 `a_redirect_is_not_followed_with_the_token`, decision 7 |
| One org binding under concurrency | T1 `two_concurrent_logins_for_different_orgs_bind_once`, decision 12 |
| §11 org administration is CLI only | no app change (T1-T2 are CLI) |
| §12 Acceptance 7 (manual / opt-in) | T4 docs and the script's hosted mode; in-process in R3c T4 |

## Execution order and parallelism

- Task 1 → Task 2 (same files). Task 3 is independent of Tasks 1-2 and may run in parallel in its own worktree (it touches only `scripts/`, `deploy/` and `crates/org/tests/deploy.rs`; it needs R3b's flags only for the docs, not for its tests). Task 4 after Tasks 1-3 and R3c Task 2. Task 5 last.
- If R3c Task 2 merged first, `crates/dat/Cargo.toml` already has `dat-org`; Task 1 then changes nothing there.
