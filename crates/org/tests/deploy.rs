//! `scripts/deploy-org-relay.sh`: only ever run with `--dry-run`, with stub `ssh`, `scp`, `cargo`, `sudo`,
//! `systemctl` and `rsync` first on PATH that record their argv and fail; the staged `install.sh` runs locally
//! against stub `id`, `useradd`, `install` and `systemctl`.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn stub(bin: &Path, name: &str, calls: &Path, exit: i32) {
    let p = bin.join(name);
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"{name} $*\" >> '{}'\nexit {exit}\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A PATH whose ssh, scp, cargo, sudo, systemctl and rsync record their argv in `calls` and fail.
fn stubs(dir: &Path) -> (String, PathBuf) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = dir.join("calls");
    for c in ["ssh", "scp", "cargo", "sudo", "systemctl", "rsync"] {
        stub(&bin, c, &calls, 1);
    }
    (format!("{}:/usr/bin:/bin", bin.display()), calls)
}

/// Stub `id` (exit 1: the users are missing), `useradd`, `install` and `systemctl` (exit 1 when `fail`), recording
/// their argv in `<dir>/calls`; `/usr/bin:/bin` after them for `sh`, `dirname` and `rm`.
fn installer_stubs(dir: &Path, fail: bool) -> (String, PathBuf) {
    let bin = dir.join("installer-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = dir.join("calls");
    stub(&bin, "id", &calls, 1);
    stub(&bin, "useradd", &calls, 0);
    stub(&bin, "install", &calls, 0);
    stub(&bin, "systemctl", &calls, i32::from(fail));
    (format!("{}:/usr/bin:/bin", bin.display()), calls)
}

fn deploy(dir: &Path, args: &[&str]) -> std::process::Output {
    let (path, _) = stubs(dir);
    Command::new("bash")
        .arg(repo().join("scripts/deploy-org-relay.sh"))
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir)
        .current_dir(repo())
        .output()
        .unwrap()
}

fn staged_dir(text: &str) -> PathBuf {
    PathBuf::from(
        text.lines()
            .find_map(|l| l.strip_prefix("staged: "))
            .unwrap_or_else(|| panic!("no staged: line in {text}")),
    )
}

/// The dry run of `a_dry_run_renders_everything_and_calls_nothing`; returns the staged dir.
fn stage_dry_run(dir: &Path) -> PathBuf {
    let key = dir.join("relay.key");
    let out = deploy(
        dir,
        &[
            "--dry-run",
            "--no-build",
            "--host",
            "deploy@host.test",
            "--relay-domain",
            "relay.example.test",
            "--org-domain",
            "org.example.test",
            "--key-file",
            key.to_str().unwrap(),
            "--prefix",
            "/opt/x",
            "--etc",
            "/etc/x",
        ],
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    staged_dir(&text)
}

#[test]
fn a_dry_run_renders_everything_and_calls_nothing() {
    let d = tempfile::tempdir().unwrap();
    let key = d.path().join("relay.key");
    let out = deploy(
        d.path(),
        &[
            "--dry-run",
            "--no-build",
            "--host",
            "deploy@host.test",
            "--relay-domain",
            "relay.example.test",
            "--org-domain",
            "org.example.test",
            "--key-file",
            key.to_str().unwrap(),
            "--prefix",
            "/opt/x",
            "--etc",
            "/etc/x",
        ],
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !d.path().join("calls").exists(),
        "a stub was called: {:?}",
        std::fs::read_to_string(d.path().join("calls"))
    );
    assert!(
        text.contains("+ ssh -- deploy@host.test") && text.contains("+ scp -rq --"),
        "{text}"
    );
    assert!(
        text.contains("admin relay-key"),
        "the key would be created: {text}"
    );
    assert!(!key.exists(), "a dry run writes no key");
    let staged = staged_dir(&text);
    let relay = std::fs::read_to_string(staged.join("dat-relay.service")).unwrap();
    assert!(relay.contains("ExecStart=/opt/x/bin/dat-relay serve --listen 127.0.0.1:8787 --trust-forwarded --admission-url http://127.0.0.1:8788/v1/relay/admission"), "{relay}");
    assert!(relay.contains("LoadCredential=relay.key:/etc/x/relay.key"));
    assert!(
        relay.contains("User=dat-relay") && relay.contains("InaccessiblePaths=/var/lib/dat-org"),
        "{relay}"
    );
    let org_unit = std::fs::read_to_string(staged.join("dat-org.service")).unwrap();
    assert!(
        org_unit.contains("User=dat-org") && org_unit.contains("--trusted-proxy 127.0.0.1"),
        "{org_unit}"
    );
    let caddy = std::fs::read_to_string(staged.join("Caddyfile.example")).unwrap();
    assert!(
        caddy.contains("read_body 10s")
            && caddy.contains("request_buffers")
            && caddy.contains("max_size"),
        "{caddy}"
    );
    assert!(
        caddy.contains("header_up X-Forwarded-For {remote_host}"),
        "{caddy}"
    );
    assert!(caddy.contains("relay.example.test {") && caddy.contains("org.example.test {"));
    assert!(
        caddy.contains("request>headers>X-Dat-Relay-Secret delete")
            && caddy
                .matches("request>headers>Authorization delete")
                .count()
                == 2
    );
    let install = std::fs::read_to_string(staged.join("install.sh")).unwrap();
    assert!(
        !install.contains("@PREFIX@") && !install.contains("@ETC@"),
        "every placeholder rendered"
    );
    assert!(install.contains("set -eu") && install.contains("trap 'rm -rf \"$S\"' EXIT"));
    assert_eq!(
        std::fs::read_to_string(staged.join("relay.key"))
            .unwrap()
            .trim(),
        "dry-run",
        "never a real key in a dry run"
    );
    std::fs::remove_dir_all(staged).unwrap();
}

#[test]
fn a_dry_run_never_stages_an_existing_key() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("relay.key"), "the real key").unwrap();
    let staged = stage_dry_run(d.path());
    assert_eq!(
        std::fs::read_to_string(staged.join("relay.key"))
            .unwrap()
            .trim(),
        "dry-run"
    );
    assert!(!d.path().join("calls").exists());
    std::fs::remove_dir_all(staged).unwrap();
}

#[test]
fn a_copied_installer_outside_a_staging_dir_deletes_nothing() {
    // install.sh copied alone into an unrelated dir (no `.dat-deploy-stage`): exits 1, the dir and its other files
    // stay, and no stub was called.
    let d = tempfile::tempdir().unwrap();
    let staged = stage_dry_run(d.path());
    let elsewhere = d.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep"), "x").unwrap();
    std::fs::copy(staged.join("install.sh"), elsewhere.join("install.sh")).unwrap();
    let (path, calls) = installer_stubs(d.path(), false);
    let out = Command::new("sh")
        .arg(elsewhere.join("install.sh"))
        .env_clear()
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(elsewhere.join("keep").exists() && elsewhere.join("install.sh").exists());
    assert!(!calls.exists());
    std::fs::remove_dir_all(staged).unwrap();
}

#[test]
fn the_installer_uses_its_own_dir_and_always_removes_it() {
    // Stage with a dry run, then run the staged install.sh from an unrelated cwd with stub id/useradd/install/
    // systemctl that record their argv (and `install` exits 0, `systemctl` exits 0): every `install` source operand
    // is an absolute path inside the staged dir, and the staged dir (with its key) is gone afterwards. A second run
    // whose `systemctl` stub exits 1 fails and still leaves no staged dir.
    let d = tempfile::tempdir().unwrap();
    for fail in [false, true] {
        let staged = stage_dry_run(d.path());
        let (path, calls) = installer_stubs(d.path(), fail);
        let out = Command::new("sh")
            .arg(staged.join("install.sh"))
            .env_clear()
            .env("PATH", path)
            .current_dir(d.path())
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            !fail,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let log = std::fs::read_to_string(&calls).unwrap();
        assert!(log.contains("useradd ") && log.contains("systemctl "), "{log}");
        let installs: Vec<_> = log
            .lines()
            .filter(|l| l.starts_with("install ") && !l.starts_with("install -d"))
            .collect();
        assert!(installs.len() >= 5, "{log}");
        for line in installs {
            let srcs: Vec<_> = line
                .split(' ')
                .filter(|w| w.starts_with('/') && !w.starts_with("/opt/x") && !w.starts_with("/etc"))
                .collect();
            assert!(!srcs.is_empty(), "{line}");
            assert!(
                srcs.iter().all(|s| s.starts_with(staged.to_str().unwrap())),
                "{line}"
            );
        }
        assert!(
            !staged.exists(),
            "the staging dir and its key are removed (fail={fail})"
        );
        std::fs::remove_file(calls).unwrap();
    }
}

#[test]
fn unsafe_paths_and_hosts_are_refused() {
    let d = tempfile::tempdir().unwrap();
    for (flag, v) in [
        ("--prefix", "/opt/dat release"),
        ("--prefix", "/opt/$(id)"),
        ("--etc", "relative"),
        ("--host", "-oProxyCommand=x"),
        ("--org-port", "0"),
        ("--relay-port", "65536"),
    ] {
        let mut a = vec![
            "--dry-run",
            "--no-build",
            "--host",
            "h.test",
            "--relay-domain",
            "r.test",
            "--org-domain",
            "o.test",
            "--key-file",
            "/tmp/k",
        ];
        a.extend([flag, v]);
        let out = deploy(d.path(), &a);
        assert!(!out.status.success(), "{flag} {v}");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("staged: "),
            "{flag} {v}"
        );
    }
    assert!(!d.path().join("calls").exists());
    let help = deploy(d.path(), &["--help"]);
    assert!(help.status.success() && String::from_utf8_lossy(&help.stdout).contains("--relay-domain"));
}

#[test]
fn missing_arguments_and_bad_domains_are_refused_before_anything_runs() {
    let d = tempfile::tempdir().unwrap();
    let out = deploy(d.path(), &["--dry-run", "--no-build"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--host"));
    let out = deploy(
        d.path(),
        &[
            "--dry-run",
            "--no-build",
            "--host",
            "h",
            "--relay-domain",
            "bad domain",
            "--org-domain",
            "o.test",
            "--key-file",
            "/tmp/k",
        ],
    );
    assert!(!out.status.success());
    assert!(!d.path().join("calls").exists());
}

#[test]
fn a_config_file_works_and_flags_override_it() {
    let d = tempfile::tempdir().unwrap();
    let cfg = d.path().join("deploy.env");
    std::fs::write(
        &cfg,
        format!(
            "# a comment\nHOST=cfg@host.test\nRELAY_DOMAIN=r.test\nORG_DOMAIN=o.test\nKEY_FILE={}/k\nRELAY_PORT=9000\n",
            d.path().display()
        ),
    )
    .unwrap();
    let out = deploy(
        d.path(),
        &[
            "--dry-run",
            "--no-build",
            "--config",
            cfg.to_str().unwrap(),
            "--host",
            "flag@host.test",
        ],
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("+ ssh -- flag@host.test") && !text.contains("cfg@host.test"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A config file is data: an unknown key, or a command, is refused and never run.
    std::fs::write(
        &cfg,
        format!(
            "HOST=h.test\nRELAY_DOMAIN=r.test\nORG_DOMAIN=o.test\nKEY_FILE=/tmp/k\ntouch {}/pwned\n",
            d.path().display()
        ),
    )
    .unwrap();
    assert!(!deploy(
        d.path(),
        &["--dry-run", "--no-build", "--config", cfg.to_str().unwrap()]
    )
    .status
    .success());
    std::fs::write(
        &cfg,
        format!(
            "HOST=h.test\nRELAY_DOMAIN=r.test\nORG_DOMAIN=o.test\nKEY_FILE=/tmp/k\nPATH=$(touch {}/pwned)\n",
            d.path().display()
        ),
    )
    .unwrap();
    assert!(!deploy(
        d.path(),
        &["--dry-run", "--no-build", "--config", cfg.to_str().unwrap()]
    )
    .status
    .success());
    assert!(!d.path().join("pwned").exists());
    let staged = staged_dir(&text);
    assert!(std::fs::read_to_string(staged.join("dat-relay.service"))
        .unwrap()
        .contains("127.0.0.1:9000"));
    std::fs::remove_dir_all(staged).unwrap();
}

#[test]
fn nothing_names_a_real_domain_or_host() {
    for f in [
        "scripts/deploy-org-relay.sh",
        "deploy/org-relay/dat-org.service.in",
        "deploy/org-relay/dat-relay.service.in",
        "deploy/org-relay/Caddyfile.example.in",
        "deploy/org-relay/deploy.env.example",
    ] {
        let t = std::fs::read_to_string(repo().join(f)).unwrap();
        for bad in [".com", ".io", ".net", ".org ", ".dev"] {
            assert!(!t.contains(bad), "{f} contains {bad:?}");
        }
    }
}
