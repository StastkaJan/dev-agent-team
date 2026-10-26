//! Deterministic checks (setup/lint/typecheck/test/build) from repos.yaml,
//! run in the repo's toolchain image behind the egress proxy.

use crate::profile::Repo;
use crate::runner::{random_key, NETWORK};
use anyhow::Result;
use std::path::{Path, PathBuf};

pub(crate) const REGISTRIES: &[&str] = &["registry.npmjs.org", "registry.yarnpkg.com", "repo.packagist.org"];
const OUTPUT_TAIL: usize = 6000;

#[derive(Debug)]
pub struct GateResult {
    pub name: String,
    pub ok: bool,
    /// Tail of combined stdout/stderr, fed back to agents on failure.
    pub output: String,
}

async fn run_cmd(root: &Path, repo: &Repo, wt: &Path, name: &str, cmd: &str) -> Result<GateResult> {
    let key = random_key()?;
    let allow = root.join("data/proxy/allow").join(&key);
    let hosts: Vec<&str> = REGISTRIES.iter().copied().chain(repo.egress.iter().map(String::as_str)).collect();
    std::fs::write(&allow, hosts.join("\n"))?;
    let container = format!("dat-gate-{key}");
    let _cleanup = crate::runner::ContainerCleanup { name: container.clone(), allow };
    let proxy = format!("http://{key}:x@dat-proxy:3128");
    let uid = String::from_utf8(std::process::Command::new("id").arg("-u").output()?.stdout)?;
    let gid = String::from_utf8(std::process::Command::new("id").arg("-g").output()?.stdout)?;
    let out = tokio::process::Command::new("docker")
        .args(["run", "--rm", "--init", "--name", &container, "--label", "dat.job", "--network", NETWORK, "--user"])
        .arg(format!("{}:{}", uid.trim(), gid.trim()))
        .args(["-e", "HOME=/tmp", "--read-only", "--tmpfs", "/tmp:exec,size=2g"])
        .args(["--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--memory", "4g", "--cpus", "2"])
        .args(["-e", &format!("HTTPS_PROXY={proxy}"), "-e", &format!("HTTP_PROXY={proxy}")])
        .args(["-e", &format!("https_proxy={proxy}"), "-e", &format!("http_proxy={proxy}")])
        .args(["-e", "CI=true", "-v", &format!("{}:/work:rw", wt.display()), "-w", "/work"])
        .args(["--entrypoint", "sh", &repo.image, "-c", cmd])
        .kill_on_drop(true)
        .output()
        .await;
    let out = out?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let start = text.len().saturating_sub(OUTPUT_TAIL);
    let start = (start..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(text.len());
    Ok(GateResult { name: name.into(), ok: out.status.success(), output: text[start..].to_string() })
}

/// Marker next to the worktree (outside the repo tree); holds the dependency stamp.
pub fn marker(wt: &Path) -> PathBuf {
    wt.with_extension("setup-done")
}

/// Manifests and lockfiles at the top or one level down (e.g. `frontend_v2/`): setup reruns
/// when they change (e.g. an agent added a dependency).
fn deps_stamp(wt: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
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
    crate::config::provider_token(root, &repo.vcs, host).ok().flatten().map(|t| (key, t))
}

async fn run_host(root: &Path, repo: &Repo, wt: &Path, cmd: &str) -> Result<GateResult> {
    let mut command = tokio::process::Command::new("sh");
    if let Some((key, token)) = provider_env(root, repo) { command.env(key, token); }
    let run = command.args(["-c", cmd]).current_dir(wt).kill_on_drop(true).output();
    let (ok, mut text) = match tokio::time::timeout(std::time::Duration::from_secs(900), run).await {
        Ok(out) => {
            let out = out?;
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
        }
        Err(_) => (false, "timed out after 900 s".into()),
    };
    let start = (text.len().saturating_sub(OUTPUT_TAIL)..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(0);
    text.drain(..start);
    Ok(GateResult { name: "setup_host".into(), ok, output: text })
}

/// Install dependencies when the worktree is new or its manifests changed.
pub async fn setup(root: &Path, repo: &Repo, wt: &Path) -> Result<Option<GateResult>> {
    let c = &repo.commands;
    let stamp = deps_stamp(wt);
    if (c.setup_host.is_none() && c.setup.is_none())
        || std::fs::read_to_string(marker(wt)).is_ok_and(|m| m == stamp)
    {
        return Ok(None);
    }
    let mut r = None;
    if let Some(cmd) = &c.setup_host {
        r = Some(run_host(root, repo, wt, cmd).await?);
    }
    if let (Some(cmd), true) = (&c.setup, r.as_ref().is_none_or(|r| r.ok)) {
        r = Some(run_cmd(root, repo, wt, "setup", cmd).await?);
    }
    if r.as_ref().is_some_and(|r| r.ok) {
        std::fs::write(marker(wt), stamp)?;
    }
    Ok(r)
}

pub async fn tests(root: &Path, repo: &Repo, wt: &Path) -> Result<Option<GateResult>> {
    if let Some(r) = setup(root, repo, wt).await?.filter(|r| !r.ok) {
        return Ok(Some(r));
    }
    match &repo.commands.test {
        Some(cmd) => run_cmd(root, repo, wt, "test", cmd).await.map(Some),
        None => Ok(None),
    }
}

/// Green gate: every configured check, stopping at the first failure.
pub async fn green(root: &Path, repo: &Repo, wt: &Path) -> Result<Vec<GateResult>> {
    let c = &repo.commands;
    let mut results = vec![];
    if let Some(r) = setup(root, repo, wt).await?.filter(|r| !r.ok) {
        return Ok(vec![r]);
    }
    for (name, cmd) in [("lint", &c.lint), ("typecheck", &c.typecheck), ("test", &c.test), ("build", &c.build)] {
        if let Some(cmd) = cmd {
            let r = run_cmd(root, repo, wt, name, cmd).await?;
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

    #[tokio::test]
    async fn host_setup_reruns_only_when_manifests_change() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("KEY-1");
        std::fs::create_dir(&wt).unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: 'echo run >> ../count'}").unwrap();
        let runs = || std::fs::read_to_string(tmp.path().join("count")).unwrap_or_default().lines().count();
        assert!(setup(tmp.path(), &repo, &wt).await.unwrap().unwrap().ok);
        assert!(setup(tmp.path(), &repo, &wt).await.unwrap().is_none());
        assert_eq!(runs(), 1);
        std::fs::write(wt.join("package-lock.json"), "{}").unwrap();
        assert!(tests(tmp.path(), &repo, &wt).await.unwrap().is_none());
        assert_eq!(runs(), 2);
        std::fs::create_dir(wt.join("frontend")).unwrap();
        std::fs::write(wt.join("frontend/package.json"), "{}").unwrap();
        assert!(tests(tmp.path(), &repo, &wt).await.unwrap().is_none());
        assert_eq!(runs(), 3);
    }
}
