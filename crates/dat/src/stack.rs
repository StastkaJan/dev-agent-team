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
}
