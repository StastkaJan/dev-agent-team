//! Local workflow bundles. Engines are host code; package files are configuration.
use crate::config::{Agent, Workspace};
use crate::workflow::Route;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine { Team, SingleAgent }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability { Ticket, Review }

/// When the manager's plan waits for the member (workflows.md › User checks), weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanApprove { Never, BigOnly, Always }

impl PlanApprove {
    pub fn as_str(self) -> &'static str {
        match self { PlanApprove::Never => "never", PlanApprove::BigOnly => "big_only", PlanApprove::Always => "always" }
    }
}

/// User checks a package declares, or the team's check floor (ADR 0004). Unset: the package
/// leaves that check as dat runs it without `checks` (the floor: requires nothing).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Checks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_approve: Option<PlanApprove>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_review: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_review: Option<bool>,
}

/// The checks a run takes, every one decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunChecks { pub plan_approve: PlanApprove, pub local_review: bool, pub remote_review: bool }

impl Checks {
    /// The first check this package sets below `floor`, said as the error a refusal shows.
    pub fn below(&self, floor: &Checks) -> Option<String> {
        let why = |own: String, min: String| format!("`{own}` is below the team's check floor (`{min}`); a package may add checks, never remove them");
        if let Some((own, min)) = self.plan_approve.zip(floor.plan_approve).filter(|(own, min)| own < min) {
            return Some(why(format!("plan_approve: {}", own.as_str()), format!("plan_approve: {}", min.as_str())));
        }
        [("local_review", self.local_review, floor.local_review), ("remote_review", self.remote_review, floor.remote_review)]
            .into_iter().find(|(_, own, min)| *own == Some(false) && *min == Some(true))
            .map(|(name, _, _)| why(format!("{name}: false"), format!("{name}: true")))
    }

    /// A run's checks: what the package declares, else `default` (dat's behaviour without
    /// `checks`), never below `floor`.
    pub fn resolve(&self, default: RunChecks, floor: &Checks) -> RunChecks {
        RunChecks {
            plan_approve: self.plan_approve.unwrap_or(default.plan_approve).max(floor.plan_approve.unwrap_or(PlanApprove::Never)),
            local_review: self.local_review.unwrap_or(default.local_review) || floor.local_review == Some(true),
            remote_review: self.remote_review.unwrap_or(default.remote_review) || floor.remote_review == Some(true),
        }
    }
}

/// The newest package manifest this dat reads (ADR 0015). Within a version changes are additive;
/// every older one keeps loading. 0: a package from before manifests.
pub const MANIFEST: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Package {
    #[serde(default)]
    pub manifest: u32,
    pub id: String,
    pub version: u32,
    pub name: String,
    pub description: String,
    pub engine: Engine,
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub subagents: bool,
    /// Codex model a review run can add as a second reviewer.
    #[serde(default)]
    pub codex_model: Option<String>,
    /// Routes a run of this package may take (ADR 0022); empty: what its engine can run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
    /// The team engine's chunk lead (ADR 0021), called only where the chunk loop would escalate.
    /// `None`: on for the team engine. Additive within manifest 1 (ADR 0015).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_lead: Option<bool>,
    /// User checks (ADR 0004); unset: dat's built-in ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Checks>,
    /// Author fields under `x-*` (ADR 0015); any other unknown field is refused at load.
    #[serde(flatten, default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Selection {
    pub id: String,
    pub version: u32,
    pub subagents: bool,
    /// Light review: which reviewers run (Claude = the package model, Codex = `codex_model`).
    #[serde(default = "yes")]
    pub claude: bool,
    #[serde(default)]
    pub codex: bool,
}

fn yes() -> bool {
    true
}

impl Package {
    /// Whether runs of this package call the chunk lead (ADR 0021); only the team engine has chunks.
    pub fn chunk_lead(&self) -> bool {
        self.engine == Engine::Team && self.chunk_lead != Some(false)
    }
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "invalid package id");
    Ok(())
}

pub fn load(root: &Path, id: &str) -> Result<Package> {
    validate_id(id)?;
    let dir = root.join("packages").join(id);
    let p: Package = serde_json::from_str(&std::fs::read_to_string(dir.join("package.json"))?)
        .with_context(|| format!("package {id}"))?;
    ensure!(p.id == id && p.version > 0 && !p.name.trim().is_empty(), "invalid package metadata: {id}");
    ensure!(p.manifest <= MANIFEST, "package {id} has manifest {}; this dat reads up to {MANIFEST}: update dat", p.manifest);
    if let Some(k) = p.extra.keys().find(|k| !k.starts_with("x-")) {
        bail!("package {id}: unknown field `{k}` (author fields go under `x-…`)");
    }
    ensure!(!p.capabilities.is_empty(), "package {id} has no workflows");
    // `standard` reviews with the team's code_reviewer and verifier; `full` is the team itself.
    ensure!(p.engine == Engine::Team || p.routes.iter().all(|r| *r == Route::Quick), "package {id}: a single-agent package runs only the quick route");
 // Only `full` has a plan to approve (workflows.md › Plan check).
    if p.checks.as_ref().is_some_and(|c| c.plan_approve == Some(PlanApprove::Always)) {
        ensure!(p.engine == Engine::Team && p.routes == [Route::Full], "package {id}: `plan_approve: always` needs `routes: [full]`");
    }
    if p.engine == Engine::Team {
        ensure!(id == "team" && !p.subagents && p.codex_model.is_none(), "team engine is reserved for the existing workflows");
    } else {
        ensure!(p.model.as_ref().is_some_and(|m| !m.trim().is_empty()), "package {id} needs a model");
        for stage in ["triage", "work", "review"] {
            if (stage == "review" && !p.capabilities.contains(&Capability::Review))
                || (stage != "review" && !p.capabilities.contains(&Capability::Ticket)) { continue; }
            ensure!(dir.join(format!("{stage}.md")).is_file(), "package {id}: missing {stage}.md");
        }
    }
    Ok(p)
}

/// Start from the maintained prompts, with the model chosen by the author.
pub fn create(root: &Path, id: &str, model: &str) -> Result<Package> {
    validate_id(id)?;
    ensure!(id != "team", "team is reserved for the built-in engine");
    ensure!(!model.trim().is_empty(), "package needs a model");
    let dest = root.join("packages").join(id);
    ensure!(!dest.exists(), "package already exists: {id}");
    std::fs::create_dir_all(root.join("packages"))?;
    let staging = tempfile::tempdir_in(root.join("packages"))?;
    let dir = staging.path().join("packages").join(id);
    std::fs::create_dir_all(&dir)?;
    let package = Package {
        id: id.into(), version: 1, name: id.into(),
        description: "Single lead for ticket implementation and PR review.".into(),
        engine: Engine::SingleAgent,
        capabilities: vec![Capability::Ticket, Capability::Review],
        model: Some(model.into()), subagents: false, codex_model: None, routes: vec![], chunk_lead: None, checks: None, manifest: MANIFEST, extra: Default::default(),
    };
    std::fs::write(dir.join("package.json"), serde_json::to_vec_pretty(&package)?)?;
    for (name, prompt) in [
        ("_common.md", include_str!("../../../packages/opus-light/_common.md")),
        ("triage.md", include_str!("../../../packages/opus-light/triage.md")),
        ("work.md", include_str!("../../../packages/opus-light/work.md")),
        ("review.md", include_str!("../../../packages/opus-light/review.md")),
    ] {
        std::fs::write(dir.join(name), prompt)?;
    }
    load(staging.path(), id)?;
    // create_dir reserves the destination without replacing a concurrently created bundle.
    std::fs::create_dir(&dest)?;
    if let Err(e) = std::fs::rename(&dir, &dest) {
        let _ = std::fs::remove_dir(&dest);
        return Err(e.into());
    }
    Ok(package)
}

pub fn list(root: &Path) -> Result<Vec<Package>> {
    let mut packages = vec![];
    for entry in std::fs::read_dir(root.join("packages"))? {
        let path = entry?.path();
        if path.join("package.json").is_file() {
            packages.push(load(root, path.file_name().and_then(|s| s.to_str()).context("package name")?)?);
        }
    }
    packages.sort_by_key(|p| (p.id != "team", p.name.clone()));
    Ok(packages)
}

/// `package check`: every package loads, states its manifest (ADR 0015: required for authors)
/// and keeps the team's check floor (ADR 0004).
pub fn check(root: &Path, floor: &Checks) -> Result<Vec<Package>> {
    let all = list(root)?;
    if let Some(p) = all.iter().find(|p| p.manifest == 0) {
        bail!("package {}: add `\"manifest\": {MANIFEST}` to its package.json", p.id);
    }
    for p in &all { p.keeps_floor(floor)?; }
    Ok(all)
}

pub fn select(root: &Path, id: &str, capability: Capability, subagents: bool) -> Result<Selection> {
    let p = load(root, id)?;
    ensure!(p.capabilities.contains(&capability), "package {id} does not support {capability:?}");
    ensure!(!subagents || p.subagents, "package {id} does not support subagents");
    Ok(Selection { id: p.id, version: p.version, subagents, claude: true, codex: false })
}

/// Review selection with its reviewers: Claude, Codex, or both (light review only).
pub fn select_review(root: &Path, id: &str, subagents: bool, claude: bool, codex: bool) -> Result<Selection> {
    let s = select(root, id, Capability::Review, subagents)?;
    let p = load(root, id)?;
    ensure!(claude || codex, "pick at least one reviewer");
    ensure!(claude || p.engine == Engine::SingleAgent, "package {id} always reviews with Claude");
    ensure!(!codex || p.codex_model.is_some(), "package {id} has no codex_model");
    Ok(Selection { claude, codex, ..s })
}

impl Selection {
    pub fn package(&self, root: &Path) -> Result<Package> {
        let p = load(root, &self.id)?;
        ensure!(p.version == self.version, "package {} version changed; restore version {} to resume this run", self.id, self.version);
        ensure!(!self.subagents || p.subagents, "package no longer supports this run's subagents");
        Ok(p)
    }
}

impl Package {
    /// Refused when its checks go below the team's floor (installs, `package check`, a run).
    pub fn keeps_floor(&self, floor: &Checks) -> Result<()> {
        match self.checks.as_ref().and_then(|c| c.below(floor)) {
            Some(why) => bail!("package {}: {why}", self.id),
            None => Ok(()),
        }
    }

    /// The routes this package allows, minus those the team profile forbids (its check floor).
    pub fn allowed_routes(&self, forbid: &[Route]) -> Vec<Route> {
        let own: &[Route] = match (self.routes.is_empty(), self.engine) {
            (false, _) => &self.routes,
            (true, Engine::Team) => &Route::ALL,
            (true, Engine::SingleAgent) => &[Route::Quick],
        };
        own.iter().copied().filter(|r| !forbid.contains(r)).collect()
    }

    pub fn agent(&self, root: &Path, role: &str, helpers: bool) -> Result<Agent> {
        let (stage, schema, mode, tools): (&str, &str, &str, &[&str]) = match role {
            "refiner" => ("triage", "refiner", "none", &["Read", "Grep", "Glob"]),
            "lead" => ("work", "pr_writer", "rw", &["Read", "Grep", "Glob", "Edit", "Write", "Bash"]),
            "code_reviewer" | "codex_reviewer" => ("review", "code_reviewer", "ro", &["Read", "Grep", "Glob"]),
            _ => bail!("role {role} is not part of the single-agent engine"),
        };
        let codex = role == "codex_reviewer";
        // Helpers are Claude subagents; Codex has none.
        let helpers = helpers && stage != "triage" && !codex;
        Ok(Agent {
            role: role.into(), image: "dat/agent-base".into(),
            model: if codex { self.codex_model.clone().context("package codex_model")? } else { self.model.clone().context("package model")? },
            prompt: root.join("packages").join(&self.id).join(format!("{stage}.md")),
            output_schema: root.join("schemas").join(format!("{schema}.json")),
            tools: tools.iter().map(|s| s.to_string()).collect(),
            workspace: Workspace { mode: mode.into(), ..Default::default() },
            egress: vec!["api.anthropic.com".into()],
            timeout_secs: 2400, max_turns: 120, subagents: helpers,
            mcp: vec![], prefetch: None, mcp_max_calls: 30,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scaffold_is_valid_and_does_not_replace_existing_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(create(root, "../escape", "test-model").is_err());
        assert!(create(root, "team", "test-model").is_err());
        assert!(create(root, "custom", " ").is_err());
        let package = create(root, "custom", "test-model").unwrap();
        assert_eq!(package.version, 1);
        assert_eq!(list(root).unwrap().len(), 1);
        assert!(select(root, "custom", Capability::Ticket, false).is_ok());
        assert!(select(root, "custom", Capability::Review, true).is_err());
        let prompt = root.join("packages/custom/work.md");
        std::fs::write(&prompt, "author edits").unwrap();
        assert!(create(root, "custom", "another-model").is_err());
        assert_eq!(std::fs::read_to_string(&prompt).unwrap(), "author edits");
        std::fs::remove_file(&prompt).unwrap();
        assert!(list(root).is_err());
    }

    #[test]
    fn runs_keep_their_package_and_active_runs_cannot_switch() {
        use crate::{db, flow, review, tracker, vcs};
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = tempfile::tempdir().unwrap();
        let c = db::open(&tmp.path().join("state.db")).unwrap();
        let issue: tracker::Issue = serde_json::from_str(r#"{"key":"PKG-1","summary":"test"}"#).unwrap();
        let choice = select(&root, "opus-light", Capability::Ticket, true).unwrap();
        flow::enqueue_with_package(&c, &issue, "test", Some(choice), Some("focus on X".into()), &crate::host::HostChoice::Default, None).unwrap();
        assert!(flow::enqueue(&c, &issue, "test").is_err());
        let read = |key: &str| -> flow::Ctx {
            let raw: String = c.query_row("SELECT ctx FROM issues WHERE key=?1", [key], |r| r.get(0)).unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        let selected = read(&issue.key).package.unwrap();
        assert_eq!(selected.id, "opus-light");
        assert!(selected.subagents);
        assert_eq!(selected.version, 1);
        assert_eq!(read(&issue.key).instructions.as_deref(), Some("focus on X"));
        c.execute("UPDATE issues SET state='DONE'", []).unwrap();
        flow::enqueue(&c, &issue, "trigger").unwrap();
        assert!(read(&issue.key).package.is_none());
        let info = vcs::PrInfo { id: 7, title: "test".into(), ..Default::default() };
        let choice = select(&root, "opus-light", Capability::Review, false).unwrap();
        let key = review::enqueue_review_with_package(&c, "repo", &info, "test", Some(choice), None, &crate::host::HostChoice::Default).unwrap();
        assert!(review::enqueue_review(&c, "repo", &info, "auto").is_err());
        assert_eq!(read(&key).package.unwrap().id, "opus-light");
    }

    #[test]
    fn packages_validate_selection_and_preserve_old_contexts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let packages = list(&root).unwrap();
        assert!(packages.iter().any(|p| p.id == "team"));
        assert!(packages.iter().any(|p| p.id == "opus-light"));
        // ADR 0021: the chunk lead is on for the team engine unless its package turns it off.
        assert!(packages.iter().all(|p| p.chunk_lead() == (p.id == "team")));
        let mut team = load(&root, "team").unwrap();
        team.chunk_lead = Some(false);
        let team: Package = serde_json::from_value(serde_json::to_value(&team).unwrap()).unwrap();
        assert!(!team.chunk_lead());
        assert!(select(&root, "team", Capability::Ticket, true).is_err());
        assert!(load(&root, "../config").is_err());
        assert!(load(&root, "unknown").is_err());
        let mut selection = select(&root, "opus-light", Capability::Review, true).unwrap();
        let p = selection.package(&root).unwrap();
        let review = p.agent(&root, "code_reviewer", true).unwrap();
        assert_eq!(review.workspace.mode, "ro");
        assert!(!review.tools.contains(&"Bash".into()));
        assert!(review.subagents);
        assert!(!p.agent(&root, "refiner", true).unwrap().subagents);
        let codex = p.agent(&root, "codex_reviewer", true).unwrap();
        assert!(crate::config::is_codex(&codex.model) && !codex.subagents);
        assert!(select_review(&root, "opus-light", false, false, true).is_ok_and(|s| !s.claude && s.codex));
        assert!(select_review(&root, "opus-light", false, false, false).is_err());
        assert!(select_review(&root, "team", false, false, true).is_err());
        let old: Selection = serde_json::from_str(r#"{"id":"opus-light","version":1,"subagents":false}"#).unwrap();
        assert!(old.claude && !old.codex);
        selection.version += 1;
        assert!(selection.package(&root).is_err());
        let old: crate::flow::Ctx = serde_json::from_str("{}").unwrap();
        assert!(old.package.is_none());
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    fn write(root: &Path, id: &str, json: serde_json::Value) {
        let dir = root.join("packages").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["triage.md", "work.md", "review.md"] { std::fs::write(dir.join(f), "x").unwrap(); }
        std::fs::write(dir.join("package.json"), json.to_string()).unwrap();
    }

    /// ADR 0015's confirmation: an old package still loads; an unknown field is refused, `x-*` kept;
    /// a newer manifest asks for a newer dat; `package check` wants the manifest stated.
    #[test]
    fn manifests_load_old_refuse_unknown_and_newer() {
        let d = tempfile::tempdir().unwrap();
        let base = |extra: serde_json::Value| { let mut v = serde_json::json!({"id": "p", "version": 1, "name": "P", "description": "d",
            "engine": "single_agent", "capabilities": ["ticket", "review"], "model": "opus"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone()); v };
        write(d.path(), "p", base(serde_json::json!({})));
        assert_eq!(load(d.path(), "p").unwrap().manifest, 0, "from before manifests: still loads");
        assert!(check(d.path(), &Checks::default()).unwrap_err().to_string().contains("\"manifest\": 1"));
        write(d.path(), "p", base(serde_json::json!({"manifest": 1, "x-team": {"owner": "jan"}})));
        assert_eq!(load(d.path(), "p").unwrap().extra["x-team"]["owner"], "jan");
        assert_eq!(check(d.path(), &Checks::default()).unwrap().len(), 1);
        write(d.path(), "p", base(serde_json::json!({"manifest": 1, "modle": "typo"})));
        assert!(load(d.path(), "p").unwrap_err().to_string().contains("unknown field `modle`"));
        write(d.path(), "p", base(serde_json::json!({"manifest": MANIFEST + 1})));
        assert!(load(d.path(), "p").unwrap_err().to_string().contains("update dat"));
    }

    /// ADR 0022: a package's routes default to what its engine runs, the profile may forbid some,
    /// and a single-agent package can't list the team's routes.
    #[test]
    fn routes_come_from_the_engine_or_the_manifest_minus_the_forbidden() {
        let d = tempfile::tempdir().unwrap();
        let p = |extra: serde_json::Value| { let mut v = serde_json::json!({"manifest": 1, "id": "p", "version": 1, "name": "P",
            "description": "d", "engine": "single_agent", "capabilities": ["ticket"], "model": "m"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone()); v };
        write(d.path(), "p", p(serde_json::json!({})));
        assert_eq!(load(d.path(), "p").unwrap().allowed_routes(&[]), [Route::Quick]);
        assert!(load(d.path(), "p").unwrap().allowed_routes(&[Route::Quick]).is_empty());
        write(d.path(), "p", p(serde_json::json!({"routes": ["quick", "standard"]})));
        assert!(load(d.path(), "p").unwrap_err().to_string().contains("only the quick route"));
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let team = load(&root, "team").unwrap();
        assert_eq!(team.allowed_routes(&[]), Route::ALL);
        assert_eq!(team.allowed_routes(&[Route::Quick]), [Route::Standard, Route::Full]);
    }

    /// ADR 0004: a package adds checks over the floor but can't remove one it requires; one that
    /// declares nothing runs dat's built-in checks.
    #[test]
    fn checks_add_to_the_floor_never_below_it() {
        let floor: Checks = serde_json::from_value(serde_json::json!({"local_review": true, "plan_approve": "big_only"})).unwrap();
        let builtin = RunChecks { plan_approve: PlanApprove::BigOnly, local_review: false, remote_review: true };
        assert_eq!(Checks::default().resolve(builtin, &Checks::default()), builtin, "no checks: unchanged");
        assert_eq!(Checks::default().resolve(builtin, &floor).local_review, true, "the floor wins over the profile default");
        let adds: Checks = serde_json::from_value(serde_json::json!({"plan_approve": "always", "remote_review": true})).unwrap();
        assert_eq!((adds.below(&floor), adds.resolve(builtin, &floor).plan_approve), (None, PlanApprove::Always));
        let removes: Checks = serde_json::from_value(serde_json::json!({"local_review": false})).unwrap();
        assert!(removes.below(&floor).unwrap().contains("`local_review: false` is below the team's check floor"));
        assert_eq!(removes.resolve(builtin, &floor).local_review, true, "a run never goes below the floor");
        assert!(removes.below(&Checks::default()).is_none(), "without a floor a package may drop it");
        let never: Checks = serde_json::from_value(serde_json::json!({"plan_approve": "never"})).unwrap();
        assert!(never.below(&floor).unwrap().contains("plan_approve: big_only"));
        assert!(serde_json::from_value::<Checks>(serde_json::json!({"local_reviw": true})).is_err(), "a typo is refused");

        // In a manifest: `package check` refuses a package below the floor; `always` needs `full`.
        let d = tempfile::tempdir().unwrap();
        let p = |checks: serde_json::Value| serde_json::json!({"manifest": 1, "id": "p", "version": 1, "name": "P",
            "description": "d", "engine": "single_agent", "capabilities": ["ticket"], "model": "m", "checks": checks});
        write(d.path(), "p", p(serde_json::json!({"local_review": false})));
        assert!(check(d.path(), &Checks::default()).is_ok());
        assert!(check(d.path(), &floor).unwrap_err().to_string().contains("package p: `local_review: false`"));
        write(d.path(), "p", p(serde_json::json!({"plan_approve": "always"})));
        assert!(load(d.path(), "p").unwrap_err().to_string().contains("needs `routes: [full]`"));
    }
}
