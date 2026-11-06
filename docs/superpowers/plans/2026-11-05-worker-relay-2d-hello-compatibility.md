# Worker relay, Plan R2d: the hello's compatibility check, automatic updates, and the self-update harness

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The connector judges a laptop by protocol **and** setup-image contexts, and a laptop's release moves the worker when that is allowed:
- R1's proto-only `judge` (`worker/connector/mod.rs:384-399`) is replaced by a decision over the hello (`proto`, `release`, `images`, and a new `arch`), the worker's own asset root, its live image labels and `update/state.json`: `welcome`, or one of §8's refusals (`updating`, `images_missing`, `manual_update`, `update_failed`, `laptop_older`, `no_release`, `no_updater`, `auto_update_off`);
- a newer laptop starts an attempt through R2c's `Updater::request` as the controller (optional when compatible, needed when not); an older one returns the worker to its retained `previous` when §9.2's three conditions hold; `update.auto: false` abandons a controller's attempt at the next hello;
- `welcome` carries the worker's `release` and an `update` summary, which `dat worker status` and Settings → Workers show for paired rows;
- an opt-in harness, `scripts/worker-selfupdate-e2e.sh`, runs spec §12's self-update cases against real systemd user units, a real Docker and real signed tarballs, inside a disposable container.

**Architecture:**
- `crates/dat/src/update/compat.rs` (the two checks, pure), `update/decide.rs` (the decision, pure: an `Answer` plus an optional action), and the connector's `admission` (`connector/mod.rs:418-456`) calling them through `Judge::on_hello` (decision 13).
- The decision reads a snapshot; the caller applies the action (start, upgrade, abandon, record `asked`) under `state.lock`, where R2c's `attempt::begin` re-checks every rule. Only a connector without a `Judge` (R1's test fixtures) keeps R1's proto-only answer (decision 13).
- The laptop side changes little: `Hello` gains `arch`; `Welcome` gains `update`; `ToolConn` keeps the welcome; `WorkerStatus` shows it. The §8 texts already exist (`worker/mod.rs:289-331`).
- The harness is a script, not a test: it never runs in `cargo test`, and it touches only its own container.

**Tech Stack:** Rust 2021, tokio, serde; React/TypeScript (`app/src/Workers.tsx`); bash + podman (or docker) for the harness.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R2d covers:

| Section | Covers |
|---|---|
| §4.2 step 4 | the hello's checks: `proto`, each named image's digest against the asset root's contexts, dat/proxy only on the same arch, the live-label check (`images_missing`), `welcome {worker, release, proto, update}` |
| §8 | the worker side of every refusal row from "Worker draining" to "Owner disabled auto-update" (the laptop's texts exist) |
| §9.2 | compatibility as two checks; the controller's request forward (optional/needed); "can't move forward" refusals; going back's three conditions; `update.auto` gating everything automatic; "Never automatically" |
| §9.4 state table, "Hello answer" column; superseding by a hello; `update.auto` off at the next hello | the decision for each attempt state, and the `install.lock` answer `updating {}` |
| §9.5 | what a laptop can cause: only what `decide` returns as an action |
| §9.6 | the laptop's outcomes (already typed by R1c); the 1-minute probe runs the same hello |
| §11 "Paired rows show … the worker's dat version, its update state" | status and app |
| §12 Unit "the hello compatibility check"; §12 "Self-update (VM or container with systemd --user)"; Acceptance 6 | unit tests; the opt-in harness; the manual acceptance step |

**Depends on:** R2a (test-key slot, `release-info`), R2b (layout, state, `installing`, stage helpers, `setup --local`), R2c (`Updater::request`, `attempt`, `settings`, the engine and apply). Task 1 (compat, pure) may start once R2b Task 3 exists.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | `Hello` gains `arch` (the laptop's `std::env::consts::ARCH`, `#[serde(default)]`). dat/proxy is judged only when it equals the worker's; a hello without `arch` (an R1 laptop) never has dat/proxy judged. | §4.2 step 4 judges dat/proxy "only when the laptop's arch equals the worker's", but R1's hello carries no arch (`link.rs:36-43`). |
| 2 | An image whose context the worker can't compute from its asset root is not judged (logged once per connector run). | The laptop side has the same rule (`stale.rs:5-7`); a checkout without a built `dat-proxy` must not refuse every laptop. |
| 3 | Order of the decision: (1) an attempt in `applying` or `rolling_back` → `updating {to}` (decided **before** anything else, including the `update.auto` abandon, which never touches these steps; round-1 cx-I2); (2) `repair` → `update_failed {version, why: "manual repair"}` for **every** hello (the daemon is stopped or gated); (2b) R2c's admission barrier still closed → `updating {to}` when an attempt is open, else **close without a welcome when no attempt is open**: the link closes without an answer, as R1 does while the daemon is down (`NoWelcome`, a plain retry; round-2 cd-N5), never `updating {}`, which a laptop reads as its owner installing dat; (3) compatible → `images_missing` if a judged live tag's label differs, else `welcome`, and an optional controller `Start` **only when it is eligible**: the laptop's release is newer, `update.auto` is on, it isn't in `failed` or `manual`, no owner attempt to another version is open, no `repair`, and nobody is installing. A compatible laptop **always keeps its `welcome`**, whatever happens to that action (round-1 cd-I5, cx-I13); (4) incompatible: `install.lock` held → `updating {}`; no laptop release → `no_release`; no updater → `no_updater`; then forward / back / same release below. | §9.4's state table puts `applying` before the live-label check; `repair`'s row answers `update_failed`; §8's rows are otherwise independent, and this order names the cause the owner can act on first. |
| 4 | Forward (laptop newer, incompatible): `auto` off → an open **owner** attempt (to `L` or any other version), or one at a step this build doesn't know, answers `updating {to: <its to>, …}` with no action (final review G), else `auto_update_off`; `failed[L]` → `update_failed {version L, why}`; `manual[L]` → `manual_update {version L}`; an open attempt to `L` → upgraded to needed, `updating {to L, …}`; an open **owner** attempt to another version → `updating {to: <its to>, …}` (it can't be superseded; the laptop waits and asks again after it); else a needed controller attempt → `updating {to L, fetching: true}`. | §9.2, §9.4's superseding table, and §9.4 `fetching`'s row ("any other laptop gets the usual answer, with this attempt's `to` when that answer is `updating`"). |
| 5 | Back (laptop older, incompatible): `auto` off → as in decision 4 (`updating` for an open owner or unknown-step attempt, else `auto_update_off`); `L == previous`, `previous` passes both checks (its `release.json` proto, its retained asset root's contexts) and the current `release.json` says `rollback_to_previous` → a needed controller attempt (`back`) → `updating {to L, building: true}`, **unless** previous's own `release.json` says `auto: false` or needs a newer updater (`min_updater`) than this release: then `manual_update {version L}` with no action, and `attempt::begin` refuses such a controller return under the lock (a return skips the download step, where those checks run for every other release; final review C); else `laptop_older {version: <current>}`. | §9.2's three conditions and §12's "refused with `laptop_older` … and with `auto_update_off` when `update.auto` is off". |
| 6 | Same release, incompatible (other contexts under one release name: a laptop whose `dat-proxy` came from elsewhere) → `no_release`, detail "same release, other image contexts". | No update can fix it; `no_release`'s text says to install the same build by hand. |
| 7 | The live-label check reads the judged images' live tags through `Docker::label`, cached for 10 s, the cache cleared at every attempt step. | Each probe would otherwise cost five `docker image inspect` calls per minute per laptop connection. |
| 8 | `asked` is written when a hello names a release other than `current` (and differs from the stored one), **best effort**: with `state::try_lock` on a blocking thread, skipped when the lock is busy. Every action of a hello uses `Updater::try_request` (no wait); a busy lock or `installing` skips the action and never changes the answer's kind for a compatible laptop. | `dat worker update` without `--to` installs "the release the controller last asked for" (§9.2). `setup --local` holds `state.lock` for minutes, and a hello must answer within the laptop's 10 s `HELLO_LIMIT` (`link.rs:99`; round-1 cd-I15, ab-M10). |
| 9 | `welcome.update` is `{"state": "fetching"|"building"|"draining"|"applying", "to", "mode", "waiting_for"?}`, absent with no attempt; `welcome.release` is the worker's current release (null for a checkout). | §11's paired rows show the worker's version and update state; the laptop learns both at the hello it already makes. |
| 10 | For an **incompatible** laptop only: an action that `attempt::begin` refuses under the lock (a race with the owner or another hello) answers `updating {}` when an attempt is now open, else `update_failed {version, why: <refusal>}`; a skipped action (busy lock) answers `updating {}`. A compatible laptop keeps its `welcome` (decision 3). | The snapshot can be stale by the time the lock is held; the answer must match what happened, and a working laptop must never be refused for an update it doesn't need. |
| 13 | The judge is separate from the updater: `connector::run` always builds a `Judge` (the worker's `Side`, the previous release's, the `Docker` seam, the layout, and an `Option<Arc<Updater>>` that is `Some` only for a layout install). A checkout connector therefore still checks image contexts and answers `no_updater` when they differ (`View.updater = false`). Only R1's test fixtures, which pass no judge, keep R1's proto-only answer. | Round-1 cd-I6, cx-I14: a checkout worker with the same proto but other contexts would otherwise welcome the laptop into an endless "images out of date". |
| 14 | `updating` refusals and `welcome.update` carry `retrying: true` while the attempt's `last_error` is set (a transient download or build failure being retried), and `worker::refusal` (`mod.rs:296-306`) says "(retrying download)" or "(retrying image build)" for `fetching`/`building`. | Spec §8's two "retrying" rows (round-1 cd-M2). |
| 11 | The harness runs in a **disposable privileged container** (podman by default, docker if `DAT_E2E_ENGINE=docker`) with systemd as PID 1 and its own `dockerd`, so no host unit, image, Docker tag or `~/.local/share` is touched. It builds its test releases from this checkout with `DAT_RELEASE=0.0.1-e2e.N` (SemVer puts `0.0.0-e2e.N` **below** the policy's `min_updater: 0.0.0`, so every update would be refused manual, round-1 cx-I15; the script asserts, before any build, that each release's predecessor satisfies its `min_updater`) and `DAT_UPDATE_TEST_KEY` (R2a decision 8), signs them with a throwaway key, and serves them from `http://127.0.0.1:8000` inside the container (R2c decision 18 allows loopback HTTP). | §12 asks for a VM or container with `systemd --user`; the user's own machine must stay untouched. |
| 12 | Harness-only hooks are compiled only with `DAT_E2E_HOOKS=1` at build time (`option_env!`): a daemon op `e2e_sleep {secs}` (a running op with no Docker), a hidden laptop command `dat worker e2e-op <worker> <id> <secs>` that starts it and follows it, and `DAT_E2E_FAULT=connector-exit@<release>` read at connector start, acting only when `<release>` is this build's release (so the rolled-back release's connector isn't hit, round-1 cd-I14), and `DAT_E2E_GIVE_UP_SECS` overriding `UpdateTuning.give_up` (round-1 cd-M10). `release-info` reports `"e2e_hooks"`, and R2a's `release`/`sign` jobs refuse a build with it. | The cases need a long-running op and a release whose connector exits at once, without agent credentials or Sysbox in the container. A release must never carry the hooks. |

## Left to later plans

- More than one controller per worker root (the decision assumes one, spec §5.4), aarch64 self-update, the app panel on the worker machine (spec §14 follow-ups).

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands** (one filter; `dat` has no lib target): `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`, `… worker::connector`, `… worker::link`, `… worker::paired`, `… worker::status`, `… worker::client`, `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli`. A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real** (R2b's rule). The harness is never run by an implementer unless the user asks; when it isn't run, say so in the PR body.
- **R1 behaviour without an `Updater`:** every R1 connector test passes unchanged (they run `serve_with(…, None)`).
- **Types decide, never texts** (R1c): the laptop maps `refuse` kinds through `worker::refusal` (`mod.rs:289-331`), never by matching detail text.
- **App check:** `cd app && pnpm check && pnpm build` after Task 4.
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r2d-clippy-base.txt`; after each task the same into `/tmp/r2d-clippy-now.txt` and `diff`. Added lines are yours; new files have none. `dat-remote` and `dat-relay` are not touched.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a file with the Write tool and committed with `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Verification at the end of each task:** the task's test filters, then the clippy diff. Run the whole `CARGO_HOME=/tmp/ch cargo test -p dat` in Tasks 3, 4 and 7.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

---

### Task 1: the two compatibility checks (spec §4.2 step 4, §9.2)

**Files:**
- Create: `crates/dat/src/update/compat.rs`
- Modify: `crates/dat/src/worker/link.rs` (`Hello` :36-43 gains `arch`; the wire test `connector_messages_have_fixed_spellings` :768-778, whose `Hello` literal gains `arch: None`)
- Modify: `crates/dat/src/worker/paired.rs` (the two `Hello` literals :88 and :114 send `arch`)

**Interfaces:**
- Produces:

  ```rust
  // link.rs
  pub struct Hello {
      pub proto: u32,
      #[serde(default)] pub release: Option<String>,
      #[serde(default)] pub images: BTreeMap<String, String>,
      /// The laptop's arch (decision 1); absent from an R1 laptop.
      #[serde(default, skip_serializing_if = "Option::is_none")] pub arch: Option<String>,
  }
  // update::compat
  /// One release's side of the checks: its protocol and its setup-image contexts.
  #[derive(Debug, Clone, PartialEq)]
  pub struct Side { pub proto: u32, pub contexts: BTreeMap<String, String> }
  impl Side {
      /// From an asset root: `setup::context_for` **per image**, dropping each image without a
      /// context (decision 2; R2b's `stage::contexts` fails as a whole, so it isn't used here, round-1 cd-M5).
      pub fn of(install: &Install, proto: u32) -> Side;
  }
  #[derive(Debug, Clone, PartialEq)]
  pub enum Fit { Compatible { judged: Vec<String> }, Incompatible { why: String } }
  /// Same proto, and the same digest for every image the hello names that `side` has a context
  /// for; dat/proxy only when `hello.arch == worker_arch` (decision 1).
  pub fn fit(hello: &Hello, side: &Side, worker_arch: &str) -> Fit;
  /// The judged images whose live tag doesn't carry `side`'s label (spec §4.2 `images_missing`).
  pub fn live_mismatch(d: &dyn Docker, side: &Side, judged: &[String]) -> anyhow::Result<Vec<String>>;
  ```

- [ ] **Step 1: Write the failing tests** in `compat.rs`:

  ```rust
  fn side() -> Side {
      Side { proto: 3, contexts: [("dat/agent-base", "aaaa"), ("dat/box", "bbbb"), ("dat/proxy", "pppp")].map(|(i, d)| (i.into(), d.into())).into() }
  }
  fn hello(images: &[(&str, &str)], arch: Option<&str>) -> Hello {
      Hello { proto: 3, release: Some("0.2.0".into()), images: images.iter().map(|(i, d)| (i.to_string(), d.to_string())).collect(), arch: arch.map(String::from) }
  }

  #[test]
  fn one_differing_context_under_the_same_protocol_is_incompatible() {
      assert!(matches!(fit(&hello(&[("dat/agent-base", "aaaa")], Some("x86_64")), &side(), "x86_64"), Fit::Compatible { .. }));
      assert!(matches!(fit(&hello(&[("dat/agent-base", "zzzz")], Some("x86_64")), &side(), "x86_64"), Fit::Incompatible { why } if why.contains("dat/agent-base")));
      assert!(matches!(fit(&Hello { proto: 4, ..hello(&[], None) }, &side(), "x86_64"), Fit::Incompatible { why } if why.contains("protocol")));
  }

  #[test]
  fn an_image_the_laptop_does_not_name_is_not_judged() {
      let Fit::Compatible { judged } = fit(&hello(&[("dat/box", "bbbb")], Some("x86_64")), &side(), "x86_64") else { panic!() };
      assert_eq!(judged, ["dat/box"]);
  }

  #[test]
  fn dat_proxy_is_judged_only_on_the_same_arch() {
      let h = |arch| hello(&[("dat/proxy", "other")], arch);
      assert!(matches!(fit(&h(Some("x86_64")), &side(), "x86_64"), Fit::Incompatible { .. }));
      assert!(matches!(fit(&h(Some("aarch64")), &side(), "x86_64"), Fit::Compatible { .. }));
      assert!(matches!(fit(&h(None), &side(), "x86_64"), Fit::Compatible { .. }), "an R1 laptop names no arch");
  }

  #[test]
  fn an_image_the_worker_has_no_context_for_is_not_judged() {
      let mut s = side();
      s.contexts.remove("dat/box");
      assert!(matches!(fit(&hello(&[("dat/box", "anything")], Some("x86_64")), &s, "x86_64"), Fit::Compatible { judged } if judged.is_empty()));
  }

  #[test]
  fn live_tags_that_lost_their_label_are_named() {
      let d = FakeDocker::new();
      d.put("dat/agent-base", "aaaa");
      d.put("dat/box", "pruned-and-rebuilt-by-another-user");
      assert_eq!(live_mismatch(&d, &side(), &["dat/agent-base".into(), "dat/box".into()]).unwrap(), ["dat/box"]);
  }
  ```

  In `link.rs` tests, the wire test also checks `{"hello":{"proto":3,…,"arch":"x86_64"}}` round-trips and that a hello without `arch` parses.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::compat`
Expected: compile errors naming `fit`, `Hello.arch`.

- [ ] **Step 3: Implement.** `fit`: proto first ("protocol <theirs>, this worker <ours>"); then each `(image, digest)` of `hello.images` with a context in `side`, skipping dat/proxy unless `hello.arch.as_deref() == Some(worker_arch)`; the first mismatch's text lists every mismatched image. `paired.rs` sends `arch: Some(std::env::consts::ARCH.into())`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::` and `… worker::link`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): judge a laptop by protocol and image contexts`.

---

### Task 2: the hello decision (spec §8, §9.2, §9.4's "Hello answer" column)

**Files:**
- Create: `crates/dat/src/update/decide.rs`

**Interfaces:**
- Produces:

  ```rust
  /// What the hello is judged against: a snapshot, taken without holding state.lock.
  pub struct View<'a> {
      pub worker_arch: &'a str,
      /// This connector's release (None: a checkout or dev build).
      pub own: Option<Release>,
      pub updater: bool,
      pub side: &'a Side,
      /// The retained previous release: its version, its side (from its asset root and release.json).
      pub previous: Option<(Release, Side)>,
      /// The current release's release.json (`rollback_to_previous`).
      pub current_info: Option<ReleaseInfo>,
      pub state: &'a State,
      pub installing: bool,
      /// R2c's admission barrier is still closed (decision 3, step 2b).
      pub recovering: bool,
      pub settings: &'a UpdateSettings,
      pub waiting_for: Option<u64>,
  }
  #[derive(Debug, Clone, PartialEq)]
  /// `Close`: no answer; the connector closes the link (the laptop sees `NoWelcome`).
  pub enum Reply { Welcome(Option<UpdateInfo>), Refuse { kind: String, detail: String, extra: serde_json::Map<String, Value> }, Close }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct UpdateInfo { pub state: Step, pub to: String, pub mode: Mode, #[serde(skip_serializing_if = "Option::is_none")] pub waiting_for: Option<u64>, #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub retrying: bool }
  #[derive(Debug, Clone, PartialEq)]
  pub enum Action { Start(Request), Abandon(String), None }
  #[derive(Debug, Clone, PartialEq)]
  pub struct Answer { pub reply: Reply, pub action: Action, /** decision 8 */ pub asked: Option<String> }
  /// Decisions 3-6. `live` is called only for a compatible laptop (it reads Docker).
  pub fn decide(hello: &Hello, v: &View, live: &mut dyn FnMut(&[String]) -> anyhow::Result<Vec<String>>) -> Answer;
  /// The `updating` refusal for an open attempt, as §8 words it: `{to, fetching|building: true}` or `{to, waiting_for: N}`.
  pub fn updating(a: &Attempt, waiting_for: Option<u64>) -> Reply;
  ```

- After step (1) of decision 3 (so never for `applying`/`rolling_back`), an open **controller** attempt in `fetching`/`building`/`draining` with `settings.auto == false` gives `Action::Abandon(id)` (spec §9.4 superseding table), and the decision continues as if no attempt were open. `attempt::abandon` refuses `applying`/`rolling_back` under the lock too (R2c Task 2), so a stale snapshot can't abandon an attempt that advanced meanwhile.

- [ ] **Step 1: Write the failing tests** in `decide.rs`: one per row, table-driven where it helps. A helper builds a `View` (worker on `0.2.0`, previous `0.1.0`, proto 3, `side_02`/`side_01` differing in `dat/agent-base`, `auto` on, no attempt) and a hello from a laptop at a given release and side.

  | Test (laptop → expected) | Covers |
  |---|---|
  | `a_compatible_laptop_on_the_same_release_is_welcomed` | `Welcome(None)`, no action |
  | `a_compatible_newer_laptop_starts_an_optional_update_and_works_meanwhile` | laptop `0.3.0`, same contexts: `Welcome(None)`, `Start{to 0.3.0, Controller, Optional}`, `asked = 0.3.0` |
  | `an_incompatible_newer_laptop_starts_a_needed_update_and_waits` | laptop `0.3.0`, other contexts: `Refuse{updating, to 0.3.0, fetching: true}`, `Start{Needed}` |
  | `an_attempt_to_the_laptops_release_is_upgraded_not_restarted` | attempt `0.3.0` optional `building`: `Refuse{updating, building: true}`, `Start{Needed}` (begin turns it into `Upgraded`) |
  | `a_needed_attempt_while_draining_names_the_jobs` | attempt `draining`, `waiting_for 1`: `extra.waiting_for == 1` |
  | `an_owners_attempt_to_another_version_makes_the_laptop_wait` | owner attempt `0.2.5`: `Refuse{updating, to 0.2.5}`, `Action::None` |
  | `applying_answers_updating_before_the_label_check` | attempt `applying`, live labels wrong: `updating {to}`, `live` never called |
  | `repair_answers_update_failed_manual_repair_to_everyone` | compatible and incompatible both |
  | `pruned_live_images_are_images_missing_never_out_of_date` | compatible, `live` returns `["dat/box"]` |
  | `auto_off_refuses_an_incompatible_laptop_and_abandons_a_controllers_attempt` | newer incompatible: `auto_update_off`; with an open controller attempt: `Action::Abandon(id)` too; an owner attempt stays |
  | `a_failed_version_is_update_failed_with_its_why` | `failed[0.3.0]` |
  | `a_manual_release_is_manual_update` | `manual[0.3.0]` |
  | `a_dev_build_laptop_is_no_release_and_a_checkout_worker_no_updater` | `release: None` incompatible → `no_release`; `updater: false` → `no_updater` |
  | `going_back_needs_all_three_conditions` | laptop `0.1.0` with `side_01`: `Start{to 0.1.0, Needed}` + `updating {building: true}`; with `rollback_to_previous: false` → `laptop_older {version 0.2.0}`; with `auto` off → `auto_update_off`; laptop `0.0.5` (not previous) → `laptop_older` |
  | `going_back_with_only_an_agent_base_change_is_the_same` | equal proto, only `dat/agent-base` differs: as above |
  | `the_owner_installing_answers_updating_without_a_version` | `installing`, incompatible: `Refuse{updating, extra {}}` |
  | `the_same_release_with_other_contexts_is_no_release` | decision 6 |
  | `a_compatible_laptop_keeps_its_welcome_when_the_update_is_ineligible` | laptop `0.3.0` compatible with `failed[0.3.0]`, with `manual[0.3.0]`, with an owner attempt to `0.2.5`, with `installing`: `Welcome`, `Action::None` in each (round-1 cd-I5, cx-I13) |
  | `auto_off_never_abandons_an_applying_attempt` | controller attempt `applying` (and `rolling_back`), `auto` off: `updating {to}`, `Action::None` (round-1 cx-I2) |
  | `recovering_answers_updating_only_for_an_attempt` | `recovering` with an attempt open: `updating {to}`; with none: `Reply::Close` (no answer, the connector closes the link); with `repair`: still `update_failed` |
  | `retrying_is_named` | attempt `fetching` with `last_error`: `extra.retrying == true`, and `worker::refusal` says "(retrying download)" |

  Assert each `Refuse`'s `extra` with the keys `worker::refusal` reads (`to`, `version`, `why`, `waiting_for`, `fetching`, `building`, `mod.rs:291-330`), so the laptop's texts come out as §8 words them: feed each `Reply::Refuse` through `worker::refusal("desk-pc", …)` and assert the text starts as §8's row (one assertion per kind).
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::decide`
Expected: compile errors naming `decide`.

- [ ] **Step 3: Implement** `decide` as decisions 3-6 in that order; one small function per branch (`compatible`, `forward`, `back`), each returning an `Answer`. `detail` is the human line the connector logs (`ctx.refused`). Extend `worker::refusal` (`mod.rs:296-306`) with decision 14's `retrying` words (a `worker::mod` test pins them).
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): decide each hello: welcome, update, or the named refusal`.

---

### Task 3: the connector answers with the decision (spec §4.2 step 4)

**Files:**
- Modify: `crates/dat/src/worker/connector/mod.rs`:
  - `judge` :384-399 stays, renamed `judge_r1` (R1's answer, used only when `ctx.judge` is `None`: R1's test fixtures);
  - `admission` :418-456: `let welcome = match judge(&hello)` (:434-441) becomes `ctx.answer(&hello)`;
  - `Ctx` gains `judge: Option<Arc<Judge>>` (decision 13); `serve_with` takes it beside R2c's updater; `run` :1009-1011 always builds one;
- Modify: `crates/dat/src/worker/link.rs` (`Welcome` :45-51 gains `update: Option<Value>`, `#[serde(default, skip_serializing_if = "Option::is_none")]`; every `Welcome { … }` literal, :775, :993, :1076 and `connector/mod.rs:387`, gains `update: None`)
- Create: `crates/dat/src/update/judge.rs` (`Judge`, its `on_hello`, the 10 s label cache)

**Interfaces:**
- Produces:

  ```rust
  pub struct Judge {
      pub install: Install,
      pub layout: Layout,
      pub docker: Arc<dyn Docker>,
      /// `Some` only for a layout install (decision 13).
      pub updater: Option<Arc<Updater>>,
      // private: own Side, previous Side (recomputed when state.previous changes), label cache
  }
  impl Judge {
      /// Snapshot (state.json, settings, installing, the barrier, sides, waiting_for), `decide`,
      /// then the action with `try_request` / abandon / best-effort `asked` (decision 8), decision 10
      /// for an incompatible laptop only. Never blocks on a lock. `None`: `Reply::Close` (the
      /// connector closes the link without a welcome).
      pub async fn on_hello(self: &Arc<Self>, hello: &Hello) -> Option<Result<Welcome, Refuse>>;
  }
  impl Ctx {
      /// `judge.on_hello`, or R1's answer when there is no judge (R1 test fixtures).
      async fn answer(self: &Arc<Self>, hello: &Hello) -> Option<Result<Welcome, Refuse>>;
  }
  ```

- The worker's own side and the previous release's side are computed once per connector run (`Side::of`) and kept in `Judge` (the asset roots don't change while it runs); `previous`'s side is recomputed when `state.previous` changes. While R2c's barrier is closed (`Ctx.ready` false), `View.recovering` is true.

- [ ] **Step 1: Write the failing tests** in `connector/mod.rs` tests, end to end through `PairedWorker::start_updating` (R2c Task 6) with an asset root fixture for the worker's release and a laptop `Hello` built by hand (its `images` from a `Side`):

  | Test | Asserts |
  |---|---|
  | `a_newer_incompatible_laptop_waits_while_the_worker_updates_and_is_then_welcomed` | laptop `0.3.0` (other contexts): the open fails with `WorkerUpdating` ("updating dat to 0.3.0 (downloading)"); the fake release is fetched, staged, drained, `run dat-worker-update` recorded; the test then plays the apply (R2c's `apply::apply` with a `FakeSystemd` whose `on_restart` restarts the in-process connector with the new `Install` and writes the marker); the next open is welcomed with `release 0.3.0` |
  | `a_compatible_laptop_runs_a_job_while_an_optional_update_waits_for_idle` | laptop `0.3.0` with the same contexts, a running op: welcomed; the attempt is `draining` optional; the laptop's second `start` is admitted; `waiting_for` shows in `welcome.update` |
  | `the_welcome_carries_release_and_update` | `welcome.release`, `welcome.update.state == "building"` while building |
  | `pruned_images_are_images_missing` | live `dat/box` relabelled: `WorkerRefused { kind: "images_missing" }` |
  | `an_r1_laptop_hello_still_works` | a hello without `arch` and `images` from a laptop on the worker's proto: welcomed |
  | `without_a_judge_the_r1_answer_stays` | `PairedWorker::start` (no judge), proto 4: `no_updater`, as `another_protocol_is_refused_at_the_connector_hello` (`:1165`) |
  | `a_checkout_connector_judges_images_and_answers_no_updater` | a judge with `Install::Checkout` and no updater, same proto, other `dat/agent-base` context: `WorkerRefused { kind: "no_updater" }`; same contexts: welcomed (round-1 cd-I6, cx-I14) |
  | `a_hello_during_a_long_setup_local_is_answered_in_time` | another thread holds `state.lock` (as `setup --local` does) and `install.lock`: a compatible newer laptop is welcomed within 1 s, no action taken, `asked` unchanged; an incompatible one gets `updating {}` (round-1 cd-I15) |
  | `repair_is_answered_without_a_daemon` | `repair` set, no daemon: `WorkerRefused { kind: "update_failed" }` "manual repair" (with R2c's early listeners) |

- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector`
Expected: compile errors naming `on_hello`, then failures on the refusal kinds.

- [ ] **Step 3: Implement** `Judge::on_hello` and `Ctx::answer`; the refusal is logged through `ctx.refused` as today (:437). Remove `judge`'s doc line "R2 replaces it" and point it at decision 13 of this plan. A judge without an updater (checkout) still reads `state.json` when a layout home exists (for `installing`), but never acts.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS, including every R1 connector test.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): the connector's hello judges images and asks for updates`.

---

### Task 4: the laptop shows the worker's release and update state (spec §11)

**Files:**
- Modify: `crates/dat/src/worker/client.rs` (`ToolConn` :109-126 gains `release`, `update`; `connect` :140-146 copies them from `o.welcome`)
- Modify: `crates/dat/src/worker/status.rs` (`WorkerStatus` :465-487 gains `release`, `update`; `probe` :570-603 fills them; `summary`/`ls_lines` :658-690 show them for paired rows)
- Modify: `app/src/Workers.tsx` (`WorkerStatus` :17-20, `StatusCell` :38-56)

**Interfaces:**
- Produces:

  ```rust
  // client.rs, ToolConn
  /// A paired worker's release and update state from its welcome; `None` for ssh and `command:`.
  pub release: Option<String>,
  pub update: Option<serde_json::Value>,
  // status.rs, WorkerStatus
  #[serde(skip_serializing_if = "Option::is_none")] pub release: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")] pub update: Option<serde_json::Value>,
  ```

  ```ts
  // Workers.tsx
  interface WorkerStatus { /* … */ release?: string | null; update?: { state: string; to: string; mode: string; waiting_for?: number } }
  ```

- The text (both `dat worker status` and the app): `dat <release>` instead of `dat <capacity.version>` when `release` is set; then, with `update`, `updating to <to>`, followed by `(downloading)` / `(building images)` / `(waiting for N jobs)` / `(waiting for an idle moment)` (optional mode, no count yet) / `(applying)`.

- [ ] **Step 1: Write the failing tests.**
  - `status.rs`: `a_paired_row_names_the_workers_release_and_update`: a `WorkerStatus { release: Some("0.2.0"), update: Some(json!({"state":"draining","to":"0.3.0","mode":"needed","waiting_for":1})), paired: true, … }` → `summary` contains `dat 0.2.0` and `updating to 0.3.0 (waiting for 1 job)`; an optional draining without a count → `(waiting for an idle moment)`.
  - `client.rs` or `paired.rs`: through `PairedWorker::start` (no updater), `ToolConn::connect` leaves `update` `None` and `release` = the welcome's.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::status`
Expected: compile errors naming `release`.

- [ ] **Step 3: Implement**, and the app: `StatusCell` shows `dat {s.release ?? c.version}` and, with `s.update`, a second muted line with the same words as the CLI. Run `cd app && pnpm check && pnpm build`; take a screenshot with the `dat-ui-screenshot` skill of a paired row with an update in `draining` (mocked bridge) and check it reads right.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): show a paired worker's release and update state`.

---

### Task 5: docs and the release gate note

**Files:**
- Modify: `docs/features/workers.md` ("What the laptop shows" :87-101: rows for `updating …`, `manual_update`, `update_failed` (both texts), `laptop_older`, `no_release`, `auto_update_off`; the `no_updater` row loses "In this release that is also how a worker on another protocol version shows up"; "Not in this release" :85 drops R2)
- Modify: `docs/MANUAL.md` §8 (the same table in brief, if §8 lists them; else a pointer to features/workers.md)
- Modify: `docs/superpowers/plans/2026-11-05-worker-relay-r0-r1-rulings.md` ("Release gate": R2 merged; the gate becomes "R1 and R2 ship in the same release; no release before `keys.rs` holds the maintainer's key and the signing secrets exist", R2a decision 5)

- [ ] **Step 1:** For each §8 refusal row, the docs row says what the laptop shows (the exact text from `worker::refusal`), what it means, and what to do on which machine. Check each quoted text against `worker/mod.rs:289-331` by copying, not retyping.
- [ ] **Step 2:** `grep -rn 'R2)\|arrives with self-update\|until `--local` arrives' docs app/src` finds nothing.
- [ ] **Step 3: Commit**

Commit `docs(workers): what a paired worker's update looks like from the laptop`.

---

### Task 6: the opt-in self-update harness (spec §12 "Self-update (VM or container with systemd --user)")

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs` (`run_op`: the `e2e_sleep` op under `option_env!("DAT_E2E_HOOKS")`)
- Modify: `crates/dat/src/worker/connector/mod.rs` (`serve_with` :850: `DAT_E2E_FAULT=connector-exit` under the same build flag)
- Modify: `crates/dat/src/main.rs` (hidden `WorkerCmd::E2eOp { name, id, secs }`, compiled into the CLI always but refusing to run without the build flag)
- Modify: `crates/dat/src/update/cli.rs` (`release_info` gains `"e2e_hooks"`) and `.github/workflows/release.yml` (the `sign` job's `jq -e` also requires `.e2e_hooks == false`)
- Create: `scripts/worker-selfupdate-e2e.sh`

**Interfaces:**
- `scripts/worker-selfupdate-e2e.sh`:
  - skipped unless `DAT_SELFUPDATE_E2E=1` (prints how to run it); needs `podman` (or `docker` with `DAT_E2E_ENGINE=docker`), `git`, and this checkout's toolchain;
  - **Build** (on the host, into a temp dir): a throwaway minisign key (generated inside a helper container, so the host needs no `minisign`); releases `0.0.1-e2e.1` … `.5` built with `DAT_RELEASE`, `DAT_UPDATE_TEST_KEY`, `DAT_E2E_HOOKS=1`, packaged exactly as `release.yml`'s Package step (`git archive` + `dat`, `dat-app` if built, `dat-proxy`): `.2` = `.1` with `# e2e 2` appended to `images/box/Dockerfile` in its tree (a context change; `dat-proxy` doesn't embed `DAT_RELEASE`, so rebuilding alone wouldn't change a context). The protocol can't be bumped by a build flag, so the "protocol-changing update" cases use this context change instead: the decision treats both as the same "incompatible" (spec §9.2). `.3` = `.2` + `images/agent-base/Dockerfile` with an appended `LABEL dat.e2e=3` (an image-only change); `.4` built with `DAT_E2E_FAULT` support and the policy `no_rollback: {"0.0.1-e2e.4": "e2e"}`; `.5` = a release whose manifest says `not_auto`;
  - **Container:** `fedora:latest` (pinned by digest in the script) with `--privileged --systemd=always`, `moby-engine`, `git`, `python3`, `minisign`; a user `owner` with `loginctl enable-linger owner`; `dockerd` inside; `python3 -m http.server 8000 --bind 127.0.0.1` serving the signed releases; worker root `/home/owner/dat-worker` with `update.source: http://127.0.0.1:8000`; a laptop root `/home/owner/laptop` (second dat root in the same container) paired over the connector's direct listener `127.0.0.1:7790`;
  - **Cases** (each prints `PASS`/`FAIL <case>` and the state it checked; the container is removed on exit, `trap`):

    | Case | Spec §12 bullet | Checks |
    |---|---|---|
    | install `.1` with `setup --local --systemd` | acceptance 1 | both units active, five live images and `:dat-0.0.1-e2e.1`, linger on |
    | happy path to `.2` | "Happy path" | a laptop on `.2` waits ("updating dat to 0.0.1-e2e.2 …"); all five images built under `staging-`, retagged at the swap; health; the laptop's `e2e-op` then runs |
    | running op, then a needed drain | "`draining`" first bullet, Acceptance 6 | `e2e-op … 60` running on `.1`; a `.2` laptop gets "waiting for 1 job"; the op finishes `done`; then the update applies |
    | `--now` with a compatible laptop | "`draining`" second bullet | that laptop stays connected, its op runs to its end, its new start is refused `updating:`; never failed |
    | optional on a busy worker | "`draining`" fourth bullet | `update status` shows "waiting for an idle moment"; starts keep running until idle |
    | connector restart and daemon restart during a drain | "`draining`" fifth bullet | the drain is re-sent before any laptop is admitted |
    | release whose connector exits (`.4`, with `DAT_E2E_FAULT=connector-exit@0.0.1-e2e.4` in the user manager's environment via `systemctl --user set-environment`) | "Rollback and `repair`" | `.4` allows no rollback → `repair`; `update_failed` "manual repair"; `dat worker update` refused; `setup --local` from `.1`'s tarball clears it |
    | the same fault on a rollback-allowed copy | "Rollback" first and second bullets | rolled back by retag only (image ids equal the old ones), `update_failed`, not retried; no attempt left; the rolled-back `.1` connector runs (the fault names `.4` only) and the laptop's next `e2e-op` runs on it |
    | image-only update (`.3`) with a late health failure | "Rollback" third bullet | an SSH-style `dat worker rpc` client's `start` during `applying` is refused `updating:` with no op dir; after the rollback the same start runs once |
    | deterministic build failure, transient then success | "`fetching` and `building`" | via a `Dockerfile` that fails (`.3` variant) and a blocked then unblocked mirror (`iptables` in the container) |
    | source unreachable | "`fetching` and `building`" | the HTTP server stopped: retried; with the 6 h bound shortened by `DAT_E2E_GIVE_UP_SECS` (hooks build only) it ends `update_failed` |
    | `auto: false` release `.5` | "`fetching` and `building`" last bullet | an incompatible laptop gets `manual_update` |
    | `applying` cases | "`applying`" | a hello between the retag and the restart gets `updating`; kill -9 of the apply unit at each step (`systemctl --user kill -s KILL dat-worker-update` after each marker in its log) → the next start resumes or rolls back; the relay down during health still commits: the worker has a relay configured (`connector relay init ws://127.0.0.1:9` on a closed port, so its relay loop is failing throughout), the laptop uses the direct path, the log shows the relay unreachable during the health window, and the update commits (round-1 cx-M2); a direct-only worker is a separate, easier case |
    | crash before the swap | "Crash before the swap" | kill the connector with all images staged: resumed without rebuilding |
    | superseding | "Superseding" | a hello for `.3` during `.2`'s drain abandons it (staging tags gone, no mark); an owner's `--to .2` survives `.1` laptop probes |
    | going back | "Going back" | a laptop back on `.1` returns the worker to its retained `.1` with no build; with `.4`'s policy → `laptop_older`; `update.auto: false` → `auto_update_off` |
    | `setup --local` on an installed worker | "`setup --local` on an installed worker" | against a v2 daemon (built from the baseline commit `af3c47e`, as the spec says): refused with the conversion text, then converted; from a checkout install; with a running op: refused after its build; Ctrl-C during the build; kill after the drain grant; an incompatible hello during the install answered `updating`; refused while an attempt is open |

- [ ] **Step 1:** Implement the build-flagged hooks with unit tests that run only when the flag is off: `e2e_sleep` is refused as an unknown op, `E2eOp` fails "built without DAT_E2E_HOOKS", `release_info()["e2e_hooks"] == false`; `fault_applies("connector-exit@0.0.1-e2e.4", Some("0.0.1-e2e.1"))` is false and `(…, Some("0.0.1-e2e.4"))` true (a pure function, tested in every build). R2a's smoke-test `jq` in the `release` job also requires `.e2e_hooks == false`.
- [ ] **Step 2:** Write the script. Keep each case a function; share helpers for "wait until `update status` shows X" (polling with a deadline), "pair the laptop root", "image id of a tag inside the container".
- [ ] **Step 3:** `bash -n scripts/worker-selfupdate-e2e.sh`; `shellcheck` if installed; run it without `DAT_SELFUPDATE_E2E` (prints the skip line). Run it for real **only if the user asks**; otherwise state in the PR body that the harness wasn't run.
- [ ] **Step 4: Commit**

Commit `test(worker): opt-in self-update harness in a disposable systemd container`.

---

### Task 7: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat` in full; `cd app && pnpm check && pnpm build`.
- [ ] Every refusal kind of spec §8 is produced by `decide` in at least one test, and each maps to its laptop text through `worker::refusal`.
- [ ] Spec §12's "Self-update" bullets: each is covered by a unit test in R2c or here, or by a harness case; list the mapping in the PR body.
- [ ] The clippy diff against `/tmp/r2d-clippy-base.txt` shows no added lines.
- [ ] Manual acceptance step 6 (spec §12) is listed in the PR body as the release check: release a new protocol or image change, update the laptop while a job runs on the worker; the run waits in `WAITING_HOST` with "updating dat, waiting for 1 job", the job isn't killed, and the run continues by itself after the update.
- [ ] `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

## Execution order and parallelism

- Task 1 needs only R2b Task 3 (`stage::contexts`) and the `Docker` seam; it may run in parallel with R2c.
- Task 2 needs Task 1 and R2c Task 2 (`attempt`, `settings`).
- Task 3 needs Task 2 and R2c Task 6 (the `Updater` in the connector).
- Task 4 needs Task 3's `Welcome.update`; Task 5 may run in parallel with Task 4 (docs only).
- Task 6 needs Task 3 (and R2a's `release-info`, R2c's `update` commands) and may run in parallel with Tasks 4-5.
- Task 7 last. This plan closes R2: per spec §14, R1 and R2 then ship together in one release.
