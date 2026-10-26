//! Per-run Sysbox boxes for repos with a `stack:` (docs/superpowers/specs/2026-10-26-stack-boxes-design.md).
//! No database: box state lives in Docker labels, so the same code can run on a LAN worker.

use crate::gates::GateResult;
use crate::profile::{PreloadImage, Repo, Stack};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            (f.len() == 7 && !f[0].is_empty()).then(|| BoxInfo {
                key: f[0].into(),
                repo: f[1].into(),
                memory: f[2].parse().unwrap_or(0),
                volume: f[3].into(),
                proxy_key: f[4].into(),
                managed: f[5] == "true",
                running: f[6] == "running",
            })
        })
        .collect()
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
    let mut a: Vec<String> = vec![
        "run".into(), "-d".into(), "--name".into(), box_name(s.key), "--runtime=sysbox-runc".into(),
        "--network".into(), crate::runner::NETWORK.into(),
        "--label".into(), format!("dat.box={}", s.key),
        "--label".into(), format!("dat.repo={}", s.repo_name),
        "--label".into(), format!("dat.memory={}", s.memory),
        "--label".into(), format!("dat.boxcache={}", s.volume),
        "--label".into(), format!("dat.proxykey={}", s.proxy_key),
        "--label".into(), format!("dat.managed={}", s.managed),
        "--memory".into(), s.memory.to_string(),
        "--cpus".into(), s.stack.cpus.to_string(),
        "--pids-limit".into(), "8192".into(),
    ];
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
        a.extend(["docker", "compose", "-f", compose.as_str(), "-f", "/dat/override.yml", "exec", "-T"].map(String::from));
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

/// Prints the first file the sweep left wrong (owner not the host user, or setuid/setgid); empty = clean.
pub fn sweep_check_script(uid: u32) -> String {
    format!("find /work -xdev \\( ! -user {uid} -o -perm /6000 \\) -print -quit")
}

/// Inner daemon back to images only: no containers, volumes or networks from a previous run.
/// Chained with `&&` so the first failing step becomes the exit status.
pub const RESET_SCRIPT: &str = "c=$(docker ps -aq) && { [ -z \"$c\" ] || docker rm -f $c >/dev/null; } && docker volume prune -af >/dev/null && docker network prune -f >/dev/null";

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

/// Sweeps /work back to the host user, then checks. `Ok(Some(path))` is a file the sweep left
/// behind; `Err` means the check itself could not run (host-safety: unverified is not clean).
async fn sweep(key: &str) -> Result<Option<String>> {
    let (uid, gid) = ids()?;
    in_box(key, &sweep_script(uid, gid), Duration::from_secs(300)).await?;
    let (ok, out) = in_box(key, &sweep_check_script(uid), Duration::from_secs(120)).await?;
    anyhow::ensure!(ok, "sweep check could not run in {}: {}", box_name(key), out.trim());
    let left = out.trim();
    Ok((!left.is_empty()).then(|| left.to_string()))
}

/// Runs one gate command in the run's box, creating the box first if needed.
pub async fn exec(t: &Target, name: &str, cmd: &str) -> Result<GateResult> {
    let stack = t.repo.stack.as_ref().context("repository has no stack")?;
    if let Some(failed) = ensure(t).await? {
        return Ok(failed);
    }
    let (ok, text) = docker_async(&exec_args(&t.key, stack, cmd), EXEC_TIMEOUT).await?;
    let swept = sweep(&t.key).await;
    if !matches!(swept, Ok(None)) {
        let _ = std::fs::remove_file(box_dir(&t.root, &t.key).join("ready")); // next call rebuilds
    }
    if let Some(left) = swept? {
        bail!("sweep left {left} unfixed in {}; refusing to continue", t.wt.display());
    }
    Ok(GateResult { name: name.into(), ok, output: crate::gates::tail(&text) })
}

/// Box up and healthy. `Some(result)` is a failed box setup, reported as gate `box`.
async fn ensure(t: &Target) -> Result<Option<GateResult>> {
    let name = box_name(&t.key);
    let running = docker(&["inspect", "-f", "{{.State.Running}}", &name])?;
    // Reuse only a box whose setup finished and whose last sweep was clean.
    if String::from_utf8_lossy(&running.stdout).trim() == "true" && box_dir(&t.root, &t.key).join("ready").exists() {
        return Ok(None);
    }
    if running.status.success() || box_dir(&t.root, &t.key).exists() {
        // Stopped, half-built, or a leftover dir from a failed teardown: verify and clean first.
        teardown(&t.root, &t.key).await?;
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
                let _ = std::fs::remove_file(dir.join("ready"));
                write_state(&dir, &t.wt, &proxy_key, t.managed)?;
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
    if let Some(left) = sweep(key).await? {
        bail!("sweep left {left} unfixed");
    }
    std::fs::write(dir.join("ready"), "")?; // last step: only now may exec reuse this box
    Ok(())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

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

/// First file under `wt` not owned by `uid` or with setuid/setgid, as seen by the host user.
/// A non-zero exit (e.g. a root-owned directory we cannot traverse) counts as dirty.
fn host_dirty(wt: &Path, uid: u32) -> Result<Option<String>> {
    let out = std::process::Command::new("find").arg(wt)
        .args(["(", "!", "-user", &uid.to_string(), "-o", "-perm", "/6000", ")", "-print", "-quit"]).output()?;
    let first = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !first.is_empty() { return Ok(Some(first)); }
    if !out.status.success() {
        return Ok(Some(format!("{} (host check failed: {})", wt.display(), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(None)
}

/// What teardown needs to finish after the container is gone; lives in the box dir until the
/// worktree has verified clean.
fn write_state(dir: &Path, wt: &Path, proxy_key: &str, managed: bool) -> Result<()> {
    Ok(std::fs::write(dir.join("state.json"), json!({"wt": wt.display().to_string(), "proxy_key": proxy_key, "managed": managed}).to_string())?)
}

fn read_state(dir: &Path) -> Option<(String, String, bool)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).ok()?).ok()?;
    Some((v["wt"].as_str()?.to_string(), v["proxy_key"].as_str()?.to_string(), v["managed"].as_bool().unwrap_or(false)))
}

/// Inner stack down, box removed, then the worktree verified from the host (as the host user)
/// and fixed by a one-shot container if needed. Dirty after that is an error for the user.
/// Works from state.json when the container is already gone (a retry after a dirty Err).
pub async fn teardown(root: &Path, key: &str) -> Result<()> {
    let dir = box_dir(root, key);
    let info = list()?.into_iter().find(|b| b.key == key);
    if info.is_none() && !dir.exists() {
        return Ok(());
    }
    let (uid, gid) = ids()?;
    let state = read_state(&dir);
    let mut wt = state.as_ref().map(|s| s.0.clone()).unwrap_or_default();
    let mut proxy_key = state.as_ref().map(|s| s.1.clone()).unwrap_or_default();
    if let Some(info) = &info {
        if wt.is_empty() {
            wt = String::from_utf8_lossy(&docker(&["inspect", "-f", "{{range .Mounts}}{{if eq .Destination \"/work\"}}{{.Source}}{{end}}{{end}}", &box_name(key)])?.stdout).trim().to_string();
        }
        if proxy_key.is_empty() {
            proxy_key = info.proxy_key.clone();
        }
        let mut usable = info.running;
        if !info.running {
            let _ = docker(&["start", &box_name(key)]);
            for _ in 0..40 {
                if docker(&["exec", &box_name(key), "docker", "info"])?.status.success() { usable = true; break; }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        if usable {
            match in_box(key, RESET_SCRIPT, Duration::from_secs(300)).await {
                Ok((true, _)) => {}
                Ok((false, out)) => eprintln!("teardown {key}: reset failed: {}", out.trim()),
                Err(e) => eprintln!("teardown {key}: reset failed: {e:#}"),
            }
            let _ = in_box(key, &sweep_script(uid, gid), Duration::from_secs(300)).await;
        } else {
            eprintln!("teardown {key}: box could not be started, removing it without a sweep");
        }
        // Remove first: after this no box process can still write into the worktree.
        let out = docker(&["rm", "-f", &box_name(key)])?;
        anyhow::ensure!(out.status.success(), "docker rm {}: {}", box_name(key), String::from_utf8_lossy(&out.stderr).trim());
    }
    anyhow::ensure!(!wt.is_empty(), "teardown {key}: worktree unknown (no state.json, no /work mount); cannot verify it");
    // Docker created empty root-owned mount points for `files:` in the worktree; drop them
    // before the host check, which would flag them.
    if let Ok(list) = std::fs::read_to_string(dir.join("placeholders.json")) {
        let rels: Vec<String> = serde_json::from_str(&list).unwrap_or_default();
        for rel in rels {
            let p = Path::new(&wt).join(rel);
            if std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 0) { let _ = std::fs::remove_file(&p); }
        }
    }
    // A vanished worktree is clean; mounting it would make dockerd create a root-owned dir.
    if Path::new(&wt).exists() {
        let mut dirty = host_dirty(Path::new(&wt), uid)?;
        if dirty.is_some() {
            let fixer = format!("dat-fix-{key}");
            let fix: Vec<String> = ["run", "--rm", "--name"].map(String::from).into_iter()
                .chain([fixer.clone()])
                .chain(["--runtime=sysbox-runc", "--network", "none", "-v"].map(String::from))
                .chain([format!("{wt}:/work")])
                .chain(["--entrypoint", "sh", BOX_IMAGE, "-c"].map(String::from))
                .chain([sweep_script(uid, gid)]).collect();
            let (ok, text) = docker_async(&fix, Duration::from_secs(600)).await?;
            if !ok {
                eprintln!("teardown {key}: fixer failed: {}", text.trim());
                let _ = docker(&["rm", "-f", &fixer]);
            }
            dirty = host_dirty(Path::new(&wt), uid)?;
        }
        if let Some(bad) = dirty {
            bail!("worktree {wt} still has root-owned or setuid files after teardown of {key}: {bad}");
        }
    }
    if !proxy_key.is_empty() {
        let _ = std::fs::remove_file(root.join("data/proxy/allow").join(&proxy_key));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Removes every managed box whose run no longer needs one (`keep` says which runs do).
/// Also finishes teardowns that removed the container but left the box dir (worktree was dirty).
pub async fn reap(root: &Path, keep: impl Fn(&str) -> bool) -> Result<(Vec<String>, Vec<(String, String)>)> {
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    let boxes = list()?;
    for b in &boxes {
        if b.managed && !keep(&b.key) {
            match teardown(root, &b.key).await {
                Ok(()) => removed.push(b.key.clone()),
                Err(e) => failed.push((b.key.clone(), format!("{e:#}"))),
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(root.join("data/boxes")) {
        for e in entries.flatten() {
            let key = e.file_name().to_string_lossy().into_owned();
            if key.starts_with('.') || !e.path().is_dir() || boxes.iter().any(|b| b.key == key) { continue; }
            let managed = read_state(&e.path()).is_some_and(|s| s.2);
            if managed && !keep(&key) {
                match teardown(root, &key).await {
                    Ok(()) => removed.push(key),
                    Err(e) => failed.push((key, format!("{e:#}"))),
                }
            }
        }
    }
    Ok((removed, failed))
}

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
        let spec = BoxSpec { key: "AYM-1", repo_name: "aym", stack: repo.stack.as_ref().unwrap(), memory: 10 << 30,
            wt: Path::new("/wt/AYM-1"), volume: "dat-boxcache-aym-0", proxy_key: "k123", box_dir: Path::new("/root/data/boxes/AYM-1"), files: &files, managed: true };
        let a = box_run_args(&spec).join(" ");
        for want in ["--runtime=sysbox-runc", "--network dat-agents", "--label dat.box=AYM-1", "--label dat.repo=aym",
            "--label dat.memory=10737418240", "--label dat.boxcache=dat-boxcache-aym-0", "--label dat.proxykey=k123", "--label dat.managed=true",
            "--memory 10737418240", "--cpus 8", "--pids-limit 8192", "-e HTTPS_PROXY=http://k123:x@dat-proxy:3128",
            "-v /wt/AYM-1:/work", "-v dat-boxcache-aym-0:/var/lib/docker", "-v /src/.env:/work/.env:ro",
            "-v /root/data/boxes/AYM-1:/dat:ro", "--entrypoint dockerd dat/box --host=unix:///var/run/docker.sock"] {
            assert!(a.contains(want), "missing {want:?} in {a}");
        }
        for banned in ["--privileged", "docker.sock:", "-p ", "--network host", "tcp://"] {
            assert!(!a.contains(banned), "{banned:?} in {a}");
        }
    }

    #[test]
    fn exec_args_for_compose_and_dockerfile() {
        let repo = compose_repo();
        assert_eq!(exec_args("AYM-1", repo.stack.as_ref().unwrap(), "vendor/bin/codecept run"),
            ["exec", "-w", "/work", "dat-box-AYM-1", "docker", "compose", "-f", "docker-compose.yml", "-f", "/dat/override.yml",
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

    fn info(key: &str, repo: &str, gib: u64, volume: &str) -> BoxInfo {
        BoxInfo { key: key.into(), repo: repo.into(), memory: gib << 30, volume: volume.into(), proxy_key: "k".into(), managed: true, running: true }
    }

    impl BoxInfo {
        fn with_proxy(mut self, k: &str) -> Self { self.proxy_key = k.into(); self }
    }

    #[test]
    fn parse_ps_reads_labels() {
        let out = "AYM-1\taym\t10737418240\tdat-boxcache-aym-0\tk1\ttrue\trunning\nX-2\tcalc\t1024\tdat-boxcache-calc-0\tk2\tfalse\texited\n";
        let b = parse_ps(out);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], info("AYM-1", "aym", 10, "dat-boxcache-aym-0").with_proxy("k1"));
        assert!(!b[1].running && !b[1].managed);
    }

    #[test]
    fn admission_respects_budget_count_and_repo_cap() {
        let stack = compose_repo().stack.unwrap(); // max_boxes 2
        let l = Limits { budget: 13 << 30, max: 2 };
        assert!(matches!(admit(&[], "aym", &stack, 10 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-aym-0"));
        let one = [info("A", "aym", 10, "dat-boxcache-aym-0")];
        assert!(matches!(admit(&one, "aym", &stack, 10 << 30, &l), Admit::Wait(r) if r.contains("budget")));
        assert!(matches!(admit(&one, "aym", &stack, 3 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-aym-1"));
        let two = [info("A", "calc", 1, "dat-boxcache-calc-0"), info("B", "calc", 1, "dat-boxcache-calc-1")];
        assert!(matches!(admit(&two, "aym", &stack, 1 << 30, &l), Admit::Wait(r) if r.contains("boxes running")));
        let roomy = Limits { budget: 64 << 30, max: 5 };
        let mine = [info("A", "aym", 1, "dat-boxcache-aym-0"), info("B", "aym", 1, "dat-boxcache-aym-1")];
        assert!(matches!(admit(&mine, "aym", &stack, 1 << 30, &roomy), Admit::Wait(r) if r.contains("max_boxes")));
    }

    #[test]
    fn budget_defaults_to_half_of_ram() {
        assert_eq!(mem_total("MemTotal:       28490000 kB\nMemFree: 1 kB\n"), Some(28490000 * 1024));
        let l = limits(&crate::profile::Boxes { memory_budget: Some("16g".into()), max: 3 }).unwrap();
        assert_eq!((l.budget, l.max), (16 << 30, 3));
        assert!(limits(&Default::default()).unwrap().budget > 0);
    }

    #[test]
    fn image_source_resolution() {
        use crate::profile::PreloadImage;
        let built = PreloadImage::Built { image: "ssp-app".into(), context: "_docker/app".into(), build_args: [("DOCKER_UID".into(), "1000".into())].into() };
        let plain = PreloadImage::Plain("ssp-rabbit".into());
        // exact label match wins, even if the context changed
        assert_eq!(resolve_source(&built, Some("sha256:l".into()), Some("sha256:x".into()), true).unwrap(), ImageSource::Host("sha256:l".into()));
        // unchanged context: the host's latest
        assert_eq!(resolve_source(&built, None, Some("sha256:x".into()), false).unwrap(), ImageSource::Host("sha256:x".into()));
        // changed context: build in the box
        assert!(matches!(resolve_source(&built, None, Some("sha256:x".into()), true).unwrap(), ImageSource::Build { context, .. } if context == "_docker/app"));
        assert_eq!(resolve_source(&plain, None, Some("sha256:r".into()), true).unwrap(), ImageSource::Host("sha256:r".into()));
        let err = resolve_source(&plain, None, None, false).unwrap_err().to_string();
        assert!(err.contains("ssp-rabbit") && err.contains("README"), "{err}");
        assert!(resolve_source(&built, None, None, false).is_err());
    }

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
        assert!(RESET_SCRIPT.contains("&& docker volume prune -af"));
        assert!(!RESET_SCRIPT.contains("; docker"));
        assert_eq!(sweep_check_script(1000), "find /work -xdev \\( ! -user 1000 -o -perm /6000 \\) -print -quit");
    }

    #[test]
    fn host_dirty_flags_setuid_and_passes_plain_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plain"), "x").unwrap();
        assert_eq!(host_dirty(dir.path(), unsafe_uid()).unwrap(), None);
        let bad = dir.path().join("suid");
        std::fs::write(&bad, "x").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o4755)).unwrap();
        assert_eq!(host_dirty(dir.path(), unsafe_uid()).unwrap(), Some(bad.display().to_string()));
        assert!(host_dirty(dir.path(), unsafe_uid() + 1).unwrap().is_some(), "wrong owner is dirty");
    }

    #[test]
    fn state_json_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_state(dir.path()), None);
        write_state(dir.path(), Path::new("/tmp/wt/STK-1"), "abc123", true).unwrap();
        assert_eq!(read_state(dir.path()), Some(("/tmp/wt/STK-1".into(), "abc123".into(), true)));
    }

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

        // A file planted behind exec's back (no sweep ran) must still end up host-owned, no setuid.
        let planted = std::process::Command::new("docker")
            .args(["exec", &box_name("STK-1"), "sh", "-c", "cp /bin/busybox /work/late && chmod 4755 /work/late"]).output().unwrap();
        assert!(planted.status.success());
        assert!(host_dirty(&wt, unsafe_uid()).unwrap().is_some());
        let proxy_key = list().unwrap().into_iter().find(|b| b.key == "STK-1").unwrap().proxy_key;
        assert!(root.join("data/proxy/allow").join(&proxy_key).exists());

        teardown(&root, "STK-1").await.unwrap();
        let m = std::fs::metadata(wt.join("late")).unwrap();
        assert_eq!(m.uid(), unsafe_uid());
        assert_eq!(m.mode() & 0o6000, 0, "setuid survived teardown");
        assert!(!root.join("data/proxy/allow").join(&proxy_key).exists());
        assert!(!list().unwrap().iter().any(|b| b.key == "STK-1"));
        assert!(!root.join("data/boxes/STK-1").exists());

        // Container gone (as after a teardown whose host check failed) but state.json kept:
        // a retry must still run the host check and the fixer, then clean up.
        let r = exec(&t, "again", "true").await.unwrap();
        assert!(r.ok, "{}", r.output);
        let proxy_key = list().unwrap().into_iter().find(|b| b.key == "STK-1").unwrap().proxy_key;
        assert!(std::process::Command::new("docker").args(["rm", "-f", &box_name("STK-1")]).output().unwrap().status.success());
        std::fs::write(wt.join("orphan"), "x").unwrap();
        std::fs::set_permissions(wt.join("orphan"), std::os::unix::fs::PermissionsExt::from_mode(0o4755)).unwrap();
        assert!(root.join("data/boxes/STK-1/state.json").exists());
        teardown(&root, "STK-1").await.unwrap();
        assert_eq!(std::fs::metadata(wt.join("orphan")).unwrap().mode() & 0o6000, 0, "fixer did not clear setuid");
        assert!(!root.join("data/proxy/allow").join(&proxy_key).exists());
        assert!(!root.join("data/boxes/STK-1").exists());
    }

    #[test]
    fn image_build_hints_label_the_context() {
        let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, preload_images: [ssp-rabbit, {image: ssp-app, context: _docker/app, build_args: {DOCKER_UID: '1000'}}]}").unwrap();
        let hints = image_hints(&repo, Path::new("/src/aym"));
        assert_eq!(hints, [
            "docker image inspect ssp-rabbit >/dev/null  # build it as the project's README says".to_string(),
            "docker build --label dat.context=$(git -C '/src/aym' rev-parse HEAD:'_docker/app') --build-arg 'DOCKER_UID=1000' -t ssp-app '/src/aym/_docker/app'".into(),
        ]);
    }

    fn unsafe_uid() -> u32 {
        String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap().trim().parse().unwrap()
    }
}
