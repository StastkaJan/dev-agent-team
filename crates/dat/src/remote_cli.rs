//! `dat remote`: serve paired phones, open a pairing, list and revoke devices.
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_remote::noise::{fingerprint, Keypair};
use dat_remote::server::term::{TermConfig, TermRoots, Tmux};
use dat_remote::server::{host_name, remote_dir, store, Server};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The profile's relay, checked: (url, secret, room). None without `remote.relay`.
pub fn relay_of(remote: &crate::profile::Remote) -> Result<Option<(String, String, String)>> {
    let Some(r) = &remote.relay else { return Ok(None) };
    dat_remote::endpoint::check_relay_url(&r.url).context("remote.relay.url")?;
    let room = dat_relay::room_of_secret(&r.secret)
        .context("remote.relay.secret is malformed: run `dat remote relay init <url> --force`")?;
    Ok(Some((r.url.trim_end_matches('/').to_string(), r.secret.clone(), room)))
}

/// `dat remote relay init`: a fresh secret for `url` in config/local/<profile>/profile.yaml
/// (only there: it's personal), kept private (0600). An existing relay stays unless `force`.
pub fn relay_init(root: &Path, profile: &str, url: &str, force: bool) -> Result<String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    anyhow::ensure!(crate::settings::identifier(profile), "invalid profile name");
    dat_remote::endpoint::check_relay_url(url)?;
    let url = url.trim_end_matches('/');
    let path = crate::profile::overlay_dir(root, profile).join("profile.yaml");
    let _lock = crate::settings::settings_lock(root)?;
    let empty = || serde_yaml::Value::Mapping(Default::default());
    let mut doc: serde_yaml::Value = match std::fs::read_to_string(&path) {
        Ok(t) if !t.trim().is_empty() => serde_yaml::from_str(&t).with_context(|| format!("parsing {}", path.display()))?,
        Ok(_) => empty(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => empty(),
        Err(e) => return Err(e.into()),
    };
    let top = doc.as_mapping_mut().with_context(|| format!("{}: not a mapping", path.display()))?;
    let remote = top.entry("remote".into()).or_insert_with(empty);
    if remote.is_null() {
        *remote = empty();
    }
    let remote = remote.as_mapping_mut().with_context(|| format!("{}: remote is not a mapping", path.display()))?;
    if remote.get("relay").is_some_and(|r| !r.is_null()) && !force {
        bail!("remote.relay is already set in {}; pass --force to replace it (phones then need pairing again)", path.display());
    }
    let secret = URL_SAFE_NO_PAD.encode(dat_remote::noise::random32());
    let mut relay = serde_yaml::Mapping::new();
    relay.insert("url".into(), url.into());
    relay.insert("secret".into(), secret.clone().into());
    remote.insert("relay".into(), serde_yaml::Value::Mapping(relay));
    crate::settings::atomic_write(&path, serde_yaml::to_string(&doc)?.as_bytes(), true)?;
    let room = dat_relay::room_of_secret(&secret).context("fresh secret")?;
    Ok(format!(
        "relay {url} set in {}\nroom {room}\non the relay: --allow-room {room}\nrestart `dat remote serve` (`systemctl --user restart dat-remote` for the service), then pair phones again (`dat remote pair`) so they learn the relay",
        path.display()
    ))
}

/// `dat remote relay show`: the URL and the room (the secret only when asked for).
pub fn relay_show(remote: &crate::profile::Remote, show_secret: bool) -> Result<String> {
    let Some((url, secret, room)) = relay_of(remote)? else {
        bail!("no remote.relay configured: run `dat remote relay init <url>`");
    };
    let mut out = format!("url {url}\nroom {room}\non the relay: --allow-room {room}");
    if show_secret {
        out.push_str(&format!("\nsecret {secret}"));
    }
    Ok(out)
}

/// Where a host terminal may start: HOME, each repo checkout, and the worktrees folder.
/// Missing folders drop out when `TermRoots` canonicalizes them. A folder that is `/` or
/// above HOME would hand out far more than a repo, so it is ignored with a warning.
pub fn term_roots(root: &Path, home: Option<PathBuf>, sources: &[PathBuf]) -> TermRoots {
    let worktrees = root.join("data/worktrees");
    if let Err(e) = std::fs::create_dir_all(&worktrees) {
        eprintln!("cannot create {}: {e}", worktrees.display());
    }
    // A HOME that is `/` would allow every folder: treat it like an unset HOME.
    let home = home.filter(|h| {
        let broad = std::fs::canonicalize(h).is_ok_and(|c| c.parent().is_none());
        if broad {
            eprintln!("ignoring terminal root {}: too broad", h.display());
        }
        !broad
    });
    let canon_home = home.as_ref().and_then(|h| std::fs::canonicalize(h).ok());
    let too_broad = |p: &Path| {
        let Ok(c) = std::fs::canonicalize(p) else { return false };
        c.parent().is_none() || canon_home.as_ref().is_some_and(|h| h != &c && h.starts_with(&c))
    };
    let mut c: Vec<PathBuf> = home.into_iter().collect();
    for p in sources.iter().cloned().chain([worktrees]) {
        if too_broad(&p) {
            eprintln!("ignoring terminal root {}: too broad", p.display());
        } else {
            c.push(p);
        }
    }
    TermRoots::new(c)
}

/// Runs the server on `listen` until killed, plus the desktop's local socket (a warning, not
/// an error, when that can't be bound). An empty list still serves device management and the socket.
pub async fn serve(root: &Path, p: &crate::profile::Profile) -> Result<()> {
    let host = dat_api::Host::with_bin(root.to_path_buf(), std::env::current_exe()?);
    let relay = relay_of(&p.remote)?;
    let mut server = Server::bind(Arc::new(host), &p.remote.listen).await?;
    let addrs = server.local_addrs();
    if addrs.is_empty() && relay.is_none() {
        println!("no remote.listen configured: only paired-device management works");
    }
    for a in addrs {
        println!("serving {a} as {}", host_name());
    }
    // Phones are served even when the desktop's socket can't be had.
    if let Err(e) = server.bind_local(&remote_dir(root).join("local.sock")) {
        eprintln!("warning: no local socket for the desktop: {e:#}");
    }
    if Tmux::available() {
        let mut sources: Vec<PathBuf> = p.repos.values().filter_map(|r| r.source_path()).collect();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if home.is_none() {
            println!("HOME is unset: terminals start only in repo checkouts and data/worktrees");
        }
        // Granted agent folders may lie outside HOME. Read at start: a new one there needs a restart.
        let (dirs, bad) = p.remote.agent_dirs(crate::profile::home_dir().as_deref());
        for b in bad {
            eprintln!("warning: ignoring remote.agent_terminal_dirs entry {b}");
        }
        sources.extend(dirs);
        let roots = term_roots(root, home, &sources);
        // claude/codex terminals: `dat agent-term` runs them in the agent container.
        let agent = vec![std::env::current_exe()?.to_string_lossy().into_owned(), "--root".into(),
            std::fs::canonicalize(root)?.to_string_lossy().into_owned(), "agent-term".into()];
        server = server.terminals(TermConfig { socket: "dat".into(), roots, max: p.remote.max_terminals, agent: Some(agent) });
    } else {
        println!("tmux is missing or older than 2.9: host terminals are off");
    }
    if let Some((url, secret, _)) = relay {
        println!("taking phones through the relay {url}");
        server = server.relay(url, secret);
    }
    server.run().await
}

/// Waits for the network at boot (the listen address may not exist yet) and keeps retrying.
/// `KillMode=process`: a stop or restart ends serve only, so the tmux server it forked (and
/// every host terminal) lives on; the attach clients end with serve's pty masters.
pub fn systemd_unit(dat: &str, root: &str) -> String {
    format!(
        "[Unit]\nDescription=dat remote server for {root}\nAfter=network-online.target\nWants=network-online.target\nStartLimitIntervalSec=0\n\n\
         [Service]\nExecStart={dat} --root {root} remote serve\nRestart=on-failure\nRestartSec=5\nKillMode=process\n\n\
         [Install]\nWantedBy=default.target\n"
    )
}

/// A path a unit's `ExecStart` takes verbatim: no whitespace, `%`, quotes, `$` or backslash.
pub(crate) fn unit_path(p: &Path) -> Result<&str> {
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

/// Opens a pairing. With a relay the code carries its URL and the room (never the secret);
/// the direct address is `--addr`, a specific `remote.listen` entry, or this machine's tailnet IP on a
/// wildcard entry's port; without one the phone goes through the relay only.
pub fn pair_code(root: &Path, remote: &crate::profile::Remote, addr: Option<String>) -> Result<dat_remote::pair::PairCode> {
    let relay = relay_of(remote)?;
    let explicit = addr.is_some();
    let addr = match addr.or_else(|| crate::tailscale::dialable(&remote.listen)) {
        Some(a) if !crate::tailscale::wildcard(&a) => a,
        _ if !explicit && relay.is_some() => String::new(),
        _ => bail!("pass --addr <ip:port the phone can reach>"),
    };
    let dir = remote_dir(root);
    store::ensure_dir(&dir)?;
    let key = Keypair::load_or_create(&dir.join("host.key"))?;
    let mut code = store::open_pairing(&dir, &addr, &key.public, dat_api::now(), store::PAIRING_TTL)?;
    if let Some((url, _, room)) = relay {
        code.relay = Some(url);
        code.room = Some(room);
    }
    Ok(code)
}

/// Opens a pairing and prints its QR code and text (or `{"code", "exp"}`).
pub fn pair(root: &Path, remote: &crate::profile::Remote, addr: Option<String>, json: bool) -> Result<()> {
    let code = pair_code(root, remote, addr)?;
    let text = code.encode();
    if json {
        // The host key's fingerprint, for the member to compare with the one the phone shows.
        let mut j = pair_json(&text, code.exp);
        if let Ok(key) = B64.decode(&code.host_pubkey) { j["fingerprint"] = fingerprint(&key).into(); }
        println!("{j}");
    } else {
        println!("{}", qr_text(&text));
        println!();
        println!("{text}");
        if code.addr.is_empty() {
            println!("through the relay only (pass --addr for a direct address too)");
        }
        println!("valid for 5 minutes");
    }
    Ok(())
}

/// The `--json` output: the code, its expiry and the QR code as SVG.
pub fn pair_json(text: &str, exp: i64) -> serde_json::Value {
    let mut j = serde_json::json!({"code": text, "exp": exp});
    if let Some(svg) = qr_svg(text) {
        j["svg"] = svg.into();
    }
    j
}

/// The text as an SVG QR code (at least 240x240), or None when it doesn't fit.
pub fn qr_svg(s: &str) -> Option<String> {
    qrcode::QrCode::new(s).ok()
        .map(|c| c.render::<qrcode::render::svg::Color>().min_dimensions(240, 240).quiet_zone(true).build())
}

/// Local `YYYY-MM-DD HH:MM`, or the raw seconds when `date` is missing.
pub(crate) fn local_time(ts: i64) -> String {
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
        let service = u.split("[Service]").nth(1).unwrap();
        assert!(service.contains("RestartSec=5\n"), "{u}");
        // A stop or restart kills serve only: the tmux server it forked keeps the sessions.
        assert!(service.split("[Install]").next().unwrap().contains("KillMode=process\n"), "{u}");
    }

    fn listening(addrs: &[&str]) -> crate::profile::Remote {
        crate::profile::Remote { listen: addrs.iter().map(|a| a.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn pairing_needs_a_reachable_address() {
        let d = tempfile::tempdir().unwrap();
        assert!(pair(d.path(), &listening(&[]), None, true).unwrap_err().to_string().contains("pass --addr"));
        assert!(pair(d.path(), &listening(&["0.0.0.0:7777"]), None, true).unwrap_err().to_string().contains("pass --addr"));
        assert!(pair(d.path(), &listening(&["[::]:7777"]), None, true).unwrap_err().to_string().contains("pass --addr"));
        pair(d.path(), &listening(&["100.64.0.2:7777"]), None, true).unwrap();
        assert!(dat_remote::server::store::pending_secret(&d.path().join("data/remote"), dat_api::now()).is_some());
    }

    #[test]
    fn a_wildcard_listener_pairs_on_the_tailnet_ip() {
        let d = tempfile::tempdir().unwrap();
        crate::tailscale::FAKE.with(|f| *f.borrow_mut() = Some("100.74.0.9".into()));
        let c = pair_code(d.path(), &listening(&["0.0.0.0:7777"]), None).unwrap();
        assert_eq!(c.addr, "100.74.0.9:7777");
        // `--addr` still wins.
        let c = pair_code(d.path(), &listening(&["0.0.0.0:7777"]), Some("192.168.1.5:7777".into())).unwrap();
        assert_eq!(c.addr, "192.168.1.5:7777");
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
        assert!(!svg.contains("<script"), "{svg}");
        assert!(pair_json(&"x".repeat(10_000), 1).get("svg").is_none());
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
    fn term_roots_ignore_folders_that_are_too_broad() {
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("home/u");
        std::fs::create_dir_all(&home).unwrap();
        let repo = home.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let up = base.path().join("link-up");
        std::os::unix::fs::symlink(base.path().join("home"), &up).unwrap();
        let root = tempfile::tempdir().unwrap();
        let canon = |d: &Path| std::fs::canonicalize(d).unwrap().to_string_lossy().into_owned();
        let srcs = [PathBuf::from("/"), base.path().join("home"), up, repo.clone()];
        let paths = term_roots(root.path(), Some(home.clone()), &srcs).paths();
        let wt = canon(&root.path().join("data/worktrees"));
        assert_eq!(paths, [canon(&home), canon(&repo), wt.clone()]);
        // HOME itself as a source is fine (already a root).
        assert_eq!(term_roots(root.path(), Some(home.clone()), &[home.clone()]).paths().len(), 2);
        // A HOME of `/`, directly or through a symlink, is no root.
        let link = base.path().join("home-link");
        std::os::unix::fs::symlink("/", &link).unwrap();
        for h in [PathBuf::from("/"), link] {
            let paths = term_roots(root.path(), Some(h), &[]).paths();
            assert_eq!(paths, [wt.clone()]);
        }
        // Without HOME only the sources and worktrees remain, and nothing is judged against HOME.
        let paths = term_roots(root.path(), None, &[repo.clone(), PathBuf::from("/")]).paths();
        assert_eq!(paths, [canon(&repo), wt]);
    }

    #[test]
    fn unit_paths_with_whitespace_or_percent_are_refused() {
        assert!(unit_path(Path::new("/home/u/dat")).is_ok());
        for bad in ["/home/my user/dat", "/tmp/100%/dat", ""] {
            assert!(unit_path(Path::new(bad)).is_err(), "{bad}");
        }
    }

    const RELAY: &str = "wss://relay.example.com";

    fn relay_bundle(local: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(d.path(), local, "{}\n");
        d
    }

    fn local_yaml(d: &Path) -> String {
        std::fs::read_to_string(d.join("config/local/t/profile.yaml")).unwrap()
    }

    #[test]
    fn relay_init_writes_the_local_profile_only_and_keeps_what_is_there() {
        use std::os::unix::fs::PermissionsExt;
        let d = relay_bundle("remote: {listen: ['100.64.0.2:7777']}\nmodel: x\n");
        let team = std::fs::read_to_string(d.path().join("profiles/default/profile.yaml")).unwrap();
        let out = relay_init(d.path(), "t", &format!("{RELAY}/"), false).unwrap();
        let p = crate::profile::load(d.path(), "t").unwrap();
        let r = p.remote.relay.as_ref().unwrap();
        assert_eq!(r.url, RELAY, "stored without the trailing slash");
        assert_eq!(r.secret.len(), 43);
        let room = dat_relay::room_of_secret(&r.secret).unwrap();
        assert!(out.contains(&room) && !out.contains(&r.secret), "{out}");
        assert!(out.contains(&format!("on the relay: --allow-room {room}")), "{out}");
        assert_eq!(p.remote.listen, vec!["100.64.0.2:7777".to_string()]);
        assert!(local_yaml(d.path()).contains("model: x"));
        let mode = std::fs::metadata(d.path().join("config/local/t/profile.yaml")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the file holds the secret");
        assert_eq!(std::fs::read_to_string(d.path().join("profiles/default/profile.yaml")).unwrap(), team);
        assert!(!d.path().join("profiles/t/profile.yaml").exists());
        assert!(!format!("{p:?}").contains(&r.secret), "the secret isn't in Debug output");
    }

    #[test]
    fn relay_init_refuses_to_replace_a_relay_without_force() {
        let d = relay_bundle("{}\n");
        relay_init(d.path(), "t", RELAY, false).unwrap();
        let before = local_yaml(d.path());
        let e = relay_init(d.path(), "t", "wss://other.example", false).unwrap_err().to_string();
        assert!(e.contains("--force"), "{e}");
        assert_eq!(local_yaml(d.path()), before);
        relay_init(d.path(), "t", "wss://other.example", true).unwrap();
        let p = crate::profile::load(d.path(), "t").unwrap();
        let r = p.remote.relay.unwrap();
        assert_eq!(r.url, "wss://other.example");
        assert!(!before.contains(&r.secret), "a new secret");
    }

    #[test]
    fn relay_init_checks_the_url_and_starts_from_no_file() {
        let d = relay_bundle("{}\n");
        std::fs::remove_file(d.path().join("config/local/t/profile.yaml")).unwrap();
        assert!(relay_init(d.path(), "t", "https://relay.example.com", false).is_err());
        assert!(!d.path().join("config/local/t/profile.yaml").exists());
        relay_init(d.path(), "t", "ws://10.0.0.1:7778", false).unwrap();
        assert!(crate::profile::load(d.path(), "t").unwrap().remote.relay.is_some());
        assert!(relay_init(d.path(), "../x", RELAY, false).is_err());
    }

    #[test]
    fn relay_show_prints_the_url_and_room_but_not_the_secret() {
        let d = relay_bundle("{}\n");
        relay_init(d.path(), "t", RELAY, false).unwrap();
        let p = crate::profile::load(d.path(), "t").unwrap();
        let secret = p.remote.relay.as_ref().unwrap().secret.clone();
        let room = dat_relay::room_of_secret(&secret).unwrap();
        let out = relay_show(&p.remote, false).unwrap();
        assert_eq!(out, format!("url {RELAY}\nroom {room}\non the relay: --allow-room {room}"));
        assert!(relay_show(&p.remote, true).unwrap().ends_with(&format!("\nsecret {secret}")));
        assert!(relay_show(&listening(&[]), false).unwrap_err().to_string().contains("relay init"));
        let bad = crate::profile::Remote {
            relay: Some(crate::profile::RelayCfg { url: RELAY.into(), secret: room }),
            ..Default::default()
        };
        assert!(format!("{:#}", relay_show(&bad, false).unwrap_err()).contains("malformed"));
    }

    #[test]
    fn pairing_codes_carry_the_relay_and_room_but_never_the_secret() {
        let d = relay_bundle("{}\n");
        relay_init(d.path(), "t", RELAY, false).unwrap();
        let p = crate::profile::load(d.path(), "t").unwrap();
        let secret = p.remote.relay.as_ref().unwrap().secret.clone();
        let room = dat_relay::room_of_secret(&secret).unwrap();
        let with_addr = crate::profile::Remote { listen: vec!["100.64.0.2:7777".into()], ..p.remote.clone() };
        let c = pair_code(d.path(), &with_addr, None).unwrap();
        assert_eq!((c.addr.as_str(), c.relay.as_deref(), c.room.as_deref()), ("100.64.0.2:7777", Some(RELAY), Some(room.as_str())));
        assert!(!c.encode().contains(&secret));
        let decoded = dat_remote::pair::PairCode::decode(&c.encode()).unwrap();
        assert_eq!(decoded, c);
        // No reachable address: the relay only. An explicit bad --addr is still an error.
        let c = pair_code(d.path(), &p.remote, None).unwrap();
        assert_eq!((c.addr.as_str(), c.room.as_deref()), ("", Some(room.as_str())));
        assert!(dat_remote::pair::PairCode::decode(&c.encode()).is_ok());
        assert!(pair_code(d.path(), &p.remote, Some("0.0.0.0:1".into())).is_err());
        // Without a relay, nothing changes.
        let c = pair_code(d.path(), &listening(&["100.64.0.2:7777"]), None).unwrap();
        assert_eq!((c.relay, c.room), (None, None));
    }
}
