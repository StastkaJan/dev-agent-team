use super::*;

#[test]
fn the_connector_unit_is_ordered_after_the_daemon_and_never_starts_it() {
    let u = connector_unit("/usr/bin/dat", "/home/o/dat-worker", None);
    assert!(u.contains("Wants=dat-worker.service") && u.contains("After=dat-worker.service"), "{u}");
    assert!(u.contains("ExecStart=/usr/bin/dat --root /home/o/dat-worker worker connector serve\n"), "{u}");
    assert!(u.contains("Restart=on-failure") && u.contains("WantedBy=default.target"));
}

#[test]
fn setup_contexts_are_plain_reproducible_tars() {
    let files = [("Dockerfile", 0o644, b"FROM x\n".as_slice()), ("dat-proxy", 0o755, b"\x7fELF".as_slice())];
    let a = ustar(&files);
    assert_eq!(a, ustar(&files));
    assert_eq!(a.len() % 512, 0);
    let dir = tempfile::tempdir().unwrap();
    let tar = dir.path().join("c.tar");
    std::fs::write(&tar, &a).unwrap();
    let out = std::process::Command::new("tar").arg("-tvf").arg(&tar).output().unwrap();
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(list.contains("-rw-r--r--") && list.contains("Dockerfile") && list.contains("-rwxr-xr-x") && list.contains("dat-proxy"), "{list}");
    let x = std::process::Command::new("tar").arg("-xOf").arg(&tar).arg("Dockerfile").output().unwrap();
    assert_eq!(x.stdout, b"FROM x\n");
}

#[test]
fn every_copy_source_of_a_setup_dockerfile_is_in_its_context() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bin = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(bin.path(), b"proxy").unwrap();
    for image in crate::worker::status::SETUP_IMAGES {
        let tar = context_for(&root, image, bin.path()).unwrap().tar;
        let (mut names, mut off) = (Vec::new(), 0);
        while off + 512 <= tar.len() && tar[off] != 0 {
            let h = &tar[off..off + 512];
            names.push(String::from_utf8_lossy(&h[..100]).trim_end_matches('\0').to_string());
            let size = usize::from_str_radix(String::from_utf8_lossy(&h[124..135]).trim(), 8).unwrap();
            off += 512 + size.div_ceil(512) * 512;
        }
        let dockerfile = {
            let out = tempfile::tempdir().unwrap();
            let f = out.path().join("c.tar");
            std::fs::write(&f, &tar).unwrap();
            let x = std::process::Command::new("tar").arg("-xOf").arg(&f).arg("Dockerfile").output().unwrap();
            String::from_utf8(x.stdout).unwrap()
        };
        for line in dockerfile.lines().map(str::trim) {
            let mut words = line.split_whitespace();
            if !matches!(words.next().map(str::to_ascii_uppercase).as_deref(), Some("COPY" | "ADD")) {
                continue;
            }
            let args: Vec<&str> = words.collect();
            if args.iter().any(|a| a.starts_with("--from=")) {
                continue;
            }
            let paths: Vec<&str> = args.into_iter().filter(|a| !a.starts_with("--")).collect();
            let (_dest, sources) = paths.split_last().unwrap();
            for src in sources {
                let src = src.trim_start_matches("./");
                let present = src == "." || names.iter().any(|n| n == src || n.starts_with(&format!("{src}/")));
                assert!(present, "{image}: Dockerfile copies {src}, the context has only {names:?}");
            }
        }
    }
}

#[test]
fn each_setup_image_has_a_context_from_this_checkout() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bin = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(bin.path(), b"proxy").unwrap();
    for image in crate::worker::status::SETUP_IMAGES {
        let c = context_for(&root, image, bin.path()).unwrap();
        assert_eq!(c.digest, crate::worker::digest(&c.tar), "{image}");
        assert!(c.tar.windows(10).any(|w| w == b"Dockerfile"), "{image}");
    }
    let proxy = context_for(&root, "dat/proxy", bin.path()).unwrap();
    assert!(proxy.tar.windows(9).any(|w| w == b"dat-proxy"));
    assert!(context_for(&root, "atlas-app", bin.path()).is_err());
}

#[test]
fn the_newest_candidate_binary_wins() {
    let dir = tempfile::tempdir().unwrap();
    let (stat, beside, gone) = (dir.path().join("static"), dir.path().join("beside"), dir.path().join("gone"));
    let at = |p: &Path, secs: u64| {
        std::fs::write(p, b"bin").unwrap();
        std::fs::File::options().write(true).open(p).unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    };
    at(&stat, 1_000);
    at(&beside, 2_000);
    assert_eq!(newest([stat.clone(), beside.clone(), gone.clone()]), Some(beside.clone()), "the fresher build beside dat");
    at(&stat, 3_000);
    assert_eq!(newest([stat.clone(), beside.clone()]), Some(stat.clone()), "a fresh static build");
    at(&beside, 3_000);
    assert_eq!(newest([stat.clone(), beside.clone()]), Some(stat.clone()), "a tie: the first");
    assert_eq!(newest([gone.clone(), dir.path().to_path_buf()]), None, "neither missing files nor directories");
}

#[test]
fn a_binary_needing_a_newer_glibc_than_the_image_is_refused() {
    let root = tempfile::tempdir().unwrap();
    crate::worker::testing::laptop_with_images(root.path());
    let mcp = root.path().join("images/mcp/dat-mcp");
    std::fs::write(&mcp, crate::worker::elf::fixture(&[("libc.so.6", &["GLIBC_2.2.5", "GLIBC_2.38"])])).unwrap();
    let e = format!("{:#}", prebuilt_binary(root.path(), "dat/mcp").unwrap_err());
    assert_eq!(e, format!("{} needs glibc 2.38, but the dat/mcp image runs Debian bookworm (glibc 2.36): \
            build static binaries with `scripts/build-static.sh`", mcp.display()));
    std::fs::write(&mcp, crate::worker::elf::fixture(&[("libc.so.6", &["GLIBC_2.36"])])).unwrap();
    assert_eq!(prebuilt_binary(root.path(), "dat/mcp").unwrap(), mcp, "bookworm's own glibc");
    std::fs::write(&mcp, crate::worker::elf::fixture(&[])).unwrap();
    assert_eq!(prebuilt_binary(root.path(), "dat/mcp").unwrap(), mcp, "a static binary");
    assert_eq!(prebuilt_binary(root.path(), "dat/proxy").unwrap(), root.path().join("images/proxy/dat-proxy"), "not an ELF: left to the build");
}

#[test]
fn the_prebuilt_glibc_is_the_prebuilt_dockerfiles_debian() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_eq!(PREBUILT_GLIBC.to_string(), "2.36", "bookworm's glibc");
    for f in ["images/mcp/prebuilt.Dockerfile", "images/proxy/prebuilt.Dockerfile"] {
        let d = std::fs::read_to_string(root.join(f)).unwrap();
        assert!(d.lines().any(|l| l.trim() == "FROM debian:bookworm-slim"), "{f}: a new base needs PREBUILT_GLIBC changed");
    }
}

#[test]
fn the_mcp_context_carries_the_prebuilt_binary() {
    let root = tempfile::tempdir().unwrap();
    crate::worker::testing::laptop_with_images(root.path());
    let bin = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(bin.path(), b"mcp").unwrap();
    let c = context_for(root.path(), "dat/mcp", bin.path()).unwrap();
    assert!(c.tar.windows(7).any(|w| w == b"dat-mcp"));
    assert_ne!(c.digest, context_for(root.path(), "dat/proxy", bin.path()).unwrap().digest);
}

/// What `dat` gets when a login shell (`sh` here) runs `remote`, the string ssh sends, with
/// HOME=/h and `dat` at `dat_rel` under it (a stub that prints its arguments).
fn remote_args(remote: &str, dat_rel: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let stub = tmp.path().join(dat_rel);
    std::fs::create_dir_all(stub.parent().unwrap()).unwrap();
    crate::worker::testing::write_script(&stub, "#!/bin/sh\nprintf '%s|' \"$@\"\n");
    // `~` is /h in the script; the stub lives at <tmp>/<dat_rel>, reached through PATH or HOME.
    let home = tmp.path().to_str().unwrap();
    let out = std::process::Command::new("sh").arg("-c").arg(remote).env("HOME", home)
        .env("PATH", format!("{home}:{}", std::env::var("PATH").unwrap_or_default())).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).replace(home, "/h")
}

#[test]
fn setup_builds_through_the_owners_shell() {
    let w: crate::profile::Worker = serde_yaml::from_str("{ssh: 'mrc@desk:2222', root: ~/w}").unwrap();
    let a = build_argv(&w, "dat/box", "0123456789abcdef").unwrap();
    // ssh's login shell gets `sh -c <script>`; the inner sh expands the tilde.
    assert_eq!(a.last().unwrap(), "sh -c ''\\''dat'\\'' --root ~/w worker setup-image '\\''dat/box'\\'' '\\''0123456789abcdef'\\'''");
    assert_eq!(remote_args(a.last().unwrap(), "dat"), "--root|/h/w|worker|setup-image|dat/box|0123456789abcdef|", "the tilde expands there");
    assert_eq!(a[..a.len() - 1], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", "2222", "--", "mrc@desk"]);
    let lo: crate::profile::Worker = serde_yaml::from_str("{root: /tmp/w, command: [/x/dat, worker, rpc, --root, /tmp/w]}").unwrap();
    assert_eq!(build_argv(&lo, "dat/egress", "0123456789abcdef").unwrap(),
        ["sh", "-c", "'/x/dat' --root /tmp/w worker setup-image 'dat/egress' '0123456789abcdef'"]);
    let bad: crate::profile::Worker = serde_yaml::from_str("{root: '/tmp/w;rm -rf x', command: [/x/dat, worker, rpc]}").unwrap();
    assert!(build_argv(&bad, "dat/box", "0123456789abcdef").is_none(), "an unchecked root never reaches a shell");
}

#[tokio::test]
async fn setup_refuses_a_paired_worker_and_names_the_local_command() {
    let tmp = tempfile::tempdir().unwrap();
    crate::profile::test_bundle(tmp.path(), "workers:\n  desk: {root: /w, paired: {key: AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=, direct: 'h:1'}}\n", "{}\n");
    let p = crate::profile::load(tmp.path(), "t").unwrap();
    let mut lines = vec![];
    assert!(!run(tmp.path(), &p, "desk", &Opts::default(), &mut |v| lines.push(v)).await.unwrap());
    let detail = lines.last().unwrap()["detail"].as_str().unwrap().to_string();
    assert!(detail.contains("paired worker") && detail.contains("dat worker setup --local"), "{detail}");
}

#[tokio::test]
async fn a_loopback_worker_builds_a_shipped_context() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::worker::testing::write_script(&bin.join("docker"),
        "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nd=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >> \"$d/docker.log\"\ncat > \"$d/ctx.tar\"\necho '#1 step one'\nexit ${FAIL:-0}\n");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let root = tmp.path().join("worker");
    let dat = crate::worker::testing::test_dat_exe();
    let w: crate::profile::Worker = serde_yaml::from_str(&format!("{{root: {r}, command: [{d}, worker, rpc, --root, {r}]}}",
        r = root.display(), d = dat.display())).unwrap();
    let tar = ustar(&[("Dockerfile", 0o644, b"FROM alpine:3.20\n".as_slice())]);
    let ctx = Context { image: "dat/agent-base".into(), digest: crate::worker::digest(&tar), tar };
    let cmd = |fail: &str, digest: &str| {
        let a = build_argv(&w, &ctx.image, digest).unwrap();
        let mut c = tokio::process::Command::new(&a[0]);
        c.args(&a[1..]).env("PATH", &path).env("FAIL", fail);
        c
    };
    let got = std::sync::Mutex::new(Vec::new());
    let emit = |l: &str| got.lock().unwrap().push(l.to_string());
    build_with(cmd("0", &ctx.digest), &ctx, &[], &emit).await.unwrap();
    build_with(cmd("0", &ctx.digest), &ctx, &["step one".into()], &emit).await.unwrap();
    assert_eq!(got.into_inner().unwrap(), ["#1 step one", "#1 <redacted>"], "build lines are redacted too");
    assert_eq!(std::fs::read(bin.join("ctx.tar")).unwrap(), ctx.tar, "the context reached docker build's stdin");
    let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
    assert!(log.contains(&format!("--label dat.setup={} ", ctx.digest)) && log.trim_end().ends_with("-t dat/agent-base -"), "{log}");
    let quiet = |_: &str| {};
    let e = build_with(cmd("1", &ctx.digest), &ctx, &["agent-base".into()], &quiet).await.unwrap_err().to_string();
    assert!(e.contains("the build of dat/agent-base on the worker failed") && e.contains("docker build of dat/<redacted> failed"), "{e}");
    let e = build_with(cmd("0", "0123456789abcdef"), &ctx, &[], &quiet).await.unwrap_err().to_string();
    assert!(e.contains("doesn't match its digest"), "{e}");
}

fn probe(dat_path: Option<&str>, version: Option<&str>, arch: &str) -> Probe {
    Probe { os: "Linux".into(), arch: arch.into(), home: "/home/u".into(), dat_path: dat_path.map(String::from),
        dat_version: version.map(String::from), root: Some("/home/u/dat-worker".into()), socket: false, home_real: Some("/home/u".into()) }
}

#[test]
fn the_probe_reads_eight_lines() {
    let p = parse_probe("Linux\nx86_64\n/home/u\n/home/u/.local/bin/dat\ndat 0.1.0\n/home/u/dat-worker\nsocket\n/home/u\n").unwrap();
    assert_eq!(p, Probe { socket: true, ..probe(Some("/home/u/.local/bin/dat"), Some("0.1.0"), "x86_64") });
    let none = parse_probe("Linux\naarch64\n/home/u\n-\n-\n-\n-\n-\n").unwrap();
    assert_eq!((none.dat_path, none.dat_version, none.root, none.socket, none.home_real), (None, None, None, false, None));
    assert!(parse_probe("Welcome!\nLinux\n").unwrap_err().to_string().contains("login shell"));
}

#[test]
fn dat_is_copied_only_to_its_own_places_and_for_the_same_arch() {
    let exe = "/laptop/dat";
    assert_eq!(plan_dat(&probe(Some("/usr/bin/dat"), Some("0.1.0"), "x86_64"), "0.1.0", "x86_64", exe), DatPlan::UpToDate);
    assert_eq!(plan_dat(&probe(None, None, "x86_64"), "0.1.0", "x86_64", exe), DatPlan::Copy("/home/u/.local/bin/dat".into()));
    assert_eq!(plan_dat(&probe(Some("/home/u/.local/bin/dat"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe),
        DatPlan::Copy("/home/u/.local/bin/dat".into()));
    assert_eq!(plan_dat(&probe(Some("/home/u/dat-worker/bin/dat"), None, "x86_64"), "0.1.0", "x86_64", exe),
        DatPlan::Copy("/home/u/dat-worker/bin/dat".into()));
    let DatPlan::Refuse(why) = plan_dat(&probe(Some("/usr/bin/dat"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe) else { panic!() };
    assert!(why.contains("/usr/bin/dat") && why.contains("doesn't replace it"), "{why}");
    let DatPlan::Refuse(why) = plan_dat(&probe(None, None, "aarch64"), "0.1.0", "x86_64", exe) else { panic!() };
    assert!(why.contains("aarch64") && why.contains("x86_64"), "{why}");
    let DatPlan::Refuse(why) = plan_dat(&Probe { home: String::new(), ..probe(None, None, "x86_64") }, "0.1.0", "x86_64", exe) else { panic!() };
    assert!(why.contains("$HOME"), "{why}");
}

#[test]
fn dat_in_local_bin_is_replaced_at_local_bin_dat_itself() {
    let exe = "/laptop/dat";
    // `/home` links to `/var/home`: `readlink -f` gives the resolved form.
    let linked = Probe { home_real: Some("/var/home/u".into()), root: Some("/var/home/u/dat-worker".into()),
        ..probe(Some("/var/home/u/.local/bin/dat"), Some("0.0.9"), "x86_64") };
    assert_eq!(plan_dat(&linked, "0.1.0", "x86_64", exe), DatPlan::Copy("/home/u/.local/bin/dat".into()));
    // ~/.local/bin/dat links to a versioned file: the link is replaced, its target kept.
    assert_eq!(plan_dat(&probe(Some("/home/u/.local/bin/dat-0.0.9"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe),
        DatPlan::Copy("/home/u/.local/bin/dat".into()));
    let DatPlan::Refuse(_) = plan_dat(&Probe { home_real: None, ..linked }, "0.1.0", "x86_64", exe) else {
        panic!("without the resolved home, /var/home/u/.local/bin is not known to be ~/.local/bin")
    };
}

#[test]
fn the_copy_replaces_a_link_not_its_target() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("dat-0.0.9"), b"old").unwrap();
    std::os::unix::fs::symlink("dat-0.0.9", bin.join("dat")).unwrap();
    let out = std::process::Command::new("sh").arg("-c").arg(copy_script(bin.join("dat").to_str().unwrap()))
        .stdin(std::process::Stdio::piped()).spawn().and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(b"new")?;
            c.wait_with_output()
        }).unwrap();
    assert!(out.status.success());
    assert_eq!(std::fs::read(bin.join("dat-0.0.9")).unwrap(), b"old");
    assert_eq!(std::fs::read(bin.join("dat")).unwrap(), b"new");
    assert!(!std::fs::symlink_metadata(bin.join("dat")).unwrap().file_type().is_symlink());
}

#[test]
fn a_stale_daemon_restarts_even_when_dat_is_current() {
    let at = |v: &str, ops| Daemon::Answered { version: v.into(), ops };
    assert_eq!(daemon_plan("desk", "0.2.0", false, Some(&at("0.2.0", 0))), DaemonPlan::Keep, "a current daemon stays");
    assert_eq!(daemon_plan("desk", "0.2.0", false, Some(&at("0.2.0", 3))), DaemonPlan::Keep);
    // A package upgrade under a running daemon, or the run after a busy copy: no copy now.
    assert_eq!(daemon_plan("desk", "0.2.0", false, Some(&at("0.1.0", 0))), DaemonPlan::Stop);
    assert_eq!(daemon_plan("desk", "0.2.0", true, Some(&at("0.2.0", 0))), DaemonPlan::Stop, "it predates the copy");
    let DaemonPlan::Warn(why) = daemon_plan("desk", "0.2.0", false, Some(&at("0.1.0", 2))) else { panic!() };
    assert!(why.contains("dat 0.1.0") && why.contains("2 op(s)") && why.contains("`dat worker setup desk --restart`"), "{why}");
    let DaemonPlan::Warn(why) = daemon_plan("desk", "0.2.0", false, Some(&Daemon::Silent)) else { panic!() };
    assert!(why.contains("`dat worker setup desk --restart`"), "{why}");
    assert_eq!(daemon_plan("desk", "0.2.0", false, None), DaemonPlan::Stop, "--restart always stops it");
}

#[test]
fn setup_scripts_never_run_sudo() {
    let unit = systemd_unit("/home/u/.local/bin/dat", "/home/u/dat-worker", None);
    assert!(unit.contains("ExecStart=/home/u/.local/bin/dat --root /home/u/dat-worker worker daemon"), "{unit}");
    for s in [probe_script("dat", "~/w"), copy_script("/home/u/.local/bin/dat"), stop_daemon_script("~/w"), systemd_script(&unit)] {
        assert!(!s.contains("sudo"), "{s}");
    }
}

#[test]
fn the_copy_lands_atomically_with_the_exec_bit() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::write(&src, b"#!/bin/sh\necho hi\n").unwrap();
    let dest = tmp.path().join("bin dir/dat");
    let out = std::process::Command::new("sh").arg("-c").arg(copy_script(dest.to_str().unwrap()))
        .stdin(std::fs::File::open(&src).unwrap()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&src).unwrap());
    assert_eq!(std::fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1, "no temp file is left");
}

#[test]
fn the_probe_script_runs_in_a_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("w");
    std::fs::create_dir_all(&root).unwrap();
    let dat = crate::worker::testing::test_dat_exe();
    let out = std::process::Command::new("sh").arg("-c").arg(probe_script(dat.to_str().unwrap(), root.to_str().unwrap())).output().unwrap();
    let p = parse_probe(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(p.os, "Linux");
    assert_eq!(p.arch, std::env::consts::ARCH);
    assert_eq!(p.dat_version.as_deref(), Some(format!("{}+{}", env!("CARGO_PKG_VERSION"), crate::worker::digest(&std::fs::read(&dat).unwrap())).as_str()));
    assert_eq!(p.root.as_deref(), Some(std::fs::canonicalize(&root).unwrap().to_str().unwrap()));
    assert!(!p.socket);
    assert_eq!(p.home_real, std::fs::canonicalize(std::env::var("HOME").unwrap()).ok().map(|h| h.display().to_string()));
}

#[test]
fn a_home_relative_dat_expands_on_the_worker() {
    assert_eq!(shell_path("~/bin/dat"), "~/'bin/dat'");
    assert_eq!(shell_path("/x y/dat"), "'/x y/dat'");
    assert_eq!(shell_path("~"), "'~'");
    assert_eq!(shell_path("~bob/dat"), "'~bob/dat'", "only the caller's own home");
    let w: crate::profile::Worker = serde_yaml::from_str("{root: ~/w, command: [ssh, u@h, ~/bin/dat, worker, rpc]}").unwrap();
    let a = build_argv(&w, "dat/box", "0123456789abcdef").unwrap();
    assert_eq!(a[..2], ["ssh", "u@h"]);
    assert_eq!(a[2], format!("sh -c {}", crate::profile::login_quote("~/'bin/dat' --root ~/w worker setup-image 'dat/box' '0123456789abcdef'")));
    // Through the extra quoting layer, the inner sh still expands both tildes.
    assert_eq!(remote_args(&a[2], "bin/dat"), "--root|/h/w|worker|setup-image|dat/box|0123456789abcdef|");
    let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_path("~/a b/it's")))
        .env("HOME", "/h").output().unwrap();
    assert_eq!(out.stdout, b"/h/a b/it's");
    assert!(probe_script("~/bin/dat", "~/w").contains("command -v ~/'bin/dat'"));
    assert_eq!(labels_script("~/bin/dat", "~/w"), "~/'bin/dat' --root ~/w worker setup-labels");
}

#[test]
fn shell_quoting_survives_quotes() {
    assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
    let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote("a'b \"c\" $x"))).output().unwrap();
    assert_eq!(out.stdout, b"a'b \"c\" $x");
}
