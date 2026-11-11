//! Whether a worker's images are the ones this laptop's `dat worker setup` builds: each image's
//! `dat.setup` label is the digest of this laptop's build context (`setup::context_for`). A
//! worker with an image a run needs out of date (missing, unlabelled, or another digest) takes
//! no run: placement and each agent job on it wait (`WAITING_HOST`) until setup rebuilds it.
//!
//! Only images this laptop can make a context for are judged: a laptop without `images/` (or
//! without any dat-proxy digest, or a worker of another arch for dat/proxy) can't tell, and
//! setup couldn't build them either. A worker whose Docker didn't answer, or whose labels
//! couldn't be read, is "unknown", never "stale". The last verdict per worker (setup's whole
//! list) is kept in `data/workers/<name>/images.json`, which `dat hosts` reads.

use super::status::{Capacity, Check, SETUP_IMAGES};
use crate::profile::Profile;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Setup's images built from this laptop's binaries: judged only on this laptop's arch.
pub const PREBUILT: &[&str] = &["dat/proxy", "dat/mcp"];

/// What this laptop makes of a worker's images.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Fresh,
    /// Setup's images (in its order) not built from this laptop's contexts.
    Stale(Vec<String>),
    /// Couldn't tell: why (its Docker didn't answer, its labels couldn't be read).
    Unknown(String),
}

fn prebuilt_record(root: &Path, name: &str, image: &str) -> PathBuf {
    root.join("data/workers").join(name).join(format!("{}.digest", image.replace('/', "-")))
}

/// The context digest setup and serve judge worker `name`'s prebuilt `image` by: the root's
/// own binary when there is one, else the digest setup last built that worker's from (it may
/// run another dat binary than serve does), else `setup::prebuilt_binary` (glibc-checked).
pub fn prebuilt_digest(root: &Path, name: &str, image: &str) -> Option<String> {
    let ctx = |bin: &Path| super::setup::context_for(root, image, bin).ok().map(|c| c.digest);
    let own = match image {
        "dat/mcp" => root.join("images/mcp/dat-mcp"),
        _ => root.join("images/proxy/dat-proxy"),
    };
    if own.is_file() {
        return ctx(&own);
    }
    let kept = std::fs::read_to_string(prebuilt_record(root, name, image)).ok().map(|s| s.trim().to_string())
        .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    kept.or_else(|| ctx(&super::setup::prebuilt_binary(root, image).ok()?))
}

/// Setup built (or found up to date) worker `name`'s prebuilt `image` from context `digest`:
/// serve judges that worker by it.
pub fn record_prebuilt_digest(root: &Path, name: &str, image: &str, digest: &str) {
    let path = prebuilt_record(root, name, image);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, digest));
    }
}

/// The `dat.setup` digest of each of setup's images this laptop can build a context for
/// worker `name`.
pub fn expected(root: &Path, name: &str) -> BTreeMap<String, String> {
    SETUP_IMAGES.iter().filter_map(|image| {
        let digest = match *image {
            i if PREBUILT.contains(&i) => prebuilt_digest(root, name, i)?,
            _ => super::setup::context_for(root, image, Path::new("")).ok()?.digest,
        };
        Some((image.to_string(), digest))
    }).collect()
}

/// The verdict on a worker's status answer, over setup's whole list. The prebuilt images are
/// judged only on this laptop's arch: setup builds them from this laptop's binaries.
pub fn verdict(expected: &BTreeMap<String, String>, cap: &Capacity) -> Verdict {
    if cap.docker.is_none() {
        return Verdict::Unknown("its Docker isn't answering".into());
    }
    let judged: Vec<(&str, &String)> = SETUP_IMAGES.iter()
        .filter(|i| !PREBUILT.contains(i) || cap.arch == std::env::consts::ARCH)
        .filter_map(|i| Some((*i, expected.get(*i)?))).collect();
    for (image, _) in &judged {
        let row = cap.checks.iter().find(|c| c.name.strip_prefix("Image ") == Some(image));
        if row.is_some_and(|r| r.detail.contains("timed out")) {
            return Verdict::Unknown("`docker images` timed out there".into());
        }
        // Present, yet no label at all (not even ""): its `docker image inspect` failed.
        if row.is_some_and(|r| r.ok) && !cap.images.contains_key(*image) {
            return Verdict::Unknown("its image labels couldn't be read (`docker image inspect` failed)".into());
        }
    }
    let stale: Vec<String> = judged.iter().filter(|(i, want)| cap.images.get(*i) != Some(*want)).map(|(i, _)| i.to_string()).collect();
    if stale.is_empty() { Verdict::Fresh } else { Verdict::Stale(stale) }
}

/// The images a run needs on a worker: dat/agent-base (workflow packages' roles run in it),
/// its agents' images (config/agents.yaml), dat/proxy, dat/box and dat/egress for a
/// repository with `stack:`, and dat/mcp when a role or the repository has `mcp:` entries
/// (live MCP calls; prefetch runs on the laptop). With no repository given, any repository
/// of the profile counts.
pub fn needed(root: &Path, p: &Profile, repo: Option<&str>) -> BTreeSet<String> {
    let agents = crate::config::load_agents(root).ok();
    let mut out: BTreeSet<String> = agents.as_ref()
        .map(|a| a.values().map(|a| a.image.clone()).collect())
        .unwrap_or_else(|| ["dat/agent-base".to_string()].into());
    out.insert("dat/agent-base".into());
    out.insert("dat/proxy".into());
    let live = agents.as_ref().is_some_and(|a| a.values().any(|a| !a.mcp.is_empty()))
        || match repo {
            Some(r) => p.repos.get(r).is_some_and(|r| !r.mcp.is_empty()),
            None => p.repos.values().any(|r| !r.mcp.is_empty()),
        };
    if live {
        out.insert("dat/mcp".into());
    }
    let stack = match repo {
        Some(r) => p.repos.get(r).is_some_and(|r| r.stack.is_some()),
        None => p.repos.values().any(|r| r.stack.is_some()),
    };
    if stack {
        out.extend([crate::stack::BOX_IMAGE.to_string(), crate::stack::EGRESS_IMAGE.to_string()]);
    }
    out
}

/// The `stale` images among `needed`.
pub fn only(stale: &[String], needed: &BTreeSet<String>) -> Vec<String> {
    stale.iter().filter(|i| needed.contains(*i)).cloned().collect()
}

/// Why worker `name` takes no run: the `HostUnavailable` reason, the hosts list's title.
/// dat/proxy and dat/mcp name their cause: they are built from this laptop's binaries. A
/// `paired` worker's fix is its owner's, there.
pub fn why_for(name: &str, stale: &[String], paired: bool) -> String {
    let list: Vec<String> = stale.iter().map(|i| match i.as_str() {
        "dat/proxy" => "dat/proxy: this laptop's dat-proxy changed".to_string(),
        "dat/mcp" => "dat/mcp: this laptop's dat-mcp changed".to_string(),
        _ => i.clone(),
    }).collect();
    let fix = if paired { "its owner runs `dat worker setup --local` there".to_string() } else { format!("run `dat worker setup {name}`") };
    format!("images out of date on {name} ({}) — {fix}", list.join(", "))
}

/// Why worker `name` takes no run when its images couldn't be judged.
pub fn unknown_why(name: &str, cause: &str) -> String {
    format!("couldn't check the images on {name}: {cause}")
}

/// The worker's `Image …` rows for `stale` images it has say `stale` instead of `present`.
/// A `paired` worker's owner rebuilds them there (`dat worker setup --local`).
pub fn mark(cap: &mut Capacity, name: &str, stale: &[String], paired: bool) {
    let fix = if paired { "its owner's `dat worker setup --local` there rebuilds it".to_string() } else { format!("`dat worker setup {name}` rebuilds it") };
    for c in cap.checks.iter_mut() {
        let Some(image) = c.name.strip_prefix("Image ") else { continue };
        if c.ok && stale.iter().any(|s| s == image) {
            *c = Check::fail(&c.name, format!("stale: not built from this laptop's images/ (its dat.setup label differs); {fix}"));
        }
    }
}

/// The verdict on `cap` from this laptop (`root`), over setup's whole list: stale rows marked,
/// and a known verdict kept for `dat hosts`.
pub fn judge(root: &Path, name: &str, cap: &mut Capacity, paired: bool) -> Verdict {
    let v = verdict(&expected(root, name), cap);
    match &v {
        Verdict::Fresh => save(root, name, &[]),
        Verdict::Stale(st) => {
            mark(cap, name, st, paired);
            save(root, name, st);
        }
        Verdict::Unknown(_) => {}
    }
    v
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    checked_at: i64,
    stale: Vec<String>,
}

fn record_path(root: &Path, name: &str) -> PathBuf {
    root.join("data/workers").join(name).join("images.json")
}

/// Keeps the latest verdict on worker `name`'s images. Best effort: a laptop that can't write
/// it shows an older verdict in `dat hosts`, and the run itself checks again anyway.
pub fn save(root: &Path, name: &str, stale: &[String]) {
    let path = record_path(root, name);
    let Some(dir) = path.parent() else { return };
    let rec = Record { checked_at: crate::db::now(), stale: stale.to_vec() };
    let tmp = dir.join(format!("images.json.{}", std::process::id()));
    let ok = std::fs::create_dir_all(dir).is_ok()
        && serde_json::to_vec(&rec).ok().is_some_and(|b| std::fs::write(&tmp, b).is_ok())
        && std::fs::rename(&tmp, &path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The reason worker `name` takes no run that needs `needed`, from the latest verdict kept;
/// `None` when those images were up to date or never checked. A `paired` worker's fix is its owner's.
pub fn load(root: &Path, name: &str, needed: &BTreeSet<String>, paired: bool) -> Option<String> {
    let rec: Record = serde_json::from_slice(&std::fs::read(record_path(root, name)).ok()?).ok()?;
    let st = only(&rec.stale, needed);
    (!st.is_empty()).then(|| why_for(name, &st, paired))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::laptop_with_images;

    fn all() -> BTreeSet<String> {
        SETUP_IMAGES.iter().map(|s| s.to_string()).collect()
    }

    /// A status answer from a worker of this arch with Docker, whose images have `labels`.
    fn cap(labels: &BTreeMap<String, String>) -> Capacity {
        Capacity { docker: Some("28.0.0".into()), arch: std::env::consts::ARCH.into(), images: labels.clone(),
            checks: SETUP_IMAGES.iter().map(|i| if labels.contains_key(*i) { Check::ok(&format!("Image {i}"), "present") }
                else { Check::fail(&format!("Image {i}"), "missing: run `dat worker setup <name>` on the laptop") }).collect(),
            ..Default::default() }
    }

    #[test]
    fn an_image_is_stale_unless_its_label_is_this_laptops_context() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(expected(tmp.path(), "w").is_empty(), "no images/: nothing can be judged");
        laptop_with_images(tmp.path());
        let want = expected(tmp.path(), "w");
        assert_eq!(want.keys().cloned().collect::<BTreeSet<_>>(), all());
        let mut labels = want.clone();
        assert_eq!(verdict(&want, &cap(&labels)), Verdict::Fresh);
        labels.insert("dat/agent-base".into(), "0123456789abcdef".into());
        labels.insert("dat/box".into(), String::new());
        labels.remove("dat/proxy");
        let st = |c: &Capacity| match verdict(&want, c) { Verdict::Stale(s) => s, v => panic!("{v:?}") };
        assert_eq!(st(&cap(&labels)), ["dat/box", "dat/proxy", "dat/agent-base"], "setup's order");
        assert_eq!(st(&Capacity { arch: "riscv64".into(), ..cap(&labels) }), ["dat/box", "dat/agent-base"], "dat/proxy: this arch only");
        let mut some = want.clone();
        some.remove("dat/agent-playwright");
        labels.remove("dat/agent-playwright");
        assert!(match verdict(&some, &cap(&labels)) { Verdict::Stale(s) => !s.contains(&"dat/agent-playwright".to_string()), _ => false },
            "what the laptop can't build isn't judged");
    }

    #[test]
    fn a_worker_whose_docker_or_labels_dont_answer_is_unknown_not_stale() {
        let tmp = tempfile::tempdir().unwrap();
        laptop_with_images(tmp.path());
        let want = expected(tmp.path(), "w");
        let unknown = |c: &Capacity| matches!(verdict(&want, c), Verdict::Unknown(_));
        assert!(unknown(&Capacity { docker: None, ..cap(&want) }), "Docker down or slow");
        let mut late = cap(&BTreeMap::new());
        late.checks[0] = Check::fail("Image dat/box", "`docker images` timed out, so it couldn't be checked");
        assert!(unknown(&late));
        // Present, but its inspect failed: no label entry at all.
        let mut no_inspect = cap(&want);
        no_inspect.images.clear();
        assert!(unknown(&no_inspect));
        assert_eq!(unknown_why("tower", "its Docker isn't answering"), "couldn't check the images on tower: its Docker isn't answering");
    }

    #[test]
    fn a_run_needs_its_agents_images_the_proxy_and_a_stack_repos_box() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n",
            "calc: {vcs: local}\nshop: {vcs: local, stack: {dockerfile: Dockerfile}}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let set = |r: Option<&str>| needed(tmp.path(), &p, r).into_iter().collect::<Vec<_>>();
        assert_eq!(set(Some("calc")), ["dat/agent-base", "dat/proxy"], "no agents.yaml: dat/agent-base");
        assert_eq!(set(Some("shop")), ["dat/agent-base", "dat/box", "dat/egress", "dat/proxy"]);
        assert_eq!(set(None), ["dat/agent-base", "dat/box", "dat/egress", "dat/proxy"], "any repository");
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(tmp.path().join("config/agents.yaml"),
            "defaults: {image: dat/agent-base, model: sonnet}\nagents:\n  lead: {}\n  ui: {image: dat/agent-playwright}\n").unwrap();
        assert_eq!(set(Some("calc")), ["dat/agent-base", "dat/agent-playwright", "dat/proxy"]);
        // Workflow packages' roles run in dat/agent-base whatever agents.yaml names.
        std::fs::write(tmp.path().join("config/agents.yaml"),
            "defaults: {image: dat/agent-playwright, model: sonnet}\nagents:\n  lead: {}\n").unwrap();
        assert_eq!(set(Some("calc")), ["dat/agent-base", "dat/agent-playwright", "dat/proxy"]);
        assert_eq!(only(&["dat/egress".into(), "dat/agent-base".into()], &needed(tmp.path(), &p, Some("calc"))), ["dat/agent-base"]);
    }

    #[test]
    fn dat_mcp_is_needed_only_where_live_calls_can_happen() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n", "a: {vcs: local, source: /x, base: master}\nb: {vcs: local, source: /x, base: master, mcp: ['loki:*']}\n");
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(tmp.path().join("config/agents.yaml"), "agents:\n  lead: {model: sonnet, prefetch: snap}\n").unwrap();
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        assert!(!needed(tmp.path(), &p, Some("a")).contains("dat/mcp"), "prefetch runs on the laptop");
        assert!(needed(tmp.path(), &p, Some("b")).contains("dat/mcp"));
        assert!(needed(tmp.path(), &p, None).contains("dat/mcp"), "before the repo is known: any repository's");
        std::fs::write(tmp.path().join("config/agents.yaml"), "agents:\n  lead: {model: sonnet, mcp: ['loki:q']}\n").unwrap();
        assert!(needed(tmp.path(), &p, Some("a")).contains("dat/mcp"));
    }

    #[test]
    fn dat_mcp_is_judged_like_dat_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        crate::worker::testing::laptop_with_images(tmp.path());
        let want = expected(tmp.path(), "w");
        assert!(want.contains_key("dat/mcp"), "{want:?}");
        let mut cap = Capacity { docker: Some("28.0".into()), arch: "riscv64".into(), ..Default::default() };
        cap.images = want.iter().filter(|(i, _)| *i != "dat/mcp" && *i != "dat/proxy").map(|(i, d)| (i.clone(), d.clone())).collect();
        assert_eq!(verdict(&want, &cap), Verdict::Fresh, "another arch: neither prebuilt image is judged");
        cap.arch = std::env::consts::ARCH.into();
        let Verdict::Stale(s) = verdict(&want, &cap) else { panic!() };
        assert!(s.contains(&"dat/mcp".to_string()));
    }

    #[test]
    fn the_reason_names_the_images_and_the_fix() {
        assert!(why_for("desk", &["dat/agent-base".into()], true).contains("its owner runs `dat worker setup --local` there"));
        assert_eq!(why_for("tower", &["dat/agent-base".into()], false), "images out of date on tower (dat/agent-base) — run `dat worker setup tower`");
        assert_eq!(why_for("t", &["dat/box".into(), "dat/proxy".into()], false),
            "images out of date on t (dat/box, dat/proxy: this laptop's dat-proxy changed) — run `dat worker setup t`");
        assert_eq!(why_for("t", &["dat/mcp".into()], false), "images out of date on t (dat/mcp: this laptop's dat-mcp changed) — run `dat worker setup t`");
    }

    #[test]
    fn setup_and_serve_judge_dat_proxy_by_the_same_digest() {
        let tmp = tempfile::tempdir().unwrap();
        laptop_with_images(tmp.path());
        let own = prebuilt_digest(tmp.path(), "tower", "dat/proxy").unwrap();
        let bin = tmp.path().join("images/proxy/dat-proxy");
        assert_eq!(own, super::super::setup::context_for(tmp.path(), "dat/proxy", &bin).unwrap().digest);
        record_prebuilt_digest(tmp.path(), "tower", "dat/proxy", "0123456789abcdef");
        assert_eq!(prebuilt_digest(tmp.path(), "tower", "dat/proxy"), Some(own), "the root's own dat-proxy comes first");
        std::fs::remove_file(&bin).unwrap();
        assert_eq!(prebuilt_digest(tmp.path(), "tower", "dat/proxy").as_deref(), Some("0123456789abcdef"), "then what setup built that worker's from");
        // Each worker keeps its own: another setup (another dat binary) doesn't overwrite it.
        record_prebuilt_digest(tmp.path(), "desk", "dat/proxy", "fedcba9876543210");
        assert_eq!(prebuilt_digest(tmp.path(), "tower", "dat/proxy").as_deref(), Some("0123456789abcdef"));
        assert_eq!(prebuilt_digest(tmp.path(), "desk", "dat/proxy").as_deref(), Some("fedcba9876543210"));
        assert!(tmp.path().join("data/workers/tower/dat-proxy.digest").is_file());
        // dat/mcp keeps its own record beside it.
        std::fs::remove_file(tmp.path().join("images/mcp/dat-mcp")).unwrap();
        record_prebuilt_digest(tmp.path(), "tower", "dat/mcp", "00112233445566ff");
        assert_eq!(prebuilt_digest(tmp.path(), "tower", "dat/mcp").as_deref(), Some("00112233445566ff"));
        assert_eq!(prebuilt_digest(tmp.path(), "tower", "dat/proxy").as_deref(), Some("0123456789abcdef"));
        assert!(tmp.path().join("data/workers/tower/dat-mcp.digest").is_file());
    }

    #[test]
    fn a_stale_image_row_says_stale() {
        let mut cap = Capacity { checks: vec![Check::ok("Image dat/agent-base", "present"), Check::ok("Image dat/box", "present"),
            Check::fail("Image dat/egress", "missing: run `dat worker setup <name>` on the laptop"), Check::ok("Docker", "29")],
            ..Default::default() };
        mark(&mut cap, "tower", &["dat/agent-base".into(), "dat/egress".into()], false);
        assert!(!cap.checks[0].ok && cap.checks[0].detail.starts_with("stale: ") && cap.checks[0].detail.contains("`dat worker setup tower`"));
        assert_eq!(cap.checks[1], Check::ok("Image dat/box", "present"));
        assert!(cap.checks[2].detail.starts_with("missing"), "a missing image stays missing");
        assert!(cap.checks[3].ok);
    }

    #[test]
    fn the_latest_verdict_is_kept_per_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let base: BTreeSet<String> = ["dat/agent-base".to_string(), "dat/proxy".to_string()].into();
        assert_eq!(load(tmp.path(), "tower", &all(), false), None, "never checked");
        save(tmp.path(), "tower", &["dat/agent-base".into(), "dat/egress".into()]);
        assert_eq!(load(tmp.path(), "tower", &base, false).as_deref(), Some("images out of date on tower (dat/agent-base) — run `dat worker setup tower`"));
        assert!(load(tmp.path(), "tower", &base, true).is_some_and(|w| w.contains("setup --local") && !w.contains("setup tower")));
        assert_eq!(load(tmp.path(), "tower", &["dat/proxy".to_string()].into(), false), None, "only what the run needs");
        assert_eq!(load(tmp.path(), "desk", &all(), false), None);
        save(tmp.path(), "tower", &[]);
        assert_eq!(load(tmp.path(), "tower", &all(), false), None, "rebuilt");
        assert_eq!(std::fs::read_dir(tmp.path().join("data/workers/tower")).unwrap().count(), 1, "no temp file is left");
    }
}
