# Worker relay, Plan R2a: signed releases and the verified download

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every tagged release publishes a signed manifest, and a worker can fetch and check a release without trusting the host it came from:
- release CI builds with `DAT_RELEASE` set, puts `dat-proxy` in the tarball, and a separate `sign` job writes and signs `dat-release.json` (minisign);
- `crates/dat/src/update/`: release versions, the manifest and its policy, the compiled-in public keys (two slots), verification, and a download of one release into a directory (manifest, signature, tarball, unpacked tree) behind an injectable `Fetch` seam;
- two hidden commands, `dat worker release-info` and `dat worker release-verify`, which CI and the opt-in harness (R2d) use to check what a built binary trusts.

**Architecture:**
- New top-level module `update` in the `dat` binary crate (`crates/dat/src/update/`), beside `worker`. R2a fills `version.rs`, `manifest.rs`, `keys.rs`, `fetch.rs`, `unpack.rs` and a test helper `testing.rs`. R2b-R2d add the layout, the engine and the hello decision to the same module.
- Nothing here runs on a worker yet except the two hidden commands. R2c's engine is the first caller of `fetch::download_release`.
- Trust comes only from the signature: the download source is a URL prefix (GitHub releases by default, any mirror allowed), and every byte that is installed is checked against the signed manifest.

**Tech Stack:** Rust 2021, tokio, serde, `minisign-verify` (new), `semver` (already in `Cargo.lock`, 1.0.28), `flate2` (already in `Cargo.lock`, 1.1.10) and `tar` (new), `reqwest` (already a dependency); dev-dependency `minisign` (signing in tests only). CI: GitHub Actions, `minisign` from apt, `jq`.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R2a covers:

| Section | Covers |
|---|---|
| §9.1 | the manifest, the `sign` job, key custody, the two key slots, verification, the download source |
| §9.2 "A release build embeds its tag (`DAT_RELEASE`, set in CI)" | CI sets it; `link::release()` (`worker/link.rs:105-108`) already reads it |
| §9.3 "The release tarball must carry `dat-proxy`" | the Package step |
| §9.4 step 1 (the checks, not the retries) | `download_release`: bad signature, version or hash fails at once; an unreachable source is a typed transient error |
| §12 Unit "the update manifest" | bad signature, wrong version, wrong hash, `auto: false` and `min_updater` refused by an old updater, a key-slot rotation |
| §15 Q3 | the spec's default: GitHub secret plus an offline backup (decision 6) |

**Depends on:** R1 (R1a-R1d, merged on this branch). Nothing in R2b-R2d. R2b uses `version`, `manifest::{Policy, ReleaseInfo}`; R2c uses `fetch::download_release`; R2d's harness uses the hidden commands and the test-key slot.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | A release version is the tag without its `v` (`0.1.0-alpha.7`), parsed and ordered as SemVer 2.0 (`semver` crate). Build metadata (`+…`) is refused. Files are fetched from `<source>/v<version>/<file>`. `DAT_RELEASE` holds the same string. | Tags are `v*` (`release.yml:4`), GitHub's download URLs name the tag, and §9.2 needs "newer than". `+` can't appear in a Docker tag, and R2b tags images `:dat-<version>`. |
| 2 | `Manifest` is **not** `deny_unknown_fields`, and has no schema version. Fields are only ever added. | §9.1: "an old updater obeys them". An old updater must still read a newer manifest's known fields. |
| 3 | The release policy lives in the tree as `release/policy.json`: `{"min_updater": "0.0.0", "not_auto": {}, "no_rollback": {}}`, where `not_auto` and `no_rollback` map a **version** to the reason. CI derives the manifest's `auto` and `rollback_to_previous` for the tag being released; the tarball carries the same file. | A flag keyed by version can't leak into the next release when a maintainer forgets to reset it. R2b's `setup --local` reads the file from its own tarball for the release it installs, which has no manifest of its own (the manifest hashes the tarball, so it can't be inside it). |
| 4 | The manifest's `proto` comes from the built binary (`dat worker release-info`), never from a hand-edited value. | It must equal what the release speaks (§10.4); a typed value can drift. |
| 5 | The `sign` job **fails the release** when its secrets are missing, unlike the Android job, which only warns (`release.yml:127-129`). | R1 and R2 ship together (§14). A release without a manifest strands every relay worker: its download would retry for 6 h and end `update_failed`. |
| 6 | Key custody is §15 Q3's default: a password-protected minisign key in the secrets `DAT_RELEASE_SIGNING_KEY` and `DAT_RELEASE_SIGNING_KEY_PASSWORD`, with an offline backup the maintainer keeps. The maintainer generates the key and pastes its public key into `keys.rs`; an implementer never generates a production key. The tree ships a placeholder that parses as no key, so a release cut before the maintainer did this fails its `sign` job (decision 5). | The open question blocks R2; the spec names this default. Only the maintainer may hold the secret key. |
| 7 | Tests sign with keys they generate at run time (dev-dependency `minisign`), passed to `manifest::verify` explicitly. The compiled slots are never touched by a test. The runtime depends only on `minisign-verify`. | No secret key is committed, and the production verifier carries no signing code. |
| 8 | A third, build-time slot: `option_env!("DAT_UPDATE_TEST_KEY")`. `release-info` reports `"test_key": true` for such a build, and the `sign` job refuses it. | R2d's opt-in harness signs its own test releases and needs binaries that trust its throwaway key. Anyone can build a binary that trusts any key anyway; the job only keeps such a build out of a published release. |
| 9 | Size caps: manifest 64 KiB, signature 4 KiB, tarball 1 GiB (the asset's `size` must also be at most that). | Bounded memory and disk before the signature check of the large file. |
| 10 | `FetchError` is typed: `Transient` (connect, timeout, HTTP 5xx, **and 404**) or `Rejected` (bad signature, version mismatch, no `linux-x86_64` asset, size or SHA-256 mismatch, an unsafe tarball entry). | §9.4 step 1 retries an unreachable source and fails a bad signature at once. A 404 is usually a mirror that hasn't caught up with a fresh tag. |
| 11 | Unpacking uses `flate2` + `tar` in-process, refusing absolute paths, `..`, entries outside `dev-agent-team/`, device files, and symlinks or hard links whose target leaves the tree. Modes are kept. | Defence in depth after the hash check, no dependency on the worker's `tar`, and tests run anywhere. |
| 12 | The manifest's `assets` hold only the tarball: `{name: "dev-agent-team-v<version>-linux-x86_64.tar.gz", target: "linux-x86_64", size, sha256}`. | §1: only the tarball self-updates; deb and rpm belong to the package manager. The name is CI's `$ASSET` (`release.yml:16`). |
| 13 | `dat worker release-verify <manifest> <sig> <version>` verifies exactly as the updater does, with the binary's compiled keys. A separate **`verify` job without secrets** runs it from the built tarball; `publish` needs it. | It proves, before publishing, that the binaries users get accept the signature they get. |
| 14 | The job that holds the signing key **never executes a build artifact**. The `release` job (no secrets) runs the built `dat worker release-info` and uploads `release-info.json` as an artifact; the `sign` job only reads that JSON and the tarball's bytes with `jq`, `sha256sum` and `minisign` from apt. | A compromised artifact run in the secret-bearing job could leave a process behind or shadow a tool and steal the key (round-1 cx-I3). Spec §9.1 confines the key to the `sign` job for exactly this reason. |
| 15 | A signature under a key id this updater doesn't trust is `Refused::UnknownKey`, distinct from a bad signature; R2c records it as `manual[v]` ("install by hand: `setup --local` from its tarball"), not as `failed[v]`. | A worker that skipped a key-rotation release (it has only the old key) must not report a "bad signature" for a correctly signed release (round-1 ab-M2). |
| 16 | The download is split in two: `fetch_manifest` (manifest and signature, verified) and `fetch_release` (tarball, hash, unpack). Each attempt downloads into its **own** directory, `releases/<v>.partial-<attempt id>`, which it creates after removing any leftover of that name. Unpacking runs on a blocking thread that checks a cancel flag between entries and removes its own directory when cancelled; the async caller awaits it. | R2c checks `auto`/`min_updater` before downloading up to 1 GiB (cd-M12); a cancelled or crashed download must not block the next one, and a detached blocking unpack can't recreate a directory another attempt uses (ab-I8, cx-I8). |
| 17 | `Http` uses a 30 s connect timeout and a **60 s idle (no-bytes) timeout**, no total timeout, reading with `Response::chunk()`. | A total 10 min limit can't fetch a large tarball at the 1 Mbit/s floor, and `bytes_stream()` needs reqwest's `stream` feature, which the workspace doesn't enable (ab-M1, cx-M1). |

## Left to later plans

- **R2b:** where a download lands (`releases/<v>.partial-<attempt>` under the asset home), `release.json` in each installed release, `setup --local`.
- **R2c:** retries with backoff for up to 6 h, attempts, the manifest's `auto`/`min_updater` decisions for an owner versus a controller.
- **R2d:** the opt-in self-update harness that builds and signs test releases with the test-key slot.

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch` (the default registry drive is detached), e.g. `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`.
- **Test commands.** `cargo test` takes **one** name filter, and `dat` is a binary crate with no lib target (`--bin dat`):
  - `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`;
  - `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli` (the hidden commands).

  A "fails" step means a compile error or failure **in the new test**, never a cargo argument error.
- **Tests touch nothing real.** No test reads `~/.local/share`, contacts GitHub, or runs `minisign`, `systemctl` or `docker`. Downloads go through `Fetch`; tests use `update::testing::FakeFetch`.
- **Clippy.** `dat` has pre-existing rustc-1.96 lints, so only changed lines must be clean, per file:
  - before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r2a-clippy-base.txt`;
  - after each task, the same into `/tmp/r2a-clippy-now.txt`, then `diff /tmp/r2a-clippy-base.txt /tmp/r2a-clippy-now.txt`. Every added line is yours to fix. New files (`update/*.rs`) must have no hits at all.
  - `dat-remote` and `dat-relay` are not touched by this plan.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N` (or `// used by R2b/R2c`); that task removes it. `dat` is a binary crate, so an unused `pub` item warns.
- **Commits:**
  - The subject is a conventional commit.
  - Write the message to a file with the Write tool, then run `git commit -F <file>` as its own Bash command. Never use a heredoc inside the commit command: a commit hook rejects it.
  - Check that the commit exists with `git log -1 --oneline`.
  - End every message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Verification at the end of each task:** `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`, then the clippy diff. Run the whole `CARGO_HOME=/tmp/ch cargo test -p dat` in Tasks 3 and 6.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task `pgrep -a sleep` shows nothing you started.

---

### Task 1: the `update` module and release versions (spec §9.1, §9.2)

**Files:**
- Create: `crates/dat/src/update/mod.rs`, `crates/dat/src/update/version.rs`
- Modify: `crates/dat/src/main.rs` (module list :1-26: add `mod update;` after `mod tracker;` :20)
- Modify: `crates/dat/Cargo.toml` (add `semver = "1"`)

**Interfaces:**
- Produces, in `update::version`:

  ```rust
  /// A dat release version: a tag without its `v`, SemVer 2.0 without build metadata.
  #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
  pub struct Release(semver::Version);
  impl Release {
      /// `0.1.0-alpha.7`; refuses a leading `v`, `+…`, `/`, and anything over 64 bytes.
      pub fn parse(s: &str) -> anyhow::Result<Release>;
      pub fn as_str(&self) -> String;
      /// The git tag: `v<version>`.
      pub fn tag(&self) -> String;
      /// The Docker tag suffix R2b retains images under: `dat-<version>`.
      pub fn image_tag(&self) -> String;
  }
  impl std::fmt::Display for Release { /* as_str */ }
  impl std::str::FromStr for Release { /* parse */ }
  /// This build's release (`worker::link::release()`), parsed; `None` for a dev build.
  pub fn this() -> Option<Release>;
  ```

- `update/mod.rs` declares `pub mod version;` and a module doc: "Worker self-update (relay spec §9): signed releases (R2a), the install layout and `setup --local` (R2b), the update engine (R2c), the hello's compatibility decision (R2d)."
- Consumes: `worker::link::release()` (`worker/link.rs:105-108`).

- [ ] **Step 1: Write the failing tests** in `version.rs`:

  ```rust
  #[test]
  fn releases_order_as_semver_with_prereleases_first() {
      let v = |s: &str| Release::parse(s).unwrap();
      assert!(v("0.1.0-alpha.6") < v("0.1.0-alpha.7"));
      assert!(v("0.1.0-alpha.10") > v("0.1.0-alpha.9"), "numeric identifiers compare as numbers");
      assert!(v("0.1.0-alpha.7") < v("0.1.0-beta.1"));
      assert!(v("0.1.0-rc.2") < v("0.1.0"));
      assert!(v("0.1.0") < v("0.2.0"));
      assert_eq!(v("0.1.0-alpha.7").tag(), "v0.1.0-alpha.7");
      assert_eq!(v("0.1.0-alpha.7").image_tag(), "dat-0.1.0-alpha.7");
  }

  #[test]
  fn a_release_is_a_bare_version() {
      for bad in ["v0.1.0", "0.1.0+build.5", "0.1", "../0.1.0", "0.1.0/x", "", &"1".repeat(65)] {
          assert!(Release::parse(bad).is_err(), "{bad:?}");
      }
  }
  ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::version`
Expected: compile errors naming `update` / `Release`.

- [ ] **Step 3: Implement.**
  - `parse`: length ≤ 64, no `/`, not starting with `v`; `semver::Version::parse`; refuse a non-empty `build`. Keep the parsed `semver::Version` (ordering is SemVer's, which compares numeric pre-release identifiers numerically).
  - `image_tag`: `format!("dat-{}", self.as_str())`. A SemVer pre-release is `[0-9A-Za-z-.]`, all legal in a Docker tag; the 64-byte cap keeps it under Docker's 128.
  - `this()`: `crate::worker::link::release().and_then(|s| Release::parse(&s).ok())`. A `DAT_RELEASE` that doesn't parse counts as a dev build (log nothing; CI's smoke test, Task 5, makes sure it parses).
  - Mark `this` `#[allow(dead_code)] // used by Task 3`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): release versions`.

---

### Task 2: the manifest, the policy and the key slots (spec §9.1)

**Files:**
- Create: `crates/dat/src/update/manifest.rs`, `crates/dat/src/update/keys.rs`, `crates/dat/src/update/testing.rs` (`#[cfg(test)]`)
- Create: `release/policy.json`
- Modify: `crates/dat/src/update/mod.rs` (declare the modules)
- Modify: `crates/dat/Cargo.toml` (add `minisign-verify = "0.2"`; `[dev-dependencies] minisign = "0.7"`)

**Interfaces:**
- Produces, in `update::manifest`:

  ```rust
  pub const TARGET: &str = "linux-x86_64";
  pub const MANIFEST: &str = "dat-release.json";
  pub const SIGNATURE: &str = "dat-release.json.minisig";
  pub const MANIFEST_MAX: u64 = 64 << 10;
  pub const SIGNATURE_MAX: u64 = 4 << 10;
  pub const TARBALL_MAX: u64 = 1 << 30;

  /// `dat-release.json` (spec §9.1). Not `deny_unknown_fields`: later releases add fields.
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Manifest {
      pub version: String,
      pub released_at: String,
      pub proto: u32,
      pub min_updater: String,
      pub auto: bool,
      pub rollback_to_previous: bool,
      pub assets: Vec<Asset>,
  }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Asset { pub name: String, pub target: String, pub size: u64, pub sha256: String }

  /// `release/policy.json` (decision 3).
  #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
  #[serde(default)]
  pub struct Policy {
      pub min_updater: String,
      pub not_auto: BTreeMap<String, String>,
      pub no_rollback: BTreeMap<String, String>,
  }
  impl Policy {
      pub fn read(asset_root: &Path) -> anyhow::Result<Policy>; // <asset root>/release/policy.json
      pub fn auto(&self, v: &Release) -> bool;                   // v not in not_auto
      pub fn rollback_to_previous(&self, v: &Release) -> bool;   // v not in no_rollback
  }

  /// What R2b keeps in each installed `releases/<v>/release.json`.
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct ReleaseInfo { pub version: String, pub proto: u32, pub min_updater: String, pub auto: bool, pub rollback_to_previous: bool }
  impl From<&Manifest> for ReleaseInfo { /* field copy */ }

  /// Why a verified manifest was refused.
  #[derive(Debug)]
  pub enum Refused { Signature(String), UnknownKey(String), Version { want: String, got: String }, Parse(String), NoAsset }
  impl std::error::Error for Refused {} // Display: one line each

  /// Spec §9.1's checks: the signature under one of `keys`, then the JSON, then `version == want`.
  pub fn verify(json: &[u8], sig: &str, want: &Release, keys: &[minisign_verify::PublicKey]) -> Result<Manifest, Refused>;
  impl Manifest {
      /// The tarball for `TARGET`.
      pub fn tarball(&self) -> Result<&Asset, Refused>;
      /// `Ok` when an updater at `updater` may install it (`min_updater`, spec §9.1).
      pub fn installable_by(&self, updater: &Release) -> Result<(), String>;
  }
  ```

- Produces, in `update::keys`:

  ```rust
  /// The maintainer's minisign public keys (spec §9.1): `CURRENT` signs today, `NEXT` is the
  /// next key during a rotation (release N ships both, N+1 signs with NEXT, a later release
  /// drops the old one). The placeholder parses as no key (decision 6).
  pub const CURRENT: &str = "PLACEHOLDER: the maintainer pastes the base64 line of release/minisign.pub here";
  pub const NEXT: Option<&str> = None;
  /// Every compiled-in key that parses, plus the build-time test slot (decision 8).
  pub fn trusted() -> Vec<minisign_verify::PublicKey>;
  /// The base64 of each, for `release-info`.
  pub fn trusted_b64() -> Vec<String>;
  /// True when `DAT_UPDATE_TEST_KEY` was set at build time.
  pub fn has_test_key() -> bool;
  ```

- Produces, in `update::testing` (`#[cfg(test)]`):

  ```rust
  /// A throwaway minisign key pair (dev-dependency `minisign`).
  pub struct TestKey { pub public: minisign_verify::PublicKey, pub b64: String, sk: minisign::SecretKey, pk: minisign::PublicKey }
  impl TestKey {
      pub fn new() -> TestKey;
      /// A `.minisig` text over `data` (prehashed, as `minisign -S` writes by default).
      pub fn sign(&self, data: &[u8]) -> String;
  }
  /// A manifest for `version` with one tarball asset of `tarball`'s size and SHA-256.
  pub fn manifest_for(version: &str, tarball: &[u8]) -> Manifest; // proto = worker::proto::VERSION, min_updater "0.0.0", auto and rollback true
  ```

- `release/policy.json`: `{"min_updater": "0.0.0", "not_auto": {}, "no_rollback": {}}`.

- [ ] **Step 1: Write the failing tests** in `manifest.rs`:

  ```rust
  use crate::update::testing::{manifest_for, TestKey};
  use crate::update::version::Release;

  fn v(s: &str) -> Release { Release::parse(s).unwrap() }

  #[test]
  fn a_signed_manifest_verifies_under_its_key_only() {
      let (k, other) = (TestKey::new(), TestKey::new());
      let m = manifest_for("0.1.0-alpha.7", b"tarball");
      let json = serde_json::to_vec(&m).unwrap();
      assert_eq!(verify(&json, &k.sign(&json), &v("0.1.0-alpha.7"), &[k.public.clone()]).unwrap(), m);
      assert!(matches!(verify(&json, &other.sign(&json), &v("0.1.0-alpha.7"), &[k.public.clone()]), Err(Refused::Signature(_))));
      let mut changed = json.clone();
      changed[10] ^= 1;
      assert!(matches!(verify(&changed, &k.sign(&json), &v("0.1.0-alpha.7"), &[k.public.clone()]), Err(Refused::Signature(_))), "a changed byte");
  }

  #[test]
  fn an_old_manifest_cannot_be_served_as_a_new_one() {
      let k = TestKey::new();
      let json = serde_json::to_vec(&manifest_for("0.1.0-alpha.6", b"t")).unwrap();
      let e = verify(&json, &k.sign(&json), &v("0.1.0-alpha.7"), &[k.public.clone()]).unwrap_err();
      assert!(matches!(e, Refused::Version { .. }), "{e}");
  }

  #[test]
  fn a_rotation_verifies_under_either_slot() {
      let (old, next) = (TestKey::new(), TestKey::new());
      let json = serde_json::to_vec(&manifest_for("0.2.0", b"t")).unwrap();
      let both = [old.public.clone(), next.public.clone()];
      assert!(verify(&json, &next.sign(&json), &v("0.2.0"), &both).is_ok(), "N+1 signed with the next key, N ships both");
      assert!(matches!(verify(&json, &next.sign(&json), &v("0.2.0"), &[old.public.clone()]), Err(Refused::UnknownKey(_))), "an updater with only the old key: a manual install, not a bad signature");
  }

  #[test]
  fn unknown_fields_are_kept_out_and_known_ones_obeyed() {
      let k = TestKey::new();
      let mut m = serde_json::to_value(manifest_for("0.3.0", b"t")).unwrap();
      m["later_field"] = serde_json::json!({"x": 1});
      m["auto"] = false.into();
      m["min_updater"] = "0.2.0".into();
      let json = serde_json::to_vec(&m).unwrap();
      let got = verify(&json, &k.sign(&json), &v("0.3.0"), &[k.public.clone()]).unwrap();
      assert!(!got.auto);
      assert!(got.installable_by(&v("0.1.9")).unwrap_err().contains("0.2.0"), "an old updater refuses it");
      assert!(got.installable_by(&v("0.2.0")).is_ok());
  }

  #[test]
  fn the_tarball_is_the_linux_x86_64_asset() {
      let m = manifest_for("0.1.0", b"abc");
      assert_eq!(m.tarball().unwrap().name, "dev-agent-team-v0.1.0-linux-x86_64.tar.gz");
      let none = Manifest { assets: vec![], ..m };
      assert!(matches!(none.tarball(), Err(Refused::NoAsset)));
  }

  #[test]
  fn the_policy_flags_only_the_versions_it_names() {
      let p: Policy = serde_json::from_str(r#"{"min_updater":"0.0.0","not_auto":{"0.3.0":"ops/ format"},"no_rollback":{"0.3.0":"ops/ format"}}"#).unwrap();
      assert!(!p.auto(&v("0.3.0")) && !p.rollback_to_previous(&v("0.3.0")));
      assert!(p.auto(&v("0.3.1")) && p.rollback_to_previous(&v("0.3.1")), "never leaks into the next release");
      let tree: Policy = serde_json::from_str(include_str!("../../../../release/policy.json")).unwrap();
      assert_eq!(tree.min_updater, "0.0.0");
  }
  ```

  In `keys.rs`:

  ```rust
  #[test]
  fn the_placeholder_is_no_key() {
      // Holds until the maintainer pastes the real key; then the real key parses.
      let parsed = minisign_verify::PublicKey::from_base64(CURRENT).is_ok();
      assert_eq!(trusted_b64().len(), usize::from(parsed) + NEXT.map_or(0, |_| 1) + usize::from(has_test_key()));
  }
  ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: compile errors naming `verify`, `TestKey`, `Policy`.

- [ ] **Step 3: Implement.**
  - **`verify`:** `Signature::decode(sig)` (`Refused::Signature` on error); when the signature's key id matches none of `keys` (compare the key-id bytes; `minisign_verify` reports a key-id mismatch as its own error kind, check the crate), `Refused::UnknownKey` (decision 15); else try each key with `pk.verify(json, &sig, false)` (prehashed only: `minisign -S` writes prehashed signatures by default; legacy ones are refused); then `serde_json::from_slice::<Manifest>`; then `Release::parse(&m.version) == *want`, else `Refused::Version`. The signature is checked **before** the JSON is parsed.
  - **`tarball`:** the one asset whose `target == TARGET` and whose name ends `.tar.gz`; also refuse `size > TARBALL_MAX` (as `NoAsset`'s sibling text "too large").
  - **`installable_by`:** `Release::parse(&self.min_updater)` (an unparsable value refuses) `<= *updater`, else `Err(format!("needs an updater of {} or newer; this worker's is {updater}", self.min_updater))`.
  - **`keys::trusted`:** parse `CURRENT`, `NEXT`, and `option_env!("DAT_UPDATE_TEST_KEY")` with `PublicKey::from_base64`; skip those that don't parse. `trusted_b64` returns the same, as text.
  - **`testing::TestKey`:** `minisign::KeyPair::generate_unencrypted_keypair()`, `minisign::sign(Some(&pk), &sk, Cursor::new(data), None, None)` → `.to_string()`; `public = PublicKey::from_base64(&pk.to_base64())`. Check the crate's exact signatures when you add it; keep the helper's interface.
  - **`manifest_for`:** `Asset { name: format!("dev-agent-team-v{version}-linux-x86_64.tar.gz"), target: TARGET.into(), size, sha256: hex(sha2::Sha256::digest(tarball)) }`, `released_at: "2026-11-05T00:00:00Z"`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): signed release manifests and compiled-in key slots`.

---

### Task 3: `dat worker release-info` and `release-verify` (decisions 4, 8, 13)

**Files:**
- Modify: `crates/dat/src/main.rs`:
  - `WorkerCmd` :258-388: two hidden variants after `SetupLabels` (:281);
  - the early dispatch :542-544 (beside `GitPipe`): both run before root resolution, with no `--root`;
- Create: `crates/dat/src/update/cli.rs`
- Modify: `crates/dat/tests/worker_cli.rs` (new tests)

**Interfaces:**
- Produces:

  ```rust
  // main.rs, WorkerCmd
  /// This build's release, worker protocol, arch and trusted keys, as JSON (CI and tests).
  #[command(hide = true)]
  ReleaseInfo,
  /// Verify a release manifest as the updater does (CI's sign job, on the built tarball).
  #[command(hide = true)]
  ReleaseVerify { manifest: PathBuf, signature: PathBuf, version: String },

  // update::cli
  /// `{"release": "0.1.0-alpha.7" | null, "release_raw": "<DAT_RELEASE>" | null, "proto": 3, "arch": "x86_64", "keys": ["RW…"], "test_key": false}`
  /// `release` is `version::this()`: null when `DAT_RELEASE` is unset **or doesn't parse** (round-1 ab-M3).
  pub fn release_info() -> serde_json::Value;
  /// Verifies with `keys::trusted()`; prints the manifest's version, proto and policy on success.
  pub fn release_verify(manifest: &Path, signature: &Path, version: &str) -> anyhow::Result<String>;
  ```

- Consumes: Task 1 `version::this`, Task 2 `manifest::verify`, `keys::*`.

- [ ] **Step 1: Write the failing tests** in `crates/dat/tests/worker_cli.rs` (it runs the built binary through its `DAT` constant, `worker_cli.rs:8`):

  ```rust
  #[test]
  fn release_info_says_what_this_build_speaks_and_trusts() {
      let out = std::process::Command::new(DAT).args(["worker", "release-info"]).output().unwrap();
      assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
      let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
      assert_eq!(v["proto"], 3, "worker::proto::VERSION");
      assert_eq!(v["arch"], std::env::consts::ARCH);
      assert!(v["release"].is_null() || v["release"].is_string());
      assert!(v["keys"].is_array() && v["test_key"].is_boolean());
  }

  #[test]
  fn release_verify_refuses_an_unsigned_manifest() {
      let d = tempfile::tempdir().unwrap();
      std::fs::write(d.path().join("m.json"), "{}").unwrap();
      std::fs::write(d.path().join("m.sig"), "not a signature").unwrap();
      let out = std::process::Command::new(DAT)
          .args(["worker", "release-verify"]).arg(d.path().join("m.json")).arg(d.path().join("m.sig")).arg("0.1.0")
          .output().unwrap();
      assert!(!out.status.success());
  }
  ```

  The `proto` literal `3` is the registry's current row (spec §10.4); change it with `VERSION`.
- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli release`
Expected: FAIL: clap reports an unknown subcommand.

- [ ] **Step 3: Implement.**
  - Add both variants; dispatch them right after the `GitPipe` early return (:542-544), before `--root` is required: `if let Cmd::Worker { action: WorkerCmd::ReleaseInfo } = &cli.cmd { println!("{}", update::cli::release_info()); return Ok(()); }`, and the same for `ReleaseVerify` (print the returned text). Neither is `on_worker()`: they read no root.
  - `release_info`: `json!({"release": version::this().map(|r| r.as_str()), "release_raw": link::release(), "proto": proto::VERSION, "arch": std::env::consts::ARCH, "keys": keys::trusted_b64(), "test_key": keys::has_test_key()})`.
  - `release_verify`: read both files with the caps of Task 2, `Release::parse(version)`, `manifest::verify(…, &keys::trusted())`, `m.tarball()?`; text `"<version> proto <proto> auto <auto> rollback_to_previous <bool> min_updater <v>"`. With `keys::trusted()` empty, the error says "this dat trusts no release key (keys.rs holds the placeholder)".
  - Remove the `dead_code` allowance on `version::this`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): hidden release-info and release-verify commands`.

---

### Task 4: the verified download (spec §9.1 "Verification", §9.4 step 1)

**Files:**
- Create: `crates/dat/src/update/fetch.rs`, `crates/dat/src/update/unpack.rs`
- Modify: `crates/dat/src/update/testing.rs` (`FakeFetch`, `tarball`)
- Modify: `crates/dat/Cargo.toml` (add `tar = "0.4"`, `flate2 = "1"`)

**Interfaces:**
- Produces:

  ```rust
  // update::fetch
  /// One GET to a file, at most `max` bytes (spec §9.1: any mirror; trust is the signature).
  pub trait Fetch: Send + Sync {
      fn get<'a>(&'a self, url: &'a str, max: u64, to: &'a Path) -> BoxFut<'a, ()>; // crate::executor::BoxFut
  }
  /// reqwest (rustls): 30 s connect, 60 s idle, no total limit (decision 17), read with
  /// `Response::chunk()` into `to`, refused past `max`.
  pub struct Http;
  /// Decision 10. Every error `download_release` returns is one of these (downcast).
  #[derive(Debug)]
  pub enum FetchError { Transient(String), Rejected(String) }
  impl std::error::Error for FetchError {}
  /// `<source>/v<version>/<file>`; `source` without a trailing slash.
  pub fn release_url(source: &str, version: &Release, file: &str) -> String;
  pub const DEFAULT_SOURCE: &str = "https://github.com/StastkaJan/dev-agent-team/releases/download";
  /// Decision 16, first half: removes a leftover `dest`, creates it (0700), fetches and verifies
  /// `dat-release.json` and its signature into it. The caller checks the policy before the tarball.
  pub async fn fetch_manifest(f: &dyn Fetch, source: &str, version: &Release, keys: &[PublicKey], dest: &Path) -> anyhow::Result<Manifest>;
  /// Second half: the tarball (size, SHA-256), unpacked into `dest/dev-agent-team/` on a blocking
  /// thread that checks `cancel` between entries (and removes `dest` itself when cancelled), then
  /// `dest/release.json`; the tarball is deleted. On any error `dest` is removed **after** the
  /// blocking job ended (it is awaited, never detached).
  pub async fn fetch_release(f: &dyn Fetch, source: &str, m: &Manifest, dest: &Path, cancel: Arc<AtomicBool>) -> anyhow::Result<()>;
  /// Both halves, for callers with no policy check between them (tests, the harness).
  pub async fn download_release(f: &dyn Fetch, source: &str, version: &Release, keys: &[PublicKey], dest: &Path) -> anyhow::Result<Manifest>;

  // update::unpack
  /// Decision 11: `tgz` into `into`, everything under `dev-agent-team/`; stops (Err) when `cancel` is set.
  pub fn unpack(tgz: &Path, into: &Path, cancel: &AtomicBool) -> anyhow::Result<()>;

  // update::testing
  /// url → body, or an error to return (`FetchError::Transient` / `Rejected`).
  pub struct FakeFetch { pub files: Mutex<HashMap<String, Result<Vec<u8>, String>>>, pub asked: Mutex<Vec<String>> }
  impl FakeFetch { pub fn new() -> FakeFetch; pub fn put(&self, url: &str, body: Vec<u8>); pub fn fail(&self, url: &str, why: &str); pub fn reject(&self, url: &str, why: &str); }
  /// Writes the body to `to`; a body over `max` → `Err(FetchError::Rejected("over max"))`, as `Http` does (round-1 ab-M12);
  /// `fail(url, why)` → `Transient(why)`, `reject(url, why)` → `Rejected(why)`.
  impl Fetch for FakeFetch { /* … */ }
  /// A `.tar.gz` of `files` (path under dev-agent-team/, mode, bytes); `extra` raw entries for the unsafe-entry tests.
  pub fn tarball(files: &[(&str, u32, &[u8])]) -> Vec<u8>;
  /// Publishes `version` (manifest, signature, tarball) on `fetch` under `source`, signed by `key`.
  pub fn publish(fetch: &FakeFetch, source: &str, key: &TestKey, version: &str, tgz: &[u8]) -> Manifest;
  ```

- Consumes: Task 2.

- [ ] **Step 1: Write the failing tests** in `fetch.rs`:

  ```rust
  use crate::update::testing::{publish, tarball, FakeFetch, TestKey};

  const SRC: &str = "https://mirror.example/releases";

  fn rel(s: &str) -> Release { Release::parse(s).unwrap() }

  fn release_tree() -> Vec<u8> {
      tarball(&[("dev-agent-team/target/release/dat", 0o755, b"#!dat"), ("dev-agent-team/images/box/Dockerfile", 0o644, b"FROM x")])
  }

  #[tokio::test]
  async fn a_verified_release_lands_unpacked_with_its_manifest() {
      let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
      publish(&f, SRC, &k, "0.1.0-alpha.7", &release_tree());
      let dest = d.path().join("0.1.0-alpha.7.partial");
      let m = download_release(&f, SRC, &rel("0.1.0-alpha.7"), &[k.public.clone()], &dest).await.unwrap();
      assert_eq!(m.version, "0.1.0-alpha.7");
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(std::fs::metadata(dest.join("dev-agent-team/target/release/dat")).unwrap().permissions().mode() & 0o777, 0o755);
      let info: ReleaseInfo = serde_json::from_slice(&std::fs::read(dest.join("release.json")).unwrap()).unwrap();
      assert_eq!((info.version.as_str(), info.proto), ("0.1.0-alpha.7", crate::worker::proto::VERSION));
      assert!(dest.join("dat-release.json.minisig").is_file() && !dest.join("dev-agent-team-v0.1.0-alpha.7-linux-x86_64.tar.gz").exists());
      assert_eq!(f.asked.lock().unwrap()[0], format!("{SRC}/v0.1.0-alpha.7/dat-release.json"));
  }

  #[tokio::test]
  async fn a_bad_signature_version_or_hash_is_rejected_at_once_and_leaves_nothing() {
      let (k, d) = (TestKey::new(), tempfile::tempdir().unwrap());
      let cases: Vec<(&str, Box<dyn Fn(&FakeFetch)>)> = vec![
          ("signature", Box::new(|f: &FakeFetch| f.put(&format!("{SRC}/v0.2.0/dat-release.json.minisig"), TestKey::new().sign(b"x").into_bytes()))),
          ("hash", Box::new(|f: &FakeFetch| f.put(&format!("{SRC}/v0.2.0/dev-agent-team-v0.2.0-linux-x86_64.tar.gz"), release_tree().into_iter().rev().collect()))),
      ];
      for (what, spoil) in cases {
          let f = FakeFetch::new();
          publish(&f, SRC, &k, "0.2.0", &release_tree());
          spoil(&f);
          let dest = d.path().join(format!("{what}.partial"));
          let e = download_release(&f, SRC, &rel("0.2.0"), &[k.public.clone()], &dest).await.unwrap_err();
          assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{what}: {e:#}");
          assert!(!dest.exists(), "{what}: nothing left behind");
      }
      // An old release's manifest served under a new tag.
      let f = FakeFetch::new();
      let old = publish(&f, SRC, &k, "0.1.0", &release_tree());
      let json = serde_json::to_vec(&old).unwrap();
      f.put(&format!("{SRC}/v0.2.0/dat-release.json"), json.clone());
      f.put(&format!("{SRC}/v0.2.0/dat-release.json.minisig"), k.sign(&json).into_bytes());
      let e = download_release(&f, SRC, &rel("0.2.0"), &[k.public.clone()], &d.path().join("old.partial")).await.unwrap_err();
      assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Rejected(_))), "{e:#}");
  }

  #[tokio::test]
  async fn an_unreachable_source_is_transient() {
      let (f, k, d) = (FakeFetch::new(), TestKey::new(), tempfile::tempdir().unwrap());
      f.fail(&format!("{SRC}/v0.2.0/dat-release.json"), "connection refused");
      let e = download_release(&f, SRC, &rel("0.2.0"), &[k.public.clone()], &d.path().join("x.partial")).await.unwrap_err();
      assert!(matches!(e.downcast_ref::<FetchError>(), Some(FetchError::Transient(_))), "{e:#}");
  }
  ```

  Also in `fetch.rs`:
  - `a_leftover_partial_is_replaced`: `dest` exists with junk from a killed download; `download_release` succeeds and the junk is gone.
  - `a_cancelled_unpack_leaves_nothing`: `fetch_release` with `cancel` set after the first entry (a test hook in `unpack`): `Err`, and `dest` doesn't exist once the call returned.
  - `size_caps_are_enforced`: a manifest of 65 KiB and a tarball one byte longer than its signed `size` are `Rejected`, and nothing is left.
  - `the_manifest_comes_before_the_tarball`: `fetch_manifest` asks for two URLs only.

  In `unpack.rs`: `fn unsafe_entries_are_refused()` builds archives (with `tar::Builder` and raw headers) holding each of: `../evil`, `/abs`, `other-top/file`, a symlink `dev-agent-team/l -> ../../x`, a hard link to `/etc/passwd`, a character device; a link chain `dev-agent-team/a/b/s -> ../..` then `dev-agent-team/t -> a/b/s/../..`, a hard link whose archive-root-relative target is outside `dev-agent-team/`; each `unpack` fails and writes nothing outside `into`. `fn inner_relative_links_are_kept()`: a symlink `dev-agent-team/a -> b/c` unpacks as a symlink.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: compile errors naming `download_release`, `FakeFetch`, `unpack`.

- [ ] **Step 3: Implement.**
  - **`Http::get`:** `reqwest::Client::builder().connect_timeout(30 s)`, no total timeout; read with `resp.chunk().await` under `tokio::time::timeout(60 s, …)` per chunk (idle limit, decision 17); status 404 and 5xx → `Transient("HTTP <code> for <url>")`; other non-2xx → `Rejected`; a body over `max` → `Rejected("over <max> bytes")`; a connect, read or idle error → `Transient`. Write into `to` (create, 0644).
  - **`fetch_manifest`:** remove a leftover `dest` (`remove_dir_all`, NotFound ignored), create it (0700); fetch the manifest (`MANIFEST_MAX`) and the signature (`SIGNATURE_MAX`) into it; `manifest::verify` with `keys` (`Refused::UnknownKey` → `Rejected` carrying that kind, so R2c can tell it apart: wrap as `FetchError::Rejected` with the `Refused` as its source; other `Refused` → `Rejected`); `m.tarball()` (→ `Rejected`).
  - **`fetch_release`:** fetch the tarball (`asset.size.min(TARBALL_MAX)`), check size and SHA-256 (→ `Rejected`, "the tarball doesn't match its signed hash"); `unpack::unpack` (→ `Rejected`) on `spawn_blocking`, the `JoinHandle` awaited; write `release.json` (`ReleaseInfo::from(m)`, atomic); delete the tarball. On error, `dest` is removed after the blocking job returned. When the caller's future is dropped mid-unpack (an aborted driver), the blocking job sees `cancel` (the caller sets it before aborting, R2c) and removes `dest` itself.
  - Every error is wrapped as one `FetchError` variant with `anyhow::Error::new(FetchError::…)` so `downcast_ref` finds it.
  - **`unpack`:** `flate2::read::GzDecoder` + `tar::Archive`; for each entry, check `cancel` first; the path must be relative, without `..`, starting with `dev-agent-team/`; refuse device and fifo entries; a **symlink** target must be relative, must not contain `..` once any earlier component of its resolution is itself a link in the tree so far (track the symlinks unpacked so far and refuse a target that passes through one), and must resolve lexically inside `into/dev-agent-team`; a **hard link** target is archive-root-relative and must start with `dev-agent-team/` without `..`; then `entry.unpack_in(into)` with `set_preserve_permissions(true)`, and an `Ok(false)` (an entry `tar` skipped) is an error (round-1 ab-M7).
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): download and verify a signed release`.

---

### Task 5: release CI: `DAT_RELEASE`, `dat-proxy`, the `sign` job (spec §9.1, §9.3)

**Files:**
- Modify: `.github/workflows/release.yml`:
  - `Version` step :39-44 (export `DAT_RELEASE`);
  - `Build` step :45-54 (`DAT_RELEASE` in cargo's environment);
  - `Package` step :55-60 (`target/release/dat-proxy` into the tarball);
  - `Smoke test tarball` :75-90 (check `dat-proxy`, run `release-info` once and keep its JSON);
  - the `desktop` artifact :103-109 also carries `release-info.json` (decision 14);
  - new `sign` and `verify` jobs between `android` (:119) and `publish` (:206); `publish.needs` :207.
- Create: `scripts/release-manifest.sh`
- Modify: `docs/MANUAL.md` (§9's signing paragraph :820-826 becomes "Signing", with a worker-release paragraph beside the Android one)

**Interfaces:**
- `scripts/release-manifest.sh <version> <tarball> <policy.json> <release-info.json> > dat-release.json`: prints the manifest (`jq -n`), with `auto`/`rollback_to_previous` from the policy for `<version>`, `proto` from `release-info.json`, `released_at` from `date -u +%FT%TZ`, and one asset (`name` = the tarball's basename, `target` `linux-x86_64`, `size` from `stat -c %s`, `sha256` from `sha256sum`). It fails when `release-info.json`'s `release` isn't `<version>`.
- Repository secrets (decision 6): `DAT_RELEASE_SIGNING_KEY` (the minisign secret key file's text) and `DAT_RELEASE_SIGNING_KEY_PASSWORD`.

- [ ] **Step 1: Write the failing check.** A local script check, since CI can't run here: `bash -n scripts/release-manifest.sh` fails (no file), and

  ```bash
  t=$(mktemp -d) && printf 'x' > "$t/dev-agent-team-v0.1.0-linux-x86_64.tar.gz" \
    && echo '{"release":"0.1.0","proto":3,"arch":"x86_64","keys":[],"test_key":false}' > "$t/info.json" \
    && scripts/release-manifest.sh 0.1.0 "$t/dev-agent-team-v0.1.0-linux-x86_64.tar.gz" release/policy.json "$t/info.json" | jq -e '.proto == 3 and .auto and .rollback_to_previous and (.assets | length) == 1'
  ```

  fails (no script).
- [ ] **Step 2: Implement the workflow and the script.**
  - **Version step:** also `printf 'DAT_RELEASE=%s\n' "$ver" >> "$GITHUB_ENV"`, so every later step and `cargo build` see it (`option_env!` reads it at compile time).
  - **Package step:** `cp target/release/dat target/release/dat-app target/release/dat-proxy "$RUNNER_TEMP/pkg/dev-agent-team/target/release/"` (`cargo build --release` at the workspace root already builds `crates/proxy`, a default member).
  - **Smoke test tarball:** after unpacking, `test -x "$home/dev-agent-team/target/release/dat-proxy"`; `"$home/dev-agent-team/target/release/dat" worker release-info > release-info.json`; `jq -e --arg v "${GITHUB_REF_NAME#v}" '.release == $v and .test_key == false and (.keys | length) > 0' release-info.json || { echo "::error::the built dat has no parsable release, trusts no release key, or a test key: see keys.rs"; exit 1; }`. `release-info.json` joins the `desktop` artifact's `path:` list. This job holds no secret, so running the build here is fine (decision 14).
  - **`sign` job** (comment block above it, in the style of the Android job's :112-118, saying: the only job that sees the key; it never runs a build artifact; it fails without the secrets; key generation and rotation are in MANUAL.md):

    ```yaml
    sign:
      needs: [release]
      runs-on: ubuntu-24.04
      timeout-minutes: 10
      env:
        ASSET: dev-agent-team-${{ github.ref_name }}-linux-x86_64.tar.gz
      steps:
        - name: Signing secrets
          env:
            KEY: ${{ secrets.DAT_RELEASE_SIGNING_KEY }}
            PW: ${{ secrets.DAT_RELEASE_SIGNING_KEY_PASSWORD }}
          run: |
            [[ -n $KEY && -n $PW ]] || { echo "::error::DAT_RELEASE_SIGNING_KEY / _PASSWORD are not set: workers can't update to an unsigned release"; exit 1; }
        - uses: actions/checkout@v5
          with:
            persist-credentials: false
        - uses: actions/download-artifact@v4
          with:
            name: desktop
            path: assets
        - name: Manifest
          run: |
            sudo apt-get update
            sudo apt-get install -y minisign jq
            # Data only: nothing from the artifact is executed in this job (decision 14).
            jq -e '.test_key == false and (.e2e_hooks // false) == false and (.keys | length) > 0' assets/release-info.json \
              || { echo "::error::the built dat trusts no release key, or a test key: see keys.rs"; exit 1; }
            scripts/release-manifest.sh "${GITHUB_REF_NAME#v}" "assets/$ASSET" release/policy.json assets/release-info.json > dat-release.json
            cat dat-release.json
        - name: Sign
          env:
            KEY: ${{ secrets.DAT_RELEASE_SIGNING_KEY }}
            PW: ${{ secrets.DAT_RELEASE_SIGNING_KEY_PASSWORD }}
          run: |
            sk=$RUNNER_TEMP/release.key
            trap 'rm -f "$sk"' EXIT
            printf '%s\n' "$KEY" > "$sk"
            printf '%s\n' "$PW" | minisign -S -s "$sk" -m dat-release.json
        - uses: actions/upload-artifact@v4
          with:
            name: manifest
            path: |
              dat-release.json
              dat-release.json.minisig
            if-no-files-found: error

    # No secrets here: the built dat checks the signature exactly as a worker's updater will.
    verify:
      needs: [release, sign]
      runs-on: ubuntu-24.04
      timeout-minutes: 10
      env:
        ASSET: dev-agent-team-${{ github.ref_name }}-linux-x86_64.tar.gz
      steps:
        - uses: actions/download-artifact@v4
          with:
            path: assets
            merge-multiple: true
        - name: Verify with the built dat
          run: |
            mkdir -p "$RUNNER_TEMP/u" && tar -xzf "assets/$ASSET" -C "$RUNNER_TEMP/u"
            "$RUNNER_TEMP/u/dev-agent-team/target/release/dat" worker release-verify \
              assets/dat-release.json assets/dat-release.json.minisig "${GITHUB_REF_NAME#v}"
    ```

    `publish.needs` becomes `[release, android, sign, verify]`; its `download-artifact` with `merge-multiple: true` (:214-217) then publishes the manifest beside the tarball. `publish` must not upload `release-info.json`: its `gh release create` names `assets/*`, so the Publish step first runs `rm -f assets/release-info.json`.
  - **MANUAL.md:** the signing paragraph (:820-826) gets a sibling paragraph for worker releases: generating the key (`minisign -G -p minisign.pub -s minisign.key`, with a password), storing `minisign.key`'s text and the password in the two secrets, pasting `minisign.pub`'s second line into `crates/dat/src/update/keys.rs` `CURRENT` before the first release that ships self-update, keeping an offline copy of the key; rotation (`NEXT` in release N, sign N+1 with it, drop the old key later); `release/policy.json`'s `not_auto`/`no_rollback` for a release that changes an on-disk format (spec §9.4 "Data compatibility").
- [ ] **Step 3: Check locally.**
  - Step 1's command passes.
  - `minisign` accepts a password on stdin: with a throwaway password-protected key (`minisign -G -p /tmp/t.pub -s /tmp/t.key`, typed password), `printf '%s\n' "<that password>" | minisign -S -s /tmp/t.key -m dat-release.json` signs without a prompt, and `minisign -V -p /tmp/t.pub -m dat-release.json` verifies. If this minisign build insists on a tty, switch the Sign step to `script -qec "minisign -S …" /dev/null <<<"$PW"` and recheck; record which in the commit message. Install `minisign` locally only if the user agrees; otherwise say this check was skipped.
  - `scripts/release-manifest.sh` reads only data (it never executes anything from the artifact): `grep -n 'target/release' scripts/release-manifest.sh` finds nothing.
  - With `DAT_RELEASE=0.0.0-local DAT_UPDATE_TEST_KEY=<base64 line of /tmp/t.pub> CARGO_HOME=/tmp/ch cargo build -p dat`, write a manifest for version `0.0.0-local` with the script, sign it with `/tmp/t.key`, and run `target/debug/dat worker release-verify dat-release.json dat-release.json.minisig 0.0.0-local`: it passes; `release-info` says `"test_key": true`. Rebuild without the two variables afterwards.
  - `actionlint .github/workflows/release.yml` if installed; else `python3 -c 'import yaml,sys; yaml.safe_load(open(sys.argv[1]))' .github/workflows/release.yml`.
- [ ] **Step 4: Commit**

Commit `ci(release): ship dat-proxy and a signed dat-release.json`.

---

### Task 6: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat` in full.
- [ ] The clippy diff against `/tmp/r2a-clippy-base.txt` shows no added lines.
- [ ] `grep -rn 'download_release\|keys::trusted' crates/dat/src` shows no caller outside `update/` yet, except the two hidden commands (R2c is the first real caller).
- [ ] `keys.rs` still holds the placeholder unless the maintainer gave you the public key: say so in the PR body, with the release gate: no release may be tagged before `CURRENT` holds the maintainer's key and the two secrets exist (the `sign` job fails otherwise, decision 5).
- [ ] `pgrep -a sleep` shows nothing you started.

## Execution order and parallelism

- Tasks 1 → 2 → 3 → 4 run in order (each builds on the previous module).
- Task 5 (CI, script, docs) needs only Task 3's two commands; it may run in parallel with Task 4 in another worktree, since they share no file. R2d Task 6 later adds `e2e_hooks` to `release-info`; the `sign` job's `jq` already treats a missing field as `false`.
- Plan R2b may start its Tasks 1-2 (layout, state, seams) once this plan's Task 2 is merged (they use `version::Release` and `manifest::ReleaseInfo`). R2c's Task 1 (the daemon's gate) needs only R2b's Task 1 (the `state.json` types), so it may run in parallel with this plan's Tasks 3-6.
