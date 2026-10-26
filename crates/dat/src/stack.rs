//! Per-run Sysbox boxes for repos with a `stack:` (docs/superpowers/specs/2026-10-26-stack-boxes-design.md).
//! No database: box state lives in Docker labels, so the same code can run on a LAN worker.

use crate::profile::{PreloadImage, Repo, Stack};
use std::collections::BTreeMap;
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

/// Prints the first file the sweep left wrong (owner not the host user, or setuid/setgid); empty = clean.
pub fn sweep_check_script(uid: u32) -> String {
    format!("find /work -xdev \\( ! -user {uid} -o -perm /6000 \\) -print -quit")
}

/// Inner daemon back to images only: no containers, volumes or networks from a previous run.
/// Chained with `&&` so the first failing step becomes the exit status.
pub const RESET_SCRIPT: &str = "c=$(docker ps -aq) && { [ -z \"$c\" ] || docker rm -f $c >/dev/null; } && docker volume prune -af >/dev/null && docker network prune -f >/dev/null";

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
}
