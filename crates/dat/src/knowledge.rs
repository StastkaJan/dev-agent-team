//! dat side of the knowledge server (docs/parts/knowledge.md): `knowledge:` in the team profile,
//! the catalogue clone, executable assets at job start (ADR 0016), the assets a job used, and
//! `dat knowledge serve` for a member-run server the gateway reaches like any MCP upstream.
use crate::flow::App;
use anyhow::{bail, Context, Result};
use dat_knowledge::catalogue::{self, Catalogue};
use dat_knowledge::signing::{self, Revoked};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// `knowledge:` in profile.yaml.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cfg {
    /// The catalogue git repo: a local path, or a clone URL `dat knowledge sync` clones into
    /// `data/knowledge/catalogue`.
    pub catalogue: String,
    /// SSH keys trusted to sign executable assets, in the team profile's directory.
    #[serde(default = "allowed_signers")]
    pub allowed_signers: String,
    /// Revoked keys and tags, in the team profile's directory; a missing file revokes nothing.
    #[serde(default = "revoked")]
    pub revoked: String,
    /// Executable assets (`name@version`) applied at every job start, each only when signed.
    #[serde(default)]
    pub apply: Vec<String>,
    /// Where `dat knowledge serve` listens.
    #[serde(default = "listen")]
    pub listen: String,
}

fn allowed_signers() -> String { "allowed_signers".into() }
fn revoked() -> String { "revoked".into() }
fn listen() -> String { "127.0.0.1:8790".into() }

/// The `.env` key of this member's knowledge token: the name `dat mcp add knowledge … --auth bearer`
/// stores it under, so the gateway and the server share it and no runtime ever sees it.
pub const TOKEN_KEY: &str = "MCP_KNOWLEDGE_TOKEN";

fn remote(url: &str) -> bool { url.contains("://") || url.starts_with("git@") }

pub fn catalogue_dir(root: &Path, cfg: &Cfg) -> PathBuf {
    if remote(&cfg.catalogue) { root.join("data/knowledge/catalogue") } else { root.join(&cfg.catalogue) }
}

fn cfg(p: &crate::profile::Profile) -> Result<&Cfg> {
    p.knowledge.as_ref().with_context(|| format!("profile {}: no `knowledge:` section", p.name))
}

/// Revoked keys and tags from the team profile. Only the team layer counts: the trust list is
/// what the team reviewed (ADR 0016), not a member's overlay.
fn trust_files(team_dir: &Path, c: &Cfg) -> Result<(PathBuf, Revoked)> {
    let revoked = match std::fs::read_to_string(team_dir.join(&c.revoked)) {
        Ok(t) => signing::parse_revoked(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Revoked::default(),
        Err(e) => return Err(e).context(c.revoked.clone()),
    };
    Ok((team_dir.join(&c.allowed_signers), revoked))
}

/// One executable asset at job start.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Verified; its files as the signed tag holds them.
    Applied(Value),
    Refused { asset: String, reason: String },
}

/// Checks every `apply` asset (ADR 0016): signed tag, key in `allowed_signers`, neither key nor
/// tag revoked. Read from the tag, never the working tree, so an unsigned edit can't ride along.
/// `team_dir`: the team profile's directory (`profiles/<name>`).
pub fn job_start(root: &Path, team_dir: &Path, c: &Cfg) -> Result<Vec<Outcome>> {
    if c.apply.is_empty() { return Ok(vec![]) }
    let cat = Catalogue::new(catalogue_dir(root, c));
    let (signers, revoked) = trust_files(team_dir, c)?;
    Ok(c.apply.iter().map(|id| {
        let refuse = |reason: String| Outcome::Refused { asset: id.clone(), reason };
        let (name, version) = match catalogue::parse_id(id) { Ok(v) => v, Err(e) => return refuse(e.to_string()) };
        if !signers.is_file() { return refuse(format!("no allowed_signers file at {}", signers.display())) }
        if let Err(e) = signing::verify_tag(cat.dir(), id, &signers, &revoked) { return refuse(e.to_string()) }
        match cat.at_tag(&name, &version) {
            Ok(a) if !a.manifest.kind.executable() =>
                refuse(format!("a {} is not executable; agents fetch it with get_asset", a.manifest.kind.label())),
            Ok(a) => Outcome::Applied(json!({"asset": id, "kind": a.manifest.kind, "commit": a.commit, "files": a.files})),
            Err(e) => refuse(e.to_string()),
        }
    }).collect())
}

/// Assets the job's knowledge calls served (`name@version`, sorted), from the gateway's audit.
pub fn used(root: &Path, job: &str) -> Result<Vec<String>> {
    let text = match std::fs::read_to_string(root.join("data/mcp/audit").join(format!("{job}.jsonl"))) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    let mut out: Vec<String> = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["status"] == "ok")
        .flat_map(|v| v["assets"].as_array().cloned().unwrap_or_default())
        .filter_map(|a| a.as_str().map(String::from)).collect();
    out.sort();
    out.dedup();
    Ok(out)
}

impl App {
    /// Job start: apply the profile's executable assets or stop the job. A refused one is an
    /// event and an error naming why, so the run escalates instead of running without it.
    pub(crate) fn knowledge_job_start(&self, key: &str, job: &str, input: &mut Value) -> Result<()> {
        let mut applied = vec![];
        let mut refused = vec![];
        let Some(c) = &self.profile.knowledge else { return Ok(()) };
        for o in job_start(&self.root, &self.profile.dir, c)? {
            match o {
                Outcome::Applied(a) => {
                    self.event(key, "knowledge_asset_applied", json!({"job": job, "asset": a["asset"], "commit": a["commit"]}))?;
                    applied.push(a);
                }
                Outcome::Refused { asset, reason } => {
                    self.event(key, "knowledge_asset_refused", json!({"job": job, "asset": asset, "reason": reason}))?;
                    refused.push(format!("{asset}: {reason}"));
                }
            }
        }
        if !refused.is_empty() { bail!("executable assets not applied (ADR 0016): {}", refused.join("; ")) }
        if let (false, Some(obj)) = (applied.is_empty(), input.as_object_mut()) {
            obj.insert("executable_assets".into(), applied.into());
        }
        Ok(())
    }

    /// Job end: which catalogue assets the job fetched, so a run can be replayed and a bad asset traced.
    pub(crate) fn knowledge_assets_used(&self, key: &str, job: &str) -> Result<()> {
        let assets = used(&self.root, job)?;
        if assets.is_empty() { return Ok(()) }
        self.event(key, "knowledge_assets_used", json!({"job": job, "assets": assets}))
    }
}

/// `dat knowledge sync`: clone or fast-forward a remote catalogue (tags included); a local one is
/// used in place. Returns the catalogue's HEAD.
pub fn sync(root: &Path, p: &crate::profile::Profile) -> Result<String> {
    let c = cfg(p)?;
    let dir = catalogue_dir(root, c);
    if remote(&c.catalogue) {
        if dir.join(".git").exists() {
            run_git(&dir, &["fetch", "--quiet", "--prune", "--tags", "--force", "origin"])?;
            run_git(&dir, &["merge", "--quiet", "--ff-only", "@{upstream}"])?;
        } else {
            std::fs::create_dir_all(dir.parent().context("catalogue dir")?)?;
            let out = dat_core::git::hardened().args(["clone", "--quiet", "--", &c.catalogue]).arg(&dir).output()?;
            if !out.status.success() { bail!("git clone {}: {}", c.catalogue, String::from_utf8_lossy(&out.stderr).trim()) }
        }
    }
    Ok(run_git(&dir, &["rev-parse", "HEAD"])?.trim().to_string())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = dat_core::git::cmd_in(dir, None)?.args(args).output()?;
    if !out.status.success() { bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()) }
    Ok(String::from_utf8(out.stdout)?)
}

/// `dat knowledge status`: the catalogue, its assets by kind, and each `apply` asset's verdict.
pub fn status(root: &Path, p: &crate::profile::Profile) -> Result<Value> {
    let c = cfg(p)?;
    let dir = catalogue_dir(root, c);
    if !dir.is_dir() { bail!("catalogue not present at {}: run `dat knowledge sync`", dir.display()) }
    let head = run_git(&dir, &["rev-parse", "HEAD"])?.trim().to_string();
    let mut kinds = std::collections::BTreeMap::<&str, usize>::new();
    for m in Catalogue::new(&dir).list()? { *kinds.entry(m.kind.label()).or_default() += 1 }
    let (signers, _) = trust_files(&p.dir, c)?;
    let apply: Vec<Value> = job_start(root, &p.dir, c)?.into_iter().map(|o| match o {
        Outcome::Applied(a) => json!({"asset": a["asset"], "status": "signed"}),
        Outcome::Refused { asset, reason } => json!({"asset": asset, "status": "refused", "reason": reason}),
    }).collect();
    Ok(json!({"catalogue": dir, "head": head, "assets": kinds, "allowed_signers": signers, "allowed_signers_present": signers.is_file(), "apply": apply}))
}

/// `dat knowledge serve`: this member's server, over the catalogue and the profile's repos at
/// their default branches. The member may read every profile repo (ADR 0014 for this slice:
/// a team-hosted server checks access on the VC host instead).
pub async fn serve(root: &Path, p: &crate::profile::Profile) -> Result<()> {
    let c = cfg(p)?;
    let token = crate::config::secrets(root)?.remove(TOKEN_KEY)
        .with_context(|| format!("{TOKEN_KEY} missing in .env: add the server with `dat mcp add knowledge <url> --auth bearer`"))?;
    let mut repos = std::collections::BTreeMap::new();
    for (name, git_dir) in crate::runner::refs(root, p).await {
        let branch = p.repos[&name].base_branch().with_context(|| format!("repository {name}"))?;
        let origin = format!("origin/{branch}");
        let rev = if run_git(&git_dir, &["rev-parse", "--verify", "--quiet", &origin]).is_ok() { origin } else { branch };
        repos.insert(name, dat_knowledge::code::CodeRepo { git_dir, rev });
    }
    let member = dat_knowledge::server::Member { name: p.name.clone(), token, repos: repos.keys().cloned().collect() };
    let listener = tokio::net::TcpListener::bind(&c.listen).await.with_context(|| format!("listen {}", c.listen))?;
    eprintln!("dat knowledge: serving {} repos and {} on http://{}/mcp", repos.len(), catalogue_dir(root, c).display(), c.listen);
    dat_knowledge::server::serve(dat_knowledge::server::Config { catalogue: catalogue_dir(root, c), repos, members: vec![member] }, listener).await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false"])
            .args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn asset(dir: &Path, name: &str, kind: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("asset.yaml"), format!("manifest: 1\nname: {name}\nkind: {kind}\nversion: 1.0.0\nfiles: [run.sh]\n")).unwrap();
        std::fs::write(dir.join(name).join("run.sh"), "echo hi\n").unwrap();
    }

    /// A profile whose catalogue has a signed hook, an unsigned hook and a signed skill.
    pub(crate) fn setup(apply: &[&str]) -> (tempfile::TempDir, PathBuf, Cfg) {
        let t = tempfile::tempdir().unwrap();
        let (root, cat) = (t.path(), t.path().join("cat"));
        std::fs::create_dir_all(&cat).unwrap();
        git(&cat, &["init", "-q"]);
        for (n, k) in [("fmt-hook", "hook"), ("raw-hook", "hook"), ("conventions", "skill")] { asset(&cat, n, k) }
        git(&cat, &["add", "."]);
        git(&cat, &["commit", "-qm", "one"]);
        let key = root.join("admin");
        assert!(std::process::Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).status().unwrap().success());
        for tag in ["fmt-hook@1.0.0", "conventions@1.0.0"] {
            git(&cat, &["-c", "gpg.format=ssh", "-c", &format!("user.signingkey={}", key.display()), "tag", "-s", "-m", "v", tag]);
        }
        git(&cat, &["tag", "-a", "-m", "v", "raw-hook@1.0.0"]);
        let pdir = root.join("profiles/p");
        std::fs::create_dir_all(&pdir).unwrap();
        let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        std::fs::write(pdir.join("allowed_signers"), format!("admin@team {pubkey}")).unwrap();
        let c: Cfg = serde_yaml::from_str(&format!("{{catalogue: {:?}, apply: {apply:?}}}", cat.display().to_string())).unwrap();
        (t, pdir, c)
    }

    fn reasons(o: &[Outcome]) -> Vec<String> {
        o.iter().map(|o| match o { Outcome::Applied(a) => format!("applied {}", a["asset"].as_str().unwrap()), Outcome::Refused { reason, .. } => reason.clone() }).collect()
    }

    #[test]
    fn only_signed_unrevoked_executables_are_applied() {
        let (t, dir, c) = setup(&["fmt-hook@1.0.0", "raw-hook@1.0.0", "conventions@1.0.0", "fmt-hook"]);
        let out = job_start(t.path(), &dir, &c).unwrap();
        let r = reasons(&out);
        assert_eq!(r[0], "applied fmt-hook@1.0.0");
        assert!(r[1].contains("not signed by a key in allowed_signers"), "{}", r[1]);
        assert!(r[2].contains("not executable"), "{}", r[2]);
        assert!(r[3].contains("not name@version"), "{}", r[3]);
        let Outcome::Applied(a) = &out[0] else { unreachable!() };
        assert_eq!(a["files"]["run.sh"], "echo hi\n");

        std::fs::write(dir.join("revoked"), "fmt-hook@1.0.0\n").unwrap();
        assert_eq!(reasons(&job_start(t.path(), &dir, &c).unwrap())[0], "tag fmt-hook@1.0.0 is revoked");
        std::fs::remove_file(dir.join("allowed_signers")).unwrap();
        assert!(reasons(&job_start(t.path(), &dir, &c).unwrap())[0].starts_with("no allowed_signers file"));
    }

    #[test]
    fn used_assets_come_from_ok_audit_lines() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("data/mcp/audit");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("j1.jsonl"), [
            r#"{"status":"ok","tool":"get_asset","assets":["b@1.0.0"]}"#,
            r#"{"status":"ok","tool":"get_asset","assets":["a@2.0.0","b@1.0.0"]}"#,
            r#"{"status":"denied","tool":"get_asset","assets":["c@1.0.0"]}"#,
            r#"{"status":"ok","tool":"search_code"}"#].join("\n")).unwrap();
        assert_eq!(used(t.path(), "j1").unwrap(), ["a@2.0.0", "b@1.0.0"]);
        assert!(used(t.path(), "j2").unwrap().is_empty());
    }
}
