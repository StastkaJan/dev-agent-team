//! The hello's two compatibility checks (spec §4.2 step 4, §9.2): a laptop fits a release when
//! their protocol ranges overlap (ADR 0017) and every image the laptop names that the release can build has the
//! same context digest. dat/proxy and dat/mcp are judged only when the laptop's arch is the worker's.

use std::collections::BTreeMap;

use crate::update::layout::Install;
use crate::worker::link::Hello;
use crate::worker::proto::Range;
use crate::worker::setup::context_for;
use crate::worker::stale::PREBUILT;
use crate::worker::status::SETUP_IMAGES;

/// One release's side of the checks: its protocol range and its setup-image contexts.
#[derive(Debug, Clone, PartialEq)]
pub struct Side {
    pub proto: Range,
    pub contexts: BTreeMap<String, String>,
}

impl Side {
    /// From an asset root: `setup::context_for` per image, dropping each image without a context
    /// (plan decision 2: an image the worker can't build isn't judged; `stage::contexts` fails as
    /// a whole, so it isn't used here).
    pub fn of(install: &Install, proto: Range) -> Side {
        let root = install.asset_root();
        let contexts = SETUP_IMAGES.iter()
            .filter_map(|image| Some((image.to_string(), context_for(&root, image, &install.prebuilt_bin(image)).ok()?.digest)))
            .collect();
        Side { proto, contexts }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fit {
    /// `judged`: the images both sides named and agreed on, for the live-label check.
    Compatible { judged: Vec<String> },
    Incompatible { why: String },
}

/// Overlapping protocol ranges, and the same digest for every image the hello names that `side` has a context
/// for; the prebuilt dat/proxy and dat/mcp only when `hello.arch == worker_arch` (plan decision 1).
pub fn fit(hello: &Hello, side: &Side, worker_arch: &str) -> Fit {
    if side.proto.agree(hello.range()).is_none() {
        return Fit::Incompatible { why: format!("protocol {}, this worker {}", hello.range(), side.proto) };
    }
    let same_arch = hello.arch.as_deref() == Some(worker_arch);
    let (mut judged, mut differ) = (vec![], vec![]);
    for (image, digest) in &hello.images {
        let Some(ours) = side.contexts.get(image) else { continue };
        if PREBUILT.contains(&image.as_str()) && !same_arch {
            continue;
        }
        if ours == digest {
            judged.push(image.clone());
        } else {
            differ.push(image.as_str());
        }
    }
    if differ.is_empty() {
        Fit::Compatible { judged }
    } else {
        Fit::Incompatible { why: format!("other image contexts: {}", differ.join(", ")) }
    }
}

/// The judged images whose live tag doesn't carry `side`'s label (spec §4.2 `images_missing`); `label` reads a live
/// tag's label (`Docker::label`, or the hello judge's cache of it). An image `side` has no context for isn't judged
/// (decision 2), nor read.
pub fn live_mismatch(label: &mut dyn FnMut(&str) -> anyhow::Result<Option<String>>, side: &Side, judged: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out = vec![];
    for image in judged {
        let Some(want) = side.contexts.get(image) else { continue };
        if label(image)?.as_deref() != Some(want.as_str()) {
            out.push(image.clone());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::sys::Docker as _;
    use crate::update::testing::FakeDocker;

    fn side() -> Side {
        Side { proto: Range::exact(4), contexts: [("dat/agent-base", "aaaa"), ("dat/box", "bbbb"), ("dat/proxy", "pppp")].map(|(i, d)| (i.into(), d.into())).into() }
    }
    fn hello(images: &[(&str, &str)], arch: Option<&str>) -> Hello {
        Hello { proto: 4, release: Some("0.2.0".into()), images: images.iter().map(|(i, d)| (i.to_string(), d.to_string())).collect(), arch: arch.map(String::from), ..Default::default() }
    }

    #[test]
    fn one_differing_context_under_the_same_protocol_is_incompatible() {
        assert!(matches!(fit(&hello(&[("dat/agent-base", "aaaa")], Some("x86_64")), &side(), "x86_64"), Fit::Compatible { .. }));
        assert!(matches!(fit(&hello(&[("dat/agent-base", "zzzz")], Some("x86_64")), &side(), "x86_64"), Fit::Incompatible { why } if why.contains("dat/agent-base")));
        assert!(matches!(fit(&Hello { proto: 5, ..hello(&[], None) }, &side(), "x86_64"), Fit::Incompatible { why } if why.contains("protocol")));
    }

    /// ADR 0017: a release fits a laptop whose protocol range overlaps its own; a laptop from
    /// before ranges sends `proto` only and speaks just that one.
    #[test]
    fn overlapping_protocol_ranges_are_compatible() {
        let ranged = |min, max| Side { proto: Range { min, max }, ..side() };
        let laptop = |min, max| Hello { proto: max, protocol: Some(Range { min, max }), ..hello(&[], None) };
        assert!(matches!(fit(&hello(&[], None), &ranged(3, 4), "x86_64"), Fit::Compatible { .. }), "an old laptop at 4, a release at 3..4");
        assert!(matches!(fit(&laptop(4, 5), &side(), "x86_64"), Fit::Compatible { .. }), "a newer laptop that still speaks 4");
        assert!(matches!(fit(&laptop(5, 6), &ranged(3, 4), "x86_64"), Fit::Incompatible { why } if why == "protocol 5..6, this worker 3..4"));
        assert!(matches!(fit(&hello(&[], None), &ranged(5, 6), "x86_64"), Fit::Incompatible { .. }));
        let info = crate::update::manifest::ReleaseInfo { version: "0.1.0".into(), proto: 6, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true };
        assert_eq!(info.proto_range(), Range::exact(6), "release.json from before ranges");
        assert_eq!(crate::update::manifest::ReleaseInfo { proto_min: Some(5), ..info }.proto_range(), Range { min: 5, max: 6 });
    }

    #[test]
    fn an_image_the_laptop_does_not_name_is_not_judged() {
        let Fit::Compatible { judged } = fit(&hello(&[("dat/box", "bbbb")], Some("x86_64")), &side(), "x86_64") else { panic!() };
        assert_eq!(judged, ["dat/box"]);
    }

    #[test]
    fn dat_proxy_is_judged_only_on_the_same_arch() {
        let h = |arch| hello(&[("dat/proxy", "other")], arch);
        assert!(matches!(fit(&h(Some("x86_64")), &side(), "x86_64"), Fit::Incompatible { .. }));
        assert!(matches!(fit(&h(Some("aarch64")), &side(), "x86_64"), Fit::Compatible { .. }));
        assert!(matches!(fit(&h(None), &side(), "x86_64"), Fit::Compatible { .. }), "an R1 laptop names no arch");
    }

    #[test]
    fn an_image_the_worker_has_no_context_for_is_not_judged() {
        let mut s = side();
        s.contexts.remove("dat/box");
        assert!(matches!(fit(&hello(&[("dat/box", "anything")], Some("x86_64")), &s, "x86_64"), Fit::Compatible { judged } if judged.is_empty()));
    }

    #[test]
    fn every_mismatched_image_is_named() {
        let Fit::Incompatible { why } = fit(&hello(&[("dat/agent-base", "x"), ("dat/box", "y")], Some("x86_64")), &side(), "x86_64") else { panic!() };
        assert!(why.contains("dat/agent-base") && why.contains("dat/box"), "{why}");
    }

    #[test]
    fn live_tags_that_lost_their_label_are_named() {
        let d = FakeDocker::new();
        d.put("dat/agent-base", "aaaa");
        d.put("dat/box", "pruned-and-rebuilt-by-another-user");
        assert_eq!(live_mismatch(&mut |t| d.label(t), &side(), &["dat/agent-base".into(), "dat/box".into()]).unwrap(), ["dat/box"]);
    }

    #[test]
    fn an_image_without_a_context_is_never_read() {
        let d = FakeDocker::new();
        d.put("dat/egress", "whatever-it-was-built-from");
        assert!(live_mismatch(&mut |t| d.label(t), &side(), &["dat/egress".into()]).unwrap().is_empty());
        assert!(live_mismatch(&mut |t| panic!("read {t}"), &side(), &["dat/egress".into()]).unwrap().is_empty());
    }

    #[test]
    fn a_side_drops_only_the_images_without_a_context() {
        let dir = tempfile::tempdir().unwrap();
        let images = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
        for (sub, file) in [("box", "Dockerfile"), ("egress", "Dockerfile"), ("agent-base", "Dockerfile"), ("agent-base", "dat-box")] {
            std::fs::create_dir_all(dir.path().join("images").join(sub)).unwrap();
            std::fs::copy(images.join(sub).join(file), dir.path().join("images").join(sub).join(file)).unwrap();
        }
        // No dat-proxy or dat-mcp binary and no agent-playwright Dockerfile: they are dropped, the rest kept.
        let s = Side::of(&Install::Checkout { asset_root: dir.path().into() }, Range::exact(3));
        assert_eq!(s.proto, Range::exact(3));
        assert_eq!(s.contexts.keys().map(String::as_str).collect::<Vec<_>>(), ["dat/agent-base", "dat/box", "dat/egress"]);
        let want = crate::worker::setup::context_for(dir.path(), "dat/box", std::path::Path::new("")).unwrap().digest;
        assert_eq!(s.contexts["dat/box"], want);
    }
}
