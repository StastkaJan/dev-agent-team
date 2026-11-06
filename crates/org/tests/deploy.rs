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

/// A POSIX shell that, unlike bash, runs no EXIT trap when a signal kills it: dash when installed, else `sh`.
fn posix_sh() -> &'static str {
    for p in ["/usr/bin/dash", "/bin/dash"] {
        if Path::new(p).exists() {
            return p;
        }
    }
    "sh"
}

/// Writes an executable stub that records its argv, then sends SIGINT to its parent shell and to itself, as a
/// Ctrl-C on the terminal reaches the whole foreground process group.
fn interrupting_stub(bin: &Path, name: &str, calls: &Path) {
    let p = bin.join(name);
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"{name} $*\" >> '{}'\nkill -INT $PPID\nkill -INT $$\nsleep 1\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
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

/// The `{ ... }` block opened by `open` (which ends in `{`), braces balanced; panics when absent.
fn braced<'a>(text: &'a str, open: &str) -> &'a str {
    let start = text.find(open).unwrap_or_else(|| panic!("no {open:?}")) + open.len();
    let mut depth = 1;
    for (i, c) in text[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &text[start..start + i];
                }
            }
            _ => {}
        }
    }
    panic!("{open:?} is never closed")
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
    // Both credential headers deleted in each site's own log block (decision 9): a worker pointed at
    // the org hostname by mistake still sends its room secret there.
    for site in ["relay.example.test {", "org.example.test {"] {
        let log = braced(braced(&caddy, site), "log {");
        for header in ["X-Dat-Relay-Secret", "Authorization"] {
            assert!(
                log.contains(&format!("request>headers>{header} delete")),
                "{site} {header}: {log}"
            );
        }
    }
    let install = std::fs::read_to_string(staged.join("install.sh")).unwrap();
    assert!(
        !install.contains("@PREFIX@") && !install.contains("@ETC@"),
        "every placeholder rendered"
    );
    assert!(install.contains("set -eu") && install.contains("trap 'rm -rf \"$S\"' EXIT"));
    // dash runs no EXIT trap when a signal kills it: the signals are turned into an exit.
    assert!(
        install.contains("trap 'exit 130' INT HUP TERM"),
        "{install}"
    );
    assert!(
        install.contains("systemctl try-restart systemd-journald@dat.service"),
        "{install}"
    );
    let journald = std::fs::read_to_string(staged.join("journald@dat.conf")).unwrap();
    assert!(
        journald.contains("MaxRetentionSec=14day") && journald.contains("MaxFileSec=1day"),
        "{journald}"
    );
    // Caddy rolls and cleans only on a write: a daily timer ages out an idle site's logs too.
    let timer = std::fs::read_to_string(staged.join("dat-caddy-logs.timer")).unwrap();
    assert!(
        timer.contains("OnCalendar=daily") && timer.contains("Persistent=true"),
        "{timer}"
    );
    let clean = std::fs::read_to_string(staged.join("dat-caddy-logs.service")).unwrap();
    assert!(
        // `-`: no failure before Caddy made the dir; no /dev: a swapped symlink can't point truncate at a device.
        clean.contains("Type=oneshot")
            && clean.contains("ReadWritePaths=-/var/log/caddy\n")
            && clean.contains("PrivateDevices=yes")
            && clean.contains("ConditionPathIsDirectory=/var/log/caddy"),
        "{clean}"
    );
    assert!(
        install.contains("systemctl enable --now dat-caddy-logs.timer"),
        "{install}"
    );
    assert_eq!(caddy.matches("roll_interval 24h").count(), 2, "{caddy}");
    assert_eq!(caddy.matches("roll_keep_for 336h").count(), 2, "{caddy}");
    for unit in [&relay, &org_unit] {
        for line in [
            "CapabilityBoundingSet=\n",
            "PrivateDevices=yes",
            "ProtectKernelTunables=yes",
            "ProtectKernelModules=yes",
            "ProtectKernelLogs=yes",
            "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
            "SystemCallFilter=@system-service",
        ] {
            assert!(unit.contains(line), "{line:?} missing in {unit}");
        }
    }
    assert_eq!(
        std::fs::read_to_string(staged.join("relay.key"))
            .unwrap()
            .trim(),
        "dry-run",
        "never a real key in a dry run"
    );
    std::fs::remove_dir_all(staged).unwrap();
}

/// The cleanup's own commands, run on a temp dir in place of /var/log/caddy: rolled dat logs older than
/// 14 days go, an active log idle for 14 days is emptied (Caddy keeps it open), newer ones and other
/// sites' logs stay.
#[test]
fn the_log_cleanup_ages_out_idle_logs() {
    let unit =
        std::fs::read_to_string(repo().join("deploy/org-relay/dat-caddy-logs.service")).unwrap();
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_str().unwrap();
    let old = "202601010000";
    let files = [
        ("dat-relay.log", true),
        ("dat-org.log", false),
        ("dat-relay-2026-01-01T00-00-00.000.log.gz", true),
        ("dat-org-2026-01-02T00-00-00.000.log", true),
        ("dat-org-2099-01-01T00-00-00.000.log", false),
        ("other.log", true),
    ];
    for (name, aged) in files {
        let p = d.path().join(name);
        std::fs::write(&p, "203.0.113.7 GET /\n").unwrap();
        if aged {
            assert!(Command::new("touch")
                .args(["-t", old])
                .arg(&p)
                .status()
                .unwrap()
                .success());
        }
    }
    let execs: Vec<_> = unit
        .lines()
        .filter_map(|l| l.strip_prefix("ExecStart="))
        .collect();
    assert_eq!(execs.len(), 2, "{unit}");
    for e in execs {
        let cmd = e.replace("/var/log/caddy", dir);
        let out = Command::new("sh").args(["-c", &cmd]).output().unwrap();
        assert!(
            out.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let left = |n: &str| std::fs::read_to_string(d.path().join(n)).ok();
    assert_eq!(
        left("dat-relay.log").as_deref(),
        Some(""),
        "an idle active log is emptied, not unlinked"
    );
    assert!(
        left("dat-org.log").is_some_and(|t| !t.is_empty()),
        "a fresh active log stays"
    );
    assert!(
        left("dat-relay-2026-01-01T00-00-00.000.log.gz").is_none()
            && left("dat-org-2026-01-02T00-00-00.000.log").is_none()
    );
    assert!(
        left("dat-org-2099-01-01T00-00-00.000.log").is_some(),
        "a recent rolled log stays"
    );
    assert!(
        left("other.log").is_some_and(|t| !t.is_empty()),
        "another site's log is not dat's"
    );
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
        assert!(
            log.contains("useradd ") && log.contains("systemctl "),
            "{log}"
        );
        if !fail {
            assert!(
                log.contains("systemctl try-restart systemd-journald@dat.service"),
                "a changed journald@dat.conf takes effect: {log}"
            );
            assert!(
                log.lines().any(|l| l.starts_with("install ")
                    && l.contains("/dat-caddy-logs.service")
                    && l.contains("/dat-caddy-logs.timer")
                    && l.ends_with("/etc/systemd/system/")),
                "the log cleanup's units are installed: {log}"
            );
            assert!(
                log.contains("systemctl enable --now dat-caddy-logs.timer"),
                "{log}"
            );
        }
        let installs: Vec<_> = log
            .lines()
            .filter(|l| l.starts_with("install ") && !l.starts_with("install -d"))
            .collect();
        assert!(installs.len() >= 5, "{log}");
        for line in installs {
            let srcs: Vec<_> = line
                .split(' ')
                .filter(|w| {
                    w.starts_with('/') && !w.starts_with("/opt/x") && !w.starts_with("/etc")
                })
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
fn an_interrupted_installer_still_removes_its_dir() {
    // A Ctrl-C (SIGINT to the foreground group) in the middle of the install: the staged dir and its key go.
    let d = tempfile::tempdir().unwrap();
    let staged = stage_dry_run(d.path());
    let (path, calls) = installer_stubs(d.path(), false);
    interrupting_stub(&d.path().join("installer-bin"), "useradd", &calls);
    let out = Command::new(posix_sh())
        .arg(staged.join("install.sh"))
        .env_clear()
        .env("PATH", path)
        .current_dir(d.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let log = std::fs::read_to_string(&calls).unwrap();
    assert!(
        log.contains("useradd ") && !log.contains("systemctl "),
        "{log}"
    );
    assert!(!staged.exists(), "the staging dir and its key are removed");
}

/// The remote command of the dry run's `+ ssh -t -- deploy@host.test '<command>'` line, unquoted.
fn printed_install_command(text: &str) -> String {
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("+ ssh -t -- deploy@host.test "))
        .unwrap_or_else(|| panic!("no install line in {text}"));
    let cmd = line
        .strip_prefix('\'')
        .and_then(|l| l.strip_suffix('\''))
        .unwrap_or_else(|| panic!("not one single-quoted word: {line}"));
    assert!(!cmd.contains('\''), "{cmd}");
    cmd.to_string()
}

#[test]
fn the_printed_remote_commands_run_as_printed_and_always_clean_up() {
    // The dry run prints the remote commands quoted so that pasting them runs them, with the staging dir as
    // "$HOME/.dat-deploy.DRYRUN" (expanded on the host). The install wrapper removes that dir whether sudo succeeds,
    // fails, or is interrupted by a Ctrl-C (which ssh -t delivers to the remote foreground group).
    let d = tempfile::tempdir().unwrap();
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
            d.path().join("relay.key").to_str().unwrap(),
        ],
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("+ scp -rq -- ") && text.contains(" deploy@host.test:.dat-deploy.DRYRUN/"),
        "{text}"
    );
    assert!(
        text.contains(
            "+ ssh -- deploy@host.test 'umask 077 && mktemp -d \"$HOME/.dat-deploy.XXXXXX\"'"
        ),
        "{text}"
    );
    let cmd = printed_install_command(&text);
    assert!(
        cmd.contains("sudo sh \"$HOME/.dat-deploy.DRYRUN/install.sh\""),
        "{cmd}"
    );
    std::fs::remove_dir_all(staged_dir(&text)).unwrap();

    for sudo in ["exit 0", "exit 3", "interrupt"] {
        let home = d.path().join("home");
        let remote = home.join(".dat-deploy.DRYRUN");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::write(remote.join("relay.key"), "k").unwrap();
        let bin = d.path().join("remote-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let calls = d.path().join("remote-calls");
        match sudo {
            "interrupt" => interrupting_stub(&bin, "sudo", &calls),
            "exit 0" => stub(&bin, "sudo", &calls, 0),
            _ => stub(&bin, "sudo", &calls, 3),
        }
        let out = Command::new(posix_sh())
            .arg("-c")
            .arg(&cmd)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", &home)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), sudo == "exit 0", "{sudo}");
        if sudo == "exit 3" {
            assert_eq!(out.status.code(), Some(3));
        }
        let log = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(
            log.trim(),
            format!("sudo sh {}/install.sh", remote.display()),
            "{sudo}"
        );
        assert!(
            !remote.exists(),
            "the remote staging dir is removed ({sudo})"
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
        ("--host", "u@-oProxyCommand=x"),
        ("--host", "u@h:22"),
        ("--host", "a@b@c"),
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
    assert!(
        help.status.success() && String::from_utf8_lossy(&help.stdout).contains("--relay-domain")
    );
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
        out.status.success()
            && text.contains("+ ssh -- flag@host.test")
            && !text.contains("cfg@host.test"),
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
