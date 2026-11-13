use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A peer repo a run brings up in its box. `sha` is set once its worktree is made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub repo: String,
    pub r#ref: String,
    pub sha: Option<String>,
    /// `--peer <repo>:rw`: asked to be writable; `state` is set at the switch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rw: bool,
    /// `readonly: <repo>` at plan review.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// Set once the peer is writable: its own branch, worktree and MR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::flow::RepoState>,
}

/// A peer as asked for (`--peer repo[@branch][:rw]`, a `peers:` answer, a refiner pick).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerArg {
    pub repo: String,
    pub r#ref: Option<String>,
    /// `:rw`: pre-marked writable (P9).
    pub rw: bool,
}

pub fn parse_arg(s: &str) -> Result<PeerArg> {
    let s = s.trim();
    let (s, rw) = match s.strip_suffix(":rw") {
        Some(rest) => (rest.trim_end(), true),
        None => (s, false),
    };
    let (repo, r#ref) = match s.split_once('@') {
        Some((r, b)) => (r.trim(), Some(b.trim())),
        None => (s, None),
    };
    if repo.is_empty() {
        bail!("invalid peer {s:?}: expected `repo` or `repo@branch`");
    }
    if let Some(b) = r#ref {
        crate::git::check_branch(b)?;
    }
    Ok(PeerArg { repo: repo.to_string(), r#ref: r#ref.map(str::to_string), rw })
}

/// `readonly: <repo>` (P16); `None` when the answer isn't one.
pub fn parse_readonly(a: &str) -> Option<Result<String>> {
    let a = a.trim();
    if !a.get(..9)?.eq_ignore_ascii_case("readonly:") {
        return None;
    }
    let repo = a[9..].trim();
    Some(match repo.is_empty() || repo.contains([' ', ',', '@']) {
        true => Err(anyhow!("invalid answer {a:?}: expected `readonly: <repo>`")),
        false => Ok(repo.to_string()),
    })
}

/// Why writable peer `repo` stays (spec §4.2).
pub fn cant_drop(repo: &str) -> String {
    format!("{repo} has commits for this run (writable); it can't be dropped. Answer `readonly: {repo}` before the plan is approved, or stop the run")
}

/// The plan card's repos line: "MRs in: aym, pr · running only: web". `writable` are the repos
/// that get an MR; every other repo of the run (the primary too) is running only.
pub fn plan_line(primary: &str, writable: &[String], peers: &[Peer]) -> String {
    let rest: Vec<&str> = std::iter::once(primary).chain(peers.iter().map(|p| p.repo.as_str()))
        .filter(|r| !writable.iter().any(|w| w == r)).collect();
    let mut line = format!("MRs in: {}", writable.join(", "));
    if !rest.is_empty() {
        line += &format!(" · running only: {}", rest.join(", "));
    }
    line
}

/// `peers: none` / `peers: a, b@x`; `None` when the answer isn't a peers answer.
pub fn parse_answer(a: &str) -> Option<Result<Vec<PeerArg>>> {
    let a = a.trim();
    if !a.get(..6)?.eq_ignore_ascii_case("peers:") {
        return None;
    }
    let rest = a[6..].trim();
    if rest.eq_ignore_ascii_case("none") {
        return Some(Ok(vec![]));
    }
    Some(rest.split(',').map(parse_arg).collect())
}

pub(crate) fn name_ok(n: &str) -> bool {
    let mut c = n.chars();
    matches!(c.next(), Some(f) if f.is_ascii_lowercase() || f.is_ascii_digit())
        && c.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn has_compose(profile: &crate::profile::Profile, repo: &str) -> bool {
    profile
        .repos
        .get(repo)
        .is_some_and(|r| r.stack.as_ref().and_then(|s| s.compose.as_ref()).is_some())
}

/// Each peer is configured, has a compose stack, a valid project name, and appears once.
pub fn check_known(profile: &crate::profile::Profile, args: &[PeerArg]) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for a in args {
        if !profile.repos.contains_key(&a.repo) {
            bail!("{} is not a configured repository", a.repo);
        }
        if !has_compose(profile, &a.repo) {
            bail!("{} has no compose `stack:`", a.repo);
        }
        if !name_ok(&a.repo) {
            bail!("{}: peer names must be compose project names (lowercase letters, digits, `-`, `_`)", a.repo);
        }
        if !seen.insert(a.repo.as_str()) {
            bail!("{} is listed twice", a.repo);
        }
    }
    Ok(())
}

pub fn validate(profile: &crate::profile::Profile, primary: &str, args: &[PeerArg]) -> Result<()> {
    if args.is_empty() {
        return Ok(());
    }
    if !has_compose(profile, primary) {
        bail!("{primary} has no compose `stack:`, so it can't share networks with peers");
    }
    for a in args {
        if a.repo == primary {
            bail!("{} is the run's own repository", a.repo);
        }
    }
    check_known(profile, args)
}

/// Repos that could be peers: a compose stack and a valid project name.
pub fn candidates(profile: &crate::profile::Profile) -> Vec<String> {
    profile.repos.keys().filter(|r| has_compose(profile, r) && name_ok(r)).cloned().collect()
}

/// The peers triage settles on: the refiner's valid picks (or the fixed set), the picks it
/// dropped with why, and a question for the requester when the run can't go on with them.
#[derive(Debug, Default)]
pub struct Chosen {
    pub peers: Vec<Peer>,
    pub dropped: Vec<(String, String)>,
    pub question: Option<String>,
}

fn args_of(peers: &[Peer]) -> Vec<PeerArg> {
    peers.iter().map(|p| PeerArg { repo: p.repo.clone(), r#ref: Some(p.r#ref.clone()).filter(|r| !r.is_empty()), rw: p.rw }).collect()
}

/// Spec §4 / D9: a fixed set (`--peer`, `--no-peers`, a `peers:` answer) stays, and an invalid
/// one is asked about; otherwise the refiner's `payload_peers` (`[{repo, ref?}]`) less the
/// entries that fail validation. A peer the run already has on the same branch keeps its
/// checkout. While peers can't go to a worker, peers on a run started with `--on <worker>` are asked about too.
pub fn from_refiner(profile: &crate::profile::Profile, primary: &str, payload_peers: &Value, current: &[Peer], fixed: bool,
    choice: &crate::host::HostChoice) -> Chosen {
    let mut out = Chosen::default();
    if fixed {
        out.peers = current.to_vec();
        out.question = validate(profile, primary, &args_of(current)).err()
            .map(|e| format!("{e}. Answer `peers: <repo>[@<branch>], …` or `peers: none`."));
    } else {
        let mut kept: Vec<PeerArg> = vec![];
        for v in payload_peers.as_array().into_iter().flatten() {
            let arg = match (v["repo"].as_str(), &v["ref"]) {
                (Some(repo), Value::Null) => Ok(PeerArg { repo: repo.to_string(), r#ref: None, rw: false }),
                (Some(repo), Value::String(b)) if b.is_empty() => Ok(PeerArg { repo: repo.to_string(), r#ref: None, rw: false }),
                (Some(repo), Value::String(b)) => crate::git::check_branch(b)
                    .map(|_| PeerArg { repo: repo.to_string(), r#ref: Some(b.clone()), rw: false }),
                (Some(_), other) => Err(anyhow!("ref {other} is not a branch name")),
                (None, _) => Err(anyhow!("not a {{repo, ref?}} entry")),
            };
            let checked = arg.and_then(|a| {
                validate(profile, primary, std::slice::from_ref(&a))?;
                if kept.iter().any(|k| k.repo == a.repo) {
                    bail!("{} is listed twice", a.repo);
                }
                Ok(a)
            });
            match checked {
                Ok(a) => kept.push(a),
                Err(e) => out.dropped.push((v["repo"].as_str().map_or_else(|| v.to_string(), str::to_string), e.to_string())),
            }
        }
        out.peers = from_args(&kept).into_iter()
            .map(|p| current.iter().find(|c| c.repo == p.repo && c.r#ref == p.r#ref).cloned().unwrap_or(p))
            .collect();
        // A writable peer can't be dropped or moved to another branch (an empty ref names its own).
        for w in current.iter().filter(|p| is_writable(p)) {
            let same = out.peers.iter().position(|p| p.repo == w.repo);
            if !same.is_some_and(|i| out.peers[i].r#ref.is_empty() || out.peers[i].r#ref == w.r#ref) {
                out.dropped.push((w.repo.clone(), cant_drop(&w.repo)));
            }
            match same {
                Some(i) => out.peers[i] = w.clone(),
                None => out.peers.push(w.clone()),
            }
        }
    }
    if let (None, crate::host::HostChoice::Explicit(crate::host::Host::Worker(w)), false, false) =
        (&out.question, choice, out.peers.is_empty(), crate::worker::remote::peers_on_workers())
    {
        out.question = Some(format!("This ticket needs {} running beside it; peers run only on this machine. \
            Answer `peers: none` to run on {w} without them, or stop and restart with `--on local`.", describe(&out.peers)));
    }
    out
}

/// A peer with commits of its own in this run (`state` set): kept by every re-pick.
pub fn is_writable(p: &Peer) -> bool {
    p.state.is_some()
}

pub fn from_args(args: &[PeerArg]) -> Vec<Peer> {
    args.iter().map(|a| Peer { repo: a.repo.clone(), r#ref: a.r#ref.clone().unwrap_or_default(), sha: None, rw: a.rw, ..Default::default() }).collect()
}

/// Peers run only on this machine until `peers_on_workers` (Task 17 removes this): an explicit
/// worker with peers is refused at start.
pub fn check_host(choice: &crate::host::HostChoice, peers: &[PeerArg]) -> Result<()> {
    if let crate::host::HostChoice::Explicit(h) = choice {
        if let (Some(w), false, false) = (h.worker(), peers.is_empty(), crate::worker::remote::peers_on_workers()) {
            bail!("peers run only on this machine (peer repos spec §3): drop --on {w}, or start with --no-peers");
        }
    }
    Ok(())
}

pub fn worktree(root: &Path, repo: &str, key: &str) -> PathBuf {
    root.join("data/worktrees/peers").join(repo).join(key)
}

/// Peer worktree beside a primary's `data/worktrees/<key>` on the run's machine (a worker's
/// root is not the laptop's): `<primary's parent>/peers/<repo>/<key>`.
pub fn worktree_beside(primary_wt: &Path, repo: &str, key: &str) -> PathBuf {
    primary_wt.parent().unwrap_or(Path::new("")).join("peers").join(repo).join(key)
}

/// Run `key`'s peer worktrees (`data/worktrees/peers/<repo>/<key>`) of repos not in `keep`, sorted.
pub fn stale_worktrees(root: &Path, key: &str, keep: &[String]) -> Vec<PathBuf> {
    if !crate::stack::valid_key(key) { return vec![]; }
    let mut out: Vec<PathBuf> = std::fs::read_dir(root.join("data/worktrees/peers")).into_iter().flatten().flatten()
        // Real directories only: never a symlink out of the collection.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().filter(|repo| !keep.iter().any(|k| k == repo)).map(|repo| worktree(root, repo, key)))
        .filter(|wt| std::fs::symlink_metadata(wt).is_ok_and(|m| m.is_dir()))
        .collect();
    out.sort();
    out
}

pub fn shas(peers: &[Peer]) -> BTreeMap<String, String> {
    peers.iter().filter_map(|p| p.sha.clone().map(|s| (p.repo.clone(), s))).collect()
}

/// First 12 characters of a sha.
pub fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

pub fn moved_note(peers: &[Peer], green: &BTreeMap<String, String>) -> Option<String> {
    let moved: Vec<String> = peers
        .iter()
        .filter_map(|p| {
            let (sha, g) = (p.sha.as_deref()?, green.get(&p.repo)?);
            (g != sha).then(|| format!("{} moved {}→{} since the last green gate", p.repo, short(g), short(sha)))
        })
        .collect();
    (!moved.is_empty()).then(|| moved.join("; "))
}

pub fn tested_with(peers: &[Peer], green: &BTreeMap<String, String>) -> String {
    if peers.is_empty() {
        return String::new();
    }
    let mut out = String::from("### Tested with\n\n");
    for p in peers {
        let sha = green.get(&p.repo).or(p.sha.as_ref()).map_or("not checked out", |s| short(s));
        let r = if p.r#ref.is_empty() { "default branch" } else { &p.r#ref };
        out.push_str(&format!("- {} @ {r} ({sha})\n", p.repo));
    }
    out
}

pub fn describe(peers: &[Peer]) -> String {
    peers
        .iter()
        .map(|p| format!("{} @ {}", p.repo, if p.r#ref.is_empty() { "default branch" } else { &p.r#ref }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A `compose ps -a --format json` entry that is restarting, dead, or exited non-zero.
fn is_down(v: &Value) -> bool {
    let state = v["State"].as_str().unwrap_or("");
    // An exited entry whose code can't be read counts as down; `dead` is down too.
    let clean_exit = v["ExitCode"].as_i64() == Some(0);
    matches!(state, "restarting" | "dead") || (state == "exited" && !clean_exit)
}

/// A `compose ps --format json` listing: one array, or one object per line.
fn ps_items(ps: &str) -> Result<Vec<Value>> {
    let ps = ps.trim();
    Ok(if ps.is_empty() {
        vec![]
    } else if ps.starts_with('[') {
        serde_json::from_str(ps)?
    } else {
        ps.lines().filter(|l| !l.trim().is_empty()).map(serde_json::from_str).collect::<Result<_, _>>()?
    })
}

/// A peer project's down service (spec §8): the first entry that is down, where `service` (the
/// stack's own) is down unless running and the others by `is_down`; else `service`
/// when the listing has no container of it, as when the project is gone (`down`, a reset,
/// a failed recreate).
pub fn peer_down(ps: &str, service: &str) -> Result<Option<String>> {
    let items = ps_items(ps)?;
    for v in &items {
        let svc = v["Service"].as_str().ok_or_else(|| anyhow!("compose ps entry without a Service"))?;
        // The stack's own service is up only while running; the others keep `is_down`'s rule.
        let down = if svc == service { v["State"].as_str() != Some("running") } else { is_down(v) };
        if down {
            return Ok(Some(svc.to_string()));
        }
    }
    Ok((!items.iter().any(|v| v["Service"].as_str() == Some(service))).then(|| service.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_worktree_beside_the_primary_is_the_one_under_the_root() {
        let root = Path::new("/r");
        assert_eq!(worktree_beside(&root.join("data/worktrees/K-1"), "pr", "K-1"), worktree(root, "pr", "K-1"));
    }

    #[test]
    fn a_piece_2_peer_loads_read_only_and_saves_unchanged() {
        let old = serde_json::json!({"repo": "pr", "ref": "master", "sha": "a"});
        let p: Peer = serde_json::from_value(old.clone()).unwrap();
        assert!(!p.rw && !p.readonly && p.state.is_none());
        assert_eq!(serde_json::to_value(&p).unwrap(), old);
    }

    #[test]
    fn peers_refuse_an_explicit_worker() {
        use crate::host::{Host, HostChoice};
        let pr = vec![parse_arg("pr").unwrap()];
        let e = check_host(&HostChoice::Explicit(Host::Worker("desk".into())), &pr).unwrap_err().to_string();
        assert!(e.contains("peers run only on this machine") && e.contains("--on desk"), "{e}");
        assert!(check_host(&HostChoice::Explicit(Host::Local), &pr).is_ok());
        assert!(check_host(&HostChoice::Default, &pr).is_ok());
        assert!(check_host(&HostChoice::Explicit(Host::Worker("desk".into())), &[]).is_ok());
    }
    use std::collections::BTreeMap;

    fn profile() -> crate::profile::Profile {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n",
            "aym: {vcs: local, stack: {compose: docker-compose.yml, service: app}}\n\
             pr: {vcs: local, stack: {compose: c.yml, service: app}}\n\
             df: {vcs: local, stack: {dockerfile: Dockerfile}}\n\
             plain: {vcs: local}\n\
             Bad_Name: {vcs: local, stack: {compose: c.yml, service: app}}\n");
        crate::profile::load(tmp.path(), "t").unwrap()
    }

    #[test]
    fn the_refiners_pick_is_filtered_and_a_fixed_set_wins() {
        use crate::host::{Host, HostChoice};
        let p = profile();
        let pick = serde_json::json!([{"repo": "pr", "ref": "feat/x"}, {"repo": "plain"}, {"repo": "aym"}]);
        let c = from_refiner(&p, "aym", &pick, &[], false, &crate::host::HostChoice::Default);
        assert_eq!(c.peers, vec![Peer { repo: "pr".into(), r#ref: "feat/x".into(), sha: None, ..Default::default() }]);
        assert_eq!(c.dropped.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["plain", "aym"]);
        assert!(c.question.is_none());
        let fixed = vec![Peer { repo: "pr".into(), ..Default::default() }];
        assert_eq!(from_refiner(&p, "aym", &pick, &fixed, true, &crate::host::HostChoice::Default).peers, fixed, "a fixed set ignores the refiner");
        let bad = vec![Peer { repo: "plain".into(), ..Default::default() }];
        let q = from_refiner(&p, "aym", &serde_json::json!([]), &bad, true, &crate::host::HostChoice::Default).question.unwrap();
        assert!(q.contains("plain has no compose `stack:`") && q.contains("peers:"), "{q}");
        assert!(from_refiner(&p, "aym", &serde_json::Value::Null, &[], false, &HostChoice::Default).peers.is_empty());
        let q = from_refiner(&p, "aym", &pick, &[], false, &HostChoice::Explicit(Host::Worker("desk".into()))).question.unwrap();
        assert!(q.contains("peers run only on this machine") && q.contains("peers: none") && q.contains("--on local"), "{q}");
        crate::worker::remote::allow_peers_on_workers();
        assert!(from_refiner(&p, "aym", &pick, &[], false, &HostChoice::Explicit(Host::Worker("desk".into()))).question.is_none(), "peers go to a worker once the wire has them");
    }

    #[test]
    fn a_refiner_pick_keeps_a_checked_out_peer_and_drops_junk() {
        let p = profile();
        let current = vec![Peer { repo: "pr".into(), r#ref: "x".into(), sha: Some("a".repeat(40)), ..Default::default() }];
        let pick = serde_json::json!([{"repo": "pr", "ref": "x"}, {"repo": "pr"}, "pr", {"repo": "nope"}, {"repo": "aym", "ref": "-bad"}]);
        let c = from_refiner(&p, "aym", &pick, &current, false, &crate::host::HostChoice::Default);
        assert_eq!(c.peers, current, "the same peer and branch keeps its checkout");
        let why: Vec<&str> = c.dropped.iter().map(|(_, w)| w.as_str()).collect();
        assert_eq!(why.len(), 4, "{why:?}");
        assert!(why[0].contains("listed twice") && why[2].contains("not a configured repository"), "{why:?}");
        let c = from_refiner(&p, "df", &serde_json::json!([{"repo": "pr"}]), &[], false, &crate::host::HostChoice::Default);
        assert!(c.peers.is_empty() && c.dropped[0].1.contains("df has no compose"), "{:?}", c.dropped);
    }

    #[test]
    fn args_and_answers_parse() {
        assert_eq!(parse_arg("pr").unwrap(), PeerArg { repo: "pr".into(), r#ref: None, rw: false });
        assert_eq!(parse_arg(" pr @ x ").unwrap(), PeerArg { repo: "pr".into(), r#ref: Some("x".into()), rw: false });
        assert_eq!(parse_arg("pr@feat/x").unwrap(), PeerArg { repo: "pr".into(), r#ref: Some("feat/x".into()), rw: false });
        for bad in ["", "@x", "pr@", "pr@-x", "pr@a b"] { assert!(parse_arg(bad).is_err(), "{bad:?}"); }
        assert!(parse_answer("approve").is_none());
        assert_eq!(parse_answer("peers: none").unwrap().unwrap(), vec![]);
        assert_eq!(parse_answer("Peers:  pr@x , aym ").unwrap().unwrap(),
            vec![PeerArg { repo: "pr".into(), r#ref: Some("x".into()), rw: false }, PeerArg { repo: "aym".into(), r#ref: None, rw: false }]);
        assert!(parse_answer("peers: pr@").unwrap().is_err());
    }

    #[test]
    fn parse_rw_and_readonly() {
        let arg = |repo: &str, r#ref: Option<&str>, rw| PeerArg { repo: repo.into(), r#ref: r#ref.map(Into::into), rw };
        assert_eq!(parse_arg("a@b:rw").unwrap(), arg("a", Some("b"), true));
        assert_eq!(parse_arg("a:rw").unwrap(), arg("a", None, true));
        assert_eq!(parse_arg("a@b").unwrap(), arg("a", Some("b"), false));
        assert_eq!(from_args(&[arg("a", Some("b"), true)])[0], Peer { repo: "a".into(), r#ref: "b".into(), rw: true, ..Default::default() });
        for bad in [":rw", "@b:rw", "a@:rw"] { assert!(parse_arg(bad).is_err(), "{bad:?}"); }
        assert_eq!(parse_readonly("readonly: a").unwrap().unwrap(), "a");
        assert_eq!(parse_readonly(" ReadOnly:a ").unwrap().unwrap(), "a");
        assert!(parse_readonly("readonly:").unwrap().is_err());
        assert!(parse_readonly("readonly: a, b").unwrap().is_err());
        assert!(parse_readonly("approve").is_none() && parse_readonly("peers: a").is_none());
    }

    #[test]
    fn plan_line_lists_writable_and_running_only() {
        let peers = [Peer { repo: "pr".into(), ..Default::default() }, Peer { repo: "web".into(), ..Default::default() }];
        assert_eq!(plan_line("aym", &["aym".into(), "pr".into()], &peers), "MRs in: aym, pr · running only: web");
        assert_eq!(plan_line("aym", &["pr".into()], &peers), "MRs in: pr · running only: aym, web");
        assert_eq!(plan_line("aym", &["aym".into(), "pr".into(), "web".into()], &peers), "MRs in: aym, pr, web");
    }

    #[test]
    fn validation_names_what_is_wrong() {
        let p = profile();
        let a = |s: &str| parse_arg(s).unwrap();
        assert!(validate(&p, "aym", &[a("pr")]).is_ok());
        assert!(validate(&p, "df", &[]).is_ok(), "no peers: nothing to check");
        for (primary, args, want) in [
            ("aym", vec![a("nope")], "nope is not a configured repository"),
            ("aym", vec![a("plain")], "plain has no compose `stack:`"),
            ("aym", vec![a("df")], "df has no compose `stack:`"),
            ("aym", vec![a("aym")], "aym is the run's own repository"),
            ("aym", vec![a("pr"), a("pr@x")], "pr is listed twice"),
            ("df", vec![a("pr")], "df has no compose `stack:`, so it can't share networks with peers"),
            ("aym", vec![a("Bad_Name")], "Bad_Name: peer names must be compose project names"),
        ] {
            let e = validate(&p, primary, &args).unwrap_err().to_string();
            assert!(e.contains(want), "{e}");
        }
        assert_eq!(candidates(&p), ["aym", "pr"]);
    }

    #[test]
    fn notes_and_sections() {
        let peers = vec![Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("bbbbbbbbbbbbbbbbbbbb".into()), ..Default::default() }];
        let green = BTreeMap::from([("pr".to_string(), "aaaaaaaaaaaaaaaaaaaa".to_string())]);
        assert_eq!(moved_note(&peers, &green).unwrap(), "pr moved aaaaaaaaaaaa→bbbbbbbbbbbb since the last green gate");
        assert_eq!(moved_note(&peers, &shas(&peers)), None);
        assert_eq!(moved_note(&peers, &BTreeMap::new()), None, "no green gate yet: nothing moved");
        assert_eq!(tested_with(&peers, &green), "### Tested with\n\n- pr @ master (aaaaaaaaaaaa)\n");
        assert_eq!(tested_with(&peers, &BTreeMap::new()), "### Tested with\n\n- pr @ master (bbbbbbbbbbbb)\n", "no green gate: current sha");
        assert_eq!(tested_with(&[], &green), "");
        let unset = vec![Peer { repo: "aym".into(), sha: Some("cccccccccccccccc".into()), ..Default::default() }];
        assert_eq!(tested_with(&unset, &BTreeMap::new()), "### Tested with\n\n- aym @ default branch (cccccccccccc)\n");
        assert_eq!(describe(&[Peer { repo: "aym".into(), ..Default::default() }]), "aym @ default branch");
        let old: crate::flow::Ctx = serde_json::from_str(r#"{"repo":"aym"}"#).unwrap();
        assert!(old.peers.is_empty() && !old.peers_fixed && old.peers_green.is_empty(), "old records load as single-repo");
        let raw = serde_json::to_string(&crate::flow::Ctx::default()).unwrap();
        assert!(!raw.contains("peers"), "single-repo records don't change: {raw}");
        assert_eq!(serde_json::to_value(&peers[0]).unwrap()["ref"], "master");
    }

    #[test]
    fn stale_peer_worktrees_are_the_ones_no_longer_wanted() {
        let tmp = tempfile::tempdir().unwrap();
        for (repo, key) in [("pr", "K-1"), ("aym", "K-1"), ("pr", "K-2")] {
            std::fs::create_dir_all(worktree(tmp.path(), repo, key)).unwrap();
        }
        assert_eq!(stale_worktrees(tmp.path(), "K-1", &["pr".into()]), vec![worktree(tmp.path(), "aym", "K-1")]);
        assert!(stale_worktrees(tmp.path(), "K-9", &[]).is_empty());
    }

    #[test]
    fn a_missing_project_or_service_is_down() {
        assert_eq!(peer_down("", "echo").unwrap().as_deref(), Some("echo"), "no containers at all");
        assert_eq!(peer_down("[]", "echo").unwrap().as_deref(), Some("echo"));
        let other = "{\"Service\":\"db\",\"State\":\"running\",\"ExitCode\":0}\n";
        assert_eq!(peer_down(other, "echo").unwrap().as_deref(), Some("echo"), "the stack's service is missing");
        let both = "{\"Service\":\"db\",\"State\":\"running\",\"ExitCode\":0}\n{\"Service\":\"echo\",\"State\":\"running\",\"ExitCode\":0}\n";
        assert_eq!(peer_down(both, "echo").unwrap(), None);
        let failed = "{\"Service\":\"db\",\"State\":\"exited\",\"ExitCode\":3}\n{\"Service\":\"echo\",\"State\":\"running\",\"ExitCode\":0}\n";
        assert_eq!(peer_down(failed, "echo").unwrap().as_deref(), Some("db"), "a failed service is named first");
    }

    #[test]
    fn the_stacks_own_service_is_up_only_while_running() {
        let row = |svc: &str, state: &str, code: i64| format!("{{\"Service\":\"{svc}\",\"State\":\"{state}\",\"ExitCode\":{code}}}\n");
        for (state, code) in [("created", 0), ("paused", 0), ("exited", 0), ("exited", 1), ("restarting", 0), ("dead", 0), ("removing", 0)] {
            let ps = row("init", "exited", 0) + &row("echo", state, code);
            assert_eq!(peer_down(&ps, "echo").unwrap().as_deref(), Some("echo"), "{state} {code}");
        }
        let ps = row("init", "exited", 0) + &row("echo", "running", 0);
        assert_eq!(peer_down(&ps, "echo").unwrap(), None, "a one-shot that exited 0 beside a running service is fine");
        let ps = row("echo", "running", 0) + &row("echo", "exited", 0);
        assert_eq!(peer_down(&ps, "echo").unwrap().as_deref(), Some("echo"), "every replica of the service runs");
        for state in ["created", "paused"] {
            assert_eq!(peer_down(&(row("db", state, 0) + &row("echo", "running", 0)), "echo").unwrap(), None,
                "other services keep today's rule: {state}");
        }
    }

    /// The first entry `is_down` names (the rule for services other than the stack's own).
    fn down_service(ps: &str) -> Result<Option<String>> {
        Ok(ps_items(ps)?.iter().find(|v| is_down(v)).map(|v| v["Service"].as_str().unwrap_or_default().to_string()))
    }

    #[test]
    fn a_restarting_or_failed_service_is_down() {
        let nd = "{\"Service\":\"app\",\"State\":\"running\",\"ExitCode\":0}\n{\"Service\":\"init\",\"State\":\"exited\",\"ExitCode\":0}\n";
        assert_eq!(down_service(nd).unwrap(), None, "a one-shot that exited 0 is fine");
        assert_eq!(down_service("{\"Service\":\"w\",\"State\":\"restarting\",\"ExitCode\":1}\n").unwrap().as_deref(), Some("w"));
        assert_eq!(down_service("[{\"Service\":\"w\",\"State\":\"exited\",\"ExitCode\":137}]").unwrap().as_deref(), Some("w"), "array form");
        assert_eq!(down_service("").unwrap(), None);
        assert!(down_service("garbage").is_err());
        assert_eq!(down_service("{\"Service\":\"w\",\"State\":\"exited\"}").unwrap().as_deref(), Some("w"), "no exit code: down");
        assert_eq!(down_service("{\"Service\":\"w\",\"State\":\"exited\",\"ExitCode\":\"x\"}").unwrap().as_deref(), Some("w"));
        assert_eq!(down_service("{\"Service\":\"w\",\"State\":\"dead\",\"ExitCode\":0}").unwrap().as_deref(), Some("w"));
        assert_eq!(worktree(Path::new("/r"), "pr", "K-1"), PathBuf::from("/r/data/worktrees/peers/pr/K-1"));
    }
}
