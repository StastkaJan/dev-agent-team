//! Desktop settings. Secrets enter through stdin and never return to the UI.
use crate::{app_packages::AppPackage, config, packages, profile};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, BTreeSet}, io::Write, path::{Path, PathBuf}, process::Stdio};

const SECRET_KEYS: &[&str] = &[
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
    "BITBUCKET_EMAIL",
    "BITBUCKET_TOKEN",
    "JIRA_EMAIL",
    "JIRA_TOKEN",
];

/// `.env` key prefix of a repo's own token and email (Settings › Repos): `REPO_<NAME>_TOKEN`.
const REPO_PREFIX: &str = "REPO_";

/// What Settings shows of a secret: its last 4 characters, only when the rest stays hidden.
fn hint(value: &str) -> Option<String> {
    let n = value.chars().count();
    (n >= 12).then(|| value.chars().skip(n - 4).collect())
}

fn chat_keys() -> impl Iterator<Item = &'static &'static str> {
    crate::chat::PROVIDERS.iter().map(|p| &p.3).filter(|k| !k.is_empty())
}

pub(crate) fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn atomic_write(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let parent = path.parent().context("settings directory")?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if private {
            0o600
        } else {
            std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o644)
        };
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn document(path: &Path) -> Result<serde_yaml::Value> {
    if !path.exists() {
        return Ok(serde_yaml::Value::Mapping(Default::default()));
    }
    Ok(serde_yaml::from_str(&std::fs::read_to_string(path)?)?)
}

mod apply;
mod doctor;
mod install;
mod secret;
mod subnets;
mod workers;
pub use apply::*;
pub use doctor::*;
use install::*;
pub(crate) use secret::*;
pub(crate) use subnets::*;
pub use workers::*;

pub fn read(root: &Path) -> Result<Value> {
    let name = profile::active_name(root);
    ensure!(identifier(&name), "invalid profile name");
    let p = profile::load(root, &name)?;
    let env = config::secrets(root)?;
    let mut keys: BTreeSet<String> = SECRET_KEYS.iter().chain(chat_keys()).map(|k| k.to_string()).collect();
    keys.extend(
        env.keys()
            .filter(|k| config::token_id(k).is_some() || k.starts_with(REPO_PREFIX))
            .cloned(),
    );
    // Never a value: whether it is set and at most its last 4 characters.
    let secrets: Vec<Value> = keys
        .into_iter()
        .map(|key| {
            let value = env.get(&key).filter(|v| !v.is_empty());
            json!({"key": key, "configured": value.is_some(), "hint": value.and_then(|v| hint(v))})
        })
        .collect();
    let repos: Vec<Value> = p
        .repos
        .iter()
        .map(|(name, repo)| {
            json!({
                "name": name, "vcs": repo.vcs, "workspace": repo.workspace,
                "project": repo.project, "api_url": repo.api_url, "source": repo.source,
                "base": repo.base,
            })
        })
        .collect();
    // Read-only facts per repo for Workspace › Repos, apart from `repos` (which round-trips into
    // a save): its machine and the keys the member's repos.yaml changes.
    let (team_repos, my_repos) = profile::layered(root, &name, "repos.yaml")?;
    let repo_info: serde_json::Map<String, Value> = p.repos.iter().map(|(name, repo)| {
        let overrides: Vec<String> = my_repos.get(name).and_then(|m| m.as_mapping()).map(|m| m.iter()
            .filter(|(k, v)| team_repos.get(name).and_then(|t| t.get(*k)) != Some(*v))
            .filter_map(|(k, _)| k.as_str().filter(|k| !k.ends_with("_secret")).map(String::from)).collect()).unwrap_or_default();
        (name.clone(), json!({"run_on": repo.run_on, "overrides": overrides,
            "token_secret": repo.token_secret, "user_secret": repo.user_secret}))
    }).collect();
    // Settings › Subscriptions: kind, job limit and reserve per credential (no token).
    let credentials: Vec<Value> = config::load_credentials(root).unwrap_or_default().iter().map(|c| json!({
        "id": c.id, "kind": c.kind, "max_concurrent": c.max_concurrent, "reserve_for_human": c.reserve_for_human, "codex": c.codex,
    })).collect();
    let mut profiles = Vec::new();
    for entry in std::fs::read_dir(root.join("profiles"))? {
        let entry = entry?;
        if entry.path().join("profile.yaml").is_file() {
            if let Some(name) = entry.file_name().to_str().filter(|s| identifier(s)) {
                profiles.push(name.to_string());
            }
        }
    }
    profiles.sort();
    let mut installed = Vec::new();
    let mut package_errors = Vec::new();
    if root.join("packages").exists() {
        for entry in std::fs::read_dir(root.join("packages"))? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if id.starts_with('.') || !entry.path().join("package.json").exists() {
                continue;
            }
            match packages::load(root, &id) {
                Ok(package) => {
                    let mut value = serde_json::to_value(package)?;
                    let source = entry.path().join("source.json");
                    if source.exists() {
                        value["source"] =
                            serde_json::from_slice(&std::fs::read(source)?).unwrap_or(Value::Null);
                    }
                    installed.push(value);
                }
                Err(e) => package_errors.push(json!({"id": id, "error": format!("{e:#}")})),
            }
        }
    }
    installed.sort_by_key(|v| {
        (
            v["id"] != "team",
            v["name"].as_str().unwrap_or_default().to_string(),
        )
    });
    Ok(
        json!({"profile": name, "profiles": profiles, "profile_from_env": std::env::var("DAT_PROFILE").is_ok(),
        "app_packages": p.app_packages, "tracker": {"kind": p.tracker.kind, "base_url": p.tracker.base_url,
            "backlog_jql": p.tracker.backlog_jql, "jql": p.tracker.jql, "trigger_keyword": p.tracker.trigger_keyword},
        "review_auto": p.review.auto, "repos": repos, "overrides": has_overrides(&profile::overlay_dir(root, &name)), "secrets": secrets, "packages": installed, "package_errors": package_errors,
        "member": crate::org::files::linked(root).ok().flatten().map(|l| json!({"org": l.org_name, "handle": l.handle})),
        "data_dir": root.join("data"), "profile_source": profile_source(root, &name),
        "checks_floor": p.checks_floor, "forbid": p.routes.forbid, "run_on": p.run_on,
        "remote": remote_info(&p.remote), "credentials": credentials, "repo_info": repo_info}),
    )
}

/// Where the team profile comes from: its folder, the checkout's `origin` and when it was last
/// fetched (FETCH_HEAD's mtime), and the member's overlay folder. Git facts are null off a checkout.
fn profile_source(root: &Path, name: &str) -> Value {
    let git = |args: &[&str]| crate::git::git_cmd(root).ok()?.args(args).stderr(Stdio::null()).output().ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
    let fetched = git(&["rev-parse", "--path-format=absolute", "--git-path", "FETCH_HEAD"])
        .and_then(|f| std::fs::metadata(f).ok()?.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs());
    json!({"dir": root.join("profiles").join(name), "remote": git(&["config", "--get", "remote.origin.url"]),
        "fetched": fetched, "overlay": profile::overlay_dir(root, name)})
}

/// Settings › Remote: the listen addresses, the address a pairing code carries (the same rule as
/// `remote_cli::pair_code`), and the relay with its room, never its secret.
fn remote_info(r: &profile::Remote) -> Value {
    let pairing = crate::tailscale::dialable(&r.listen).filter(|a| !crate::tailscale::wildcard(a));
    let relay = match crate::remote_cli::relay_of(r) {
        Ok(Some((url, _, room))) => json!({"url": url, "room": room}),
        Ok(None) => Value::Null,
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    json!({"listen": r.listen, "pairing_addr": pairing, "relay": relay})
}

/// Configuration changes are applied after in-flight steps have saved their results.
pub fn revision(root: &Path) -> Result<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let name = profile::active_name(root);
    for path in [
        "config/active_profile".into(),
        "config/agents.yaml".into(),
        "config/credentials.yaml".into(),
        ".env".into(),
        "profiles/default/profile.yaml".into(),
        format!("profiles/{name}/profile.yaml"),
        format!("profiles/{name}/repos.yaml"),
        format!("config/local/{name}/profile.yaml"),
        format!("config/local/{name}/repos.yaml"),
    ] {
        match std::fs::read(root.join(path)) {
            Ok(bytes) => bytes.hash(&mut hasher),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0u8.hash(&mut hasher),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(hasher.finish())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod install_tests;
