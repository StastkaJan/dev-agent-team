//! The hidden `dat worker release-info` and `release-verify` commands (decisions 4, 8, 13), the real environment
//! of `dat worker setup --local` (R2b), and `dat worker update` with its `status` and hidden `apply` (R2c).

use std::ffi::OsString;
use std::io::{IsTerminal, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{anyhow, bail, Context};
use minisign_verify::PublicKey;
use serde_json::json;

use crate::executor::BoxFut;
use crate::update::install::{check_source, own_release_info};
use crate::update::layout::Layout;
use crate::update::local::{check_daemon, setup_local, signal_daemon, LocalEnv, LocalOpts, Source};
use crate::update::manifest::{self, MANIFEST_MAX, SIGNATURE_MAX};
use crate::update::state;
use crate::update::sys::{RealDocker, RealSystemd, Systemd, UPDATE_UNIT};
use crate::update::{fetch, keys, version};
use crate::worker::connector::DaemonSeen;
use crate::worker::status::{self, Check};

/// `{"release": "0.1.0-alpha.7" | null, "release_raw": "<DAT_RELEASE>" | null, "proto": 6, "proto_min": 6, "arch": "x86_64", "keys": ["RW…"], "test_key": false,
/// "e2e_hooks": false}`: the release workflow refuses a test key and the self-update harness's hooks (R2d decision 12).
/// `release` is `version::this()`: null when `DAT_RELEASE` is unset **or doesn't parse**.
pub fn release_info() -> serde_json::Value {
    json!({
        "release": version::this().map(|r| r.as_str()),
        "release_raw": crate::worker::link::release(),
        "proto": crate::worker::proto::VERSION,
        "proto_min": crate::worker::proto::MIN_VERSION,
        "arch": std::env::consts::ARCH,
        "keys": keys::trusted_b64(),
        "test_key": keys::has_test_key(),
        "e2e_hooks": crate::worker::e2e::hooks(),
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

/// The fix for a worker in `repair` or with a broken state.json (spec §9.4 state table, decision 2).
const REPAIR_FIX: &str = "run `dat worker setup --local` from a release tarball";

/// `update/state.json`, a broken file reported with its fix (decision 2).
fn read_state(l: &Layout) -> anyhow::Result<state::State> {
    state::read(l).map_err(|e| anyhow!("{e:#}: {REPAIR_FIX}, which sets the broken file aside"))
}

/// `repair`'s refusal (§9.4: whether or not the connector runs).
fn repair_text(r: &state::Repair) -> String {
    format!("{} needs a manual repair ({}): {REPAIR_FIX}", r.version, r.why)
}

/// One line for an attempt, as `update status` and `dat worker update` print it.
fn attempt_line(a: &state::Attempt) -> String {
    use state::Step;
    let doing = match a.step {
        Step::Fetching => "downloading".to_string(),
        Step::Building => "building its images (jobs keep running)".to_string(),
        // Spec §9.4 "Drain modes": an optional drain waits for an idle moment while compatible jobs keep starting; a
        // needed one refuses new starts and waits for the running ones.
        Step::Draining => match (a.mode, a.waiting_for) {
            (state::Mode::Optional, Some(n)) if n > 0 => format!("waiting for an idle moment ({n} job(s) running)"),
            (state::Mode::Optional, _) => "waiting for an idle moment".to_string(),
            (state::Mode::Needed, Some(n)) if n > 0 => format!("waiting for {n} running job(s) to end"),
            (state::Mode::Needed, _) => "waiting for the running jobs to end".to_string(),
        },
        Step::Applying => "applying (`journalctl --user -u dat-worker-update`)".to_string(),
        Step::RollingBack => "rolling back (`journalctl --user -u dat-worker-update`)".to_string(),
        Step::Unknown => "at a step a later release knows".to_string(),
    };
    let mode = match a.mode {
        state::Mode::Optional => "optional",
        state::Mode::Needed => "needed",
    };
    let by = match a.by {
        state::By::Owner => "you",
        state::By::Controller => "a laptop",
    };
    let age = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) - a.started_at;
    let mut line = format!("updating to {}: {doing}\n  attempt {}, {mode}, started by {by} {} min ago", a.to, a.id, age.max(0) / 60);
    if let Some(e) = &a.last_error {
        line += &format!("\n  last error: {e}");
    }
    line
}

/// `dat worker update status` (decision 15): a reader of `update/state.json` only. As text, also whether the apply
/// unit is active and the linger line; `json` prints the file's state and asks systemd nothing.
pub fn status_text(root: &Path, l: &Layout, sys: &dyn Systemd, json: bool) -> anyhow::Result<String> {
    let s = read_state(l)?;
    if json {
        return Ok(serde_json::to_string(&s)?);
    }
    let mut out = vec![match &s.current {
        Some(v) => format!("current {v}"),
        None => format!("no release installed in {} (`dat worker setup --local` from a release tarball)", l.home.display()),
    }];
    if let Some(v) = &s.previous {
        out.push(format!("previous {v}"));
    }
    if let Some(r) = s.root.as_ref().filter(|r| std::fs::canonicalize(r).ok().as_deref() != Some(root)) {
        out.push(format!("this install serves {}, not {}", r.display(), root.display()));
    }
    if let Some(v) = &s.asked {
        out.push(format!("a laptop last asked for {v}"));
    }
    let settings = crate::update::settings::read(root);
    match &settings.problem {
        Some(p) => out.push(format!("automatic updates are off: {p}; `dat worker update` is refused until it is fixed (only the cancel, `--to` the installed version, still works)")),
        None if !settings.auto => out.push("automatic updates are off (update.auto: false)".into()),
        None => {}
    }
    out.push(match &s.attempt {
        Some(a) => attempt_line(a),
        None => "no update in progress".into(),
    });
    out.extend(s.failed.iter().map(|(v, why)| format!("failed {v}: {why} (`dat worker update --to {v}` tries again)")));
    out.extend(s.manual.iter().map(|(v, why)| format!("manual {v}: {why}")));
    if let Some(r) = &s.repair {
        out.push(format!("repair: {}", repair_text(r)));
    }
    out.push(format!("{UPDATE_UNIT} is {}", if sys.is_active(UPDATE_UNIT) { "active" } else { "not active" }));
    out.push(crate::worker::connector::cli::linger_line(sys.linger()).into());
    Ok(out.join("\n"))
}

/// `dat worker update` (spec §9.2, §10.3): refuses in `repair`, resolves the target (`--to`, else `asked`, decision
/// 17), and hands the connector that exact version; the connector's downgrade warning is asked here.
pub async fn update_cli(root: &Path, to: Option<String>, allow_downgrade: bool, now: bool, yes: bool) -> anyhow::Result<String> {
    let layout = Layout::for_process()?;
    let mut ask = prompt;
    let ask = std::io::stdin().is_terminal().then_some(&mut ask as &mut (dyn FnMut(&str) -> bool + Send));
    let request = |to: String, confirmed: Option<String>| crate::worker::connector::ctl::request_update(root, Some(to), allow_downgrade, now, confirmed);
    update_in(&layout, to, allow_downgrade, yes, ask, request).await
}

/// How often a confirmation is asked again because the connector's `current` changed meanwhile.
const CONFIRM_ROUNDS: usize = 3;

/// `update_cli` over its seams: the y/N (`None`: no terminal) and the connector's request for the resolved target
/// (with the `current` whose warning was confirmed). The local state read is a convenience (repair, `asked`, the
/// missing `--allow-downgrade`): the warning is the connector's, decided on its own state under state.lock, and a
/// `current` that changed between the answer and the resend is asked again.
pub(crate) async fn update_in<F, Fut>(l: &Layout, to: Option<String>, allow_downgrade: bool, yes: bool,
    mut ask: Option<&mut (dyn FnMut(&str) -> bool + Send)>, mut request: F) -> anyhow::Result<String>
where
    F: FnMut(String, Option<String>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<crate::worker::connector::ctl::UpdateAnswer>>,
{
    use crate::worker::connector::ctl::UpdateAnswer;
    let s = read_state(l)?;
    if let Some(r) = &s.repair {
        bail!("{}", repair_text(r));
    }
    let target = match to.or(s.asked) {
        Some(t) => version::Release::parse(&t)?,
        None => bail!("no laptop has asked for a release yet: `dat worker update --to <version>`"),
    };
    if let Some(cur) = s.current.as_deref().map(version::Release::parse).transpose()? {
        if target < cur && !allow_downgrade {
            bail!("{target} is older than the installed {cur}: add --allow-downgrade");
        }
    }
    let mut confirmed = None;
    for _ in 0..CONFIRM_ROUNDS {
        let (warning, current) = match request(target.as_str(), confirmed.take()).await? {
            UpdateAnswer::Attempt(answer) => {
                let a: state::Attempt = serde_json::from_value(answer.clone()).context("the connector's answer is no attempt")?;
                if answer["cancelled"].as_bool() == Some(true) {
                    return Ok(format!("cancelled the update to {}", a.to));
                }
                return Ok(attempt_line(&a));
            }
            UpdateAnswer::Confirm { warning, current } => (warning, current),
        };
        if !yes {
            match ask.as_deref_mut() {
                Some(ask) => {
                    if !ask(&format!("{warning}; update anyway? [y/N]")) {
                        bail!("not updated");
                    }
                }
                None => bail!("{warning}; add --yes to update anyway"),
            }
        }
        confirmed = Some(current);
    }
    bail!("the installed release kept changing while you confirmed; run this again")
}

/// `dat worker update apply <id>`: the apply unit's command (decision 11). Its outcome goes to stderr, the unit's
/// journal. An ending recorded in state.json is a success of the unit; only an unrecorded one is an error.
pub async fn apply_cli(root: &Path, attempt: &str) -> anyhow::Result<()> {
    use crate::update::apply::Applied;
    match crate::update::apply::apply_cli(root, attempt).await? {
        Applied::Committed => eprintln!("attempt {attempt}: committed"),
        Applied::Failed(why) => eprintln!("attempt {attempt}: failed: {why}"),
        Applied::RolledBack(why) => eprintln!("attempt {attempt}: rolled back: {why}"),
        Applied::Repair(why) => eprintln!("attempt {attempt}: needs a manual repair: {why}"),
        Applied::NotOpen => eprintln!("attempt {attempt}: not open any more; nothing to do"),
    }
    Ok(())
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
    use crate::worker::connector::ctl::UpdateAnswer;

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
        assert_eq!(v["e2e_hooks"], crate::worker::e2e::hooks());
        if !crate::worker::e2e::hooks() {
            assert_eq!(v["e2e_hooks"], false, "the release workflow's jq requires it");
        }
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

    #[test]
    fn status_text_describes_the_attempt() {
        use crate::update::state::{self, Attempt, By, Mode, State, Step};
        use crate::update::sys::UPDATE_UNIT;
        use crate::update::testing::FakeSystemd;

        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().join("home") };
        let root = d.path().join("root");
        state::write(&l, &State {
            root: Some(root.clone()), current: Some("0.1.0".into()),
            attempt: Some(Attempt { id: "1-0a0b0c0d".into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::Draining,
                mode: Mode::Optional, by: By::Owner, started_at: 5, staged: vec![], back: false, waiting_for: None, last_error: None }),
            ..Default::default()
        }).unwrap();
        let mut sys = FakeSystemd::new(d.path().join("units"));
        sys.linger = Some(false);
        sys.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let text = status_text(&root, &l, &sys, false).unwrap();
        assert!(text.contains("current 0.1.0"), "{text}");
        assert!(text.contains("updating to 0.2.0: waiting for an idle moment"), "{text}");
        // The engine records the running count in both modes; the text says what each waits for.
        let busy = |mode| Attempt { id: "1-0a0b0c0d".into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::Draining, mode, by: By::Owner,
            started_at: 5, staged: vec![], back: false, waiting_for: Some(1), last_error: None };
        assert!(attempt_line(&busy(Mode::Optional)).starts_with("updating to 0.2.0: waiting for an idle moment (1 job(s) running)"));
        assert!(attempt_line(&busy(Mode::Needed)).starts_with("updating to 0.2.0: waiting for 1 running job(s) to end"));
        assert!(text.contains("dat-worker-update is active"), "{text}");
        assert!(text.contains(crate::worker::connector::cli::linger_line(Some(false))), "{text}");
        assert!(!text.contains("automatic updates are off"), "{text}");
        let profile = root.join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, "update:\n  source: http://mirror.lan/dat\n").unwrap();
        let text = status_text(&root, &l, &sys, false).unwrap();
        assert!(text.contains("automatic updates are off: update.source \"http://mirror.lan/dat\": must be https://"), "{text}");

        // `--json`: state.json alone, and no systemd call at all.
        let quiet = FakeSystemd::new(d.path().join("units"));
        let json: serde_json::Value = serde_json::from_str(&status_text(&root, &l, &quiet, true).unwrap()).unwrap();
        assert_eq!(json["current"], "0.1.0");
        assert_eq!(json["attempt"]["step"], "draining");
        assert!(quiet.calls.lock().unwrap().is_empty());
    }

    /// What a connector whose `current` (0.1.0) doesn't allow going back answers: a `Confirm` until the request names
    /// that `current`.
    fn connector(to: String, confirmed: Option<String>, current: &str) -> UpdateAnswer {
        if confirmed.as_deref() != Some(current) {
            return UpdateAnswer::Confirm { warning: format!("{current} doesn't allow going back: {to} can't read what {current} wrote"),
                current: current.into() };
        }
        UpdateAnswer::Attempt(json!({"id": "1-0a0b0c0d", "to": to, "from": current, "step": "fetching", "mode": "optional", "by": "owner",
            "started_at": 1}))
    }

    #[tokio::test]
    async fn asked_based_downgrade_asks_first() {
        use crate::update::state::{self, State};

        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        state::write(&l, &State { current: Some("0.1.0".into()), asked: Some("0.0.9".into()), ..Default::default() }).unwrap();
        let sent = std::sync::Mutex::new(Vec::<(String, Option<String>)>::new());
        let request = |to: String, confirmed: Option<String>| {
            sent.lock().unwrap().push((to.clone(), confirmed.clone()));
            let answer = connector(to, confirmed, "0.1.0");
            async move { Ok(answer) }
        };

        // Without --allow-downgrade: refused before the connector hears of it (a local convenience).
        let e = update_in(&l, None, false, false, None, request).await.unwrap_err();
        assert!(format!("{e:#}").contains("0.0.9 is older than the installed 0.1.0: add --allow-downgrade"), "{e:#}");
        assert!(sent.lock().unwrap().is_empty());

        // With it: the connector's warning is asked; a no sends no confirmation.
        let asked = std::sync::Mutex::new(Vec::<String>::new());
        let mut no = |q: &str| {
            asked.lock().unwrap().push(q.into());
            false
        };
        assert!(update_in(&l, None, true, false, Some(&mut no), request).await.is_err());
        assert_eq!(*sent.lock().unwrap(), [("0.0.9".to_string(), None)]);
        let mut yes = |q: &str| {
            asked.lock().unwrap().push(q.into());
            true
        };
        let out = update_in(&l, None, true, false, Some(&mut yes), request).await.unwrap();
        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].contains("0.1.0 doesn't allow going back") && asked[1].contains("[y/N]"), "{asked:?}");
        // The exact target the owner said yes to, not whatever `asked` says later, confirmed for that `current`.
        assert_eq!(sent.lock().unwrap()[1..], [("0.0.9".to_string(), None), ("0.0.9".to_string(), Some("0.1.0".to_string()))]);
        assert!(out.contains("updating to 0.0.9"), "{out}");

        // No terminal and no --yes: refused, naming the flag.
        let e = update_in(&l, None, true, false, None, request).await.unwrap_err();
        assert!(format!("{e:#}").contains("0.1.0 doesn't allow going back") && format!("{e:#}").contains("--yes"), "{e:#}");
        // --yes answers the warning.
        sent.lock().unwrap().clear();
        update_in(&l, None, true, true, None, request).await.unwrap();
        assert_eq!(*sent.lock().unwrap(), [("0.0.9".to_string(), None), ("0.0.9".to_string(), Some("0.1.0".to_string()))]);
    }

    /// A commit between the owner's yes and the resend: the connector's `current` changed, so the owner is asked again.
    #[tokio::test]
    async fn a_commit_between_the_confirmation_and_the_send_asks_again() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        let calls = std::sync::Mutex::new(0);
        let request = |to: String, confirmed: Option<String>| {
            let mut n = calls.lock().unwrap();
            *n += 1;
            let current = if *n == 1 { "0.3.0" } else { "0.4.0" };
            let answer = connector(to, confirmed, current);
            async move { Ok(answer) }
        };
        let asked = std::sync::Mutex::new(Vec::<String>::new());
        let mut yes = |q: &str| {
            asked.lock().unwrap().push(q.into());
            true
        };
        let out = update_in(&l, Some("0.1.0".into()), true, false, Some(&mut yes), request).await.unwrap();
        assert!(out.contains("updating to 0.1.0"), "{out}");
        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].starts_with("0.3.0 doesn't allow going back") && asked[1].starts_with("0.4.0 doesn't allow going back"), "{asked:?}");
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn update_reads_repair_and_cancellations() {
        use crate::update::state::{self, Repair, State};

        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        let request = |to: String, _: Option<String>| async move {
            Ok(UpdateAnswer::Attempt(json!({"id": "1-0a0b0c0d", "to": to, "from": "0.1.0", "step": "fetching", "mode": "optional", "by": "owner",
                "started_at": 1, "cancelled": true})))
        };
        // Decision 17: no `--to`, no ask.
        let e = update_in(&l, None, false, false, None, request).await.unwrap_err();
        assert!(format!("{e:#}").contains("no laptop has asked for a release yet: `dat worker update --to <version>`"), "{e:#}");
        // An owner's `--to <current>` came back cancelled.
        let out = update_in(&l, Some("0.2.0".into()), false, false, None, request).await.unwrap();
        assert_eq!(out, "cancelled the update to 0.2.0");
        // `repair`: refused with the fix, the connector never asked.
        state::write(&l, &State { current: Some("0.2.0".into()), repair: Some(Repair { version: "0.2.0".into(), why: "no marker".into() }),
            ..Default::default() }).unwrap();
        let never = |_: String, _: Option<String>| async { Err(anyhow::anyhow!("the connector was asked")) };
        let e = update_in(&l, Some("0.3.0".into()), false, false, None, never).await.unwrap_err();
        assert!(format!("{e:#}").contains("run `dat worker setup --local` from a release tarball"), "{e:#}");
    }
}
