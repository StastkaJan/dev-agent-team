//! Installing a release into the layout and writing its units (spec §9.3 "Units", step 5).

use std::path::{Component, Path};

use anyhow::{bail, Context, Result};

use super::layout::{is_temporary, sync_dir, Layout};
use super::manifest::{Policy, ReleaseInfo};
use super::sys::{Docker, CONNECTOR_UNIT, DAEMON_UNIT};
use super::version::Release;
use crate::worker::status::SETUP_IMAGES;

/// What a source tree must hold to be a release (decision 5).
const SOURCE_PARTS: [&str; 4] = ["release/policy.json", "images", "target/release/dat-proxy", "target/release/dat-mcp"];

/// Copies the release tree at `asset_root` (an unpacked tarball's `dev-agent-team/`, anywhere)
/// into `releases/.partial-<v>-local/dev-agent-team`, writes `release.json` (decision 4), renames
/// to `releases/<v>`. Reuses an existing `releases/<v>` whose release.json equals `info`; when
/// `asset_root` **is** `l.asset_root(v)` (a re-run from `current/…`) it copies nothing.
pub fn copy_release(l: &Layout, v: &Release, asset_root: &Path, info: &ReleaseInfo) -> Result<()> {
    let dest = l.release(v);
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canon(asset_root) == canon(&l.asset_root(v)) {
        // Its own tree: only a missing or stale release.json is written.
        if l.release_info(v).as_ref() != Some(info) {
            write_release_json(&dest, info)?;
        }
        return Ok(());
    }
    if l.release_info(v).as_ref() == Some(info) {
        return Ok(());
    }
    let replacing = dest.symlink_metadata().is_ok();
    if replacing && l.current().as_ref() == Some(v) {
        bail!("{} is the current release but holds another release.json; remove {} by hand", dest.display(), l.home.display());
    }
    let partial = l.partial(v, "local");
    remove_any(&partial)?;
    std::fs::create_dir_all(&partial).with_context(|| format!("creating {}", partial.display()))?;
    let copied = copy_tree(asset_root, asset_root, &partial.join(tree_name(l, v)))
        .and_then(|()| write_release_json(&partial, info));
    if let Err(e) = copied {
        let _ = remove_any(&partial);
        return Err(e.context(format!("copying the release from {}", asset_root.display())));
    }
    // A differing `releases/<v>` is moved aside in one step, the new one renamed in, and only
    // then is the old one removed: `releases/<v>` is never half there, and a failed removal
    // leaves a `.stale-<v>` that `retain` sweeps.
    let stale = l.stale(v);
    if replacing {
        remove_any(&stale)?;
        std::fs::rename(&dest, &stale).with_context(|| format!("moving {} aside", dest.display()))?;
    }
    std::fs::rename(&partial, &dest).with_context(|| format!("renaming {} to {}", partial.display(), dest.display()))?;
    sync_dir(&l.releases())?;
    if replacing {
        if let Err(e) = remove_any(&stale) {
            eprintln!("warning: {e:#}; it is removed with the next retention");
        }
    }
    Ok(())
}

/// The asset root's name inside `releases/<v>/` (`dev-agent-team`).
fn tree_name(l: &Layout, v: &Release) -> std::ffi::OsString {
    l.asset_root(v).file_name().expect("asset_root ends in the tree's name").to_os_string()
}

/// `release.json` in `release_dir`, atomically.
fn write_release_json(release_dir: &Path, info: &ReleaseInfo) -> Result<()> {
    let (tmp, file) = (release_dir.join(".release.json.tmp"), release_dir.join("release.json"));
    let mut text = serde_json::to_vec_pretty(info)?;
    text.push(b'\n');
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::File::open(&tmp).and_then(|f| f.sync_all()).with_context(|| format!("syncing {}", tmp.display()))?;
    std::fs::rename(&tmp, &file).with_context(|| format!("writing {}", file.display()))?;
    sync_dir(release_dir)
}

/// Removes a file, link or directory at `p`; a missing one is fine.
fn remove_any(p: &Path) -> Result<()> {
    let r = match p.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
    };
    r.with_context(|| format!("removing {}", p.display()))
}

/// Copies directory `from` (inside the tree at `top`) to `to`: files with their modes, directories
/// with their permission bits plus owner rwx (so the layout can always remove them; no setgid or
/// sticky bit), and links whose relative
/// target stays inside the tree; anything else is refused.
fn copy_tree(top: &Path, from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let rel_dir = from.strip_prefix(top).unwrap_or(from);
    let dir_mode = std::fs::metadata(from).with_context(|| format!("reading {}", from.display()))?.permissions().mode();
    std::fs::create_dir(to).with_context(|| format!("creating {}", to.display()))?;
    let mut entries = std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))?
        .collect::<std::io::Result<Vec<_>>>().with_context(|| format!("reading {}", from.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let rel = src.strip_prefix(top).unwrap_or(&src);
        let meta = src.symlink_metadata().with_context(|| format!("reading {}", src.display()))?;
        let kind = meta.file_type();
        if kind.is_dir() {
            copy_tree(top, &src, &dst)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dst).with_context(|| format!("copying {}", rel.display()))?;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(meta.permissions().mode() & 0o7777))
                .with_context(|| format!("setting the mode of {}", rel.display()))?;
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&src).with_context(|| format!("reading {}", rel.display()))?;
            if !stays_inside(rel, &target) {
                bail!("{} links to {}, outside the release tree", rel.display(), target.display());
            }
            std::os::unix::fs::symlink(&target, &dst).with_context(|| format!("linking {}", rel.display()))?;
        } else {
            bail!("{} is not a file, directory or link", rel.display());
        }
    }
    // After the contents, so a read-only directory was writable while it was filled.
    std::fs::set_permissions(to, std::fs::Permissions::from_mode((dir_mode & 0o777) | 0o700))
        .with_context(|| format!("setting the mode of {}", rel_dir.display()))
}

/// Whether a link at `rel` (relative to the tree) with `target` resolves inside the tree. `..` is
/// taken only as a leading prefix: it then resolves from the link's real directory, and every later
/// component is a name in the tree (a link among them obeys this rule too, so by induction it stays
/// inside). A `..` after a name could climb out of a directory link's target, so it is refused.
fn stays_inside(rel: &Path, target: &Path) -> bool {
    let mut depth = rel.components().count().saturating_sub(1);
    let mut named = false;
    for c in target.components() {
        match c {
            Component::Normal(_) => {
                named = true;
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir if !named && depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

/// Pure (round-1 ab-M6): `v`'s `ReleaseInfo` from the tree's `release/policy.json` and this build's proto.
pub fn release_info_for(v: &Release, asset_root: &Path) -> Result<ReleaseInfo> {
    let policy = Policy::read(asset_root)?;
    Ok(ReleaseInfo {
        version: v.as_str(),
        proto: crate::worker::proto::VERSION,
        proto_min: Some(crate::worker::proto::MIN_VERSION),
        auto: policy.auto(v),
        rollback_to_previous: policy.rollback_to_previous(v),
        min_updater: policy.min_updater,
    })
}

/// This binary's release: `version::this()` and `release_info_for` (decision 5); `Ok(None)` for a dev build.
pub fn own_release_info(asset_root: &Path) -> Result<Option<(Release, ReleaseInfo)>> {
    let Some(v) = super::version::this() else { return Ok(None) };
    let info = release_info_for(&v, asset_root)?;
    Ok(Some((v, info)))
}

/// Decision 5's check of a source tree: policy, images, dat-proxy, dat-mcp.
pub fn check_source(asset_root: &Path) -> Result<()> {
    let missing: Vec<&str> = SOURCE_PARTS.iter().copied().filter(|p| !asset_root.join(p).exists()).collect();
    if !missing.is_empty() {
        bail!("{} has no {}: a package install has no updater (spec §9.3): run setup --local from the release tarball",
            asset_root.display(), missing.join(", "));
    }
    Ok(())
}

/// Retention (spec §9.3, "current and previous, exactly"): removes every `releases/<v>` not of a
/// version in `keep`, every temporary tree (`.partial-*`, `.stale-*`) except `in_flight` (the open
/// attempt's, if any), leaves any other name alone, and removes
/// **every** `<image>:dat-<v>` tag whose `v` isn't in `keep`, whether or not its directory still
/// exists (round-2 ab-N4). Used by `setup --local` and by R2c's commit and rollback.
pub fn retain(l: &Layout, d: &dyn Docker, keep: &[&Release], in_flight: Option<&Path>) -> Result<()> {
    let kept = |name: &str| Release::parse(name).is_ok_and(|r| keep.contains(&&r));
    if let Some(current) = l.current() {
        anyhow::ensure!(keep.contains(&&current), "retention would remove the current release {current}");
    }
    match std::fs::read_dir(l.releases()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", l.releases().display())),
        Ok(entries) => {
            for e in entries {
                let e = e.with_context(|| format!("reading {}", l.releases().display()))?;
                let name = e.file_name().to_string_lossy().into_owned();
                let goes = if is_temporary(&name) {
                    in_flight != Some(e.path().as_path())
                } else {
                    Release::parse(&name).is_ok() && !kept(&name)
                };
                if goes {
                    remove_any(&e.path())?;
                }
            }
        }
    }
    for image in SETUP_IMAGES {
        for tag in d.tags(image, "dat-")? {
            let Some(v) = tag.strip_prefix("dat-") else { continue };
            // A `dat-` tag that names no release isn't one of ours.
            if Release::parse(v).is_ok() && !kept(v) {
                d.untag(&format!("{image}:{tag}"))?;
            }
        }
    }
    Ok(())
}

/// The two units for `root`, running `dat` (layout: `l.current_dat()`; checkout: its binary),
/// both with `Environment=DAT_WORKER_HOME=<home>` when `home` is given (decision 1). Every path must be absolute:
/// systemd refuses a relative ExecStart, and this runs before step 4 stops anything.
pub fn units(root: &Path, dat: &Path, home: Option<&Path>) -> Result<Vec<(&'static str, String)>> {
    for p in [Some(root), Some(dat), home].into_iter().flatten() {
        if !p.is_absolute() {
            bail!("{} is not absolute: a systemd unit can't name it", p.display());
        }
    }
    let (dat, root) = (crate::remote_cli::unit_path(dat)?, crate::remote_cli::unit_path(root)?);
    let home = home.map(crate::remote_cli::unit_path).transpose()?;
    Ok(vec![
        (DAEMON_UNIT, crate::worker::setup::systemd_unit(dat, root, home)),
        (CONNECTOR_UNIT, crate::worker::setup::connector_unit(dat, root, home)),
    ])
}

/// The `--root` an ExecStart line names.
pub(crate) fn exec_root(unit: &str) -> Option<&str> {
    let line = unit.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
    let mut it = line.split_whitespace();
    it.find(|t| *t == "--root")?;
    it.next()
}

/// The home an `Environment=DAT_WORKER_HOME=<home>` line of a unit names (decision 1).
pub(crate) fn unit_home(unit: &str) -> Option<&str> {
    unit.lines().find_map(|l| l.strip_prefix("Environment=DAT_WORKER_HOME="))
}

/// How an existing unit that differs is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Differing {
    Keep,
    Replace,
}

/// `Keep` is today's `connector::cli::write_units` exactly (round-1 ab-M5): a differing
/// `dat-worker.service` of the **same** root is kept with a note, any other differing unit is an
/// error. `Replace`: a differing unit of the same root is replaced (noted as `replaced <name>`).
/// Another root's unit is always refused (spec §4.1). Every unit is checked before any is written.
/// Returns the notes and the replaced units' names.
pub fn write_units(dir: &Path, units: &[(&'static str, String)], differing: Differing) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let mut todo = Vec::new();
    for (name, text) in units {
        let file = dir.join(name);
        match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => todo.push((name, text)),
            Err(e) => bail!("can't read {}: {e}; remove it or fix it by hand", file.display()),
            Ok(old) if old == *text => {}
            Ok(old) if *name == DAEMON_UNIT || differing == Differing::Replace => {
                let (theirs, ours) = (exec_root(&old), exec_root(text));
                if theirs.is_none() || theirs != ours {
                    let what = if *name == DAEMON_UNIT { "the daemon" } else { "the connector" };
                    bail!("{} runs {what} for {}, not {}; a Unix user has one worker root, so remove it or edit it by hand",
                        file.display(), theirs.unwrap_or("an unknown root"), ours.unwrap_or("?"));
                }
                if differing == Differing::Replace {
                    notes.push(format!("replaced {name}"));
                    todo.push((name, text));
                } else {
                    notes.push(format!("your {DAEMON_UNIT} differs but names the same root; it is kept"));
                }
            }
            Ok(_) => bail!("{} exists and differs; remove it or edit it by hand", file.display()),
        }
    }
    std::fs::create_dir_all(dir)?;
    for (name, text) in todo {
        let tmp = dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, dir.join(name))?;
    }
    Ok(notes)
}

/// The units that exist and differ from `units` (shown before the `y` prompt): (name, old, new).
pub fn differing_units(dir: &Path, units: &[(&'static str, String)]) -> Result<Vec<(String, String, String)>> {
    let mut out = Vec::new();
    for (name, text) in units {
        let file = dir.join(name);
        match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => bail!("can't read {}: {e}; remove it or fix it by hand", file.display()),
            Ok(old) if old == *text => {}
            Ok(old) => out.push((name.to_string(), old, text.clone())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::testing::FakeDocker;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn v(s: &str) -> Release { Release::parse(s).unwrap() }

    fn info(version: &str) -> ReleaseInfo {
        ReleaseInfo { version: version.into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true }
    }

    /// A source tree as a release tarball unpacks: dat (0755), dat-proxy, dat-mcp, images/, release/policy.json.
    fn source(dir: &Path) -> PathBuf {
        let root = dir.join("dev-agent-team");
        std::fs::create_dir_all(root.join("target/release")).unwrap();
        std::fs::create_dir_all(root.join("images/box")).unwrap();
        std::fs::create_dir_all(root.join("release")).unwrap();
        std::fs::write(root.join("target/release/dat"), "#!dat").unwrap();
        std::fs::set_permissions(root.join("target/release/dat"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.join("target/release/dat-proxy"), "proxy").unwrap();
        std::fs::write(root.join("target/release/dat-mcp"), "mcp").unwrap();
        std::fs::write(root.join("images/box/Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(root.join("release/policy.json"), r#"{"min_updater": "0.1.0"}"#).unwrap();
        root
    }

    #[test]
    fn copy_release_lands_whole_or_not_at_all() {
        let (home, unpacked) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let l = Layout { home: home.path().to_path_buf() };
        let src = source(unpacked.path());
        std::os::unix::fs::symlink("../box/Dockerfile", src.join("images/box/Dockerfile.link")).unwrap();
        std::fs::create_dir_all(src.join("images/other")).unwrap();
        std::os::unix::fs::symlink("../box/Dockerfile", src.join("images/other/Dockerfile")).unwrap();
        let i = info("0.2.0");
        copy_release(&l, &v("0.2.0"), &src, &i).unwrap();
        let dst = l.asset_root(&v("0.2.0"));
        assert_eq!(dst, l.home.join("releases/0.2.0/dev-agent-team"));
        assert_eq!(std::fs::metadata(dst.join("target/release/dat")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_to_string(dst.join("images/box/Dockerfile")).unwrap(), "FROM scratch\n");
        assert_eq!(std::fs::read_link(dst.join("images/other/Dockerfile")).unwrap(), Path::new("../box/Dockerfile"));
        assert_eq!(std::fs::read_link(dst.join("images/box/Dockerfile.link")).unwrap(), Path::new("../box/Dockerfile"));
        assert_eq!(l.release_info(&v("0.2.0")), Some(i.clone()));
        assert!(!l.partial(&v("0.2.0"), "local").exists());
        assert!(src.join("target/release/dat").exists(), "copied, not moved");

        // The same info again: a no-op (the tree isn't touched).
        std::fs::write(dst.join("marker"), "").unwrap();
        copy_release(&l, &v("0.2.0"), &src, &i).unwrap();
        assert!(dst.join("marker").exists());
        // A re-run from `current/…` itself copies nothing.
        copy_release(&l, &v("0.2.0"), &dst, &i).unwrap();
        assert!(dst.join("marker").exists());

        // A link out of the tree: refused, and no releases/0.3.0.
        let bad = tempfile::tempdir().unwrap();
        let bsrc = source(bad.path());
        std::os::unix::fs::symlink("/etc", bsrc.join("images/etc")).unwrap();
        let e = copy_release(&l, &v("0.3.0"), &bsrc, &info("0.3.0")).unwrap_err();
        assert!(format!("{e:#}").contains("images/etc"), "{e:#}");
        assert!(!l.release(&v("0.3.0")).exists());
        let left: Vec<_> = std::fs::read_dir(l.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(left.iter().all(|n| n == "0.2.0" || n == ".partial-0.3.0-local"), "{left:?}");
        // A relative link that climbs out is refused too.
        std::fs::remove_file(bsrc.join("images/etc")).unwrap();
        std::os::unix::fs::symlink("../../../x", bsrc.join("images/up")).unwrap();
        assert!(copy_release(&l, &v("0.3.0"), &bsrc, &info("0.3.0")).is_err());
        assert!(!l.release(&v("0.3.0")).exists());
        // A leftover partial is removed first.
        std::fs::remove_file(bsrc.join("images/up")).unwrap();
        std::fs::create_dir_all(l.partial(&v("0.3.0"), "local").join("junk")).unwrap();
        copy_release(&l, &v("0.3.0"), &bsrc, &info("0.3.0")).unwrap();
        assert!(!l.release(&v("0.3.0")).join("junk").exists() && !l.partial(&v("0.3.0"), "local").exists());
    }

    /// A `..` after a name could climb out through a directory link: only a leading `..` counts.
    #[test]
    fn links_climb_only_by_a_leading_parent_prefix() {
        let cases: [(&str, &str, bool); 8] = [
            ("d1/d2/l", "../..", true),
            ("d1/d2/m", "l/../../../x", false),
            ("a/l", "a/../../x", false),
            ("a/l", "../b/c", true),
            ("a/l", "./b", true),
            ("l", "..", false),
            ("a/b/l", "../../../x", false),
            ("a/l", "/etc", false),
        ];
        for (rel, target, ok) in cases {
            assert_eq!(stays_inside(Path::new(rel), Path::new(target)), ok, "{rel} -> {target}");
        }
        // The chain from a real tree: the first link is kept, the second refused.
        let (home, unpacked) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let l = Layout { home: home.path().to_path_buf() };
        let src = source(unpacked.path());
        std::fs::create_dir_all(src.join("d1/d2")).unwrap();
        std::os::unix::fs::symlink("../..", src.join("d1/d2/l")).unwrap();
        std::os::unix::fs::symlink("l/../../../x", src.join("d1/d2/m")).unwrap();
        let e = format!("{:#}", copy_release(&l, &v("0.2.0"), &src, &info("0.2.0")).unwrap_err());
        assert!(e.contains("d1/d2/m") && e.contains("outside the release tree"), "{e}");
        assert!(!l.release(&v("0.2.0")).exists());
    }

    #[test]
    fn a_differing_release_is_replaced_unless_current() {
        let (home, unpacked) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let l = Layout { home: home.path().to_path_buf() };
        let src = source(unpacked.path());
        copy_release(&l, &v("0.2.0"), &src, &info("0.2.0")).unwrap();
        std::fs::write(l.asset_root(&v("0.2.0")).join("old"), "").unwrap();
        let other = ReleaseInfo { auto: false, ..info("0.2.0") };
        copy_release(&l, &v("0.2.0"), &src, &other).unwrap();
        assert_eq!(l.release_info(&v("0.2.0")), Some(other.clone()));
        assert!(!l.asset_root(&v("0.2.0")).join("old").exists(), "a fresh copy");
        assert!(!l.stale(&v("0.2.0")).exists() && !l.partial(&v("0.2.0"), "local").exists());
        // The current release is never replaced in place.
        l.swap_current(&v("0.2.0")).unwrap();
        let e = copy_release(&l, &v("0.2.0"), &src, &info("0.2.0")).unwrap_err().to_string();
        assert!(e.contains("is the current release"), "{e}");
        assert_eq!(l.release_info(&v("0.2.0")), Some(other));
        assert!(!l.partial(&v("0.2.0"), "local").exists());
    }

    /// Read-only source directories (and the tree's root) arrive owner-writable, so retention can remove them.
    #[test]
    fn copied_directories_stay_removable() {
        let (home, unpacked) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let l = Layout { home: home.path().to_path_buf() };
        let src = source(unpacked.path());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        set(&src.join("images/box"), 0o555);
        set(&src.join("images"), 0o3755);
        set(&src, 0o750);
        let r = copy_release(&l, &v("0.2.0"), &src, &info("0.2.0"));
        set(&src.join("images/box"), 0o755);
        r.unwrap();
        let dst = l.asset_root(&v("0.2.0"));
        assert_eq!(mode(&dst.join("images/box")), 0o755);
        assert_eq!(mode(&dst.join("images")), 0o755, "no setgid or sticky bit");
        assert_eq!(mode(&dst), 0o750, "the tree's root keeps its mode");
        retain(&l, &FakeDocker::new(), &[&v("0.3.0")], None).unwrap();
        assert!(!l.release(&v("0.2.0")).exists());
    }

    #[test]
    fn release_info_follows_the_trees_policy() {
        let d = tempfile::tempdir().unwrap();
        let root = source(d.path());
        std::fs::write(root.join("release/policy.json"),
            r#"{"min_updater": "0.2.0", "no_rollback": {"0.3.0": "x"}, "not_auto": {"0.3.0": "x"}}"#).unwrap();
        let i = release_info_for(&v("0.3.0"), &root).unwrap();
        assert_eq!(i, ReleaseInfo { version: "0.3.0".into(), proto: crate::worker::proto::VERSION, proto_min: Some(crate::worker::proto::MIN_VERSION), min_updater: "0.2.0".into(),
            auto: false, rollback_to_previous: false });
        let i = release_info_for(&v("0.3.1"), &root).unwrap();
        assert!(i.auto && i.rollback_to_previous && i.version == "0.3.1");
        std::fs::remove_file(root.join("release/policy.json")).unwrap();
        assert!(release_info_for(&v("0.3.1"), &root).is_err());
    }

    #[test]
    fn a_package_binary_is_not_a_source() {
        let d = tempfile::tempdir().unwrap();
        let root = source(d.path());
        check_source(&root).unwrap();
        for missing in ["release/policy.json", "images", "target/release/dat-proxy", "target/release/dat-mcp"] {
            let d = tempfile::tempdir().unwrap();
            let root = source(d.path());
            let p = root.join(missing);
            if p.is_dir() { std::fs::remove_dir_all(&p).unwrap() } else { std::fs::remove_file(&p).unwrap() }
            let e = format!("{:#}", check_source(&root).unwrap_err());
            assert!(e.contains("a package install has no updater (spec §9.3): run setup --local from the release tarball") && e.contains(missing), "{e}");
        }
        // `/usr/bin/dat`'s tree is `/`.
        let e = format!("{:#}", check_source(Path::new("/nonexistent-dat-root")).unwrap_err());
        assert!(e.contains("a package install has no updater"), "{e}");
    }

    #[test]
    fn retain_keeps_current_and_previous_only() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        let docker = FakeDocker::new();
        for r in ["0.1.0", "0.2.0", "0.3.0"] {
            std::fs::create_dir_all(l.asset_root(&v(r))).unwrap();
            for image in SETUP_IMAGES {
                docker.put(&format!("{image}:dat-{r}"), "x");
            }
        }
        let (p4, p3) = (l.partial(&v("0.4.0"), "x"), l.partial(&v("0.3.0"), "y"));
        std::fs::create_dir_all(&p4).unwrap();
        std::fs::create_dir_all(&p3).unwrap();
        docker.put("dat/box:dat-0.0.5", "x");
        docker.put("dat/box", "x");
        docker.put("dat/box:staging-a", "x");
        docker.put("other/img:dat-0.1.0", "x");
        retain(&l, &docker, &[&v("0.3.0"), &v("0.2.0")], Some(&p4)).unwrap();
        let left = |l: &Layout| {
            let mut n: Vec<_> = std::fs::read_dir(l.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            n.sort();
            n
        };
        assert_eq!(left(&l), [".partial-0.4.0-x", "0.2.0", "0.3.0"], "the open attempt's partial stays");
        retain(&l, &docker, &[&v("0.3.0"), &v("0.2.0")], None).unwrap();
        assert_eq!(left(&l), ["0.2.0", "0.3.0"]);
        let tags: Vec<String> = docker.tags.lock().unwrap().keys().cloned().collect();
        let mut want: Vec<String> = ["dat/box", "dat/box:staging-a", "other/img:dat-0.1.0"].map(String::from).to_vec();
        for image in SETUP_IMAGES {
            for r in ["0.2.0", "0.3.0"] {
                want.push(format!("{image}:dat-{r}"));
            }
        }
        want.sort();
        assert_eq!(tags, want);
        // Never the current release.
        l.swap_current(&v("0.3.0")).unwrap();
        let e = retain(&l, &docker, &[&v("0.2.0")], None).unwrap_err().to_string();
        assert!(e.contains("current release 0.3.0"), "{e}");
        assert_eq!(left(&l), ["0.2.0", "0.3.0"]);
        retain(&l, &docker, &[&v("0.3.0")], None).unwrap();
        assert_eq!(left(&l), ["0.3.0"]);
        // Nothing to retain from is fine.
        let empty = tempfile::tempdir().unwrap();
        retain(&Layout { home: empty.path().into() }, &docker, &[&v("0.3.0")], None).unwrap();
    }

    /// A release may be named `0.2.0-alpha.partial-1`: no temporary tree may share a release's name, and retention
    /// tells them apart by namespace, not by a substring.
    #[test]
    fn temporary_trees_never_take_a_release_name() {
        let (home, unpacked) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let l = Layout { home: home.path().to_path_buf() };
        let src = source(unpacked.path());
        let (cur, prev) = ("0.2.0-alpha.partial-1", "0.2.0-alpha.partial-local");
        for r in [prev, cur] {
            copy_release(&l, &v(r), &src, &info(r)).unwrap();
        }
        l.swap_current(&v(cur)).unwrap();
        retain(&l, &FakeDocker::new(), &[&v(cur), &v(prev)], None).unwrap();
        assert!(l.release(&v(cur)).is_dir() && l.release(&v(prev)).is_dir(), "current and previous survive retention");
        // Copying 0.2.0-alpha can't take the installed 0.2.0-alpha.partial-local for its temporary tree.
        copy_release(&l, &v("0.2.0-alpha"), &src, &info("0.2.0-alpha")).unwrap();
        assert_eq!(l.release_info(&v(prev)), Some(info(prev)), "the installed release is untouched");
        for r in ["0.2.0-alpha", cur, prev] {
            for t in [l.partial(&v(r), "local"), l.stale(&v(r))] {
                let name = t.file_name().unwrap().to_str().unwrap().to_string();
                assert!(Release::parse(&name).is_err(), "{name} parses as a release");
            }
        }
        // Leftover temporary trees go; a name that is neither a release nor ours stays.
        std::fs::create_dir_all(l.partial(&v("0.3.0"), "local")).unwrap();
        std::fs::create_dir_all(l.stale(&v(cur))).unwrap();
        std::fs::write(l.releases().join("notes.txt"), "mine").unwrap();
        retain(&l, &FakeDocker::new(), &[&v(cur), &v(prev)], None).unwrap();
        let mut left: Vec<_> = std::fs::read_dir(l.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, [cur, prev, "notes.txt"]);
    }

    #[test]
    fn units_carry_the_home() {
        let (root, home) = (Path::new("/home/o/dat-worker"), Path::new("/home/o/.local/share/dat-worker"));
        let dat = Path::new("/home/o/.local/share/dat-worker/current/dev-agent-team/target/release/dat");
        let u = units(root, dat, Some(home)).unwrap();
        assert_eq!(u.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [DAEMON_UNIT, CONNECTOR_UNIT]);
        for (name, text) in &u {
            let env: Vec<_> = text.lines().filter(|l| l.starts_with("Environment=")).collect();
            assert_eq!(env, ["Environment=DAT_WORKER_HOME=/home/o/.local/share/dat-worker"], "{name}");
            let service = text.split("\n[Service]\n").nth(1).unwrap().split("\n[").next().unwrap();
            assert!(service.contains("Environment=DAT_WORKER_HOME=") && service.contains(&format!("ExecStart={}", dat.display())), "{text}");
            assert_eq!(exec_root(text), Some("/home/o/dat-worker"));
        }
        let plain = units(root, Path::new("/usr/bin/dat"), None).unwrap();
        assert_eq!(plain[0].1, crate::worker::setup::systemd_unit("/usr/bin/dat", "/home/o/dat-worker", None));
        assert!(plain.iter().all(|(_, t)| !t.contains("Environment=")), "today's text");
        assert!(units(root, dat, Some(Path::new("/home/my home"))).is_err());
        // systemd rejects a relative ExecStart: refused here, before anything stops.
        for (r, d, h) in [("w", "/dat", None), ("/w", "dat-home/current/dev-agent-team/target/release/dat", None), ("/w", "/dat", Some("dat-home"))] {
            let e = units(Path::new(r), Path::new(d), h.map(Path::new)).unwrap_err();
            assert!(format!("{e:#}").contains("not absolute"), "{r} {d} {h:?}: {e:#}");
        }
    }

    #[test]
    fn keep_and_replace_do_what_they_say() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let (w, other) = (Path::new("/w"), Path::new("/other"));
        let checkout = units(w, Path::new("/src/target/release/dat"), None).unwrap();
        write_units(dir, &checkout, Differing::Keep).unwrap();
        let layout = units(w, Path::new("/h/current/dev-agent-team/target/release/dat"), Some(Path::new("/h"))).unwrap();
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        let diff = differing_units(dir, &layout).unwrap();
        assert_eq!(diff.iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>(), [DAEMON_UNIT, CONNECTOR_UNIT]);
        assert_eq!((&diff[0].1, &diff[0].2), (&checkout[0].1, &layout[0].1));

        // Keep, the daemon unit alone differing: kept with today's note.
        let notes = write_units(dir, &[layout[0].clone()], Differing::Keep).unwrap();
        assert_eq!(notes, [format!("your {DAEMON_UNIT} differs but names the same root; it is kept")]);
        assert_eq!(read(DAEMON_UNIT), checkout[0].1);
        // Keep with a differing connector unit: refused, nothing written.
        let e = write_units(dir, &layout, Differing::Keep).unwrap_err().to_string();
        assert!(e.contains(CONNECTOR_UNIT) && e.contains("exists and differs"), "{e}");
        assert_eq!(read(DAEMON_UNIT), checkout[0].1);

        // Replace: both written.
        let notes = write_units(dir, &layout, Differing::Replace).unwrap();
        assert_eq!(notes, [format!("replaced {DAEMON_UNIT}"), format!("replaced {CONNECTOR_UNIT}")]);
        assert_eq!((read(DAEMON_UNIT), read(CONNECTOR_UNIT)), (layout[0].1.clone(), layout[1].1.clone()));
        assert!(differing_units(dir, &layout).unwrap().is_empty());
        assert!(write_units(dir, &layout, Differing::Replace).unwrap().is_empty(), "same text: nothing to say");

        // Another root: refused even with Replace, naming /w, nothing written.
        let elsewhere = units(other, Path::new("/h/current/dev-agent-team/target/release/dat"), Some(Path::new("/h"))).unwrap();
        for mode in [Differing::Keep, Differing::Replace] {
            let e = write_units(dir, &elsewhere, mode).unwrap_err().to_string();
            assert!(e.contains("/w") && e.contains("one worker root"), "{mode:?}: {e}");
            assert_eq!(read(DAEMON_UNIT), layout[0].1);
        }
        // Another root's connector unit alone is refused too, under Replace.
        std::fs::remove_file(dir.join(DAEMON_UNIT)).unwrap();
        let e = write_units(dir, &elsewhere, Differing::Replace).unwrap_err().to_string();
        assert!(e.contains("/w") && e.contains("one worker root"), "{e}");
        assert!(!dir.join(DAEMON_UNIT).exists(), "checked before writing");
        // An unreadable unit is an error under Replace as well.
        std::fs::write(dir.join(CONNECTOR_UNIT), [0xff, 0xfe]).unwrap();
        assert!(write_units(dir, &layout, Differing::Replace).is_err());
        assert_eq!(std::fs::read(dir.join(CONNECTOR_UNIT)).unwrap(), [0xff, 0xfe]);
    }
}
