//! `dat worker setup <name>` (spec §9), run on the laptop. It checks the worker over its shell,
//! copies this dat there when the versions differ (same arch only), starts the daemon, and
//! builds dat's images there: each context goes over the owner's shell to `dat worker
//! setup-image`, never over the RPC, whose laptops may build no image the worker host runs
//! (§11a). It never runs `sudo`; it prints the fixes that need it.

// Building blocks only: `dat worker setup` (Plan 4 Task 5) uses them; drop this then.
#![allow(dead_code)]

use anyhow::{bail, Context as _, Result};
use std::path::{Path, PathBuf};

use crate::profile::Worker;

/// One image's build context, as the tar a worker builds it from (`dat.setup=<digest>`).
pub struct Context {
    pub image: String,
    pub tar: Vec<u8>,
    pub digest: String,
}

/// A ustar archive of plain files, reproducible: uid 0, mtime 0, entries in the given order.
/// Names are at most 99 bytes.
pub fn ustar(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    fn octal(h: &mut [u8], at: usize, len: usize, v: u64) {
        let s = format!("{v:0w$o}\0", w = len - 1);
        h[at..at + len].copy_from_slice(s.as_bytes());
    }
    let mut out = Vec::new();
    for (name, mode, data) in files {
        assert!(name.len() < 100, "tar name {name} is too long");
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut h, 100, 8, u64::from(*mode));
        octal(&mut h, 108, 8, 0);
        octal(&mut h, 116, 8, 0);
        octal(&mut h, 124, 12, data.len() as u64);
        octal(&mut h, 136, 12, 0);
        h[148..156].copy_from_slice(b"        ");
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// This laptop's dat-proxy binary: beside the Dockerfile of a deb/rpm install, else beside dat.
pub fn proxy_binary(root: &Path) -> Result<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat-proxy")));
    [Some(root.join("images/proxy/dat-proxy")), beside].into_iter().flatten().find(|p| p.is_file())
        .context("no dat-proxy binary in images/proxy or beside dat: `cargo build -p dat-proxy`")
}

/// The build context of setup image `image` from this checkout's `images/`. dat/proxy gets the
/// prebuilt Dockerfile and `proxy_bin`, since the worker has no Rust sources.
pub fn context_for(root: &Path, image: &str, proxy_bin: &Path) -> Result<Context> {
    let read = |p: &str| std::fs::read(root.join(p)).with_context(|| p.to_string());
    let tar = match image {
        "dat/box" => ustar(&[("Dockerfile", 0o644, &read("images/box/Dockerfile")?)]),
        "dat/egress" => ustar(&[("Dockerfile", 0o644, &read("images/egress/Dockerfile")?)]),
        "dat/agent-base" => ustar(&[("Dockerfile", 0o644, &read("images/agent-base/Dockerfile")?)]),
        "dat/proxy" => {
            let bin = std::fs::read(proxy_bin).with_context(|| proxy_bin.display().to_string())?;
            ustar(&[("Dockerfile", 0o644, &read("images/proxy/prebuilt.Dockerfile")?), ("dat-proxy", 0o755, &bin)])
        }
        other => bail!("{other} is not one of dat's images"),
    };
    Ok(Context { image: image.into(), digest: crate::worker::digest(&tar), tar })
}

/// `s` as one shell word.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A setup build over the owner's shell, at most: the worker's own build limit plus slack.
const BUILD_ON_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35 * 60);
/// Bytes of the shell's stderr a failed build quotes, at most.
const BUILD_ERR_TAIL: usize = 2048;

/// argv that builds `image` on worker `w` from a context on its stdin, through the owner's
/// shell (`Worker::shell_argv`): `<dat> --root <root> worker setup-image <image> <digest>`. The
/// root goes in unquoted, as in the probe: `Worker::check` keeps it shell-safe, and a `~/…`
/// root must expand there. `None` for an invalid entry or a `command:` with no `dat`.
pub fn build_argv(w: &Worker, image: &str, digest: &str) -> Option<Vec<String>> {
    w.check("setup").ok()?;
    let dat = w.worker_dat()?;
    w.shell_argv(&format!("{} --root {} worker setup-image {} {}", shell_quote(&dat), w.root, shell_quote(image), shell_quote(digest)))
}

/// Builds `ctx` on worker `w` over its owner's shell, each build output line to `emit`.
/// A `command:` worker's arguments are redacted from a failure's stderr.
pub async fn build_on(w: &Worker, ctx: &Context, emit: &(dyn Fn(&str) + Send + Sync)) -> Result<()> {
    let argv = build_argv(w, &ctx.image, &ctx.digest).context("this worker has no shell setup can use: its `command:` runs no `dat … worker rpc`")?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    build_with(cmd, ctx, &crate::worker::client::transport_secrets(w), emit).await
}

/// Runs `cmd` (a `build_argv`) with `ctx.tar` on its stdin, passing its stdout lines to `emit`.
/// It leads its own process group, killed when this is dropped or times out. A failure quotes
/// the tail of its stderr, `secrets` redacted.
pub async fn build_with(mut cmd: tokio::process::Command, ctx: &Context, secrets: &[String],
    emit: &(dyn Fn(&str) + Send + Sync)) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .process_group(0).kill_on_drop(true).spawn().with_context(|| format!("can't start the build of {} on the worker", ctx.image))?;
    let (mut stdin, out, mut err) = (child.stdin.take().context("stdin")?, child.stdout.take().context("stdout")?, child.stderr.take().context("stderr")?);
    let mut child = crate::worker::client::Group(child);
    let lines = std::sync::atomic::AtomicUsize::new(0);
    let run = async {
        let send = async {
            // A worker that refuses early closes its stdin: its exit status tells why.
            let _ = stdin.write_all(&ctx.tar).await;
            drop(stdin);
        };
        let tail = async {
            let (mut tail, mut buf) = (Vec::new(), [0u8; 4096]);
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&buf[..n]);
                let cut = tail.len().saturating_sub(BUILD_ERR_TAIL);
                tail.drain(..cut);
            }
            tail
        };
        let (_, read, tail) = tokio::join!(send, crate::worker::images::pump(out, emit, &lines), tail);
        if read.is_err() {
            let _ = child.0.start_kill();
        }
        let status = child.0.wait().await?;
        anyhow::Ok((status, read, tail))
    };
    let (status, read, tail) = tokio::time::timeout(BUILD_ON_TIMEOUT, run).await
        .map_err(|_| anyhow::anyhow!("the build of {} on the worker took over {} min", ctx.image, BUILD_ON_TIMEOUT.as_secs() / 60))??;
    read.context("reading the worker's build output")?;
    if !status.success() {
        let mut text = String::from_utf8_lossy(&tail).into_owned();
        for s in secrets {
            text = crate::runner::redact(&text, s);
        }
        bail!("the build of {} on the worker failed ({status}): {}", ctx.image, text.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(context_for(&root, "ssp-app", bin.path()).is_err());
    }

    #[test]
    fn setup_builds_through_the_owners_shell() {
        let w: crate::profile::Worker = serde_yaml::from_str("{ssh: 'mrc@desk:2222', root: ~/w}").unwrap();
        let a = build_argv(&w, "dat/box", "0123456789abcdef").unwrap();
        assert_eq!(a.last().unwrap(), "'dat' --root ~/w worker setup-image 'dat/box' '0123456789abcdef'", "the tilde expands there");
        assert_eq!(a[..a.len() - 1], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", "2222", "--", "mrc@desk"]);
        let lo: crate::profile::Worker = serde_yaml::from_str("{root: /tmp/w, command: [/x/dat, worker, rpc, --root, /tmp/w]}").unwrap();
        assert_eq!(build_argv(&lo, "dat/egress", "0123456789abcdef").unwrap(),
            ["sh", "-c", "'/x/dat' --root /tmp/w worker setup-image 'dat/egress' '0123456789abcdef'"]);
        let bad: crate::profile::Worker = serde_yaml::from_str("{root: '/tmp/w;rm -rf x', command: [/x/dat, worker, rpc]}").unwrap();
        assert!(build_argv(&bad, "dat/box", "0123456789abcdef").is_none(), "an unchecked root never reaches a shell");
    }

    #[tokio::test]
    async fn a_loopback_worker_builds_a_shipped_context() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::worker::testing::write_script(&bin.join("docker"),
            "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/docker.log\"\ncat > \"$d/ctx.tar\"\necho '#1 step one'\nexit ${FAIL:-0}\n");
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
        assert_eq!(got.into_inner().unwrap(), ["#1 step one"]);
        assert_eq!(std::fs::read(bin.join("ctx.tar")).unwrap(), ctx.tar, "the context reached docker build's stdin");
        let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
        assert!(log.contains(&format!("--label dat.setup={} ", ctx.digest)) && log.trim_end().ends_with("-t dat/agent-base -"), "{log}");
        let quiet = |_: &str| {};
        let e = build_with(cmd("1", &ctx.digest), &ctx, &["agent-base".into()], &quiet).await.unwrap_err().to_string();
        assert!(e.contains("the build of dat/agent-base on the worker failed") && e.contains("docker build of dat/<redacted> failed"), "{e}");
        let e = build_with(cmd("0", "0123456789abcdef"), &ctx, &[], &quiet).await.unwrap_err().to_string();
        assert!(e.contains("doesn't match its digest"), "{e}");
    }

    #[test]
    fn shell_quoting_survives_quotes() {
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote("a'b \"c\" $x"))).output().unwrap();
        assert_eq!(out.stdout, b"a'b \"c\" $x");
    }
}
