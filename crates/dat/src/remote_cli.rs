//! `dat remote`: serve paired phones, open a pairing, list and revoke devices.
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_remote::noise::{fingerprint, Keypair};
use dat_remote::server::term::{TermConfig, TermRoots, Tmux};
use dat_remote::server::{host_name, remote_dir, store, Server};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a host terminal may start: HOME, each repo checkout, and the worktrees folder.
/// Missing folders drop out when `TermRoots` canonicalizes them.
pub fn term_roots(root: &Path, home: Option<PathBuf>, sources: &[PathBuf]) -> TermRoots {
    let worktrees = root.join("data/worktrees");
    let _ = std::fs::create_dir_all(&worktrees);
    let mut c: Vec<PathBuf> = home.into_iter().collect();
    c.extend(sources.iter().cloned());
    c.push(worktrees);
    TermRoots::new(c)
}

/// Runs the server on `listen` until killed, plus the desktop's local socket. An empty list
/// still serves device management and the socket.
pub async fn serve(root: &Path, p: &crate::profile::Profile) -> Result<()> {
    let host = dat_api::Host::with_bin(root.to_path_buf(), std::env::current_exe()?);
    let mut server = Server::bind(Arc::new(host), &p.remote.listen).await?;
    let addrs = server.local_addrs();
    if addrs.is_empty() {
        println!("no remote.listen configured: only paired-device management works");
    }
    for a in addrs {
        println!("serving {a} as {}", host_name());
    }
    server = server.local_socket(&remote_dir(root).join("local.sock"))?;
    if Tmux::available() {
        let sources: Vec<PathBuf> = p.repos.values().filter_map(|r| r.source.as_ref()).map(PathBuf::from).collect();
        let roots = term_roots(root, std::env::var_os("HOME").map(PathBuf::from), &sources);
        server = server.terminals(TermConfig { socket: "dat".into(), roots, max: p.remote.max_terminals });
    } else {
        println!("tmux not found: host terminals are off");
    }
    server.run().await
}

/// Waits for the network at boot (the listen address may not exist yet) and keeps retrying.
pub fn systemd_unit(dat: &str, root: &str) -> String {
    format!(
        "[Unit]\nDescription=dat remote server for {root}\nAfter=network-online.target\nWants=network-online.target\nStartLimitIntervalSec=0\n\n\
         [Service]\nExecStart={dat} --root {root} remote serve\nRestart=on-failure\nRestartSec=5\n\n\
         [Install]\nWantedBy=default.target\n"
    )
}

/// A path a unit's `ExecStart` takes verbatim: no whitespace, `%`, quotes, `$` or backslash.
fn unit_path(p: &Path) -> Result<&str> {
    let s = p.to_str().context("path is not UTF-8")?;
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '%' | '"' | '\'' | '$' | '\\')) {
        bail!("{s:?} has whitespace or characters a systemd unit can't take; move dat or the root, or write the unit by hand");
    }
    Ok(s)
}

/// Writes ~/.config/systemd/user/dat-remote.service and enables it, unless a different unit is there.
pub fn install_unit(dat: &Path, root: &Path) -> Result<()> {
    let unit = systemd_unit(unit_path(dat)?, unit_path(root)?);
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let dir = Path::new(&home).join(".config/systemd/user");
    let file = dir.join("dat-remote.service");
    if let Ok(old) = std::fs::read_to_string(&file) {
        if old != unit {
            bail!("{} exists and differs; remove it or edit it by hand", file.display());
        }
    }
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(".dat-remote.service.tmp");
    std::fs::write(&tmp, &unit)?;
    std::fs::rename(&tmp, &file)?;
    for args in [&["daemon-reload"][..], &["enable", "--now", "dat-remote.service"]] {
        let st = std::process::Command::new("systemctl").arg("--user").args(args).status().context("can't run systemctl")?;
        if !st.success() {
            bail!("systemctl --user {} failed ({st})", args.join(" "));
        }
    }
    println!("dat-remote.service enabled; `loginctl enable-linger` keeps it running after you log out");
    Ok(())
}

/// Opens a pairing and prints its QR code and text (or `{"code", "exp"}`).
pub fn pair(root: &Path, listen: &[String], addr: Option<String>, json: bool) -> Result<()> {
    let addr = match addr.or_else(|| listen.first().cloned()) {
        Some(a) if !unreachable_addr(&a) => a,
        _ => bail!("pass --addr <ip:port the phone can reach>"),
    };
    let dir = remote_dir(root);
    store::ensure_dir(&dir)?;
    let key = Keypair::load_or_create(&dir.join("host.key"))?;
    let code = store::open_pairing(&dir, &addr, &key.public, dat_api::now(), store::PAIRING_TTL)?;
    let text = code.encode();
    if json {
        println!("{}", pair_json(&text, code.exp));
    } else {
        println!("{}", qr_text(&text));
        println!();
        println!("{text}");
        println!("valid for 5 minutes");
    }
    Ok(())
}

/// The `--json` output: the code, its expiry and the QR code as SVG.
pub fn pair_json(text: &str, exp: i64) -> serde_json::Value {
    serde_json::json!({"code": text, "exp": exp, "svg": qr_svg(text)})
}

/// The text as an SVG QR code (at least 240x240), or empty when it doesn't fit.
pub fn qr_svg(s: &str) -> String {
    qrcode::QrCode::new(s)
        .map(|c| c.render::<qrcode::render::svg::Color>().min_dimensions(240, 240).quiet_zone(true).build())
        .unwrap_or_default()
}

/// A wildcard host (or no host) is no address a phone can dial.
fn unreachable_addr(a: &str) -> bool {
    let host = a.rsplit_once(':').map_or(a, |(h, _)| h);
    matches!(host.trim_matches(|c| c == '[' || c == ']'), "" | "0.0.0.0" | "::")
}

/// Local `YYYY-MM-DD HH:MM`, or the raw seconds when `date` is missing.
fn local_time(ts: i64) -> String {
    std::process::Command::new("date")
        .args(["-d", &format!("@{ts}"), "+%Y-%m-%d %H:%M"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| ts.to_string())
}

/// Lists paired phones, or revokes `rm`.
pub fn devices(root: &Path, rm: Option<&str>, json: bool) -> Result<()> {
    let dir = remote_dir(root);
    if let Some(name) = rm {
        if !store::remove_device(&dir, name)? {
            bail!("no paired device {name}");
        }
        println!("revoked {name}");
        return Ok(());
    }
    let list = store::devices(&dir)?;
    if json {
        println!("{}", serde_json::to_string(&list)?);
        return Ok(());
    }
    for d in list {
        let fp = B64.decode(&d.pubkey).map(|k| fingerprint(&k)).unwrap_or_else(|_| "?".into());
        let seen = d.last_seen.map_or_else(|| "never".into(), local_time);
        println!("{}  {fp}  {}  {seen}", d.name, local_time(d.paired_at));
    }
    Ok(())
}

/// The text as a unicode half-block QR code, with a quiet zone.
pub fn qr_text(s: &str) -> String {
    match qrcode::QrCode::new(s) {
        Ok(c) => c.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build(),
        Err(e) => format!("(no QR code: {e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_runs_remote_serve_for_this_root() {
        let u = systemd_unit("/usr/bin/dat", "/home/u/dat");
        assert!(u.contains("ExecStart=/usr/bin/dat --root /home/u/dat remote serve\n"), "{u}");
        assert!(u.contains("WantedBy=default.target"));
        // Waits for the network at boot and never gives up restarting.
        let unit = u.split("[Service]").next().unwrap();
        for l in ["After=network-online.target\n", "Wants=network-online.target\n", "StartLimitIntervalSec=0\n"] {
            assert!(unit.contains(l), "{l} in [Unit]: {u}");
        }
        assert!(u.split("[Service]").nth(1).unwrap().contains("RestartSec=5\n"), "{u}");
    }

    #[test]
    fn pairing_needs_a_reachable_address() {
        let d = tempfile::tempdir().unwrap();
        assert!(pair(d.path(), &[], None, true).unwrap_err().to_string().contains("pass --addr"));
        assert!(pair(d.path(), &["0.0.0.0:7777".into()], None, true).unwrap_err().to_string().contains("pass --addr"));
        assert!(pair(d.path(), &["[::]:7777".into()], None, true).unwrap_err().to_string().contains("pass --addr"));
        pair(d.path(), &["100.64.0.2:7777".into()], None, true).unwrap();
        assert!(dat_remote::server::store::pending_secret(&d.path().join("data/remote"), dat_api::now()).is_some());
    }

    #[test]
    fn the_qr_code_is_printable() {
        let q = qr_text("dat-pair:v1:abc");
        assert!(q.lines().count() > 10 && q.contains('█'), "{q}");
    }

    #[test]
    fn pair_json_carries_an_svg_qr_code() {
        let j = pair_json("dat-pair:v1:abc", 5);
        let svg = j["svg"].as_str().unwrap();
        assert!(svg.starts_with("<?xml") || svg.starts_with("<svg"), "{svg}");
        assert_eq!((j["code"].as_str(), j["exp"].as_i64()), (Some("dat-pair:v1:abc"), Some(5)));
    }

    #[test]
    fn term_roots_are_home_existing_sources_and_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let missing = PathBuf::from("/nonexistent/dat-src");
        let paths = term_roots(root.path(), Some(home.path().to_path_buf()), &[src.path().to_path_buf(), missing]).paths();
        let canon = |d: &Path| std::fs::canonicalize(d).unwrap().to_string_lossy().into_owned();
        let want = [canon(home.path()), canon(src.path()), canon(&root.path().join("data/worktrees"))];
        assert_eq!(paths, want);
    }

    #[test]
    fn unit_paths_with_whitespace_or_percent_are_refused() {
        assert!(unit_path(Path::new("/home/u/dat")).is_ok());
        for bad in ["/home/my user/dat", "/tmp/100%/dat", ""] {
            assert!(unit_path(Path::new(bad)).is_err(), "{bad}");
        }
    }
}
