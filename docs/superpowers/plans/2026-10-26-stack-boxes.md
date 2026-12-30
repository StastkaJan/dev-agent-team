# Stack Boxes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Gates for repos with a `stack:` block (Dockerfile or docker-compose) run inside a
per-run Sysbox box with its own `dockerd`, behind `dat-proxy`. Repos without `stack:`
behave exactly as today.

**Architecture:** A new `crates/dat/src/stack.rs` owns the box lifecycle: admission,
create, image preload or build, prepare, `compose up`, exec, sweep, teardown and reap.
It keeps no database state; everything lives in Docker labels. `gates.rs` routes a command
to `stack::exec` when the repo has a `stack:` block, and to today's `run_cmd` otherwise.
`flow.rs` passes an owned `stack::Target` and runs a reaper every minute.

**Tech Stack:**
- Rust 2021 (rustc 1.96), tokio, serde/serde_yaml/serde_json, anyhow
- the Docker CLI with the Sysbox runtime (`sysbox-runc`)
- the `docker:29-dind` base image

**Spec:** `docs/superpowers/specs/2026-10-26-stack-boxes-design.md`. Read it before any task.

## Global Constraints

- No new crate dependencies. Use `std::fs::File::lock`, which is stable in this toolchain,
  for the admission lock.
- `stack.rs` must not touch SQLite. Events go through the `Sink` callback that the caller
  supplies (spec §4a).
- Box state lives in labels: `dat.box=<key>`, `dat.repo=<repo>`, `dat.memory=<bytes>`,
  `dat.boxcache=<volume>`, `dat.proxykey=<key>`, `dat.managed=true|false`. The reaper only
  removes managed boxes (created by `serve`); boxes from `dat stack gate` are removed with `dat stack down`.
- The inner `dockerd` listens on `--host=unix:///var/run/docker.sock` only, never TCP.
- No `--privileged`, no Docker socket mount, no published ports, no host network.
  Only `--runtime=sysbox-runc`, `--memory`, `--cpus` and `--pids-limit 8192`.
- The box network is `crate::runner::NETWORK` (`dat-agents`, `--internal`). The proxy is
  `http://<proxy_key>:x@dat-proxy:3128`.
- Box repos refuse to run unless the worktrees dir is on a mount with both `nosuid` and
  `nodev`.
- Defaults:
  - `stack.memory` = `"8g"`, `stack.cpus` = `4.0`, `stack.max_boxes` = `2`;
  - profile `boxes.max` = `2`;
  - `boxes.memory_budget` = 50% of `MemTotal`;
  - builder cache `--keep-storage 10GB`;
  - gate exec timeout 3600 s.
- Masked sysfs paths in the override file: `/sys/class/thermal`, `/sys/class/hwmon`.
- Match the code style around each change: compact, few comments, `anyhow` errors with
  context. Doc comments state what a thing is, not how.
- Commit messages are conventional commits (`feat(stack): …`, `test(stack): …`). End each
  one with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Run the tests with `cargo test -q -p dat` from the repo root. The baseline is 49 passing.

## File Structure

| File | Responsibility |
|---|---|
| `crates/dat/src/profile.rs` (modify) | `Stack`, `PreloadImage`, `Boxes` config, `parse_bytes`, `Repo::check_stack`, validation in `load` |
| `crates/dat/src/stack.rs` (create) | Box lifecycle; pure argument and script builders; admission; image resolution; host-safety helpers |
| `crates/dat/src/git.rs` (modify) | `tree_hash`, `path_changed`, `path_dirty` |
| `crates/dat/src/gates.rs` (modify) | Gates take `&stack::Target`; route to the box; `tail` helper |
| `crates/dat/src/flow.rs` (modify) | Build the `Target`; reaper in `serve` |
| `crates/dat/src/main.rs` (modify) | `mod stack;` and the `dat stack {gate,ls,down,images}` CLI |
| `crates/dat/src/settings.rs` (modify) | Doctor checks for box repos |
| `images/box/Dockerfile` (create) | The `dat/box` image |
| `crates/dat/tests/fixtures/stack/` (create) | A two-service compose fixture for the Sysbox-gated integration test |
| `scripts/box-acceptance.sh` (create) | The two-box atlas acceptance test (spec §8) |
| `docs/MANUAL.md`, `docs/HOW_IT_WORKS.md`, `.claude/skills/dat-sandbox-e2e/SKILL.md` (modify) | User docs and an e2e section |

---

### Task 1: Stack configuration and validation

**Files:**
- Modify: `crates/dat/src/profile.rs`. Add types after `Commands` (around line 113), a field
  on `Repo` (lines 116–146), a field on `Profile` (lines 50–65), and validation in `load`
  (around line 332).
- Test: the `#[cfg(test)] mod tests` in `crates/dat/src/profile.rs`.

**Interfaces:**
- Produces:
  - `pub struct Stack { compose: Option<String>, dockerfile: Option<String>, service: Option<String>, workdir: Option<String>, user: Option<String>, preload_images: Vec<PreloadImage>, files: Vec<String>, prepare: Option<String>, memory: String, cpus: f64, max_boxes: usize }`
  - `pub enum PreloadImage { Plain(String), Built { image: String, context: String, build_args: BTreeMap<String, String> } }`, with `fn image(&self) -> &str`
  - `pub struct Boxes { memory_budget: Option<String>, max: usize }`
  - `pub fn parse_bytes(s: &str) -> Result<u64>`
  - `Repo.stack: Option<Stack>`, `Profile.boxes: Boxes`, `Repo::check_stack(&self) -> Result<()>`

- [ ] **Step 1: Write the failing tests** (append to `mod tests` in `profile.rs`)

```rust
    #[test]
    fn stack_config_parses_and_validates() {
        let repo: Repo = serde_yaml::from_str(r#"
vcs: gitlab
stack:
  compose: docker-compose.yml
  service: app
  workdir: /var/docker/backend
  user: "1000"
  preload_images:
    - atlas-rabbit
    - {image: atlas-app, context: _docker/app, build_args: {DOCKER_UID: "1000"}}
  files: [.env, "backend/src/*/config/config.local.neon"]
  prepare: mkdir -p .worktrees.d
  memory: 10g
  cpus: 8
"#).unwrap();
        repo.check_stack().unwrap();
        let s = repo.stack.as_ref().unwrap();
        assert_eq!(s.max_boxes, 2);
        assert_eq!(s.preload_images[0], PreloadImage::Plain("atlas-rabbit".into()));
        assert_eq!(s.preload_images[1].image(), "atlas-app");
        assert_eq!(parse_bytes(&s.memory).unwrap(), 10 << 30);

        let bad = |yaml: &str| serde_yaml::from_str::<Repo>(yaml).unwrap().check_stack().unwrap_err().to_string();
        assert!(bad("vcs: local\nstack: {compose: a.yml, dockerfile: Dockerfile, service: app}").contains("exactly one"));
        assert!(bad("vcs: local\nstack: {compose: a.yml}").contains("service"));
        assert!(bad("vcs: local\ncommands: {setup_host: x}\nstack: {dockerfile: Dockerfile}").contains("setup_host"));
        assert!(bad("vcs: local\nstack: {dockerfile: Dockerfile, files: [../etc/passwd]}").contains("files"));
        assert!(bad("vcs: local\nstack: {dockerfile: Dockerfile, memory: lots}").contains("memory"));
        assert!(serde_yaml::from_str::<Repo>("vcs: local\nstack: {dockerfile: D, typo: 1}").is_err());
        let plain: Repo = serde_yaml::from_str("vcs: local").unwrap();
        plain.check_stack().unwrap();
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(parse_bytes("512m").unwrap(), 512 << 20);
        assert_eq!(parse_bytes("1.5g").unwrap(), 3 << 29);
        assert_eq!(parse_bytes("2048").unwrap(), 2048);
        assert!(parse_bytes("").is_err());
        assert!(parse_bytes("8x").is_err());
    }
```

- [ ] **Step 2: Run the tests to check they fail**

Run: `cargo test -q -p dat stack_config 2>&1 | tail -5`
Expected: a compile error, because `check_stack`, `PreloadImage` and `parse_bytes` aren't defined.

- [ ] **Step 3: Implement**

Add after `pub struct Commands { … }`:

```rust
/// Project-defined runtime for gates, run in a Sysbox box (stack.rs).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stack {
    pub compose: Option<String>,
    pub dockerfile: Option<String>,
    /// Compose service the gate commands run in.
    pub service: Option<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    #[serde(default)]
    pub preload_images: Vec<PreloadImage>,
    /// Gitignored files from the source checkout, mounted read-only into the box only.
    #[serde(default)]
    pub files: Vec<String>,
    /// Shell run in the box as box root before `compose up`.
    pub prepare: Option<String>,
    #[serde(default = "box_memory")]
    pub memory: String,
    #[serde(default = "box_cpus")]
    pub cpus: f64,
    #[serde(default = "two")]
    pub max_boxes: usize,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum PreloadImage {
    Plain(String),
    /// Image built from `context`; a branch that changes the context builds it in its box.
    Built { image: String, context: String, #[serde(default)] build_args: BTreeMap<String, String> },
}

impl PreloadImage {
    pub fn image(&self) -> &str {
        match self { Self::Plain(i) | Self::Built { image: i, .. } => i }
    }
}

/// Per-machine box limits; set them in the local profile layer.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Boxes {
    /// Total `stack.memory` of running boxes, e.g. `16g`. Default: half of RAM.
    pub memory_budget: Option<String>,
    pub max: usize,
}

impl Default for Boxes {
    fn default() -> Self { Self { memory_budget: None, max: 2 } }
}

/// `512m`, `1.5g`, `2048` (bytes).
pub fn parse_bytes(s: &str) -> Result<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, unit) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => s.split_at(i),
        None => (s.as_str(), ""),
    };
    let mult: u64 = match unit { "" | "b" => 1, "k" => 1 << 10, "m" => 1 << 20, "g" => 1 << 30, _ => anyhow::bail!("size {s:?}: use k, m or g") };
    let n: f64 = num.parse().with_context(|| format!("size {s:?}"))?;
    anyhow::ensure!(n > 0.0, "size {s:?} must be positive");
    Ok((n * mult as f64) as u64)
}

fn box_memory() -> String {
    "8g".into()
}
fn box_cpus() -> f64 {
    4.0
}
fn two() -> usize {
    2
}
```

In `pub struct Repo`, after `egress`:

```rust
    /// Gates run in a Sysbox box (stack.rs) instead of `image`.
    #[serde(default)]
    pub stack: Option<Stack>,
```

In `impl Repo`:

```rust
    pub fn check_stack(&self) -> Result<()> {
        let Some(s) = &self.stack else { return Ok(()) };
        anyhow::ensure!(s.compose.is_some() != s.dockerfile.is_some(), "set exactly one of `compose` or `dockerfile`");
        anyhow::ensure!(s.compose.is_none() || s.service.is_some(), "`compose` needs `service` (where gate commands run)");
        anyhow::ensure!(self.commands.setup_host.is_none(), "`setup_host` runs on the host; use `setup` (it runs in the box)");
        parse_bytes(&s.memory).context("`memory`")?;
        anyhow::ensure!(s.cpus > 0.0 && s.max_boxes > 0, "`cpus` and `max_boxes` must be positive");
        let relative = |p: &str| !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|c| c == "..");
        anyhow::ensure!(s.files.iter().all(|f| relative(f)), "`files` must be relative paths inside the repository");
        anyhow::ensure!(s.preload_images.iter().all(|i| match i {
            PreloadImage::Built { context, .. } => relative(context), PreloadImage::Plain(_) => true,
        }), "`preload_images` contexts must be relative paths inside the repository");
        Ok(())
    }
```

In `pub struct Profile`, after `review`:

```rust
    #[serde(default)]
    pub boxes: Boxes,
```

In `pub fn load`, inside `for (name, r) in p.repos.iter_mut() {`, as the first statement:

```rust
        r.check_stack().with_context(|| format!("repository {name}: stack"))?;
```

- [ ] **Step 4: Run the tests**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 51 passed`

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/profile.rs
git commit -m "feat(stack): stack and boxes config with validation"
```

---

### Task 2: Pure builders for the box (stack.rs skeleton)

**Files:**
- Create: `crates/dat/src/stack.rs`
- Modify: `crates/dat/src/main.rs` (add `mod stack;` after `mod runner;`)
- Modify: `crates/dat/src/gates.rs:9` (make `REGISTRIES` `pub(crate)`)

**Interfaces:**
- Consumes: `profile::{Repo, Stack}` (Task 1), `runner::NETWORK`, `gates::REGISTRIES`
- Produces:
  - `pub const BOX_IMAGE: &str = "dat/box"`, `pub const MASKED: &[&str]`, `pub const DOCKERFILE_TAG: &str = "dat-stack:latest"`
  - `pub fn box_name(key: &str) -> String`
  - `pub fn cache_volume(repo: &str, n: usize) -> String`
  - `pub struct BoxSpec<'a> { key, repo_name, stack: &Stack, memory: u64, wt: &Path, volume: &str, proxy_key: &str, box_dir: &Path, files: &[(PathBuf, String)], managed: bool }`
  - `pub fn box_run_args(s: &BoxSpec) -> Vec<String>`
  - `pub fn exec_args(key: &str, stack: &Stack, cmd: &str) -> Vec<String>`
  - `pub fn override_yaml(services: &[String]) -> String`
  - `pub fn docker_config(proxy: &str) -> String`
  - `pub fn allowlist(repo: &Repo) -> Vec<String>`

- [ ] **Step 1: Write the failing tests.** Create `crates/dat/src/stack.rs` with only the
  test module below, and add `mod stack;` to `main.rs`.

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn compose_repo() -> Repo {
        serde_yaml::from_str("vcs: local\negress: [repo.packagist.org]\nstack: {compose: docker-compose.yml, service: app, user: '1000', workdir: /var/docker/backend, cpus: 8}").unwrap()
    }

    #[test]
    fn box_run_args_are_locked_down() {
        let repo = compose_repo();
        let files = vec![(PathBuf::from("/src/.env"), ".env".to_string())];
        let spec = BoxSpec { key: "ATLAS-1", repo_name: "atlas", stack: repo.stack.as_ref().unwrap(), memory: 10 << 30,
            wt: Path::new("/wt/ATLAS-1"), volume: "dat-boxcache-atlas-0", proxy_key: "k123", box_dir: Path::new("/root/data/boxes/ATLAS-1"), files: &files, managed: true };
        let a = box_run_args(&spec).join(" ");
        for want in ["--runtime=sysbox-runc", "--network dat-agents", "--label dat.box=ATLAS-1", "--label dat.repo=atlas",
            "--label dat.memory=10737418240", "--label dat.boxcache=dat-boxcache-atlas-0", "--label dat.proxykey=k123", "--label dat.managed=true",
            "--memory 10737418240", "--cpus 8", "--pids-limit 8192", "-e HTTPS_PROXY=http://k123:x@dat-proxy:3128",
            "-v /wt/ATLAS-1:/work", "-v dat-boxcache-atlas-0:/var/lib/docker", "-v /src/.env:/work/.env:ro",
            "-v /root/data/boxes/ATLAS-1:/dat:ro", "--entrypoint dockerd dat/box --host=unix:///var/run/docker.sock"] {
            assert!(a.contains(want), "missing {want:?} in {a}");
        }
        for banned in ["--privileged", "docker.sock:", "-p ", "--network host", "tcp://"] {
            assert!(!a.contains(banned), "{banned:?} in {a}");
        }
    }

    #[test]
    fn exec_args_for_compose_and_dockerfile() {
        let repo = compose_repo();
        assert_eq!(exec_args("ATLAS-1", repo.stack.as_ref().unwrap(), "vendor/bin/codecept run"),
            ["exec", "-w", "/work", "dat-box-ATLAS-1", "docker", "compose", "-f", "docker-compose.yml", "-f", "/dat/override.yml",
             "exec", "-T", "-u", "1000", "-w", "/var/docker/backend", "app", "sh", "-c", "vendor/bin/codecept run"]);
        let df: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile}").unwrap();
        assert_eq!(exec_args("K", df.stack.as_ref().unwrap(), "make test"),
            ["exec", "-w", "/work", "dat-box-K", "docker", "run", "--rm", "-v", "/work:/work", "-w", "/work", DOCKERFILE_TAG, "sh", "-c", "make test"]);
    }

    #[test]
    fn override_masks_sysfs_for_every_service() {
        assert_eq!(override_yaml(&["app".into(), "ch-1".into()]),
            "services:\n  app:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n  ch-1:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n");
        assert_eq!(override_yaml(&[]), "services: {}\n");
    }

    #[test]
    fn proxy_config_and_allowlist() {
        let c: serde_json::Value = serde_json::from_str(&docker_config("http://k:x@dat-proxy:3128")).unwrap();
        assert_eq!(c["proxies"]["default"]["httpsProxy"], "http://k:x@dat-proxy:3128");
        let hosts = allowlist(&compose_repo());
        for h in ["registry-1.docker.io", "auth.docker.io", "*.docker.com", "registry.npmjs.org", "repo.packagist.org"] {
            assert!(hosts.iter().any(|x| x == h), "{h}");
        }
        assert_eq!(cache_volume("my repo/x", 1), "dat-boxcache-my-repo-x-1");
    }
}
```

- [ ] **Step 2: Run the tests to check they fail**

Run: `cargo test -q -p dat stack:: 2>&1 | tail -5`
Expected: compile errors (`BoxSpec`, `box_run_args` and the rest are undefined).

- [ ] **Step 3: Implement.** Put this at the top of `stack.rs`, above the tests. In
  `gates.rs`, change `const REGISTRIES` to `pub(crate) const REGISTRIES`.

```rust
//! Per-run Sysbox boxes for repos with a `stack:` (docs/superpowers/specs/2026-10-26-stack-boxes-design.md).
//! No database: box state lives in Docker labels, so the same code can run on a LAN worker.

use crate::profile::{Repo, Stack};
use std::path::{Path, PathBuf};

pub const BOX_IMAGE: &str = "dat/box";
/// Sysbox fakes these; ClickHouse (and others) abort on the empty sensor files.
pub const MASKED: &[&str] = &["/sys/class/thermal", "/sys/class/hwmon"];
pub const DOCKERFILE_TAG: &str = "dat-stack:latest";
const DOCKER_HOSTS: &[&str] = &["registry-1.docker.io", "auth.docker.io", "*.docker.com"];

pub fn box_name(key: &str) -> String {
    format!("dat-box-{key}")
}

pub fn cache_volume(repo: &str, n: usize) -> String {
    let safe: String = repo.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    format!("dat-boxcache-{safe}-{n}")
}

pub struct BoxSpec<'a> {
    pub key: &'a str,
    pub repo_name: &'a str,
    pub stack: &'a Stack,
    pub memory: u64,
    pub wt: &'a Path,
    pub volume: &'a str,
    pub proxy_key: &'a str,
    /// data/boxes/<key>: override.yml and docker-config.json, mounted at /dat.
    pub box_dir: &'a Path,
    /// (source file, path relative to the worktree)
    pub files: &'a [(PathBuf, String)],
    /// Created by `serve` (reaped automatically) rather than `dat stack gate`.
    pub managed: bool,
}

/// `docker run` arguments for a box. Pure, so the access rules are testable.
pub fn box_run_args(s: &BoxSpec) -> Vec<String> {
    let proxy = format!("http://{}:x@dat-proxy:3128", s.proxy_key);
    let mut a: Vec<String> = ["run", "-d", "--name", &box_name(s.key), "--runtime=sysbox-runc", "--network", crate::runner::NETWORK,
        "--label", &format!("dat.box={}", s.key), "--label", &format!("dat.repo={}", s.repo_name),
        "--label", &format!("dat.memory={}", s.memory), "--label", &format!("dat.boxcache={}", s.volume),
        "--label", &format!("dat.proxykey={}", s.proxy_key), "--label", &format!("dat.managed={}", s.managed),
        "--memory", &s.memory.to_string(), "--cpus", &s.stack.cpus.to_string(), "--pids-limit", "8192"]
        .map(String::from).to_vec();
    for var in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        a.extend(["-e".into(), format!("{var}={proxy}")]);
    }
    a.extend(["-e".into(), "NO_PROXY=localhost,127.0.0.1".into()]);
    a.extend(["-v".into(), format!("{}:/work", s.wt.display())]);
    a.extend(["-v".into(), format!("{}:/var/lib/docker", s.volume)]);
    for (src, rel) in s.files {
        a.extend(["-v".into(), format!("{}:/work/{rel}:ro", src.display())]);
    }
    a.extend(["-v".into(), format!("{}:/dat:ro", s.box_dir.display())]);
    a.extend(["--entrypoint".into(), "dockerd".into(), BOX_IMAGE.into(), "--host=unix:///var/run/docker.sock".into()]);
    a
}

/// `docker exec` arguments that run one gate command in the stack.
pub fn exec_args(key: &str, stack: &Stack, cmd: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["exec".into(), "-w".into(), "/work".into(), box_name(key)];
    if let Some(compose) = &stack.compose {
        a.extend(["docker", "compose", "-f", compose, "-f", "/dat/override.yml", "exec", "-T"].map(String::from));
        if let Some(u) = &stack.user { a.extend(["-u".into(), u.clone()]); }
        if let Some(w) = &stack.workdir { a.extend(["-w".into(), w.clone()]); }
        a.push(stack.service.clone().unwrap_or_default());
    } else {
        a.extend(["docker", "run", "--rm", "-v", "/work:/work", "-w"].map(String::from));
        a.push(stack.workdir.clone().unwrap_or_else(|| "/work".into()));
        if let Some(u) = &stack.user { a.extend(["-u".into(), u.clone()]); }
        a.push(DOCKERFILE_TAG.into());
    }
    a.extend(["sh".into(), "-c".into(), cmd.into()]);
    a
}

/// dat-owned compose override; the project's compose file stays as the agent left it.
pub fn override_yaml(services: &[String]) -> String {
    if services.is_empty() { return "services: {}\n".into(); }
    let mut s = String::from("services:\n");
    for svc in services {
        s += &format!("  {svc}:\n    tmpfs: [{}]\n", MASKED.join(", "));
    }
    s
}

/// Docker CLI config in the box: inner containers get the proxy, their only way out.
pub fn docker_config(proxy: &str) -> String {
    serde_json::json!({"proxies": {"default": {"httpProxy": proxy, "httpsProxy": proxy, "noProxy": "localhost,127.0.0.1"}}}).to_string()
}

pub fn allowlist(repo: &Repo) -> Vec<String> {
    DOCKER_HOSTS.iter().chain(crate::gates::REGISTRIES).map(|h| h.to_string()).chain(repo.egress.iter().cloned()).collect()
}
```

- [ ] **Step 4: Run the tests**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 55 passed`. Dead-code warnings are fine for now.

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/stack.rs crates/dat/src/main.rs crates/dat/src/gates.rs
git commit -m "feat(stack): pure builders for box run, exec, override, proxy"
```

---

### Task 3: Admission, leases and memory budget

**Files:**
- Modify: `crates/dat/src/stack.rs` (add the code above `#[cfg(test)]`, and tests to `mod tests`)

**Interfaces:**
- Consumes: `profile::{Stack, Boxes, parse_bytes}`, `cache_volume` (Task 2)
- Produces:
  - `pub struct BoxInfo { pub key: String, pub repo: String, pub memory: u64, pub volume: String, pub proxy_key: String, pub managed: bool, pub running: bool }`
  - `pub const PS_FORMAT: &str`
  - `pub fn parse_ps(out: &str) -> Vec<BoxInfo>`
  - `pub struct Limits { pub budget: u64, pub max: usize }`
  - `pub fn limits(b: &crate::profile::Boxes) -> anyhow::Result<Limits>`
  - `pub enum Admit { Volume(String), Wait(String) }`
  - `pub fn admit(boxes: &[BoxInfo], repo_name: &str, stack: &Stack, memory: u64, l: &Limits) -> Admit`
  - `pub(crate) fn mem_total(meminfo: &str) -> Option<u64>`

- [ ] **Step 1: Write the failing tests**

```rust
    fn info(key: &str, repo: &str, gib: u64, volume: &str) -> BoxInfo {
        BoxInfo { key: key.into(), repo: repo.into(), memory: gib << 30, volume: volume.into(), proxy_key: "k".into(), managed: true, running: true }
    }

    #[test]
    fn parse_ps_reads_labels() {
        let out = "ATLAS-1\tatlas\t10737418240\tdat-boxcache-atlas-0\tk1\ttrue\trunning\nX-2\tcalc\t1024\tdat-boxcache-calc-0\tk2\tfalse\texited\n";
        let b = parse_ps(out);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], info("ATLAS-1", "atlas", 10, "dat-boxcache-atlas-0").with_proxy("k1"));
        assert!(!b[1].running && !b[1].managed);
    }

    #[test]
    fn admission_respects_budget_count_and_repo_cap() {
        let stack = compose_repo().stack.unwrap(); // max_boxes 2
        let l = Limits { budget: 13 << 30, max: 2 };
        assert!(matches!(admit(&[], "atlas", &stack, 10 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-atlas-0"));
        let one = [info("A", "atlas", 10, "dat-boxcache-atlas-0")];
        assert!(matches!(admit(&one, "atlas", &stack, 10 << 30, &l), Admit::Wait(r) if r.contains("budget")));
        assert!(matches!(admit(&one, "atlas", &stack, 3 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-atlas-1"));
        let two = [info("A", "calc", 1, "dat-boxcache-calc-0"), info("B", "calc", 1, "dat-boxcache-calc-1")];
        assert!(matches!(admit(&two, "atlas", &stack, 1 << 30, &l), Admit::Wait(r) if r.contains("boxes running")));
        let roomy = Limits { budget: 64 << 30, max: 5 };
        let mine = [info("A", "atlas", 1, "dat-boxcache-atlas-0"), info("B", "atlas", 1, "dat-boxcache-atlas-1")];
        assert!(matches!(admit(&mine, "atlas", &stack, 1 << 30, &roomy), Admit::Wait(r) if r.contains("max_boxes")));
    }

    #[test]
    fn budget_defaults_to_half_of_ram() {
        assert_eq!(mem_total("MemTotal:       28490000 kB\nMemFree: 1 kB\n"), Some(28490000 * 1024));
        let l = limits(&crate::profile::Boxes { memory_budget: Some("16g".into()), max: 3 }).unwrap();
        assert_eq!((l.budget, l.max), (16 << 30, 3));
        assert!(limits(&Default::default()).unwrap().budget > 0);
    }
```

Add this helper in `mod tests` too:

```rust
    impl BoxInfo {
        fn with_proxy(mut self, k: &str) -> Self { self.proxy_key = k.into(); self }
    }
```

- [ ] **Step 2: Run the tests to check they fail**

Run: `cargo test -q -p dat stack:: 2>&1 | tail -5`
Expected: compile errors (`BoxInfo`, `admit` and the rest are undefined).

- [ ] **Step 3: Implement**

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct BoxInfo {
    pub key: String,
    pub repo: String,
    pub memory: u64,
    pub volume: String,
    pub proxy_key: String,
    pub managed: bool,
    pub running: bool,
}

/// `docker ps -a --filter label=dat.box --format …` columns for `parse_ps`.
pub const PS_FORMAT: &str = "{{.Label \"dat.box\"}}\t{{.Label \"dat.repo\"}}\t{{.Label \"dat.memory\"}}\t{{.Label \"dat.boxcache\"}}\t{{.Label \"dat.proxykey\"}}\t{{.Label \"dat.managed\"}}\t{{.State}}";

pub fn parse_ps(out: &str) -> Vec<BoxInfo> {
    out.lines().filter_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        (f.len() == 7 && !f[0].is_empty()).then(|| BoxInfo {
            key: f[0].into(), repo: f[1].into(), memory: f[2].parse().unwrap_or(0),
            volume: f[3].into(), proxy_key: f[4].into(), managed: f[5] == "true", running: f[6] == "running",
        })
    }).collect()
}

pub struct Limits {
    pub budget: u64,
    pub max: usize,
}

pub(crate) fn mem_total(meminfo: &str) -> Option<u64> {
    let kb: u64 = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb * 1024)
}

pub fn limits(b: &crate::profile::Boxes) -> anyhow::Result<Limits> {
    let budget = match &b.memory_budget {
        Some(s) => crate::profile::parse_bytes(s)?,
        None => mem_total(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default()).unwrap_or(8 << 30) / 2,
    };
    Ok(Limits { budget, max: b.max })
}

pub enum Admit {
    /// Cache volume this box leases.
    Volume(String),
    /// Why it has to wait.
    Wait(String),
}

pub fn admit(boxes: &[BoxInfo], repo_name: &str, stack: &Stack, memory: u64, l: &Limits) -> Admit {
    let gib = |b: u64| format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64);
    if boxes.len() >= l.max {
        return Admit::Wait(format!("{} of {} boxes running", boxes.len(), l.max));
    }
    let used: u64 = boxes.iter().map(|b| b.memory).sum();
    if used + memory > l.budget {
        return Admit::Wait(format!("box memory budget: {} in use + {} needed > {}", gib(used), gib(memory), gib(l.budget)));
    }
    if boxes.iter().filter(|b| b.repo == repo_name).count() >= stack.max_boxes {
        return Admit::Wait(format!("{repo_name}: max_boxes {} reached", stack.max_boxes));
    }
    match (0..stack.max_boxes).map(|n| cache_volume(repo_name, n)).find(|v| !boxes.iter().any(|b| &b.volume == v)) {
        Some(v) => Admit::Volume(v),
        None => Admit::Wait(format!("{repo_name}: all cache volumes leased")),
    }
}
```

- [ ] **Step 4: Run the tests**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 58 passed`

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/stack.rs
git commit -m "feat(stack): box admission against memory budget and leases"
```

---

### Task 4: Image resolution per branch

**Files:**
- Modify: `crates/dat/src/git.rs` (add after `changed_files`, around line 163; tests in its `mod tests`)
- Modify: `crates/dat/src/stack.rs`

**Interfaces:**
- Consumes: `profile::PreloadImage` (Task 1)
- Produces:
  - `git::tree_hash(wt: &Path, path: &str) -> Result<String>`
  - `git::path_changed(wt: &Path, base: &str, path: &str) -> Result<bool>`: working tree versus `base`, including uncommitted changes
  - `git::path_dirty(wt: &Path, path: &str) -> Result<bool>`: working tree versus `HEAD`
  - `pub enum ImageSource { Host(String), Build { context: String, build_args: BTreeMap<String, String> } }`
  - `pub fn resolve_source(entry: &PreloadImage, labelled: Option<String>, latest: Option<String>, changed: bool) -> anyhow::Result<ImageSource>`

- [ ] **Step 1: Write the failing tests**

In `git.rs` `mod tests`:

```rust
    #[test]
    fn context_tree_hash_and_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        git(wt, &["init", "-q", "-b", "main"]).unwrap();
        git(wt, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(wt, &["config", "user.name", "Test"]).unwrap();
        std::fs::create_dir_all(wt.join("_docker/app")).unwrap();
        std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM alpine\n").unwrap();
        std::fs::write(wt.join("README"), "x").unwrap();
        commit_all(wt, "base").unwrap();
        let base = head(wt).unwrap();
        let tree = tree_hash(wt, "_docker/app").unwrap();
        assert_eq!(tree.len(), 40);
        std::fs::write(wt.join("README"), "y").unwrap();
        commit_all(wt, "docs").unwrap();
        assert!(!path_changed(wt, &base, "_docker/app").unwrap());
        assert_eq!(tree_hash(wt, "_docker/app").unwrap(), tree);
        std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM alpine\nLABEL x=1\n").unwrap();
        assert!(path_dirty(wt, "_docker/app").unwrap());
        assert!(path_changed(wt, &base, "_docker/app").unwrap());
        commit_all(wt, "dockerfile").unwrap();
        assert!(!path_dirty(wt, "_docker/app").unwrap());
        assert_ne!(tree_hash(wt, "_docker/app").unwrap(), tree);
    }
```

In `stack.rs` `mod tests`:

```rust
    #[test]
    fn image_source_resolution() {
        use crate::profile::PreloadImage;
        let built = PreloadImage::Built { image: "atlas-app".into(), context: "_docker/app".into(), build_args: [("DOCKER_UID".into(), "1000".into())].into() };
        let plain = PreloadImage::Plain("atlas-rabbit".into());
        // exact label match wins, even if the context changed
        assert_eq!(resolve_source(&built, Some("sha256:l".into()), Some("sha256:x".into()), true).unwrap(), ImageSource::Host("sha256:l".into()));
        // unchanged context: the host's latest
        assert_eq!(resolve_source(&built, None, Some("sha256:x".into()), false).unwrap(), ImageSource::Host("sha256:x".into()));
        // changed context: build in the box
        assert!(matches!(resolve_source(&built, None, Some("sha256:x".into()), true).unwrap(), ImageSource::Build { context, .. } if context == "_docker/app"));
        assert_eq!(resolve_source(&plain, None, Some("sha256:r".into()), true).unwrap(), ImageSource::Host("sha256:r".into()));
        let err = resolve_source(&plain, None, None, false).unwrap_err().to_string();
        assert!(err.contains("atlas-rabbit") && err.contains("README"), "{err}");
        assert!(resolve_source(&built, None, None, false).is_err());
    }
```

- [ ] **Step 2: Run the tests to check they fail**

Run: `cargo test -q -p dat context_tree image_source 2>&1 | tail -5`
Expected: compile errors (`tree_hash`, `resolve_source` and the rest are undefined).

- [ ] **Step 3: Implement**

In `git.rs`:

```rust
/// Tree hash of `path` at HEAD: the identity of an image's build context.
pub fn tree_hash(wt: &Path, path: &str) -> Result<String> {
    git(wt, &["rev-parse", &format!("HEAD:{path}")])
}

fn diff_quiet(wt: &Path, rev: &str, path: &str) -> Result<bool> {
    let s = Command::new("git").arg("-C").arg(wt).args(["diff", "--quiet", rev, "--", path]).status()?;
    match s.code() { Some(0) => Ok(false), Some(1) => Ok(true), _ => bail!("git diff {rev} -- {path} failed") }
}

/// Working tree differs from `base` under `path` (uncommitted changes included).
pub fn path_changed(wt: &Path, base: &str, path: &str) -> Result<bool> {
    diff_quiet(wt, base, path)
}

/// Uncommitted changes under `path`.
pub fn path_dirty(wt: &Path, path: &str) -> Result<bool> {
    diff_quiet(wt, "HEAD", path)
}
```

In `stack.rs`, extend the `use` line to
`use crate::profile::{PreloadImage, Repo, Stack};` and add `use std::collections::BTreeMap;`:

```rust
#[derive(Debug, PartialEq)]
pub enum ImageSource {
    /// Image ID in the worker's image store, preloaded into the box.
    Host(String),
    /// Branch changed the context: build it inside the box.
    Build { context: String, build_args: BTreeMap<String, String> },
}

/// `labelled`: host image with `dat.context=<tree hash>`; `latest`: host `<image>:latest`;
/// `changed`: the run's branch changed the context compared with its base.
pub fn resolve_source(entry: &PreloadImage, labelled: Option<String>, latest: Option<String>, changed: bool) -> anyhow::Result<ImageSource> {
    let missing = || anyhow::anyhow!("image {} is not on this worker; build it as the project's README says (see `dat stack images`)", entry.image());
    match entry {
        PreloadImage::Plain(_) => latest.map(ImageSource::Host).ok_or_else(missing),
        PreloadImage::Built { context, build_args, .. } => match (labelled, changed) {
            (Some(id), _) => Ok(ImageSource::Host(id)),
            (None, false) => latest.map(ImageSource::Host).ok_or_else(missing),
            (None, true) => Ok(ImageSource::Build { context: context.clone(), build_args: build_args.clone() }),
        },
    }
}
```

- [ ] **Step 4: Run the tests**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 60 passed`

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/git.rs crates/dat/src/stack.rs
git commit -m "feat(stack): resolve preload images per branch by context tree hash"
```

---

### Task 5: Host-safety helpers

**Files:**
- Modify: `crates/dat/src/stack.rs`

**Interfaces:**
- Produces:
  - `pub fn mount_flags_ok(options: &str) -> bool`
  - `pub fn mount_ok(dir: &Path) -> anyhow::Result<bool>` (uses `findmnt`)
  - `pub const MOUNT_FIX: &str`: the hint text
  - `pub fn resolve_files(source: &Path, wt: &Path, patterns: &[String]) -> anyhow::Result<Vec<(PathBuf, String)>>`
  - `pub fn sweep_script(uid: u32, gid: u32) -> String`
  - `pub const RESET_SCRIPT: &str`

- [ ] **Step 1: Write the failing tests**

```rust
    #[test]
    fn mount_flags() {
        assert!(mount_flags_ok("rw,nosuid,nodev,relatime"));
        assert!(!mount_flags_ok("rw,relatime,seclabel,compress=zstd:1"));
        assert!(!mount_flags_ok("rw,nosuid"));
    }

    fn git_in(dir: &Path, args: &[&str]) {
        assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
    }

    #[test]
    fn files_must_be_ignored_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = (tmp.path().join("src"), tmp.path().join("wt"));
        for d in [&src, &wt] {
            std::fs::create_dir_all(d.join("backend/src/a/config")).unwrap();
            git_in(d, &["init", "-q"]);
            std::fs::write(d.join(".gitignore"), ".env\n*.local.neon\n").unwrap();
        }
        std::fs::write(src.join(".env"), "SECRET=1").unwrap();
        std::fs::write(src.join("backend/src/a/config/config.local.neon"), "x").unwrap();
        std::fs::write(src.join("tracked.txt"), "t").unwrap();
        let got = resolve_files(&src, &wt, &[".env".into(), "backend/src/*/config/config.local.neon".into()]).unwrap();
        let rels: Vec<&str> = got.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(rels, [".env", "backend/src/a/config/config.local.neon"]);
        assert_eq!(got[0].0, src.join(".env"));
        assert!(resolve_files(&src, &wt, &["tracked.txt".into()]).unwrap_err().to_string().contains("matched nothing"));
        std::fs::write(wt.join(".gitignore"), "").unwrap(); // the branch no longer ignores it
        assert!(resolve_files(&src, &wt, &[".env".into()]).unwrap_err().to_string().contains("not ignored"));
        std::fs::write(wt.join(".gitignore"), ".env\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link.env")).unwrap();
        std::fs::write(src.join(".gitignore"), ".env\n*.env\n").unwrap();
        std::fs::write(wt.join(".gitignore"), ".env\n*.env\n").unwrap();
        assert!(resolve_files(&src, &wt, &["link.env".into()]).unwrap_err().to_string().contains("regular file"));
    }

    #[test]
    fn sweep_script_fixes_owner_and_setuid_without_crossing_mounts() {
        let s = sweep_script(1000, 1000);
        assert!(s.contains("find /work -xdev ! -user 1000 -exec chown -h 1000:1000 {} +"));
        assert!(s.contains("find /work -xdev -perm /6000 -exec chmod u-s,g-s {} +"));
        assert!(RESET_SCRIPT.contains("docker volume prune -af"));
    }
```

- [ ] **Step 2: Run the tests to check they fail**

Run: `cargo test -q -p dat stack:: 2>&1 | tail -5`
Expected: compile errors.

- [ ] **Step 3: Implement**

```rust
pub fn mount_flags_ok(options: &str) -> bool {
    let o: Vec<&str> = options.split(',').collect();
    o.contains(&"nosuid") && o.contains(&"nodev")
}

pub const MOUNT_FIX: &str = "box repos need the worktrees folder on a nosuid,nodev mount (box root writes files as host root): \
    sudo mount --bind -o nosuid,nodev <dir> <dir>, and add `<dir> <dir> none bind,nosuid,nodev 0 0` to /etc/fstab";

pub fn mount_ok(dir: &Path) -> anyhow::Result<bool> {
    let out = std::process::Command::new("findmnt").args(["-n", "-o", "OPTIONS", "-T"]).arg(dir).output()?;
    anyhow::ensure!(out.status.success(), "findmnt {} failed", dir.display());
    Ok(mount_flags_ok(String::from_utf8_lossy(&out.stdout).trim()))
}

/// `files:` patterns → (file in the source checkout, path in the worktree). Each match must be
/// a regular file the source ignores and the run's branch still ignores: it's mounted over
/// the worktree path inside the box, and must never be committed.
pub fn resolve_files(source: &Path, wt: &Path, patterns: &[String]) -> anyhow::Result<Vec<(PathBuf, String)>> {
    use anyhow::Context;
    anyhow::ensure!(patterns.is_empty() || source.join(".git").exists(), "`files:` needs a working checkout as `source` ({})", source.display());
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for pat in patterns {
        let ls = std::process::Command::new("git").arg("-C").arg(source)
            .args(["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--", pat]).output()?;
        anyhow::ensure!(ls.status.success(), "git ls-files {pat} in {}", source.display());
        let rels: Vec<String> = String::from_utf8(ls.stdout)?.split('\0').filter(|s| !s.is_empty()).map(String::from).collect();
        anyhow::ensure!(!rels.is_empty(), "files: {pat:?} matched nothing ignored in {}", source.display());
        for rel in rels {
            let src = source.join(&rel);
            let meta = std::fs::symlink_metadata(&src).with_context(|| src.display().to_string())?;
            anyhow::ensure!(meta.is_file(), "files: {rel} must be a regular file");
            let ignored = std::process::Command::new("git").arg("-C").arg(wt).args(["check-ignore", "-q", "--", &rel]).status()?;
            anyhow::ensure!(ignored.success(), "files: {rel} is not ignored in the run's branch; it would be committed");
            if !out.iter().any(|(_, r)| r == &rel) { out.push((src, rel)); }
        }
    }
    Ok(out)
}

/// Run in the box as box root: worktree files back to the host user, no setuid/setgid.
/// `-xdev` skips the read-only `files:` mounts.
pub fn sweep_script(uid: u32, gid: u32) -> String {
    format!("find /work -xdev ! -user {uid} -exec chown -h {uid}:{gid} {{}} + ; find /work -xdev -perm /6000 -exec chmod u-s,g-s {{}} + ; true")
}

/// Inner daemon back to images only: no containers, volumes or networks from a previous run.
pub const RESET_SCRIPT: &str = "c=$(docker ps -aq); [ -z \"$c\" ] || docker rm -f $c >/dev/null; docker volume prune -af >/dev/null; docker network prune -f >/dev/null";
```

- [ ] **Step 4: Run the tests**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 63 passed`

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/stack.rs
git commit -m "feat(stack): host-safety helpers (mount check, files, sweep)"
```

---

### Task 6: The box image and lifecycle (ensure, exec, teardown, reap)

**Files:**
- Create: `images/box/Dockerfile`
- Create: `crates/dat/tests/fixtures/stack/docker-compose.yml`
- Modify: `crates/dat/src/stack.rs`
- Modify: `crates/dat/src/gates.rs` (add the `tail` helper; `run_cmd` and `run_host` use it)

**Interfaces:**
- Consumes: everything in Tasks 2–5; `runner::{ensure_network, random_key}`; `gates::GateResult`; `git::{tree_hash, path_changed, path_dirty}`
- Produces:
  - `pub type Sink = std::sync::Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>`, `pub fn noop_sink() -> Sink`
  - `pub struct Target { pub root: PathBuf, pub key: String, pub repo_name: String, pub repo: Repo, pub wt: PathBuf, pub base_sha: Option<String>, pub boxes: crate::profile::Boxes, pub managed: bool, pub sink: Sink }`
  - `pub async fn exec(t: &Target, name: &str, cmd: &str) -> anyhow::Result<GateResult>`
  - `pub async fn teardown(root: &Path, key: &str) -> anyhow::Result<()>`
  - `pub async fn reap(root: &Path, keep: impl Fn(&str) -> bool) -> anyhow::Result<Vec<String>>`
  - `pub fn list() -> anyhow::Result<Vec<BoxInfo>>`
  - `pub(crate) fn tail(text: &str) -> String` (in `gates.rs`)

- [ ] **Step 1: Create the image and the fixture**

`images/box/Dockerfile`:

```dockerfile
# dat stack box (stack.rs): runs under --runtime=sysbox-runc with its own dockerd.
# dat starts it with `--entrypoint dockerd … --host=unix:///var/run/docker.sock`; never use the
# stock dind entrypoint, which also opens an unauthenticated API on :2375.
FROM docker:29-dind
RUN apk add --no-cache findutils coreutils
```

`crates/dat/tests/fixtures/stack/docker-compose.yml`:

```yaml
# stack.rs integration test: one app, one dependency, unmodified compose.
services:
  app:
    image: busybox:1.36
    command: sleep infinity
  redis:
    image: redis:7-alpine
```

Build: `docker build -t dat/box images/box`
Expected: `naming to docker.io/dat/box` at the end.

- [ ] **Step 2: Write the failing integration test.** It's skipped unless
  `DAT_BOX_TESTS=1`, `sysbox-runc` is registered and the `dat/box` image exists.

```rust
    fn box_tests_enabled() -> bool {
        let runtimes = std::process::Command::new("docker").args(["info", "--format", "{{json .Runtimes}}"]).output();
        std::env::var("DAT_BOX_TESTS").as_deref() == Ok("1")
            && runtimes.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("sysbox-runc"))
            && std::process::Command::new("docker").args(["image", "inspect", BOX_IMAGE]).output().is_ok_and(|o| o.status.success())
    }

    #[tokio::test]
    async fn box_runs_compose_gates_isolated_and_cleans_up() {
        if !box_tests_enabled() { eprintln!("skipped: set DAT_BOX_TESTS=1 with sysbox and dat/box"); return; }
        // The shared dat-proxy reads allowlists from the checkout's data/proxy/allow.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let tmp = tempfile::tempdir().unwrap(); // /tmp is nosuid,nodev on Fedora/Ubuntu
        let wt = tmp.path().join("STK-1");
        std::fs::create_dir(&wt).unwrap();
        std::fs::copy(root.join("crates/dat/tests/fixtures/stack/docker-compose.yml"), wt.join("docker-compose.yml")).unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {compose: docker-compose.yml, service: app, memory: 1g, cpus: 1}").unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = events.clone();
        let t = Target { root: root.clone(), key: "STK-1".into(), repo_name: "stk".into(), repo, wt: wt.clone(), base_sha: None,
            boxes: crate::profile::Boxes { memory_budget: Some("4g".into()), max: 2 }, managed: false,
            sink: std::sync::Arc::new(move |kind, _| seen.lock().unwrap().push(kind.to_string())) };

        let r = exec(&t, "test", "echo PING | nc -w 2 redis 6379 | grep -q PONG && echo reachable").await.unwrap();
        assert!(r.ok && r.output.contains("reachable"), "{}", r.output);
        assert!(events.lock().unwrap().iter().any(|e| e == "box_up"));

        let r = exec(&t, "egress", "nc -w 5 1.1.1.1 443 </dev/null").await.unwrap();
        assert!(!r.ok, "inner container reached the internet: {}", r.output);

        let r = exec(&t, "plant", "cp /bin/busybox /work/planted && chmod 4755 /work/planted").await.unwrap();
        assert!(r.ok, "{}", r.output);
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(wt.join("planted")).unwrap();
        assert_eq!(m.uid(), unsafe_uid());
        assert_eq!(m.mode() & 0o6000, 0, "setuid survived the sweep");

        teardown(&root, "STK-1").await.unwrap();
        assert!(!list().unwrap().iter().any(|b| b.key == "STK-1"));
        assert!(!root.join("data/boxes/STK-1").exists());
    }

    fn unsafe_uid() -> u32 {
        String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap().trim().parse().unwrap()
    }
```

- [ ] **Step 3: Run it to check it fails**

Run: `DAT_BOX_TESTS=1 cargo test -q -p dat box_runs_compose 2>&1 | tail -5`
Expected: a compile error, because `Target`, `exec`, `teardown` and `list` are undefined.

- [ ] **Step 4: Implement `tail` in `gates.rs`**

Add to `gates.rs`, and use it in `run_cmd` and `run_host` in place of their own tail code:

```rust
/// Last OUTPUT_TAIL bytes, on a char boundary: what agents get on failure.
pub(crate) fn tail(text: &str) -> String {
    let start = text.len().saturating_sub(OUTPUT_TAIL);
    let start = (start..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(text.len());
    text[start..].to_string()
}
```

In `run_cmd`, replace the three lines from `let start = text.len()…` to the `Ok(GateResult { … })` with:

```rust
    Ok(GateResult { name: name.into(), ok: out.status.success(), output: tail(&text) })
```

In `run_host`, replace the `let start = …; text.drain(..start);` lines and the return with:

```rust
    Ok(GateResult { name: "setup_host".into(), ok, output: tail(&text) })
```

(`text` no longer needs `mut` there.)

- [ ] **Step 5: Implement the lifecycle in `stack.rs`**

```rust
use crate::gates::GateResult;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub type Sink = std::sync::Arc<dyn Fn(&str, Value) + Send + Sync>;

pub fn noop_sink() -> Sink {
    std::sync::Arc::new(|_, _| {})
}

/// Everything `stack.rs` needs for one run; owned, so it can travel to a worker later (#6).
#[derive(Clone)]
pub struct Target {
    pub root: PathBuf,
    pub key: String,
    pub repo_name: String,
    pub repo: Repo,
    pub wt: PathBuf,
    pub base_sha: Option<String>,
    pub boxes: crate::profile::Boxes,
    /// `serve` runs: the reaper may remove the box. `dat stack gate`: only `dat stack down`.
    pub managed: bool,
    /// Run events (box_up, box_waiting); the caller decides where they go.
    pub sink: Sink,
}

const EXEC_TIMEOUT: Duration = Duration::from_secs(3600);
const WAIT_LIMIT: Duration = Duration::from_secs(2 * 3600);

fn docker(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("docker").args(args).output()?)
}

async fn docker_async(args: &[String], timeout: Duration) -> Result<(bool, String)> {
    let run = tokio::process::Command::new("docker").args(args).kill_on_drop(true).output();
    match tokio::time::timeout(timeout, run).await {
        Ok(out) => {
            let out = out?;
            Ok((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)))
        }
        Err(_) => Ok((false, format!("timed out after {} s", timeout.as_secs()))),
    }
}

/// `docker exec <box> sh -c <script>` as box root, in /work.
async fn in_box(key: &str, script: &str, timeout: Duration) -> Result<(bool, String)> {
    docker_async(&["exec".into(), "-w".into(), "/work".into(), box_name(key), "sh".into(), "-c".into(), script.into()], timeout).await
}

pub fn list() -> Result<Vec<BoxInfo>> {
    let out = docker(&["ps", "-a", "--filter", "label=dat.box", "--format", PS_FORMAT])?;
    anyhow::ensure!(out.status.success(), "docker ps: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

fn ids() -> Result<(u32, u32)> {
    let id = |f: &str| -> Result<u32> { Ok(String::from_utf8(std::process::Command::new("id").arg(f).output()?.stdout)?.trim().parse()?) };
    Ok((id("-u")?, id("-g")?))
}

fn box_dir(root: &Path, key: &str) -> PathBuf {
    root.join("data/boxes").join(key)
}

/// Runs one gate command in the run's box, creating the box first if needed.
pub async fn exec(t: &Target, name: &str, cmd: &str) -> Result<GateResult> {
    let stack = t.repo.stack.as_ref().context("repository has no stack")?;
    if let Some(failed) = ensure(t).await? {
        return Ok(failed);
    }
    let (ok, text) = docker_async(&exec_args(&t.key, stack, cmd), EXEC_TIMEOUT).await?;
    let (uid, gid) = ids()?;
    in_box(&t.key, &sweep_script(uid, gid), Duration::from_secs(300)).await?;
    Ok(GateResult { name: name.into(), ok, output: crate::gates::tail(&text) })
}

/// Box up and healthy. `Some(result)` is a failed box setup, reported as gate `box`.
async fn ensure(t: &Target) -> Result<Option<GateResult>> {
    let name = box_name(&t.key);
    let running = docker(&["inspect", "-f", "{{.State.Running}}", &name])?;
    if String::from_utf8_lossy(&running.stdout).trim() == "true" {
        return Ok(None);
    }
    if running.status.success() {
        teardown(&t.root, &t.key).await?; // stopped or half-built: start clean
    }
    let stack = t.repo.stack.as_ref().context("repository has no stack")?;
    let worktrees = t.wt.parent().context("worktree parent")?;
    anyhow::ensure!(mount_ok(worktrees)?, "{}", MOUNT_FIX.replace("<dir>", &worktrees.display().to_string()));
    let files = match t.repo.source_path() {
        Some(src) => resolve_files(&src, &t.wt, &stack.files)?,
        None if stack.files.is_empty() => vec![],
        None => bail!("`files:` needs the repository's `source` checkout"),
    };
    let memory = crate::profile::parse_bytes(&stack.memory)?;
    let limits = limits(&t.boxes)?;
    let dir = box_dir(&t.root, &t.key);
    let started = Instant::now();
    let mut waited = false;
    let proxy_key = crate::runner::random_key()?;
    // Admission and `docker run` under one lock, so two runs can't lease one volume.
    loop {
        std::fs::create_dir_all(t.root.join("data/boxes"))?;
        let lock = std::fs::File::create(t.root.join("data/boxes/.admit.lock"))?;
        lock.lock()?;
        match admit(&list()?, &t.repo_name, stack, memory, &limits) {
            Admit::Wait(reason) => {
                drop(lock);
                if !waited { (t.sink)("box_waiting", json!({"reason": reason})); waited = true; }
                anyhow::ensure!(started.elapsed() < WAIT_LIMIT, "no box capacity for 2 hours: {reason}");
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
            Admit::Volume(volume) => {
                crate::runner::ensure_network(&t.root)?;
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join("override.yml"), override_yaml(&[]))?;
                std::fs::write(dir.join("docker-config.json"), docker_config(&format!("http://{proxy_key}:x@dat-proxy:3128")))?;
                std::fs::write(dir.join("placeholders.json"), serde_json::to_string(&files.iter().map(|(_, r)| r).collect::<Vec<_>>())?)?;
                std::fs::write(t.root.join("data/proxy/allow").join(&proxy_key), allowlist(&t.repo).join("\n"))?;
                let spec = BoxSpec { key: &t.key, repo_name: &t.repo_name, stack, memory, wt: &t.wt, volume: &volume,
                    proxy_key: &proxy_key, box_dir: &dir, files: &files, managed: t.managed };
                let out = docker(&box_run_args(&spec).iter().map(String::as_str).collect::<Vec<_>>())?;
                drop(lock);
                anyhow::ensure!(out.status.success(), "box start failed: {}", String::from_utf8_lossy(&out.stderr).trim());
                break;
            }
        }
    }
    let waited_secs = started.elapsed().as_secs();
    let mut phases: Vec<(String, f64)> = Vec::new();
    let mut images: Vec<Value> = Vec::new();
    match setup_box(t, stack, &dir, &mut phases, &mut images).await {
        Ok(()) => {
            (t.sink)("box_up", json!({"waited_secs": waited_secs, "phases": phases, "images": images}));
            Ok(None)
        }
        Err(e) => {
            let output = crate::gates::tail(&format!("{e:#}"));
            (t.sink)("box_failed", json!({"phases": phases, "error": output}));
            teardown(&t.root, &t.key).await?;
            Ok(Some(GateResult { name: "box".into(), ok: false, output }))
        }
    }
}

async fn setup_box(t: &Target, stack: &Stack, dir: &Path, phases: &mut Vec<(String, f64)>, images: &mut Vec<Value>) -> Result<()> {
    let key = &t.key;
    let mut phase = |name: &str, since: Instant| phases.push((name.into(), since.elapsed().as_secs_f64()));
    let step = |what: &'static str, (ok, out): (bool, String)| if ok { Ok(out) } else { Err(anyhow::anyhow!("{what} failed:\n{out}")) };

    let since = Instant::now();
    let mut ready = false;
    for _ in 0..60 {
        if docker(&["exec", &box_name(key), "docker", "info"])?.status.success() { ready = true; break; }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    anyhow::ensure!(ready, "inner dockerd did not start in 30 s");
    step("docker config", in_box(key, "mkdir -p /root/.docker && cp /dat/docker-config.json /root/.docker/config.json", Duration::from_secs(30)).await?)?;
    step("reset inner daemon", in_box(key, RESET_SCRIPT, Duration::from_secs(300)).await?)?;
    phase("dockerd", since);

    let since = Instant::now();
    for entry in &stack.preload_images {
        images.push(preload(t, entry).await?);
    }
    step("image prune", in_box(key, "docker image prune -f >/dev/null; docker builder prune -f --keep-storage 10GB >/dev/null", Duration::from_secs(600)).await?)?;
    phase("images", since);

    let since = Instant::now();
    if let Some(df) = &stack.dockerfile {
        step("docker build", in_box(key, &format!("docker build -q -f {} -t {DOCKERFILE_TAG} .", sh_quote(df)), Duration::from_secs(3600)).await?)?;
    }
    if let Some(compose) = &stack.compose {
        let services = step("compose config", in_box(key, &format!("docker compose -f {} config --services", sh_quote(compose)), Duration::from_secs(60)).await?)?;
        let services: Vec<String> = services.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
        std::fs::write(dir.join("override.yml"), override_yaml(&services))?;
        step("compose build", in_box(key, &format!("docker compose -f {} -f /dat/override.yml build -q", sh_quote(compose)), Duration::from_secs(3600)).await?)?;
    }
    phase("build", since);

    let since = Instant::now();
    if let Some(prepare) = &stack.prepare {
        step("prepare", in_box(key, prepare, Duration::from_secs(1800)).await?)?;
    }
    phase("prepare", since);

    if let Some(compose) = &stack.compose {
        let since = Instant::now();
        step("compose up", in_box(key, &format!("docker compose -f {} -f /dat/override.yml up -d", sh_quote(compose)), Duration::from_secs(900)).await?)?;
        phase("up", since);
    }
    let (uid, gid) = ids()?;
    in_box(key, &sweep_script(uid, gid), Duration::from_secs(300)).await?;
    Ok(())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn host_id(reference: &str) -> Result<Option<String>> {
    let out = docker(&["image", "inspect", "-f", "{{.Id}}", reference])?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

fn host_labelled(image: &str, tree: &str) -> Result<Option<String>> {
    let out = docker(&["images", "--no-trunc", "--filter", &format!("reference={image}"), "--filter", &format!("label=dat.context={tree}"), "--format", "{{.ID}}"])?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().next().map(String::from))
}

/// One `preload_images` entry into the box, tagged `<image>:latest`; drops its other versions there.
async fn preload(t: &Target, entry: &PreloadImage) -> Result<Value> {
    let image = entry.image();
    let latest = host_id(&format!("{image}:latest"))?;
    let (labelled, changed) = match entry {
        PreloadImage::Built { context, .. } => {
            let dirty = crate::git::path_dirty(&t.wt, context)?;
            let labelled = if dirty { None } else { host_labelled(image, &crate::git::tree_hash(&t.wt, context)?)? };
            let changed = match &t.base_sha { Some(base) => crate::git::path_changed(&t.wt, base, context)?, None => false };
            (labelled, changed)
        }
        PreloadImage::Plain(_) => (None, false),
    };
    let tag = format!("{image}:latest");
    let key = &t.key;
    let fail = |what: &str, out: String| anyhow::anyhow!("{image}: {what} failed:\n{out}");
    match resolve_source(entry, labelled, latest, changed)? {
        ImageSource::Host(id) => {
            let (present, _) = in_box(key, &format!("docker image inspect {id} >/dev/null 2>&1"), Duration::from_secs(30)).await?;
            if !present {
                let pipe = tokio::process::Command::new("sh").args(["-c", "docker save \"$1\" | docker exec -i \"$2\" docker load -q", "sh", &id, &box_name(key)])
                    .kill_on_drop(true).output();
                let out = tokio::time::timeout(Duration::from_secs(1800), pipe).await.context("image load timed out")??;
                if !out.status.success() { return Err(fail("load", String::from_utf8_lossy(&out.stderr).into_owned())); }
            }
            let (ok, out) = in_box(key, &format!("docker tag {id} {} && for i in $(docker images --no-trunc -q {}); do [ \"$i\" = {id} ] || docker rmi -f \"$i\" >/dev/null; done",
                sh_quote(&tag), sh_quote(image)), Duration::from_secs(120)).await?;
            if !ok { return Err(fail("tag", out)); }
            Ok(json!({"image": image, "source": "host", "id": id, "copied": !present}))
        }
        ImageSource::Build { context, build_args } => {
            let args: String = build_args.iter().map(|(k, v)| format!(" --build-arg {}", sh_quote(&format!("{k}={v}")))).collect();
            let (ok, out) = in_box(key, &format!("docker build -q -t {}{args} {}", sh_quote(&tag), sh_quote(&context)), Duration::from_secs(3600)).await?;
            if !ok { return Err(fail("build", out)); }
            Ok(json!({"image": image, "source": "build", "context": context}))
        }
    }
}

/// Inner stack down, worktree swept back to the host user, box and its proxy key removed.
pub async fn teardown(root: &Path, key: &str) -> Result<()> {
    let Some(info) = list()?.into_iter().find(|b| b.key == key) else {
        let _ = std::fs::remove_dir_all(box_dir(root, key));
        return Ok(());
    };
    if !info.running {
        let _ = docker(&["start", &box_name(key)]);
        for _ in 0..40 {
            if docker(&["exec", &box_name(key), "docker", "info"])?.status.success() { break; }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let _ = in_box(key, RESET_SCRIPT, Duration::from_secs(300)).await;
    let (uid, gid) = ids()?;
    let _ = in_box(key, &sweep_script(uid, gid), Duration::from_secs(300)).await;
    let wt = String::from_utf8_lossy(&docker(&["inspect", "-f", "{{range .Mounts}}{{if eq .Destination \"/work\"}}{{.Source}}{{end}}{{end}}", &box_name(key)])?.stdout).trim().to_string();
    let out = docker(&["rm", "-f", &box_name(key)])?;
    anyhow::ensure!(out.status.success(), "docker rm {}: {}", box_name(key), String::from_utf8_lossy(&out.stderr).trim());
    if !info.proxy_key.is_empty() {
        let _ = std::fs::remove_file(root.join("data/proxy/allow").join(&info.proxy_key));
    }
    // Docker created empty root-owned mount points for `files:` in the worktree.
    let dir = box_dir(root, key);
    if let (false, Ok(list)) = (wt.is_empty(), std::fs::read_to_string(dir.join("placeholders.json"))) {
        let rels: Vec<String> = serde_json::from_str(&list).unwrap_or_default();
        for rel in rels {
            let p = Path::new(&wt).join(rel);
            if std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 0) { let _ = std::fs::remove_file(&p); }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Removes every managed box whose run no longer needs one (`keep` says which runs do).
pub async fn reap(root: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<String>> {
    let mut removed = Vec::new();
    for b in list()? {
        if b.managed && !keep(&b.key) {
            teardown(root, &b.key).await?;
            removed.push(b.key);
        }
    }
    Ok(removed)
}
```

- [ ] **Step 6: Run the unit tests, then the integration test**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 64 passed` (the integration test prints "skipped" without the env).

Run: `DAT_BOX_TESTS=1 cargo test -q -p dat box_runs_compose -- --nocapture 2>&1 | tail -15`
Expected: PASS within about 2 minutes (pulls busybox and redis through the proxy on the first run).

If the egress assertion fails (a direct TCP connection got out), check that `dat-agents` is `--internal` (`docker network inspect dat-agents -f '{{.Internal}}'`).

- [ ] **Step 7: Commit**

```bash
git add images/box/Dockerfile crates/dat/tests/fixtures/stack crates/dat/src/stack.rs crates/dat/src/gates.rs
git commit -m "feat(stack): box lifecycle with preload, prepare, sweep and reaper"
```

---

### Task 7: Route gates through boxes and wire the flow

**Files:**
- Modify: `crates/dat/src/gates.rs` (`setup`, `tests`, `green` and the test take `&stack::Target`)
- Modify: `crates/dat/src/flow.rs`: callers at lines 602, 741, 748, 826, 872 and 896; a new `target()`; the reaper in `serve` (line 1121) and after `recover()`

**Interfaces:**
- Consumes: `stack::{Target, exec, reap, noop_sink, Sink}` (Task 6)
- Produces:
  - `gates::setup(t: &stack::Target) -> Result<Option<GateResult>>`
  - `gates::tests(t: &stack::Target) -> Result<Option<GateResult>>`
  - `gates::green(t: &stack::Target) -> Result<Vec<GateResult>>`
  - `App::target(&self, key: &str, ctx: &Ctx) -> Result<stack::Target>`
  - `pub(crate) fn needs_box(state: IssueState) -> bool` (in `flow.rs`)

- [ ] **Step 1: Update the existing gates test (failing)**

Replace the body of `host_setup_reruns_only_when_manifests_change` in `gates.rs`:

```rust
    #[tokio::test]
    async fn host_setup_reruns_only_when_manifests_change() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("KEY-1");
        std::fs::create_dir(&wt).unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: 'echo run >> ../count'}").unwrap();
        let t = crate::stack::Target { root: tmp.path().into(), key: "KEY-1".into(), repo_name: "r".into(), repo, wt: wt.clone(),
            base_sha: None, boxes: Default::default(), managed: false, sink: crate::stack::noop_sink() };
        let runs = || std::fs::read_to_string(tmp.path().join("count")).unwrap_or_default().lines().count();
        assert!(setup(&t).await.unwrap().unwrap().ok);
        assert!(setup(&t).await.unwrap().is_none());
        assert_eq!(runs(), 1);
        std::fs::write(wt.join("package-lock.json"), "{}").unwrap();
        assert!(tests(&t).await.unwrap().is_none());
        assert_eq!(runs(), 2);
    }
```

Add to `flow.rs` tests:

```rust
    #[test]
    fn boxes_only_live_in_gate_states() {
        use IssueState::*;
        for s in [Planning, Chunks, CodeReview, Verify] { assert!(needs_box(s), "{s:?}"); }
        for s in [Detected, Triage, NeedsInfo, PlanReview, PrDraft, CiWait, Uat, PrReady, PrMonitor, Done, Escalated, WaitingQuota,
                  ReviewContext, ReviewLoop, MyReview, ReviewWatch] { assert!(!needs_box(s), "{s:?}"); }
    }
```

- [ ] **Step 2: Run the tests to check they fail**

Run: `cargo test -q -p dat 2>&1 | tail -5`
Expected: compile errors (the signatures don't match, `needs_box` is undefined).

- [ ] **Step 3: Implement in `gates.rs`**

Change the three public functions to take `t: &crate::stack::Target`, and add a router:

```rust
use crate::stack::Target;

async fn run(t: &Target, name: &str, cmd: &str) -> Result<GateResult> {
    if t.repo.stack.is_some() {
        crate::stack::exec(t, name, cmd).await
    } else {
        run_cmd(&t.root, &t.repo, &t.wt, name, cmd).await
    }
}

/// Install dependencies when the worktree is new or its manifests changed.
pub async fn setup(t: &Target) -> Result<Option<GateResult>> {
    let (c, wt) = (&t.repo.commands, t.wt.as_path());
    let stamp = deps_stamp(wt);
    if (c.setup_host.is_none() && c.setup.is_none())
        || std::fs::read_to_string(marker(wt)).is_ok_and(|m| m == stamp)
    {
        return Ok(None);
    }
    let mut r = None;
    if let Some(cmd) = &c.setup_host {
        r = Some(run_host(wt, cmd).await?);
    }
    if let (Some(cmd), true) = (&c.setup, r.as_ref().is_none_or(|r| r.ok)) {
        r = Some(run(t, "setup", cmd).await?);
    }
    if r.as_ref().is_some_and(|r| r.ok) {
        std::fs::write(marker(wt), stamp)?;
    }
    Ok(r)
}

pub async fn tests(t: &Target) -> Result<Option<GateResult>> {
    if let Some(r) = setup(t).await?.filter(|r| !r.ok) {
        return Ok(Some(r));
    }
    match &t.repo.commands.test {
        Some(cmd) => run(t, "test", cmd).await.map(Some),
        None => Ok(None),
    }
}

/// Green gate: every configured check, stopping at the first failure.
pub async fn green(t: &Target) -> Result<Vec<GateResult>> {
    let c = &t.repo.commands;
    let mut results = vec![];
    if let Some(r) = setup(t).await?.filter(|r| !r.ok) {
        return Ok(vec![r]);
    }
    for (name, cmd) in [("lint", &c.lint), ("typecheck", &c.typecheck), ("test", &c.test), ("build", &c.build)] {
        if let Some(cmd) = cmd {
            let r = run(t, name, cmd).await?;
            let failed = !r.ok;
            results.push(r);
            if failed {
                break;
            }
        }
    }
    Ok(results)
}
```

(`setup_host` never reaches a box repo, because `check_stack` rejects that combination at
profile load.)

- [ ] **Step 4: Implement in `flow.rs`**

Add near the other free functions (after `state_str` or the `use` block):

```rust
/// States that run gates; a run's box is reaped in every other state (stack.rs).
pub(crate) fn needs_box(state: IssueState) -> bool {
    use IssueState::*;
    matches!(state, Planning | Chunks | CodeReview | Verify)
}
```

Add to `impl App`, next to `wt()`:

```rust
    /// Gate target for this run; box events go to the run's event log.
    pub(crate) fn target(&self, key: &str, ctx: &Ctx) -> Result<crate::stack::Target> {
        let (root, k) = (self.root.clone(), key.to_string());
        let sink: crate::stack::Sink = std::sync::Arc::new(move |kind, data| {
            if let Ok(c) = db::open(&root.join("data/state.db")) { let _ = db::event(&c, Some(&k), None, kind, &data); }
        });
        Ok(crate::stack::Target {
            root: self.root.clone(), key: key.into(), repo_name: ctx.repo.clone().context("repository name")?,
            repo: self.repo(ctx)?.clone(), wt: Self::wt(ctx)?, base_sha: ctx.base_sha.clone(),
            boxes: self.profile.boxes.clone(), managed: true, sink,
        })
    }
```

Replace each gates call. The left side is the current code, the right side what replaces it:

| Line | Before | After |
|---|---|---|
| 602 | `gates::green(&self.root, &repo, &wt).await?` | `gates::green(&self.target(key, ctx)?).await?` |
| 741 | `gates::setup(&self.root, &repo, &wt).await?` | `gates::setup(&self.target(key, ctx)?).await?` |
| 748 | `gates::tests(&self.root, &repo, &wt).await?` | `gates::tests(&self.target(key, ctx)?).await?` |
| 826 | `gates::tests(&self.root, &repo, &wt).await?` | `gates::tests(&self.target(key, ctx)?).await?` |
| 872 | `gates::tests(&self.root, repo, &wt).await?` | `gates::tests(&self.target(key, ctx)?).await?` |
| 896 | `gates::green(&self.root, repo, &wt).await?` | `gates::green(&self.target(key, ctx)?).await?` |

If a `repo` or `wt` local becomes unused, remove it, or prefix it with `_` if it's still
needed later in that function. The `implement` and `green_fix` functions keep their
`repo: &profile::Repo` parameter: other code in them still uses it.

Add the reaper to `serve`. Add a field to `App`:

```rust
    /// Set while a reaper pass runs, so passes don't overlap.
    pub reaping: std::sync::Arc<std::sync::atomic::AtomicBool>,
```

Initialize it in `main.rs` (`reaping: Default::default(),`) and in the `flow.rs` test that
builds `App` (line ~1180, `reaping: Default::default(),`). Then in `serve`, change the start to:

```rust
    pub async fn serve(self: Arc<Self>) -> Result<()> {
        if self.profile.features().coding || self.profile.features().reviews { self.recover()?; }
        self.clone().reap_boxes().await;
        let revision = crate::settings::revision(&self.root)?;
        let mut next_poll = 0;
        let mut next_reap = db::now() + 60;
        loop {
```

and inside the loop, right after the `if db::now() >= next_poll { … }` block:

```rust
            if db::now() >= next_reap {
                next_reap = db::now() + 60;
                tokio::spawn(self.clone().reap_boxes());
            }
```

Add the method:

```rust
    /// Removes boxes whose run is DONE, gone, or in a state without gates.
    async fn reap_boxes(self: Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.reaping.swap(true, Ordering::SeqCst) { return; }
        let keep: Result<std::collections::HashSet<String>> = self.db(|c| {
            let mut s = c.prepare("SELECT key, state FROM issues WHERE state != 'DONE'")?;
            let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.into_iter().filter(|(_, st)| parse_state(st).is_some_and(needs_box)).map(|(k, _)| k).collect())
        });
        match keep {
            Ok(keep) => match crate::stack::reap(&self.root, |k| keep.contains(k)).await {
                Ok(removed) => for key in removed { let _ = self.event(&key, "box_down", json!({})); },
                Err(e) => eprintln!("box reaper: {e:#}"),
            },
            Err(e) => eprintln!("box reaper: {e:#}"),
        }
        self.reaping.store(false, Ordering::SeqCst);
    }
```

`parse_state` is the inverse of `state_str`. Find the existing function with
`grep -n "fn state_str\|fn parse_state\|from_str" crates/dat/src/flow.rs` and use it. If
there's no string-to-state function, add one next to `state_str`:

```rust
fn parse_state(s: &str) -> Option<IssueState> {
    serde_json::from_value(serde_json::Value::String(s.into())).ok()
}
```

Check it with a quick assert in `boxes_only_live_in_gate_states`:
`assert_eq!(parse_state(state_str(Chunks)), Some(Chunks));`. That requires `state_str`
output to match serde's representation. If it doesn't, map with `match` over the variants,
mirroring `state_str`.

`docker` not being installed must not crash `serve`: `stack::list()` returns `Err`, and the
reaper logs it. No change is needed for that.

- [ ] **Step 5: Run the tests**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 65 passed`

Run: `cargo build -q -p dat 2>&1 | grep -E "^(warning|error)" | sort | uniq -c`
Expected: no errors, and no new unused warnings from `stack.rs`.

- [ ] **Step 6: Commit**

```bash
git add crates/dat/src/gates.rs crates/dat/src/flow.rs crates/dat/src/main.rs
git commit -m "feat(stack): run gates in boxes for stack repos; reap idle boxes"
```

---

### Task 8: The `dat stack` CLI and doctor checks

**Files:**
- Modify: `crates/dat/src/main.rs` (the `Cmd` enum around line 39, plus a match arm)
- Modify: `crates/dat/src/settings.rs` (`doctor`, around lines 604–640)

**Interfaces:**
- Consumes: `stack::{Target, exec, teardown, list, mount_ok, MOUNT_FIX, BOX_IMAGE}`, `gates::{setup, tests, green}`, `profile::PreloadImage`
- Produces the CLI:
  - `dat stack gate <repo> <setup|test|green> --worktree <dir> [--key K] [--base SHA]`
  - `dat stack ls`
  - `dat stack down <key>`
  - `dat stack images <repo>`

- [ ] **Step 1: Write the failing test for the images hint** (in `stack.rs` `mod tests`)

```rust
    #[test]
    fn image_build_hints_label_the_context() {
        let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, preload_images: [atlas-rabbit, {image: atlas-app, context: _docker/app, build_args: {DOCKER_UID: '1000'}}]}").unwrap();
        let hints = image_hints(&repo, Path::new("/src/atlas"));
        assert_eq!(hints, [
            "docker image inspect atlas-rabbit >/dev/null  # build it as the project's README says".to_string(),
            "docker build --label dat.context=$(git -C '/src/atlas' rev-parse HEAD:'_docker/app') --build-arg 'DOCKER_UID=1000' -t atlas-app '/src/atlas/_docker/app'".into(),
        ]);
    }
```

- [ ] **Step 2: Run it to check it fails**

Run: `cargo test -q -p dat image_build_hints 2>&1 | tail -3`
Expected: compile error (`image_hints` is undefined).

- [ ] **Step 3: Implement `image_hints` in `stack.rs`**

```rust
/// Commands that build the worker's host images; labelled builds give exact matches.
pub fn image_hints(repo: &Repo, source: &Path) -> Vec<String> {
    let Some(stack) = &repo.stack else { return vec![] };
    let src = source.display().to_string();
    stack.preload_images.iter().map(|e| match e {
        PreloadImage::Plain(i) => format!("docker image inspect {i} >/dev/null  # build it as the project's README says"),
        PreloadImage::Built { image, context, build_args } => {
            let args: String = build_args.iter().map(|(k, v)| format!("--build-arg {} ", sh_quote(&format!("{k}={v}")))).collect();
            format!("docker build --label dat.context=$(git -C {} rev-parse HEAD:{}) {args}-t {image} {}",
                sh_quote(&src), sh_quote(context), sh_quote(&format!("{src}/{context}")))
        }
    }).collect()
}
```

- [ ] **Step 4: Add the CLI in `main.rs`**

In `enum Cmd`:

```rust
    /// Stack boxes (repos with `stack:`): run gates by hand, list, remove, image hints.
    Stack {
        #[command(subcommand)]
        action: StackCmd,
    },
```

After `enum Cmd`:

```rust
#[derive(Subcommand)]
enum StackCmd {
    /// Run `setup`, `test` or `green` for a worktree in its box.
    Gate {
        repo: String,
        gate: String,
        #[arg(long)]
        worktree: PathBuf,
        /// Box key; default: the worktree folder name.
        #[arg(long)]
        key: Option<String>,
        /// Base commit for image resolution; default: merge-base with the repo's base branch.
        #[arg(long)]
        base: Option<String>,
    },
    /// Boxes on this machine.
    Ls,
    /// Remove a box and sweep its worktree.
    Down { key: String },
    /// Build commands for the repo's preload images.
    Images { repo: String },
}
```

The match arm. Put it with the other arms that need `root`; it doesn't need `conn`:

```rust
        Cmd::Stack { action } => {
            let profile = profile::load(&root, &profile::active_name(&root))?;
            match action {
                StackCmd::Gate { repo, gate, worktree, key, base } => {
                    let r = profile.repos.get(&repo).with_context(|| format!("unknown repository {repo}"))?.clone();
                    anyhow::ensure!(r.stack.is_some(), "{repo} has no `stack:`");
                    let wt = std::fs::canonicalize(&worktree)?;
                    let key = key.unwrap_or_else(|| wt.file_name().unwrap_or_default().to_string_lossy().into_owned());
                    let base = match base {
                        Some(b) => Some(b),
                        None => r.base_branch().ok().and_then(|b| git::merge_base(&wt, &b).ok()),
                    };
                    let t = stack::Target { root: root.clone(), key, repo_name: repo, repo: r, wt, base_sha: base,
                        boxes: profile.boxes.clone(), managed: false,
                        sink: std::sync::Arc::new(|kind, data| eprintln!("{kind} {data}")) };
                    let results = match gate.as_str() {
                        "setup" => gates::setup(&t).await?.into_iter().collect::<Vec<_>>(),
                        "test" => gates::tests(&t).await?.into_iter().collect(),
                        "green" => gates::green(&t).await?,
                        other => bail!("unknown gate {other}: setup, test or green"),
                    };
                    let mut failed = false;
                    for r in &results {
                        println!("{} {}\n{}", r.name, if r.ok { "ok" } else { "FAILED" }, r.output);
                        failed |= !r.ok;
                    }
                    if failed { std::process::exit(1); }
                }
                StackCmd::Ls => {
                    for b in stack::list()? {
                        println!("{}\t{}\t{:.1} GiB\t{}\t{}", b.key, b.repo, b.memory as f64 / (1u64 << 30) as f64, b.volume,
                            if b.running { "running" } else { "stopped" });
                    }
                }
                StackCmd::Down { key } => stack::teardown(&root, &key).await?,
                StackCmd::Images { repo } => {
                    let r = profile.repos.get(&repo).with_context(|| format!("unknown repository {repo}"))?;
                    let src = r.source_path().context("repository has no `source` checkout")?;
                    for line in stack::image_hints(r, &src) { println!("{line}"); }
                }
            }
        }
```

Add `git::merge_base` to `git.rs`:

```rust
pub fn merge_base(wt: &Path, branch: &str) -> Result<String> {
    git(wt, &["merge-base", "HEAD", branch]).or_else(|_| git(wt, &["merge-base", "HEAD", &format!("origin/{branch}")]))
}
```

If `main.rs` matches on `cli.cmd` *after* opening `conn`, that's fine: `Stack` simply
doesn't use `conn`. Add `Cmd::Stack { .. }` to any exhaustive `unreachable!()` lists only
if the compiler asks for it.

- [ ] **Step 5: Add the doctor checks in `settings.rs`**

After `let p = profile::load(root, &name)?;`, compute:

```rust
    let box_repos: Vec<(&String, &profile::Repo)> = p.repos.iter().filter(|(_, r)| r.stack.is_some()).collect();
```

When building `images`, insert the box image if needed:

```rust
    if !box_repos.is_empty() {
        images.insert((crate::stack::BOX_IMAGE.into(), format!("docker build -t {} {}", crate::stack::BOX_IMAGE, at("images/box"))));
    }
```

After the image loop, add:

```rust
    if !box_repos.is_empty() {
        let runtimes = std::process::Command::new("docker").args(["info", "--format", "{{json .Runtimes}}"]).output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        out.push(if runtimes.contains("sysbox-runc") { ok("Sysbox", "runtime registered".into()) }
            else { fail("Sysbox", "install Sysbox (https://github.com/nestybox/sysbox); on Fedora use the static binaries from the Ubuntu .deb and register `sysbox-runc` in /etc/docker/daemon.json".into()) });
        let worktrees = root.join("data/worktrees");
        std::fs::create_dir_all(&worktrees)?;
        out.push(match crate::stack::mount_ok(&worktrees) {
            Ok(true) => ok("Worktrees mount", "nosuid,nodev".into()),
            Ok(false) => fail("Worktrees mount", crate::stack::MOUNT_FIX.replace("<dir>", &worktrees.display().to_string())),
            Err(e) => fail("Worktrees mount", format!("{e:#}")),
        });
        for (name, r) in &box_repos {
            for e in &r.stack.as_ref().unwrap().preload_images {
                let label = format!("Box image {} ({name})", e.image());
                out.push(if runs("docker", &["image", "inspect", e.image()]) { ok(&label, "present".into()) }
                    else { fail(&label, format!("build it on this worker: `dat stack images {name}`")) });
            }
        }
    }
```

- [ ] **Step 6: Run the tests and try the CLI**

Run: `cargo test -q -p dat 2>&1 | tail -3`
Expected: `test result: ok. 66 passed`

Run: `cargo build -q -p dat && target/debug/dat stack ls; echo rc=$?`
Expected: no output and `rc=0` (no boxes running).

- [ ] **Step 7: Commit**

```bash
git add crates/dat/src/main.rs crates/dat/src/settings.rs crates/dat/src/stack.rs crates/dat/src/git.rs
git commit -m "feat(stack): dat stack CLI and doctor checks for box repos"
```

---

### Task 9: atlas recipe, two-box acceptance script, docs

**Files:**
- Create: `scripts/box-acceptance.sh`
- Modify: `docs/MANUAL.md` (a new "Project stacks (boxes)" section), `docs/HOW_IT_WORKS.md` (the pieces diagram line plus a short "Stack boxes" section), `.claude/skills/dat-sandbox-e2e/SKILL.md` (a "Stack box" section)

**Interfaces:**
- Consumes: `dat stack gate|ls|down` (Task 8)

- [ ] **Step 1: Write the acceptance script**

`scripts/box-acceptance.sh`. It uses the committed `e2e` profile, with a temporary local
`config/local/e2e/repos.yaml` that is backed up and restored, so your own profile is untouched:

```bash
#!/usr/bin/env bash
# Two-box atlas acceptance test (docs/superpowers/specs/2026-10-26-stack-boxes-design.md §8).
# Needs: Sysbox, dat/box, atlas's atlas-* images on this host, an atlas checkout (ATLAS_SRC),
# and data/worktrees on a nosuid,nodev mount. Uses profile e2e with a temporary local
# repos.yaml (backed up and restored). Usage: scripts/box-acceptance.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
ATLAS_SRC=${ATLAS_SRC:-$HOME/Projects/acme/atlas}
export DAT_PROFILE=e2e
DAT="$ROOT/target/release/dat"
WT="$ROOT/data/worktrees"
LOCAL="$ROOT/config/local/e2e"
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo; echo "== $*"; }
box_id() { docker exec "dat-box-$1" docker image inspect -f '{{.Id}}' atlas-app:latest; }

cargo build -q --release -p dat
[ -d "$ATLAS_SRC/.git" ] || fail "ATLAS_SRC=$ATLAS_SRC is not a checkout"
mkdir -p "$WT" "$LOCAL"
findmnt -n -o OPTIONS -T "$WT" | grep -q nosuid || fail "$WT is not nosuid,nodev; run dat doctor"

[ -f "$LOCAL/repos.yaml" ] && mv "$LOCAL/repos.yaml" "$LOCAL/repos.yaml.acceptance-bak"
restore() {
  for k in ACC-A ACC-B ACC-C; do "$DAT" stack down "$k" >/dev/null 2>&1 || true; done
  rm -f "$LOCAL/repos.yaml"
  [ -f "$LOCAL/repos.yaml.acceptance-bak" ] && mv "$LOCAL/repos.yaml.acceptance-bak" "$LOCAL/repos.yaml"
  for k in ACC-A ACC-B ACC-C; do git -C "$ATLAS_SRC" worktree remove --force "$WT/$k" 2>/dev/null || true; done
  git -C "$ATLAS_SRC" branch -D acc-dockerfile >/dev/null 2>&1 || true
}
trap restore EXIT
cat > "$LOCAL/repos.yaml" <<EOF
atlas:
  vcs: local
  source: $ATLAS_SRC
  base: master
  stack:
    compose: docker-compose.yml
    service: app
    workdir: /var/docker/backend
    user: "$(id -u)"
    memory: 6g
    cpus: 4
    preload_images:
      - atlas-rabbit
      - atlas-assets
      - {image: atlas-app, context: _docker/app, build_args: {DOCKER_UID: "$(id -u)"}}
    files: [.env, .env.local, "backend/src/**/config.local.neon"]
    prepare: |
      mkdir -p .worktrees.d && chown $(id -u):$(id -g) .worktrees.d
      docker network inspect intranet >/dev/null 2>&1 || docker network create --subnet 172.21.0.0/16 intranet
  commands:
    test: php -d xdebug.mode=off vendor/bin/codecept run unit && php -d xdebug.mode=off vendor/bin/codecept run functional tests/functional/ExampleCest.php
EOF

step "worktrees: A and C on master, B with a changed _docker/app/Dockerfile"
BASE=$(git -C "$ATLAS_SRC" rev-parse master)
git -C "$ATLAS_SRC" worktree add -q -f --detach "$WT/ACC-A" "$BASE"
git -C "$ATLAS_SRC" worktree add -q -f --detach "$WT/ACC-C" "$BASE"
git -C "$ATLAS_SRC" worktree add -q -f -b acc-dockerfile "$WT/ACC-B" "$BASE"
echo 'LABEL dat.acceptance="b"' >> "$WT/ACC-B/_docker/app/Dockerfile"
git -C "$WT/ACC-B" -c user.name=acc -c user.email=acc@example.invalid commit -qam "acceptance: change app Dockerfile"
for k in ACC-A ACC-B ACC-C; do rsync -a "$ATLAS_SRC/backend/vendor" "$WT/$k/backend/"; done
HOST_ID=$(docker image inspect -f '{{.Id}}' atlas-app:latest)
HOST_IDS_BEFORE=$(docker images --no-trunc -q | sort | md5sum)

step "1+2: two boxes at once; A preloads, B builds"
"$DAT" stack gate atlas test --worktree "$WT/ACC-A" --base "$BASE" > /tmp/acc-A.log 2>&1 & PA=$!
"$DAT" stack gate atlas test --worktree "$WT/ACC-B" --base "$BASE" > /tmp/acc-B.log 2>&1 & PB=$!
wait $PA || { tail -40 /tmp/acc-A.log; fail "A failed"; }
wait $PB || { tail -40 /tmp/acc-B.log; fail "B failed"; }
grep -E -q '"id":"[^"]*","image":"atlas-app","source":"host"' /tmp/acc-A.log || fail "A did not preload atlas-app from the host"
grep -E -q '"context":"_docker/app","image":"atlas-app","source":"build"' /tmp/acc-B.log || fail "B did not build atlas-app in its box"
[ "$(box_id ACC-A)" = "$HOST_ID" ] || fail "A's atlas-app differs from the host's"
[ "$(box_id ACC-B)" != "$HOST_ID" ] || fail "B uses the host's atlas-app despite its Dockerfile change"
[ "$(docker images --no-trunc -q | sort | md5sum)" = "$HOST_IDS_BEFORE" ] || fail "host image store changed"

step "4: a third box waits while A and B are up"
timeout 40 "$DAT" stack gate atlas test --worktree "$WT/ACC-C" --base "$BASE" > /tmp/acc-C.log 2>&1 || true
grep -q box_waiting /tmp/acc-C.log || fail "third box did not wait"

step "3: reuse after recreation"
"$DAT" stack down ACC-A; "$DAT" stack down ACC-B
"$DAT" stack gate atlas test --worktree "$WT/ACC-A" --base "$BASE" > /tmp/acc-A2.log 2>&1 || fail "A rerun failed"
grep -q '"copied":false' /tmp/acc-A2.log || fail "A copied atlas-app again"
"$DAT" stack gate atlas test --worktree "$WT/ACC-B" --base "$BASE" > /tmp/acc-B2.log 2>&1 || fail "B rerun failed"
grep -h '"phases"' /tmp/acc-A.log /tmp/acc-A2.log /tmp/acc-B.log /tmp/acc-B2.log

step "5: hygiene, a master run on B's volume drops B's built atlas-app"
VOL_B=$(docker inspect -f '{{index .Config.Labels "dat.boxcache"}}' dat-box-ACC-B)
"$DAT" stack down ACC-B                 # A keeps its volume, so C must lease B's
"$DAT" stack gate atlas test --worktree "$WT/ACC-C" --base "$BASE" > /tmp/acc-C2.log 2>&1 || fail "C failed"
[ "$(docker inspect -f '{{index .Config.Labels "dat.boxcache"}}' dat-box-ACC-C)" = "$VOL_B" ] || fail "C did not lease B's volume"
[ "$(docker exec dat-box-ACC-C docker images -q atlas-app | wc -l)" = 1 ] || fail "stale atlas-app versions left in $VOL_B"
[ "$(box_id ACC-C)" = "$HOST_ID" ] || fail "C runs B's atlas-app"

step "6: host safety after teardown"
"$DAT" stack down ACC-A; "$DAT" stack down ACC-C
for k in ACC-A ACC-B ACC-C; do
  bad=$(find "$WT/$k" \( ! -user "$(id -u)" -o -perm /6000 \) -print -quit)
  [ -z "$bad" ] || fail "$k has $bad (wrong owner or setuid)"
done
[ -z "$(docker ps -aq --filter label=dat.box)" ] || fail "boxes left"
echo; echo "ACCEPTANCE PASSED"
```

Make it executable: `chmod +x scripts/box-acceptance.sh`

Note: `serde_json` here is built without `preserve_order`, so the event JSON prints keys
sorted. The greps above rely on that. If they fail, check `grep -o '"images":.*' /tmp/acc-A.log`.

- [ ] **Step 2: Run the acceptance test on this machine**

Prerequisites (one-time, you run them):
- `! sudo mount --bind -o nosuid,nodev data/worktrees data/worktrees`, run from the repo
  root after `mkdir -p data/worktrees`
- `docker build -t dat/box images/box`
- atlas's `atlas-*` images, which already exist on this host

Run: `scripts/box-acceptance.sh 2>&1 | tail -30`
Expected: `ACCEPTANCE PASSED`, plus `box_up` phase timings for the cold and warm runs.
Record the timings for the PR description.

If step 1 fails on ClickHouse, check that `override.yml` in `data/boxes/ACC-A/` lists every
service with the tmpfs masks. If `files:` fails with "matched nothing", adjust the glob
list in the script to the config paths in the atlas checkout.

- [ ] **Step 3: Docs**

Add to `docs/MANUAL.md` a "Project stacks (boxes)" section. Use the YAML example from
spec §3 and cover:
- one-time worker setup: Sysbox, `dat/box`, the `nosuid,nodev` worktrees mount, and
  building the host images with `dat stack images <repo>`;
- the `boxes.memory_budget` and `boxes.max` local settings;
- `dat stack ls|down|gate`.

In `docs/HOW_IT_WORKS.md`, add `stack.rs  per-run Sysbox box for repos with stack:` under
`gates.rs` in the pieces diagram, and a short "Stack boxes" section: what runs where, the
host-safety rules, and teardown and the reaper.

In `.claude/skills/dat-sandbox-e2e/SKILL.md`, add a "Stack box" section: create
`data/sandbox/calcstack`, a git repo with a node test and a `docker-compose.yml` using
`node:24-alpine` (app with `command: sleep infinity`) plus `redis:7-alpine`. Add a local
`calcstack` repo with `stack: {compose: docker-compose.yml, service: app}` and
`commands: {test: "node --test"}`. Run a ticket through, and expect `box_up` in its events
and the box removed (`box_down`) once the run reaches `CI_WAIT`.

- [ ] **Step 4: Commit**

```bash
git add scripts/box-acceptance.sh docs/MANUAL.md docs/HOW_IT_WORKS.md .claude/skills/dat-sandbox-e2e/SKILL.md
git commit -m "docs(stack): manual, how-it-works, e2e notes and two-box atlas acceptance"
```

---

## Self-review notes

Spec coverage:

| Spec | Task |
|---|---|
| §3 config | 1 |
| §4 lifecycle, admission, reaper | 3, 6, 7 |
| §4 image cache and per-branch resolution | 4, 6 |
| §4 box container | 2, 6 |
| §4a no SQLite, labels, sink | 3, 6, 7 |
| §5 gate flow | 7 |
| §6 host safety | 5, 6, 8 |
| §7 doctor | 8 |
| §8 tests | 1–9; the atlas acceptance is 9 |

Known trade-offs written into the plan:
- The admission lock only covers processes that share one `DAT_ROOT`. Two different roots
  on one machine also share `dat-proxy`, which is an existing constraint.
- `compose build -q` runs even when the compose file has no `build:` sections; it's a
  cheap no-op then.
