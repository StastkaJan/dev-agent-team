//! Deterministic checks (setup/lint/typecheck/test/build) from repos.yaml,
//! run in the repo's toolchain image behind the egress proxy.

use crate::profile::Repo;
use crate::runner::{random_key, NETWORK};
use crate::stack::Target;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub(crate) const REGISTRIES: &[&str] = &["registry.npmjs.org", "registry.yarnpkg.com", "repo.packagist.org"];
const OUTPUT_TAIL: usize = 6000;

/// Last OUTPUT_TAIL bytes, on a char boundary: what agents get on failure.
pub(crate) fn tail(text: &str) -> String {
    let start = text.len().saturating_sub(OUTPUT_TAIL);
    let start = (start..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(text.len());
    text[start..].to_string()
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GateResult {
    pub name: String,
    pub ok: bool,
    /// Combined stdout/stderr; ordinary gates keep the tail, interactive checks return it all.
    pub output: String,
}

/// Prints each result for `dat stack gate`; the process exit code: 1 if any gate failed.
pub fn report(results: &[GateResult], out: &mut impl std::io::Write) -> std::io::Result<i32> {
    let mut code = 0;
    for r in results {
        writeln!(out, "{} {}\n{}", r.name, if r.ok { "ok" } else { "FAILED" }, r.output)?;
        if !r.ok { code = 1; }
    }
    Ok(code)
}

/// Runs `cmd` in its own container of the repo's image; past `limit` it fails and the container goes.
async fn run_cmd(t: &Target, name: &str, cmd: &str, limit: std::time::Duration) -> Result<GateResult> {
    let (root, repo, wt) = (&t.root, t.target_repo()?, t.job_wt()?);
    let key = random_key()?;
    let allow = root.join("data/proxy/allow").join(&key);
    let hosts: Vec<&str> = REGISTRIES.iter().copied().chain(repo.egress.iter().map(String::as_str)).collect();
    std::fs::write(&allow, hosts.join("\n"))?;
    let container = format!("dat-gate-{key}");
    let _cleanup = crate::runner::ContainerCleanup { name: container.clone(), allow, grant: None };
    write_registry_file(root, repo, &key)?;
    let proxy = format!("http://{key}:x@dat-proxy:3128");
    let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output()?.stdout)?;
    let gid = String::from_utf8(std::process::Command::new("id").arg("-g").output()?.stdout)?;
    let mut docker = tokio::process::Command::new("docker");
    docker.args(["run", "--rm", "--init", "--name", &container, "--label", "dat.job"])
        .args(crate::runner::root_labels(root))
        .args(["--label", &format!("dat.check={}", t.key)])
        .args(["--network", NETWORK, "--user"])
        .arg(format!("{}:{}", uid.trim(), gid.trim()))
        .args(repo.hosts.iter().flat_map(|h| ["--add-host".to_string(), h.replace('=', ":")]))
        .args(["-e", "HOME=/tmp", "--read-only", "--tmpfs", "/tmp:exec,size=2g"])
        .args(["--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--memory", "4g", "--cpus", "2"])
        .args(["-e", &format!("HTTPS_PROXY={proxy}"), "-e", &format!("HTTP_PROXY={proxy}")])
        .args(["-e", &format!("https_proxy={proxy}"), "-e", &format!("http_proxy={proxy}")])
        .args(registry_env(repo, &key).into_iter().flat_map(|e| ["-e".to_string(), e]))
        .args(["-e", "CI=true", "-v", &format!("{}:/work:rw", wt.display()), "-w", "/work"])
        .args(["--entrypoint", "sh", &repo.image, "-c", cmd]);
    let (ok, text) = match crate::stack::run_timed(docker, limit).await? {
        (Some(ok), text) => (ok, text),
        (None, text) => (false, crate::stack::with_timeout_note(&text,
            &format!("timed out after {} s: a check has to end by itself (no watch mode, no server left running)", limit.as_secs()))),
    };
    Ok(GateResult { name: name.into(), ok, output: text })
}

/// The mirror URL of `repo`'s registry `name` for the job with proxy key `key` (ADR 0023).
fn mirror_url(key: &str, name: &str) -> String {
    format!("http://{}:3129/{key}/{name}/", crate::runner::PROXY)
}

/// `NAME=value` env pointing the gate's package managers at dat-proxy's mirror for each of
/// `repo`'s `registries:`; empty without them. npm reads `npm_config_*` over any `.npmrc`; a
/// default (unscoped) registry also takes lockfile URLs on its host through the mirror.
/// Composer has no env for repositories: a setup command adds `$DAT_REGISTRY_<NAME>` with
/// `composer config` (and `secure-http false`, the mirror is plain HTTP inside dat's network).
pub(crate) fn registry_env(repo: &Repo, key: &str) -> Vec<String> {
    use crate::profile::RegistryKind;
    if repo.registries.is_empty() { return vec![]; }
    // The mirror is called directly, not through the CONNECT proxy.
    let mut env = vec![format!("NO_PROXY={}", crate::runner::PROXY), format!("no_proxy={}", crate::runner::PROXY)];
    for r in &repo.registries {
        let url = mirror_url(key, &r.name);
        env.push(format!("DAT_REGISTRY_{}={url}", r.name.to_ascii_uppercase().replace('-', "_")));
        match (r.kind, &r.scope) {
            (RegistryKind::Npm, Some(scope)) => env.push(format!("npm_config_{scope}:registry={url}")),
            (RegistryKind::Npm, None) => {
                env.push(format!("npm_config_registry={url}"));
                let host = r.url.trim_start_matches("https://").split('/').next().unwrap_or_default();
                env.push(format!("npm_config_replace_registry_host={host}"));
            }
            (RegistryKind::Composer, _) => {}
        }
    }
    env
}

/// Writes `data/proxy/allow/<key>.registries`, the credentials dat-proxy's mirror uses for this
/// job (format: crates/proxy). Only the proxy mounts that directory; `ContainerCleanup` removes
/// the file with the job's allowlist.
fn write_registry_file(root: &Path, repo: &Repo, key: &str) -> Result<()> {
    use base64::Engine;
    use std::os::unix::fs::PermissionsExt;
    if repo.registries.is_empty() { return Ok(()); }
    let secrets = crate::config::secrets(root)?;
    let mut lines = String::new();
    for r in &repo.registries {
        let value = secrets.get(&r.secret).filter(|v| !v.is_empty())
            .with_context(|| format!("registry {}: secret {} is not set (Settings → Secrets)", r.name, r.secret))?;
        anyhow::ensure!(!value.contains(['\n', '\r']), "registry {}: secret {} spans lines", r.name, r.secret);
        let auth = match value.contains(':') {
            true => format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(value)),
            false => format!("Bearer {value}"),
        };
        lines += &format!("{} {} {auth}\n", r.name, r.url);
    }
    let path = root.join("data/proxy/allow").join(format!("{key}.registries"));
    std::fs::write(&path, lines)?;
    // dat-proxy runs as nobody.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Only these configured checks are callable from an agent; never host setup or arbitrary shell.
pub fn check_commands(repo: &Repo) -> impl Iterator<Item = (&'static str, &str)> {
    let c = &repo.commands;
    [("lint", &c.lint), ("typecheck", &c.typecheck), ("test", &c.test), ("build", &c.build)]
        .into_iter().filter_map(|(name, cmd)| cmd.as_deref().map(|cmd| (name, cmd)))
}

pub async fn check(t: &Target, name: &str, timeout: std::time::Duration, on_out: &mut (dyn FnMut(&[u8]) + Send)) -> Result<crate::stack::ShellResult> {
    let (_, cmd) = check_commands(t.target_repo()?).find(|(n, _)| *n == name)
        .with_context(|| format!("unknown or unconfigured check {name:?}; use lint, typecheck, test, or build"))?;
    let started = std::time::Instant::now();
    (t.sink)("gate_started", serde_json::json!({"name": name}));
    let (exit, timed_out) = match tokio::time::timeout(timeout, run_cmd(t, name, cmd, crate::stack::EXEC_TIMEOUT)).await {
        Ok(result) => {
            let result = result?;
            on_out(result.output.as_bytes());
            (Some(if result.ok { 0 } else { 1 }), false)
        }
        Err(_) => (Some(124), true),
    };
    Ok(crate::stack::ShellResult { exit, timed_out, secs: started.elapsed().as_secs_f64() })
}

/// Stop surviving check containers before restoring guarded paths, including after a crash.
pub async fn stop_checks(root: &Path, key: &str) -> Result<()> {
    let id = crate::runner::root_id(root)?;
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), tokio::process::Command::new("docker")
        .args(["ps", "-aq", "--filter", &format!("label=dat.check={key}"), "--filter", &format!("label=dat.root-id={id}")])
        .kill_on_drop(true).output()).await.context("listing check containers timed out")??;
    anyhow::ensure!(out.status.success(), "cannot list the run's check containers");
    let ids = String::from_utf8(out.stdout)?;
    if !ids.trim().is_empty() {
        let out = tokio::time::timeout(std::time::Duration::from_secs(60), tokio::process::Command::new("docker")
            .args(["rm", "-f"]).args(ids.split_whitespace()).kill_on_drop(true).output())
            .await.context("stopping check containers timed out")??;
        anyhow::ensure!(out.status.success(), "cannot stop the run's check containers");
    }
    Ok(())
}

/// Marker next to the worktree (outside the repo tree); holds the dependency stamp.
pub fn marker(wt: &Path) -> PathBuf {
    wt.with_extension("setup-done")
}

/// Manifests and lockfiles at the top or one level down (e.g. `frontend_v2/`): setup reruns
/// when they or the configured setup commands change.
fn deps_stamp(wt: &Path, commands: &crate::profile::Commands) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    commands.setup_host.hash(&mut h);
    commands.setup.hash(&mut h);
    let mut dirs = vec![wt.to_path_buf()];
    let mut subdirs: Vec<PathBuf> = std::fs::read_dir(wt).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.is_dir() && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.') || n == "node_modules" || n == "vendor"))
        .collect();
    subdirs.sort();
    dirs.extend(subdirs);
    for d in dirs {
        for f in ["package.json", "package-lock.json", "yarn.lock", "pnpm-lock.yaml", "composer.json", "composer.lock"] {
            std::fs::read(d.join(f)).ok().hash(&mut h);
        }
    }
    format!("{:x}", h.finish())
}

/// The repo provider's token (Settings → Secrets, else the gh/glab login) as GITHUB_TOKEN /
/// GITLAB_TOKEN, so host setup can reach private package registries with the app's login.
fn provider_env(root: &Path, repo: &Repo) -> Option<(&'static str, String)> {
    let (key, default) = match repo.vcs.as_str() { "github" => ("GITHUB_TOKEN", "github.com"), "gitlab" => ("GITLAB_TOKEN", "gitlab.com"), _ => return None };
    let url = reqwest::Url::parse(&repo.api_url).ok();
    let host = match url.as_ref().and_then(|u| u.host_str()) { Some("api.github.com") | None => default, Some(h) => h };
    crate::config::provider_token(root, repo, host).ok().flatten().map(|t| (key, t))
}

async fn run_host(root: &Path, repo: &Repo, wt: &Path, cmd: &str) -> Result<GateResult> {
    let mut command = tokio::process::Command::new("sh");
    if let Some((key, token)) = provider_env(root, repo) { command.env(key, token); }
    // git in the command (npm/yarn git deps) runs no hooks or fsmonitor. Config from the env,
    // not GIT_DIR: the command's own clones must still discover their repositories.
    command.envs([("GIT_CONFIG_COUNT", "2"), ("GIT_CONFIG_KEY_0", "core.fsmonitor"), ("GIT_CONFIG_VALUE_0", "false"),
        ("GIT_CONFIG_KEY_1", "core.hooksPath"), ("GIT_CONFIG_VALUE_1", "/dev/null")]);
    let run = command.args(["-c", cmd]).current_dir(wt).kill_on_drop(true).output();
    let (ok, text) = match tokio::time::timeout(std::time::Duration::from_secs(900), run).await {
        Ok(out) => {
            let out = out?;
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
        }
        Err(_) => (false, "timed out after 900 s".into()),
    };
    Ok(GateResult { name: "setup_host".into(), ok, output: tail(&text) })
}

async fn run(t: &Target, name: &str, cmd: &str) -> Result<GateResult> {
    (t.sink)("gate_started", serde_json::json!({"name": name}));
    if t.target_repo()?.stack.is_some() {
        crate::stack::exec(t, name, cmd).await
    } else {
        let mut r = run_cmd(t, name, cmd, crate::stack::EXEC_TIMEOUT).await?;
        r.output = tail(&r.output);
        Ok(r)
    }
}

/// Install dependencies when the worktree, manifests, or setup commands change.
pub async fn setup(t: &Target) -> Result<Option<GateResult>> {
    let (repo, wt) = (t.target_repo()?, t.job_wt()?);
    let (c, wt) = (&repo.commands, wt.as_path());
    let stamp = deps_stamp(wt, c);
    if (c.setup_host.is_none() && c.setup.is_none())
        || std::fs::read_to_string(marker(wt)).is_ok_and(|m| m == stamp)
    {
        return Ok(None);
    }
    let mut r = None;
    if let Some(cmd) = &c.setup_host {
        (t.sink)("gate_started", serde_json::json!({"name": "setup_host"}));
        r = Some(run_host(&t.root, repo, wt, cmd).await?);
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
    match &t.target_repo()?.commands.test {
        Some(cmd) => run(t, "test", cmd).await.map(Some),
        None => Ok(None),
    }
}

/// Green gate: every configured check, stopping at the first failure.
pub async fn green(t: &Target) -> Result<Vec<GateResult>> {
    let c = &t.target_repo()?.commands;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_gate_exit_code_follows_the_results() {
        let r = |name: &str, ok: bool| GateResult { name: name.into(), ok, output: format!("{name} output") };
        let run = |rs: &[GateResult]| { let mut out = Vec::new(); let code = report(rs, &mut out).unwrap(); (code, String::from_utf8(out).unwrap()) };
        assert_eq!(run(&[]), (0, String::new()), "no results is a pass");
        assert_eq!(run(&[r("setup", true), r("test", true)]).0, 0);
        let (code, out) = run(&[r("setup", true), r("test", false), r("green", true)]);
        assert_eq!(code, 1, "one failed gate fails the command");
        assert_eq!(out, "setup ok\nsetup output\ntest FAILED\ntest output\ngreen ok\ngreen output\n");
        assert_eq!(run(&[r("box", false)]).0, 1);
    }

    #[test]
    fn gates_of_a_repo_with_registries_get_the_mirror_and_never_the_token() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("data/proxy/allow")).unwrap();
        std::fs::write(tmp.path().join(".env"), "NPM_GH=ghp_s3cret\nPACKAGIST=token:pk_s3cret\n").unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\nregistries:\n  - {name: gh, kind: npm, url: 'https://npm.pkg.github.com', secret: NPM_GH, scope: '@acme'}\n  \
            - {name: pub, kind: npm, url: 'https://npm.example.com/', secret: NPM_GH}\n  - {name: private-packagist, kind: composer, url: 'https://repo.packagist.com/acme', secret: PACKAGIST}\n").unwrap();
        let env = registry_env(&repo, "k1");
        assert_eq!(env, [
            "NO_PROXY=dat-proxy", "no_proxy=dat-proxy",
            "DAT_REGISTRY_GH=http://dat-proxy:3129/k1/gh/", "npm_config_@acme:registry=http://dat-proxy:3129/k1/gh/",
            "DAT_REGISTRY_PUB=http://dat-proxy:3129/k1/pub/", "npm_config_registry=http://dat-proxy:3129/k1/pub/",
            "npm_config_replace_registry_host=npm.example.com",
            "DAT_REGISTRY_PRIVATE_PACKAGIST=http://dat-proxy:3129/k1/private-packagist/",
        ]);
        assert!(!env.iter().any(|e| e.contains("s3cret")), "{env:?}");
        write_registry_file(tmp.path(), &repo, "k1").unwrap();
        let file = std::fs::read_to_string(tmp.path().join("data/proxy/allow/k1.registries")).unwrap();
        assert_eq!(file, "gh https://npm.pkg.github.com Bearer ghp_s3cret\npub https://npm.example.com/ Bearer ghp_s3cret\n\
            private-packagist https://repo.packagist.com/acme Basic dG9rZW46cGtfczNjcmV0\n");

        let plain: Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert!(registry_env(&plain, "k2").is_empty(), "a repo without registries gets no mirror env");
        write_registry_file(tmp.path(), &plain, "k2").unwrap();
        assert!(!tmp.path().join("data/proxy/allow/k2.registries").exists(), "nor credentials in the proxy");
        std::fs::write(tmp.path().join(".env"), "").unwrap();
        let err = write_registry_file(tmp.path(), &repo, "k3").unwrap_err().to_string();
        assert!(err.contains("NPM_GH is not set"), "{err}");
    }

    /// In a real container (`DAT_BOX_TESTS=1`, dat's network and proxy up, `dat/egress` as the image).
    #[tokio::test]
    async fn a_check_that_never_ends_fails_and_says_why() {
        if std::env::var("DAT_BOX_TESTS").as_deref() != Ok("1") { eprintln!("skipped: set DAT_BOX_TESTS=1"); return; }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("data/proxy/allow")).unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let t = Target { target: None, root: tmp.path().into(), key: "GATE-1".into(), repo_name: "r".into(),
            repo: serde_yaml::from_str("{vcs: local, image: dat/egress}").unwrap(), wt, base_sha: None, boxes: Default::default(), managed: false,
            sink: std::sync::Arc::new(|_, _| {}), shipped: None, peers: vec![] };
        let started = std::time::Instant::now();
        let r = run_cmd(&t, "test", "echo watching; sleep 60", std::time::Duration::from_secs(12)).await.unwrap();
        assert!(!r.ok && r.output.starts_with("watching\ntimed out after 12 s"), "{}", r.output);
        assert!(started.elapsed().as_secs() < 50);
        let left = std::process::Command::new("docker").args(["ps", "-aq", "--filter", "label=dat.check=GATE-1"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&left.stdout), "", "its container is gone");
        let r = run_cmd(&t, "test", "echo fine", std::time::Duration::from_secs(60)).await.unwrap();
        assert!(r.ok && r.output == "fine\n", "{}", r.output);
    }

    #[tokio::test]
    async fn host_setup_git_is_hardened_and_still_clones() {
        let tmp = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        git(&src, &["init", "-q", "-b", "master"]);
        git(&src, &["-c", "user.email=t@example.invalid", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init"]);
        let wt = tmp.path().join("data/worktrees/KEY-1");
        crate::git::prepare(&src, &wt, "dat-KEY-1", "master").unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local").unwrap();
        // What npm does for a git dependency, from inside the worktree.
        let cmd = format!("git clone -q {} dep && env | grep '^GIT_CONFIG' | sort", src.display());
        let r = run_host(tmp.path(), &repo, &wt, &cmd).await.unwrap();
        assert!(r.ok, "{}", r.output);
        assert!(wt.join("dep/.git").is_dir());
        assert_eq!(r.output.trim(), "GIT_CONFIG_COUNT=2\nGIT_CONFIG_KEY_0=core.fsmonitor\nGIT_CONFIG_KEY_1=core.hooksPath\n\
            GIT_CONFIG_VALUE_0=false\nGIT_CONFIG_VALUE_1=/dev/null");
        let config = std::fs::read_to_string(src.join(".git/config")).unwrap();
        assert!(!config.contains("remote"), "the source repo's config is untouched: {config}");
    }

    #[tokio::test]
    async fn gates_announce_their_start() {
        let tmp = tempfile::tempdir().unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: 'true'}").unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let s = seen.clone();
        let sink: crate::stack::Sink = std::sync::Arc::new(move |k, d| s.lock().unwrap().push((k.to_string(), d)));
        let t = crate::stack::Target { root: tmp.path().into(), key: "KEY-1".into(), repo_name: "r".into(), repo, wt: tmp.path().into(),
            base_sha: None, boxes: Default::default(), managed: false, sink, shipped: None, peers: vec![], target: None };
        assert!(setup(&t).await.unwrap().unwrap().ok);
        assert_eq!(*seen.lock().unwrap(), [("gate_started".to_string(), serde_json::json!({"name": "setup_host"}))]);
    }

    #[tokio::test]
    async fn the_setup_stamp_is_per_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a/KEY-1"), tmp.path().join("peers/pr/KEY-1"));
        for d in [&a, &b] { std::fs::create_dir_all(d).unwrap(); }
        let repo = |cmd: &str| -> Repo { serde_yaml::from_str(&format!("vcs: local\ncommands: {{setup_host: '{cmd}'}}")).unwrap() };
        let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: repo("echo peer >> ../../count"), wt: b.clone(), files: vec![], sha: None };
        let mut t = crate::stack::Target { target: None, root: tmp.path().into(), key: "KEY-1".into(), repo_name: "r".into(), repo: repo("echo main >> ../count"),
            wt: a.clone(), base_sha: None, boxes: Default::default(), managed: false, sink: crate::stack::noop_sink(), shipped: None, peers: vec![peer] };
        assert!(setup(&t).await.unwrap().unwrap().ok);
        t.target = Some("pr".into());
        assert!(setup(&t).await.unwrap().unwrap().ok, "the primary's stamp does not cover the peer");
        assert!(setup(&t).await.unwrap().is_none());
        assert_ne!(marker(&a), marker(&b));
        assert!(marker(&a).exists() && marker(&b).exists());
        assert_eq!(std::fs::read_to_string(tmp.path().join("peers/count")).unwrap(), "peer\n", "the peer's command ran in the peer's worktree");
    }

    #[tokio::test]
    async fn host_setup_reruns_when_manifests_or_setup_commands_change() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("KEY-1");
        std::fs::create_dir(&wt).unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: 'echo run >> ../count'}").unwrap();
        let mut t = crate::stack::Target { root: tmp.path().into(), key: "KEY-1".into(), repo_name: "r".into(), repo, wt: wt.clone(),
            base_sha: None, boxes: Default::default(), managed: false, sink: crate::stack::noop_sink(), shipped: None, peers: vec![], target: None };
        let runs = || std::fs::read_to_string(tmp.path().join("count")).unwrap_or_default().lines().count();
        assert!(setup(&t).await.unwrap().unwrap().ok);
        assert!(setup(&t).await.unwrap().is_none());
        assert_eq!(runs(), 1);
        std::fs::write(wt.join("package-lock.json"), "{}").unwrap();
        assert!(tests(&t).await.unwrap().is_none());
        assert_eq!(runs(), 2);
        std::fs::create_dir(wt.join("frontend")).unwrap();
        std::fs::write(wt.join("frontend/package.json"), "{}").unwrap();
        assert!(tests(&t).await.unwrap().is_none());
        assert_eq!(runs(), 3);
        t.repo.commands.setup_host = Some("echo changed >> ../count".into());
        assert!(setup(&t).await.unwrap().unwrap().ok);
        assert_eq!(runs(), 4);
        assert!(setup(&t).await.unwrap().is_none());
        t.repo.commands.setup = Some("true".into());
        assert_ne!(deps_stamp(&wt, &t.repo.commands), std::fs::read_to_string(marker(&wt)).unwrap());
    }
}
