//! The hidden `dat worker release-info` and `release-verify` commands (decisions 4, 8, 13), and
//! the real environment of `dat worker setup --local` (R2b).

use std::ffi::OsString;
use std::io::{IsTerminal, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context};
use minisign_verify::PublicKey;
use serde_json::json;

use crate::executor::BoxFut;
use crate::update::install::{check_source, own_release_info};
use crate::update::layout::Layout;
use crate::update::local::{check_daemon, setup_local, signal_daemon, LocalEnv, LocalOpts, Source};
use crate::update::manifest::{self, MANIFEST_MAX, SIGNATURE_MAX};
use crate::update::sys::{RealDocker, RealSystemd};
use crate::update::{fetch, keys, version};
use crate::worker::connector::DaemonSeen;
use crate::worker::status::{self, Check};

/// `{"release": "0.1.0-alpha.7" | null, "release_raw": "<DAT_RELEASE>" | null, "proto": 3, "arch": "x86_64", "keys": ["RW…"], "test_key": false}`
/// `release` is `version::this()`: null when `DAT_RELEASE` is unset **or doesn't parse**.
pub fn release_info() -> serde_json::Value {
    json!({
        "release": version::this().map(|r| r.as_str()),
        "release_raw": crate::worker::link::release(),
        "proto": crate::worker::proto::VERSION,
        "arch": std::env::consts::ARCH,
        "keys": keys::trusted_b64(),
        "test_key": keys::has_test_key(),
    })
}

/// Verifies with `keys::trusted()`; prints the manifest's version, proto and policy on success.
/// With `tarball`, also installs it as the updater would (CI's `verify` job, on the real
/// artifact): its name, size and SHA-256 against the verified manifest, then unpacked under the
/// updater's rules into a temporary directory, which must hold an executable
/// `dev-agent-team/target/release/dat`. A tarball the updater would refuse never publishes.
pub fn release_verify(manifest: &Path, signature: &Path, version: &str, tarball: Option<&Path>) -> anyhow::Result<String> {
    verify_with(manifest, signature, version, &keys::trusted(), tarball)
}

/// `{"auto": bool, "rollback_to_previous": bool, "min_updater": "0.0.0"}` for `version`, from
/// `<root>/release/policy.json` read with the updater's own `Policy::read` (a typo fails).
pub fn release_policy(root: &Path, version: &str) -> anyhow::Result<serde_json::Value> {
    let release = version::Release::parse(version)?;
    let policy = manifest::Policy::read(root)?;
    Ok(json!({
        "auto": policy.auto(&release),
        "rollback_to_previous": policy.rollback_to_previous(&release),
        "min_updater": policy.min_updater,
    }))
}

/// The layout `setup --local` works on: `Layout::of_exe(exe)` when the running binary already
/// sits in a managed layout (a re-run, or a retained older release), else `Layout::from_env` with
/// the given variables (a newly unpacked tarball). Pure: tests pass the exe path and the env.
/// `of_exe` counts only when that home is a managed layout: a tarball unpacked to `~/releases/0.3.0/` has the
/// path's shape, but neither `update/state.json` nor `current`, so `~` is no home. A damaged home is never swapped
/// for another (its downgrade checks would be skipped): with state.json and no `current` it is used (setup's
/// `follow_state` restores the link); a `current` that isn't a symlink, or one without state.json, is refused.
/// The variables are `OsString`s, so a non-UTF-8 home works as in `Layout::from_env`.
pub fn local_layout(exe: &Path, env: &dyn Fn(&str) -> Option<OsString>) -> anyhow::Result<Layout> {
    let Some(l) = Layout::of_exe(exe) else { return Layout::from_vars(env) };
    let state = l.state_json().exists();
    let current = std::fs::symlink_metadata(l.current_link()).ok().map(|m| m.file_type().is_symlink());
    match (state, current) {
        (false, None) => Layout::from_vars(env),
        (true, Some(false)) => bail!("{} is not a symlink: move it aside and run this again (setup re-creates it from {})",
            l.current_link().display(), l.state_json().display()),
        (false, Some(false)) => {
            let theirs = Layout::from_vars(env).map_or_else(|e| format!("no home ({e:#})"), |h| h.home.display().to_string());
            bail!("{} is not a symlink and {} has no update/state.json: moved aside, setup would install into the \
                environment's home, {theirs}; to install into this one, move it aside and run this again with DAT_WORKER_HOME={}",
                l.current_link().display(), l.home.display(), l.home.display())
        }
        (false, Some(true)) => bail!("{} is a worker home whose update/state.json is missing: restore it, or run `setup --local` \
            from a release tarball unpacked outside {}", l.home.display(), l.home.display()),
        (true, _) => Ok(l),
    }
}

/// Step 0's machine checks, as the daemon's status reports them (`docker` from PATH).
fn preflight(root: &Path) -> BoxFut<'_, Vec<Check>> {
    Box::pin(async move {
        let f = status::gather(Some("docker"), root).await;
        Ok(status::checks(&f, &root.join("data/worktrees")))
    })
}

/// Decision 18: the restarted daemon's hello.
fn daemon_answer(root: &Path) -> BoxFut<'_, DaemonSeen> {
    Box::pin(async move { Ok(crate::worker::connector::probe_daemon(root).await) })
}

/// Decision 11's y/N on the terminal (the question on stderr, so `--json` stays clean).
fn prompt(q: &str) -> bool {
    use std::io::Write;
    tokio::task::block_in_place(|| {
        eprint!("{q} ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    })
}

/// Builds the real `LocalEnv` (`local_layout(current_exe, std::env::var_os)`, the `Source` of current_exe, the real
/// preflight, RealDocker, RealSystemd, a tty prompt) and prints steps as `dat worker setup` does (`--json` lines,
/// ending with `{"done": true, "ok": …}`, or text). Unlike `dat worker setup --json`, a failure exits non-zero.
pub async fn setup_local_cli(root: &Path, json: bool, o: LocalOpts) -> anyhow::Result<bool> {
    let exe = std::env::current_exe().context("finding this binary")?;
    let exe = std::fs::canonicalize(&exe).with_context(|| format!("resolving {}", exe.display()))?;
    let layout = local_layout(&exe, &|k| std::env::var_os(k))?;
    // Decision 5: the tree this binary sits in (`<tree>/target/release/dat`).
    let asset_root = exe.ancestors().nth(3).context("this binary sits in no asset tree")?.to_path_buf();
    let release = match own_release_info(&asset_root) {
        Ok(r) => r,
        // A packaged binary carries a release but no tree: say that, not which file is missing.
        Err(e) => {
            check_source(&asset_root)?;
            return Err(e);
        }
    };
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).context("HOME is not set: the user units live under it")?;
    let docker = RealDocker { docker: "docker".into() };
    let systemd = RealSystemd { home: home.into() };
    let mut ask = prompt;
    let ask = std::io::stdin().is_terminal().then_some(&mut ask as &mut (dyn FnMut(&str) -> bool + Send));
    let mut emit = |v: serde_json::Value| crate::worker::setup::print_step(json, &v);
    let env = LocalEnv {
        root, layout: &layout, source: Source { asset_root, exe, release }, preflight: &preflight, daemon_answer: &daemon_answer,
        docker: &docker, systemd: &systemd, daemon_check: &check_daemon, signal: &signal_daemon, ask, emit: &mut emit,
    };
    let ran = setup_local(env, &o).await;
    if json {
        match &ran {
            Ok(ok) => println!("{}", json!({"done": true, "ok": ok})),
            Err(e) => println!("{}", json!({"done": true, "ok": false, "error": format!("{e:#}")})),
        }
    }
    ran
}

/// At most `max` bytes of `path`; more is an error, not a truncation.
fn read_capped(path: &Path, max: u64) -> anyhow::Result<Vec<u8>> {
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).with_context(|| format!("read {}", path.display()))?;
    if buf.len() as u64 > max {
        bail!("{} is larger than {max} bytes", path.display());
    }
    Ok(buf)
}

fn verify_with(manifest: &Path, signature: &Path, version: &str, keys: &[PublicKey], tarball: Option<&Path>) -> anyhow::Result<String> {
    let want = version::Release::parse(version)?;
    let json = read_capped(manifest, MANIFEST_MAX)?;
    let sig = String::from_utf8(read_capped(signature, SIGNATURE_MAX)?)
        .with_context(|| format!("{} is not UTF-8", signature.display()))?;
    if keys.is_empty() {
        bail!("this dat trusts no release key (keys.rs holds the placeholder)");
    }
    let m = manifest::verify(&json, &sig, &want, keys)?;
    let asset = m.tarball()?;
    let mut out = format!(
        "{} proto {} auto {} rollback_to_previous {} min_updater {}",
        m.version, m.proto, m.auto, m.rollback_to_previous, m.min_updater
    );
    if let Some(t) = tarball {
        if t.file_name() != Some(asset.name.as_ref()) {
            bail!("{} is not the signed asset {}", t.display(), asset.name);
        }
        let into = tempfile::tempdir().context("a temporary directory to unpack into")?;
        fetch::check_and_unpack(t, asset, into.path(), &AtomicBool::new(false))?;
        let dat = into.path().join("dev-agent-team/target/release/dat");
        if !std::fs::metadata(&dat).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            bail!("the tarball has no executable dev-agent-team/target/release/dat");
        }
        out += &format!(" tarball {} unpacks", asset.name);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::testing::{manifest_for, TestKey};

    fn files(json: &[u8], sig: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("m.json"), json).unwrap();
        std::fs::write(d.path().join("m.sig"), sig).unwrap();
        d
    }

    #[test]
    fn release_info_reports_the_build() {
        let v = release_info();
        assert_eq!(v["proto"], crate::worker::proto::VERSION);
        assert_eq!(v["arch"], std::env::consts::ARCH);
        assert_eq!(v["test_key"], crate::update::keys::has_test_key());
        assert_eq!(v["keys"], serde_json::json!(crate::update::keys::trusted_b64()));
        assert_eq!(v["release_raw"], serde_json::json!(crate::worker::link::release()));
        assert_eq!(v["release"], serde_json::json!(crate::update::version::this().map(|r| r.as_str())));
    }

    #[test]
    fn a_signed_manifest_prints_what_ci_and_the_updater_read() {
        let k = TestKey::new();
        let mut m = manifest_for("0.1.0-alpha.7", b"tarball");
        m.auto = false;
        let json = serde_json::to_vec(&m).unwrap();
        let d = files(&json, &k.sign(&json));
        let out = verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), "0.1.0-alpha.7", std::slice::from_ref(&k.public), None).unwrap();
        assert_eq!(out, format!("0.1.0-alpha.7 proto {} auto false rollback_to_previous true min_updater 0.0.0", m.proto));
    }

    #[test]
    fn release_verify_refuses_what_the_updater_refuses() {
        let (k, other) = (TestKey::new(), TestKey::new());
        let json = serde_json::to_vec(&manifest_for("0.1.0", b"t")).unwrap();
        let keys = std::slice::from_ref(&k.public);
        let run = |json: &[u8], sig: &str, version: &str, keys: &[PublicKey]| {
            let d = files(json, sig);
            verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), version, keys, None).map_err(|e| format!("{e:#}"))
        };
        assert!(run(&json, &other.sign(&json), "0.1.0", keys).unwrap_err().contains("does not trust"));
        assert!(run(&json, &k.sign(&json), "0.1.1", keys).unwrap_err().contains("not 0.1.1"));
        assert!(run(&json, &k.sign(&json), "v0.1.0", keys).is_err(), "a tag is not a version");
        assert!(run(&json, &k.sign(&json), "0.1.0", &[]).unwrap_err().contains("this dat trusts no release key"));
        let mut none = manifest_for("0.1.0", b"t");
        none.assets.clear();
        let json = serde_json::to_vec(&none).unwrap();
        assert!(run(&json, &k.sign(&json), "0.1.0", keys).unwrap_err().contains("no linux-x86_64 tarball"));
        let big = vec![b' '; crate::update::manifest::MANIFEST_MAX as usize + 1];
        assert!(run(&big, &k.sign(&big), "0.1.0", keys).unwrap_err().contains("larger than"));
        let d = files(b"{}", "s");
        assert!(verify_with(&d.path().join("missing.json"), &d.path().join("m.sig"), "0.1.0", keys, None).is_err());
    }

    /// The manifest for `tgz`, signed by `k`, and `tgz` itself under `name` (the asset's name
    /// unless given), in one directory. Runs `verify_with --tarball` on them.
    fn verify_tarball(k: &TestKey, tgz: &[u8], name: Option<&str>) -> Result<String, String> {
        let m = manifest_for("0.1.0", tgz);
        let json = serde_json::to_vec(&m).unwrap();
        let d = files(&json, &k.sign(&json));
        let t = d.path().join(name.unwrap_or(&m.assets[0].name));
        std::fs::write(&t, tgz).unwrap();
        verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), "0.1.0", std::slice::from_ref(&k.public), Some(&t)).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn release_verify_installs_the_real_tarball_as_the_updater_would() {
        use crate::update::testing::tarball;
        let k = TestKey::new();
        let good = tarball(&[("dev-agent-team/target/release/dat", 0o755, b"#!dat")]);
        let out = verify_tarball(&k, &good, None).unwrap();
        assert!(out.ends_with("tarball dev-agent-team-v0.1.0-linux-x86_64.tar.gz unpacks"), "{out}");

        // Signed for its exact bytes, so only the updater's own checks can refuse these.
        let unsafe_entry = tarball(&[("dev-agent-team/target/release/dat", 0o755, b"#!dat"), ("evil/x", 0o644, b"x")]);
        assert!(verify_tarball(&k, &unsafe_entry, None).unwrap_err().contains("refused tarball entry"));
        let no_dat = tarball(&[("dev-agent-team/README", 0o644, b"x")]);
        assert!(verify_tarball(&k, &no_dat, None).unwrap_err().contains("target/release/dat"));
        assert!(verify_tarball(&k, &good, Some("other.tar.gz")).unwrap_err().contains("not the signed asset"));

        // Bytes other than the signed ones.
        let m = manifest_for("0.1.0", &good);
        let json = serde_json::to_vec(&m).unwrap();
        let d = files(&json, &k.sign(&json));
        let t = d.path().join(&m.assets[0].name);
        std::fs::write(&t, &no_dat).unwrap();
        let e = verify_with(&d.path().join("m.json"), &d.path().join("m.sig"), "0.1.0", std::slice::from_ref(&k.public), Some(&t)).unwrap_err();
        assert!(format!("{e:#}").contains("signed hash"), "{e:#}");
    }

    #[test]
    fn a_managed_binary_finds_its_own_home_without_env() {
        let d = tempfile::tempdir().unwrap();
        // A custom home, not ~/.local/share.
        let h = std::fs::canonicalize(d.path()).unwrap().join("custom/worker-home");
        let l = Layout { home: h.clone() };
        for r in ["0.2.0", "0.3.0"] {
            crate::update::testing::tree(&l.asset_root(&version::Release::parse(r).unwrap()));
        }
        crate::update::state::write(&l, &crate::update::state::State {
            current: Some("0.3.0".into()), previous: Some("0.2.0".into()), ..Default::default() }).unwrap();
        l.swap_current(&version::Release::parse("0.3.0").unwrap()).unwrap();
        let old = h.join("releases/0.2.0/dev-agent-team/target/release/dat");
        // Every home-selection variable cleared: the binary alone names its home.
        assert_eq!(local_layout(&old, &|_| None).unwrap(), Layout { home: h.clone() });
        // Whatever the environment says.
        assert_eq!(local_layout(&old, &|_| Some("/elsewhere".into())).unwrap(), Layout { home: h });

        // A binary outside any layout (a newly unpacked tarball): the environment's home.
        let unpacked = d.path().join("Downloads/dev-agent-team/target/release/dat");
        std::fs::create_dir_all(unpacked.parent().unwrap()).unwrap();
        std::fs::write(&unpacked, "#!dat").unwrap();
        let env = |k: &str| match k {
            "DAT_WORKER_HOME" => Some(std::ffi::OsString::from("/x/home")),
            "HOME" => Some(std::ffi::OsString::from("/home/owner")),
            _ => None,
        };
        assert_eq!(local_layout(&unpacked, &env).unwrap(), Layout { home: "/x/home".into() });
        let env = |k: &str| (k == "HOME").then(|| std::ffi::OsString::from("/home/owner"));
        assert_eq!(local_layout(&unpacked, &env).unwrap(), Layout { home: "/home/owner/.local/share/dat-worker".into() });
        assert!(local_layout(&unpacked, &|_| None).is_err());
    }

    #[test]
    fn a_tarball_unpacked_into_a_releases_dir_is_no_managed_home() {
        // `~/releases/0.3.0/` has a layout's shape, but no state.json and no `current`: `~` is no home.
        let d = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(d.path()).unwrap();
        let exe = home.join("releases/0.3.0/dev-agent-team/target/release/dat");
        crate::update::testing::tree(&home.join("releases/0.3.0/dev-agent-team"));
        let env = |k: &str| (k == "DAT_WORKER_HOME").then(|| std::ffi::OsString::from("/x/home"));
        assert_eq!(local_layout(&exe, &env).unwrap(), Layout { home: "/x/home".into() });
        // state.json without `current` is a managed home that lost its link: setup's follow_state heals it.
        let l = Layout { home: home.clone() };
        crate::update::state::write(&l, &crate::update::state::State::default()).unwrap();
        assert_eq!(local_layout(&exe, &env).unwrap(), l);
        // A `current` that isn't a symlink: refused, never another home.
        std::fs::write(l.current_link(), "x").unwrap();
        let e = format!("{:#}", local_layout(&exe, &env).unwrap_err());
        assert!(e.contains("is not a symlink") && e.contains("re-creates it from"), "{e}");
        // Without state.json, moving it aside makes setup use the environment's home: the message says so.
        std::fs::remove_file(l.state_json()).unwrap();
        let e = format!("{:#}", local_layout(&exe, &env).unwrap_err());
        assert!(e.contains("is not a symlink") && !e.contains("re-creates") && e.contains("/x/home")
            && e.contains(&format!("DAT_WORKER_HOME={}", home.display())), "{e}");
        crate::update::state::write(&l, &crate::update::state::State::default()).unwrap();
        // `current` without state.json: refused too (that home's downgrade checks would read an empty state).
        std::fs::remove_file(l.state_json()).unwrap();
        std::fs::remove_file(l.current_link()).unwrap();
        l.swap_current(&version::Release::parse("0.3.0").unwrap()).unwrap();
        let e = format!("{:#}", local_layout(&exe, &env).unwrap_err());
        assert!(e.contains("update/state.json is missing"), "{e}");
    }

    #[tokio::test]
    async fn the_retained_older_binary_needs_allow_downgrade_even_with_yes() {
        use crate::update::install::{copy_release, release_info_for};
        use crate::update::state::{self, State};
        use crate::update::testing::{tree, FakeDocker, FakeSystemd};

        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        let (root, unpacked) = (base.join("root"), base.join("unpacked/dev-agent-team"));
        std::fs::create_dir_all(&root).unwrap();
        tree(&unpacked);
        let l = Layout { home: base.join("custom-home") };
        let v = |s: &str| version::Release::parse(s).unwrap();
        for r in ["0.2.0", "0.3.0"] {
            copy_release(&l, &v(r), &unpacked, &release_info_for(&v(r), &unpacked).unwrap()).unwrap();
        }
        l.swap_current(&v("0.3.0")).unwrap();
        state::write(&l, &State { root: Some(root.clone()), current: Some("0.3.0".into()), previous: Some("0.2.0".into()),
            ..Default::default() }).unwrap();
        // The retained 0.2.0 binary, run by hand: it finds this home by itself, also with `current` lost.
        let exe = l.dat(&v("0.2.0"));
        assert_eq!(local_layout(&exe, &|_| None).unwrap(), l);
        std::fs::remove_file(l.current_link()).unwrap();
        assert_eq!(local_layout(&exe, &|k| (k == "HOME").then(|| base.join("owner").into())).unwrap(), l);
        let asset_root = l.asset_root(&v("0.2.0"));
        let source = Source { asset_root: asset_root.clone(), exe: exe.clone(), release: Some((v("0.2.0"), release_info_for(&v("0.2.0"), &asset_root).unwrap())) };

        let docker = FakeDocker::new();
        let systemd = FakeSystemd::new(base.join("units"));
        fn pass(_: &Path) -> BoxFut<'_, Vec<Check>> {
            Box::pin(async { Ok(vec![Check::ok("Docker", "27.3.1")]) })
        }
        fn answer(_: &Path) -> BoxFut<'_, DaemonSeen> {
            Box::pin(async { Ok(DaemonSeen::Absent) })
        }
        fn never(_: u32, _: &Path) -> anyhow::Result<()> {
            panic!("nothing is stopped")
        }
        let lines = std::sync::Mutex::new(vec![]);
        let mut emit = |line: serde_json::Value| lines.lock().unwrap().push(line);
        let asked = std::sync::Mutex::new(Vec::<String>::new());
        let mut ask = |q: &str| {
            asked.lock().unwrap().push(q.to_string());
            true
        };
        let env = LocalEnv {
            root: &root, layout: &l, source, preflight: &pass, daemon_answer: &answer, docker: &docker, systemd: &systemd,
            daemon_check: &never, signal: &never, ask: Some(&mut ask), emit: &mut emit,
        };
        let o = LocalOpts { images: crate::worker::setup::ImageMode::Build, allow_downgrade: false, yes: true,
            restart_wait: std::time::Duration::from_millis(50) };
        assert!(!setup_local(env, &o).await.unwrap());
        let text: Vec<String> = lines.lock().unwrap().iter().map(|l| l["detail"].as_str().unwrap_or_default().to_string()).collect();
        assert!(text.iter().any(|t| t == "0.2.0 is older than the installed 0.3.0: add --allow-downgrade"), "{text:?}");
        assert!(asked.lock().unwrap().is_empty(), "--yes never stands in for --allow-downgrade");
        assert!(docker.calls.lock().unwrap().iter().all(|c| !c.starts_with("build ")));
        assert!(systemd.calls.lock().unwrap().is_empty());
        let s = state::read(&l).unwrap();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.3.0"), Some("0.2.0")));
        assert_eq!(l.current(), Some(v("0.3.0")), "the link follows the state again");
    }
}
