//! Deterministic checks (setup/lint/typecheck/test/build) from repos.yaml,
//! run in the repo's toolchain image behind the egress proxy.

use crate::profile::Repo;
use crate::runner::{random_key, NETWORK};
use anyhow::Result;
use std::path::Path;

const REGISTRIES: &[&str] = &["registry.npmjs.org", "registry.yarnpkg.com", "repo.packagist.org"];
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

/// Setup once per worktree (marker file outside the repo tree).
pub async fn setup(root: &Path, repo: &Repo, wt: &Path, marker: &Path) -> Result<Option<GateResult>> {
    let Some(cmd) = &repo.commands.setup else { return Ok(None) };
    if marker.exists() {
        return Ok(None);
    }
    let r = run_cmd(root, repo, wt, "setup", cmd).await?;
    if r.ok {
        std::fs::write(marker, "")?;
    }
    Ok(Some(r))
}

pub async fn tests(root: &Path, repo: &Repo, wt: &Path) -> Result<Option<GateResult>> {
    match &repo.commands.test {
        Some(cmd) => run_cmd(root, repo, wt, "test", cmd).await.map(Some),
        None => Ok(None),
    }
}

/// Green gate: every configured check, stopping at the first failure.
pub async fn green(root: &Path, repo: &Repo, wt: &Path) -> Result<Vec<GateResult>> {
    let c = &repo.commands;
    let mut results = vec![];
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
