//! `dat worker setup <name>` (spec §9), run on the laptop. It checks the worker over its shell,
//! copies this dat there when the versions differ (same arch only), starts the daemon, and
//! builds dat's images there from contexts shipped over the RPC. It never runs `sudo`; it
//! prints the fixes that need it.

// Building blocks only: `dat worker setup` (Plan 4 Task 5) uses them; drop this then.
#![allow(dead_code)]

use anyhow::{bail, Context as _, Result};
use std::path::{Path, PathBuf};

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
    fn shell_quoting_survives_quotes() {
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote("a'b \"c\" $x"))).output().unwrap();
        assert_eq!(out.stdout, b"a'b \"c\" $x");
    }
}
