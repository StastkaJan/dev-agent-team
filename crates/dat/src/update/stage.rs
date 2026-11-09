//! Staged image builds from the asset root (spec §9.3 "Where image contexts come from", §9.4
//! step 2): every build goes to a `:staging-…` tag, recorded first, and no live or retained tag
//! moves until `promote`.

use std::path::Path;

use anyhow::{bail, Context as _, Result};

use crate::update::layout::Install;
use crate::update::sys::Docker;
use crate::update::version::Release;
use crate::worker::setup::{context_for, Context};
use crate::worker::status::SETUP_IMAGES;

/// Every setup image's context from `install`'s asset root, in `SETUP_IMAGES` order. An image
/// without a context (no dat-proxy or dat-mcp beside dat) is an error: a release tarball carries everything.
pub fn contexts(install: &Install) -> Result<Vec<Context>> {
    let root = install.asset_root();
    SETUP_IMAGES.iter().map(|image| context_for(&root, image, &install.prebuilt_bin(image))).collect()
}

/// The images whose `tag_of(image)` doesn't carry its context's label.
pub fn mismatched(d: &dyn Docker, ctxs: &[Context], tag_of: impl Fn(&str) -> String) -> Result<Vec<String>> {
    let mut out = vec![];
    for c in ctxs {
        if d.label(&tag_of(&c.image))?.as_deref() != Some(c.digest.as_str()) {
            out.push(c.image.clone());
        }
    }
    Ok(out)
}

/// Builds `which` (all when `None`) as `<image>:staging-<suffix>`; calls `record(tag)` before each
/// build starts, so a crash leaves the tag on record. An image in `which` without a context is an error
/// (before any build). Returns the staged tags.
pub async fn stage(d: &dyn Docker, root: &Path, ctxs: &[Context], suffix: &str, which: Option<&[String]>,
    record: &mut (dyn FnMut(&str) -> Result<()> + Send), emit: &(dyn Fn(&str) + Send + Sync)) -> Result<Vec<String>> {
    if let Some(w) = which.and_then(|w| w.iter().find(|i| !ctxs.iter().any(|c| c.image == **i))) {
        bail!("{w} has no build context in this tree");
    }
    let mut staged = vec![];
    for c in ctxs.iter().filter(|c| which.is_none_or(|w| w.contains(&c.image))) {
        let tag = format!("{}:staging-{suffix}", c.image);
        record(&tag)?;
        d.build(root, &c.image, &tag, &c.digest, &c.tar, emit).await.with_context(|| format!("building {}", c.image))?;
        staged.push(tag);
    }
    Ok(staged)
}

/// The repository of a `<image>:<tag>` reference.
fn image_of(tag: &str) -> &str {
    tag.rsplit_once(':').map_or(tag, |(i, _)| i)
}

/// Install: each staged image tagged `:dat-<v>` (when `v` is given), then each live tag pointed at
/// it. An image that wasn't staged keeps its `:dat-<v>` tag, or, without `v`, its live tag (it
/// already matched). Idempotent.
pub fn promote(d: &dyn Docker, staged: &[String], v: Option<&Release>) -> Result<()> {
    // Two passes: a failure while retaining leaves every live tag where it was.
    let Some(v) = v else {
        for s in staged {
            d.tag(s, image_of(s))?;
        }
        return Ok(());
    };
    for s in staged {
        d.tag(s, &format!("{}:{}", image_of(s), v.image_tag()))?;
    }
    for s in staged {
        let image = image_of(s);
        d.tag(&format!("{image}:{}", v.image_tag()), image)?;
    }
    Ok(())
}

/// Every live tag pointed at `<image>:dat-<v>` (a rollback or a re-run apply). Idempotent.
pub fn live_from(d: &dyn Docker, v: &Release) -> Result<()> {
    for image in SETUP_IMAGES {
        let kept = format!("{image}:{}", v.image_tag());
        if d.id(&kept)?.is_none() {
            bail!("{kept} is missing: {image} needs a manual repair (`dat worker setup` or a fresh `setup --local`)");
        }
    }
    for image in SETUP_IMAGES {
        d.tag(&format!("{image}:{}", v.image_tag()), image)?;
    }
    Ok(())
}

/// Removes `tags` (only these: never a tag someone else created).
pub fn drop_tags(d: &dyn Docker, tags: &[String]) {
    for t in tags {
        if let Err(e) = d.untag(t) {
            eprintln!("note: couldn't remove {t}: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::layout::Install;
    use crate::update::testing::FakeDocker;

    struct Fx {
        dir: tempfile::TempDir,
        install: Install,
    }

    impl Fx {
        fn root(&self) -> &Path {
            self.dir.path()
        }
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let dst = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_dir(&e.path(), &dst);
            } else {
                std::fs::copy(e.path(), &dst).unwrap();
            }
        }
    }

    fn fixture() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("assets");
        copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images"), &assets.join("images"));
        std::fs::create_dir_all(assets.join("target/release")).unwrap();
        std::fs::write(assets.join("target/release/dat-proxy"), b"proxy").unwrap();
        std::fs::write(assets.join("target/release/dat-mcp"), b"mcp").unwrap();
        Fx { install: Install::Checkout { asset_root: assets }, dir }
    }

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    #[tokio::test]
    async fn staged_builds_never_touch_a_live_or_retained_tag_until_promoted() {
        let (fx, d) = (fixture(), FakeDocker::new());
        let live_box = d.put("dat/box", "old");
        let kept = d.put("dat/box:dat-0.1.0", "old");
        let ctxs = contexts(&fx.install).unwrap();
        let mut recorded = vec![];
        let staged = stage(&d, fx.root(), &ctxs, "a1", None, &mut |t| { recorded.push(t.to_string()); Ok(()) }, &|_| {}).await.unwrap();
        assert_eq!(staged.len(), SETUP_IMAGES.len());
        assert_eq!(recorded, staged, "each tag recorded before its build");
        assert_eq!(d.id("dat/box").unwrap(), Some(live_box.clone()), "live untouched");
        assert_eq!(d.id("dat/box:dat-0.1.0").unwrap(), Some(kept), "retained untouched");
        promote(&d, &staged, Some(&v("0.2.0"))).unwrap();
        let new = d.id("dat/box:staging-a1").unwrap();
        assert_eq!(d.id("dat/box").unwrap(), new);
        assert_eq!(d.id("dat/box:dat-0.2.0").unwrap(), new);
        assert_eq!(d.label("dat/box").unwrap().as_deref(), Some(ctxs[0].digest.as_str()));
        promote(&d, &staged, Some(&v("0.2.0"))).unwrap(); // idempotent
        assert_eq!(d.id("dat/box").unwrap(), new);
        assert_eq!(d.id("dat/box:dat-0.2.0").unwrap(), new);
        live_from(&d, &v("0.1.0")).unwrap_err(); // only dat/box has a 0.1.0 tag
        for i in SETUP_IMAGES {
            d.put(&format!("{i}:dat-0.1.0"), "old");
        }
        let old_box = d.id("dat/box:dat-0.1.0").unwrap();
        let before = d.tags.lock().unwrap().len();
        live_from(&d, &v("0.1.0")).unwrap();
        assert_eq!(d.id("dat/box").unwrap(), old_box, "a rollback only retags");
        assert_eq!(d.tags.lock().unwrap().len(), before, "no new image, no new tag");
    }

    #[tokio::test]
    async fn a_failure_while_retaining_moves_no_live_tag() {
        let (fx, d) = (fixture(), FakeDocker::new());
        let ctxs = contexts(&fx.install).unwrap();
        let live: Vec<_> = SETUP_IMAGES.iter().map(|i| d.put(i, "old")).collect();
        let staged = stage(&d, fx.root(), &ctxs, "a3", None, &mut |_| Ok(()), &|_| {}).await.unwrap();
        d.untag(&staged[2]).unwrap();
        promote(&d, &staged, Some(&v("0.2.0"))).unwrap_err();
        for (i, id) in SETUP_IMAGES.iter().zip(live) {
            assert_eq!(d.id(i).unwrap(), Some(id), "{i} stays");
        }
    }

    #[tokio::test]
    async fn only_mismatched_images_are_staged_and_a_failure_names_its_image() {
        let (fx, d) = (fixture(), FakeDocker::new());
        let ctxs = contexts(&fx.install).unwrap();
        for c in &ctxs {
            d.put(&c.image, &c.digest);
        }
        d.put("dat/egress", "stale");
        let which = mismatched(&d, &ctxs, |i| i.to_string()).unwrap();
        assert_eq!(which, ["dat/egress"]);
        d.fail_next("dat/egress", &["E: Unable to locate package"]);
        let seen = std::sync::Mutex::new(vec![]);
        let e = stage(&d, fx.root(), &ctxs, "a2", Some(&which), &mut |_| Ok(()), &|l| seen.lock().unwrap().push(l.to_string())).await.unwrap_err();
        assert!(format!("{e:#}").contains("dat/egress"), "{e:#}");
        assert_eq!(*seen.lock().unwrap(), ["E: Unable to locate package"], "the build's output went to emit");
        assert_eq!(*d.calls.lock().unwrap(), ["build dat/egress:staging-a2"], "an attempted build is recorded even when it fails");
        // An image `which` names that has no context is an error, not a silent skip.
        let which = ["dat/egress".to_string(), "dat/nope".to_string()];
        let e = stage(&d, fx.root(), &ctxs, "a4", Some(&which), &mut |_| Ok(()), &|_| {}).await.unwrap_err();
        assert!(format!("{e:#}").contains("dat/nope"), "{e:#}");
        assert_eq!(d.calls.lock().unwrap().len(), 1, "nothing built");
    }

    #[test]
    fn a_missing_proxy_binary_is_an_error_and_drop_removes_only_what_it_is_given() {
        let fx = fixture();
        std::fs::remove_file(fx.install.proxy_bin()).unwrap();
        assert!(contexts(&fx.install).is_err());
        let d = FakeDocker::new();
        d.put("dat/box:staging-a1", "x");
        d.put("dat/box:staging-other", "x");
        drop_tags(&d, &["dat/box:staging-a1".into()]);
        assert_eq!(d.id("dat/box:staging-a1").unwrap(), None);
        assert!(d.id("dat/box:staging-other").unwrap().is_some());
    }
}
