//! Whether a worker's images are the ones this laptop's `dat worker setup` builds: each image's
//! `dat.setup` label is the digest of this laptop's build context (`setup::context_for`). A
//! worker with one out of date (missing, unlabelled, or another digest) takes no run: placement
//! and each agent job on it wait (`WAITING_HOST`) until setup rebuilds it, then go on.
//!
//! Only images this laptop can make a context for are judged: a laptop without `images/` (or
//! without a dat-proxy binary, or a worker of another arch for dat/proxy) can't tell, and setup
//! couldn't build them either. The last verdict per worker is kept in
//! `data/workers/<name>/images.json`, which `dat hosts` (the app's Host options) reads.

use super::status::{Capacity, Check, SETUP_IMAGES};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The `dat.setup` digest of each of setup's images this laptop can build a context for.
pub fn expected(root: &Path) -> BTreeMap<String, String> {
    let proxy = super::setup::proxy_binary(root).ok();
    SETUP_IMAGES.iter().filter_map(|image| {
        let bin = match (*image, &proxy) {
            ("dat/proxy", None) => return None,
            (_, p) => p.clone().unwrap_or_default(),
        };
        let ctx = super::setup::context_for(root, image, &bin).ok()?;
        Some((image.to_string(), ctx.digest))
    }).collect()
}

/// Setup's images, in its order, whose label on a worker of `arch` isn't `expected`'s. dat/proxy
/// is judged only on this laptop's arch: setup builds it from this laptop's binary.
pub fn stale(expected: &BTreeMap<String, String>, arch: &str, labels: &BTreeMap<String, String>) -> Vec<String> {
    SETUP_IMAGES.iter().filter(|i| **i != "dat/proxy" || arch == std::env::consts::ARCH)
        .filter_map(|i| Some((*i, expected.get(*i)?)))
        .filter(|(i, want)| labels.get(*i) != Some(*want))
        .map(|(i, _)| i.to_string()).collect()
}

/// Why worker `name` takes no run: the `HostUnavailable` reason, the hosts list's title.
pub fn why(name: &str, stale: &[String]) -> String {
    format!("images out of date on {name} ({}) — run `dat worker setup {name}`", stale.join(", "))
}

/// The worker's `Image …` rows for `stale` images it has say `stale` instead of `present`.
pub fn mark(cap: &mut Capacity, name: &str, stale: &[String]) {
    for c in cap.checks.iter_mut() {
        let Some(image) = c.name.strip_prefix("Image ") else { continue };
        if c.ok && stale.iter().any(|s| s == image) {
            *c = Check::fail(&c.name, format!("stale: not built from this laptop's images/ (its dat.setup label differs); \
                `dat worker setup {name}` rebuilds it"));
        }
    }
}

/// The verdict on `cap` from this laptop (`root`): stale images, and the check rows marked.
pub fn judge(root: &Path, name: &str, cap: &mut Capacity) -> Vec<String> {
    let st = stale(&expected(root), &cap.arch, &cap.images);
    mark(cap, name, &st);
    st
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

/// The reason worker `name` takes no run, from the latest verdict kept; `None` when its images
/// were up to date or never checked.
pub fn load(root: &Path, name: &str) -> Option<String> {
    let rec: Record = serde_json::from_slice(&std::fs::read(record_path(root, name)).ok()?).ok()?;
    (!rec.stale.is_empty()).then(|| why(name, &rec.stale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::laptop_with_images;

    #[test]
    fn an_image_is_stale_unless_its_label_is_this_laptops_context() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(expected(tmp.path()).is_empty(), "no images/: nothing can be judged");
        laptop_with_images(tmp.path());
        let want = expected(tmp.path());
        assert_eq!(want.keys().map(String::as_str).collect::<Vec<_>>(), {
            let mut all = SETUP_IMAGES.to_vec();
            all.sort();
            all
        });
        let mut labels = want.clone();
        let here = std::env::consts::ARCH;
        assert!(stale(&want, here, &labels).is_empty());
        labels.insert("dat/agent-base".into(), "0123456789abcdef".into());
        labels.insert("dat/box".into(), String::new());
        labels.remove("dat/proxy");
        assert_eq!(stale(&want, here, &labels), ["dat/box", "dat/proxy", "dat/agent-base"], "setup's order");
        assert_eq!(stale(&want, "riscv64", &labels), ["dat/box", "dat/agent-base"], "dat/proxy is judged on this arch only");
        let mut some = want.clone();
        some.remove("dat/agent-playwright");
        labels.remove("dat/agent-playwright");
        assert!(!stale(&some, here, &labels).contains(&"dat/agent-playwright".to_string()), "what the laptop can't build isn't judged");
    }

    #[test]
    fn the_reason_names_the_images_and_the_fix() {
        assert_eq!(why("tower", &["dat/agent-base".into()]), "images out of date on tower (dat/agent-base) — run `dat worker setup tower`");
        assert_eq!(why("t", &["dat/box".into(), "dat/proxy".into()]), "images out of date on t (dat/box, dat/proxy) — run `dat worker setup t`");
    }

    #[test]
    fn a_stale_image_row_says_stale() {
        let mut cap = Capacity { checks: vec![Check::ok("Image dat/agent-base", "present"), Check::ok("Image dat/box", "present"),
            Check::fail("Image dat/egress", "missing: run `dat worker setup <name>` on the laptop"), Check::ok("Docker", "29")],
            ..Default::default() };
        mark(&mut cap, "tower", &["dat/agent-base".into(), "dat/egress".into()]);
        assert!(!cap.checks[0].ok && cap.checks[0].detail.starts_with("stale: ") && cap.checks[0].detail.contains("`dat worker setup tower`"));
        assert_eq!(cap.checks[1], Check::ok("Image dat/box", "present"));
        assert!(cap.checks[2].detail.starts_with("missing"), "a missing image stays missing");
        assert!(cap.checks[3].ok);
    }

    #[test]
    fn the_latest_verdict_is_kept_per_worker() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load(tmp.path(), "tower"), None, "never checked");
        save(tmp.path(), "tower", &["dat/agent-base".into()]);
        assert_eq!(load(tmp.path(), "tower").as_deref(), Some("images out of date on tower (dat/agent-base) — run `dat worker setup tower`"));
        assert_eq!(load(tmp.path(), "desk"), None);
        save(tmp.path(), "tower", &[]);
        assert_eq!(load(tmp.path(), "tower"), None, "rebuilt");
        assert_eq!(std::fs::read_dir(tmp.path().join("data/workers/tower")).unwrap().count(), 1, "no temp file is left");
    }
}
