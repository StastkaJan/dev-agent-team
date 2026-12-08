use super::*;

#[test]
fn a_wildcard_listener_pairs_on_the_tailnet_ip_when_tailscale_is_up() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("config/local/worker/profile.yaml");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "connector:\n  listen: [\"0.0.0.0:7790\"]\n").unwrap();
    let o = |direct: Option<&str>| PairOpts { replace: false, endpoints_only: true, direct: direct.map(Into::into), json: true };
    // No Tailscale, no relay: nothing to put in the code.
    assert!(make_code(d.path(), &o(None), 0).unwrap_err().to_string().contains("no way to reach this worker"));
    crate::tailscale::FAKE.with(|f| *f.borrow_mut() = Some("100.74.0.9".into()));
    assert_eq!(make_code(d.path(), &o(None), 0).unwrap().direct.as_deref(), Some("100.74.0.9:7790"));
    assert_eq!(make_code(d.path(), &o(Some("192.168.1.5:7790")), 0).unwrap().direct.as_deref(), Some("192.168.1.5:7790"));
}

#[test]
fn write_units_checks_everything_before_writing() {
    let (d, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let u = units(d.path(), Path::new("/usr/bin/dat")).unwrap();
    assert!(write_units(d.path(), &u).unwrap().is_empty());
    assert!(write_units(d.path(), &u).unwrap().is_empty());
    let (daemon, conn) = (d.path().join("dat-worker.service"), d.path().join("dat-worker-connector.service"));
    // same root, edited: kept, with a note
    std::fs::write(&daemon, format!("{}# mine\n", u[0].1)).unwrap();
    assert_eq!(write_units(d.path(), &u).unwrap().len(), 1);
    assert!(std::fs::read_to_string(&daemon).unwrap().ends_with("# mine\n"));
    // another root: refused, naming that root
    let u2 = units(other.path(), Path::new("/usr/bin/dat")).unwrap();
    let e = write_units(d.path(), &u2).unwrap_err().to_string();
    assert!(e.contains(d.path().to_str().unwrap()) && e.contains("one worker root"), "{e}");
    // a refused connector unit leaves nothing half-written
    let fresh = tempfile::tempdir().unwrap();
    std::fs::write(fresh.path().join("dat-worker-connector.service"), "mine").unwrap();
    assert!(write_units(fresh.path(), &u).is_err());
    assert!(!fresh.path().join("dat-worker.service").exists());
    // an unreadable (not UTF-8) unit is a conflict, left as it is
    std::fs::write(&conn, [0xff, 0xfe]).unwrap();
    assert!(write_units(d.path(), &u).is_err());
    assert_eq!(std::fs::read(&conn).unwrap(), [0xff, 0xfe]);
}

/// `--systemd` beside a running older daemon writes nothing and runs no systemctl: it says
/// how to restart the daemon instead (that ends its jobs, so it's the owner's call).
#[test]
fn systemd_beside_an_older_daemon_says_so_and_touches_nothing() {
    let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sys = crate::update::testing::FakeSystemd::new(home.path().join(".config/systemd/user"));
    let layout = Layout { home: home.path().join("dat-worker") };
    let seen = super::super::DaemonSeen::Speaks(2, None);
    let e = systemd_with(root.path(), Path::new("/usr/bin/dat"), &layout, &seen, &sys).unwrap_err().to_string();
    assert!(e.contains("an older dat worker daemon is running for this root") && e.contains("systemctl --user restart dat-worker"), "{e}");
    assert!(sys.calls.lock().unwrap().is_empty() && !home.path().join(".config").exists());
    let seen = super::super::DaemonSeen::Speaks(crate::worker::proto::VERSION, None);
    systemd_with(root.path(), Path::new("/usr/bin/dat"), &layout, &seen, &sys).unwrap();
    assert_eq!(*sys.calls.lock().unwrap(), ["systemctl daemon-reload", "systemctl enable --now dat-worker.service dat-worker-connector.service"]);
    assert!(home.path().join(".config/systemd/user/dat-worker-connector.service").exists());
}

/// Decision 24: on a layout install `--systemd` writes no unit and runs no systemctl, and says
/// who manages the units; a checkout's `--systemd` still writes today's units.
#[test]
fn systemd_on_a_layout_install_changes_nothing() {
    let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let sys = crate::update::testing::FakeSystemd::new(home.path().join(".config/systemd/user"));
    let layout = Layout { home: home.path().join("dat-worker") };
    let v = crate::update::version::Release::parse("0.2.0").unwrap();
    std::fs::create_dir_all(layout.dat(&v).parent().unwrap()).unwrap();
    std::fs::write(layout.dat(&v), "").unwrap();
    layout.swap_current(&v).unwrap();
    let seen = super::super::DaemonSeen::Speaks(crate::worker::proto::VERSION, None);
    for dat in [layout.current_dat(), layout.dat(&v)] {
        let out = systemd_with(root.path(), &dat, &layout, &seen, &sys).unwrap();
        assert_eq!(out, [MANAGED_BY_SETUP]);
        assert_eq!(out[0], "this worker's units are managed by `dat worker setup --local`");
    }
    // Even beside an older daemon: nothing to say but that.
    let old = super::super::DaemonSeen::Speaks(2, None);
    assert_eq!(systemd_with(root.path(), &layout.current_dat(), &layout, &old, &sys).unwrap(), [MANAGED_BY_SETUP]);
    assert!(sys.calls.lock().unwrap().is_empty() && !home.path().join(".config").exists());
    // A checkout's units are today's text: no Environment= line.
    let u = units(root.path(), Path::new("/usr/bin/dat")).unwrap();
    assert!(u.iter().all(|(_, t)| !t.contains("Environment=")));
}

#[test]
fn units_refuse_paths_a_unit_cannot_take() {
    let d = tempfile::tempdir().unwrap();
    assert!(units(Path::new("/home/o/my worker"), Path::new("/usr/bin/dat")).is_err());
    let u = units(d.path(), Path::new("/usr/bin/dat")).unwrap();
    assert_eq!(u.iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["dat-worker.service", "dat-worker-connector.service"]);
}

#[test]
fn relay_init_makes_a_room_and_show_never_prints_the_secret() {
    let d = tempfile::tempdir().unwrap();
    let out = relay_init(d.path(), "wss://relay.example/", false, None).unwrap();
    let cfg = super::super::files::relay(d.path()).unwrap().unwrap();
    assert_eq!(cfg.url, "wss://relay.example");
    let room = cfg.room().unwrap();
    assert!(out.contains(&format!("--allow-room {room}")), "{out}");
    assert!(relay_init(d.path(), "wss://relay.example", false, None).unwrap_err().to_string().contains("--force"));
    let shown = relay_show(d.path()).unwrap();
    assert!(shown.contains(&room) && !shown.contains(&cfg.secret), "{shown}");
    let again = relay_init(d.path(), "wss://relay.example", true, None).unwrap();
    assert!(!again.contains(&room), "--force makes a new room");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(d.path().join("data/worker/relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(again.contains("restart the connector (`dat worker connector serve`)"), "tests never run systemctl: {again}");
}

fn token_file(expires_at: Option<i64>) -> dat_org::wire::TokenFile {
    dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                               org_id: Some("oaaaaaaaaaaaa".into()), handle: Some("machine-desk".into()), expires_at }
}

#[test]
fn init_with_a_token_keeps_it_and_prints_no_allow_room() {
    let d = tempfile::tempdir().unwrap();
    let tf = token_file(Some(1_900_000_000));
    let out = relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
    assert!(!out.contains("--allow-room") && out.contains("token tabcdefghijkl"), "{out}");
    let cfg = files::relay(d.path()).unwrap().unwrap();
    assert_eq!((cfg.token.as_deref(), cfg.token_id.as_deref(), cfg.token_expires_at), (Some(tf.token.as_str()), Some("tabcdefghijkl"), Some(1_900_000_000)));
    // --force makes a new room and keeps the token with its id and expiry.
    let room = cfg.room().unwrap();
    relay_init(d.path(), "wss://relay.example", true, None).unwrap();
    let again = files::relay(d.path()).unwrap().unwrap();
    assert_ne!(again.room().unwrap(), room);
    assert_eq!((again.token, again.token_id, again.token_expires_at), (cfg.token, cfg.token_id, cfg.token_expires_at));
    // A new token file on --force replaces the token, its id and its expiry.
    let other = dat_org::wire::TokenFile { id: None, expires_at: None, ..token_file(None) };
    relay_init(d.path(), "wss://relay.example", true, Some(&other)).unwrap();
    let third = files::relay(d.path()).unwrap().unwrap();
    assert_eq!((third.token.as_deref(), third.token_id, third.token_expires_at), (Some(other.token.as_str()), None, None));
}

/// The connector retries a 4411 every 15 s for 2 min after this (the relay may not have the token yet).
#[test]
fn storing_a_token_records_when() {
    let d = tempfile::tempdir().unwrap();
    let set_at = |d: &Path| files::relay(d).unwrap().unwrap().token_set_at;
    relay_init(d.path(), "wss://relay.example", false, None).unwrap();
    assert_eq!(set_at(d.path()), None, "no token");
    relay_init(d.path(), "wss://relay.example", true, Some(&token_file(None))).unwrap();
    let first = set_at(d.path()).expect("init --token-file records it");
    assert!((crate::db::now() - first).abs() <= 2, "{first}");
    // --force without a token file keeps the token and its time.
    let mut cfg = files::relay(d.path()).unwrap().unwrap();
    cfg.token_set_at = Some(first - 1000);
    files::write_relay(d.path(), &cfg).unwrap();
    relay_init(d.path(), "wss://relay.example", true, None).unwrap();
    assert_eq!(set_at(d.path()), Some(first - 1000));
    relay_token(d.path(), &token_file(None)).unwrap();
    let swapped = set_at(d.path()).expect("relay token records it");
    assert!((crate::db::now() - swapped).abs() <= 2, "{swapped}");
}

#[test]
fn a_token_travels_only_over_wss_or_loopback() {
    let d = tempfile::tempdir().unwrap();
    let e = relay_init(d.path(), "ws://relay.example", false, Some(&token_file(None))).unwrap_err().to_string();
    assert!(e.contains("wss://"), "{e}");
    assert!(files::relay(d.path()).unwrap().is_none());
    relay_init(d.path(), "ws://127.0.0.1:9", false, Some(&token_file(None))).unwrap(); // loopback: tests, local operator
    assert!(relay_init(d.path(), "ws://relay.example", true, None).is_err(), "--force keeping a token onto ws://");
    let plain = tempfile::tempdir().unwrap();
    relay_init(plain.path(), "ws://relay.example", false, None).unwrap(); // token-free self-hosted: unchanged
    assert!(relay_token(plain.path(), &token_file(None)).is_err(), "a token onto an existing ws:// relay");
    for ok in ["wss://relay.example", "ws://localhost:7", "ws://[::1]:7/x", "ws://127.0.0.1"] {
        assert!(token_url_ok(ok).is_ok(), "{ok}");
    }
    for bad in ["ws://relay.example", "ws://127.0.0.1.evil.example", "ws://localhost.evil:7", "ws://10.0.0.1:7", "ws://user@relay.example"] {
        assert!(token_url_ok(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_member_token_file_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("alice.token");
    let tf = dat_org::wire::TokenFile { handle: Some("alice".into()), ..token_file(None) };
    std::fs::write(&p, serde_json::to_vec(&tf).unwrap()).unwrap();
    assert!(read_token_arg(&p).unwrap_err().to_string().contains("dat org login"));
    let machine = token_file(None);
    std::fs::write(&p, serde_json::to_vec(&machine).unwrap()).unwrap();
    assert_eq!(read_token_arg(&p).unwrap().token, machine.token);
}

#[test]
fn a_token_file_error_never_echoes_the_file() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("t");
    let secret = dat_org::token::new_token("oaaaaaaaaaaaa");
    // A value of the wrong type: serde would quote it in its message.
    std::fs::write(&p, format!(r#"{{"token":"{secret}","expires_at":"{secret}"}}"#)).unwrap();
    let e = format!("{:#}", read_token_arg(&p).unwrap_err());
    assert!(!e.contains(&secret) && e.contains(&p.display().to_string()), "{e}");
    assert!(format!("{:#}", read_token_arg(&d.path().join("missing")).unwrap_err()).contains("missing"));
}

/// The user's connector unit is restarted only when it serves this root: `relay token` for root B must
/// not restart root A's connector (and leave B's on the old token).
#[test]
fn only_this_roots_connector_unit_is_restarted() {
    use crate::update::testing::FakeSystemd;
    let d = tempfile::tempdir().unwrap();
    let (mine, other) = (d.path().join("mine"), d.path().join("other"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let sys = FakeSystemd::new(d.path().join("units"));
    std::fs::create_dir_all(&sys.unit_dir).unwrap();
    sys.active.lock().unwrap().insert(CONNECTOR_UNIT.into());
    let unit = |root: &Path| crate::worker::setup::connector_unit("/usr/bin/dat", &root.display().to_string(), None);
    std::fs::write(sys.unit_dir.join(CONNECTOR_UNIT), unit(&other)).unwrap();
    let out = restart_connector_on(&sys, &mine);
    assert!(out.contains("serves another root") && out.contains("worker connector serve"), "{out}");
    assert!(sys.calls.lock().unwrap().is_empty(), "nothing restarted: {:?}", sys.calls.lock().unwrap());
    std::fs::remove_file(sys.unit_dir.join(CONNECTOR_UNIT)).unwrap();
    assert!(restart_connector_on(&sys, &mine).contains("worker connector serve"), "no unit: by hand");
    assert!(sys.calls.lock().unwrap().is_empty());
    std::fs::write(sys.unit_dir.join(CONNECTOR_UNIT), unit(&mine)).unwrap();
    assert_eq!(restart_connector_on(&sys, &mine), "restarted dat-worker-connector");
    assert_eq!(*sys.calls.lock().unwrap(), [format!("systemctl restart {CONNECTOR_UNIT}")]);
}

#[test]
fn relay_token_keeps_the_room_and_secret() {
    let d = tempfile::tempdir().unwrap();
    assert!(relay_token(d.path(), &token_file(None)).unwrap_err().to_string().contains("relay init"));
    relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
    let before = files::relay(d.path()).unwrap().unwrap();
    let new = dat_org::wire::TokenFile { id: Some("tnewnewnewnew".into()), ..token_file(Some(2_000_000_000)) };
    let out = relay_token(d.path(), &new).unwrap();
    assert!(out.contains("restart the connector"), "{out}");
    assert!(!out.contains(&new.token), "{out}");
    let after = files::relay(d.path()).unwrap().unwrap();
    assert_eq!((after.secret, after.url), (before.secret, before.url));
    assert_eq!((after.token, after.token_id.as_deref()), (Some(new.token.clone()), Some("tnewnewnewnew")));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(files::dir(d.path()).join("relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn show_names_the_token_and_the_last_close_with_its_fix_but_never_secrets() {
    let d = tempfile::tempdir().unwrap();
    let tf = token_file(Some(1_900_000_000));
    relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
    std::fs::write(files::dir(d.path()).join("connector-state.json"),
        r#"{"relay":{"event":"closed 4411 token invalid, expired or revoked","code":4411,"at":5}}"#).unwrap();
    let out = relay_show(d.path()).unwrap();
    assert!(out.contains("token tabcdefghijkl, valid through 2030-03-17 (expires 2030-03-17T17:46:40Z)"), "{out}");
    let midnight = dat_org::day::day_start("2030-03-18").unwrap();
    let cfg = files::RelayCfg { url: "wss://r".into(), secret: "s".into(), token: Some("x".into()), token_id: Some("t1".into()), token_expires_at: Some(midnight), token_set_at: None };
    assert_eq!(token_line(&cfg), "token t1, valid through 2030-03-17 (expires 2030-03-18T00:00:00Z)");
    assert!(out.contains("closed 4411") && out.contains("relay token --token-file"), "{out}");
    assert!(!out.contains("--allow-room"), "{out}");
    let cfg = files::relay(d.path()).unwrap().unwrap();
    assert!(!out.contains(&tf.token) && !out.contains(&cfg.secret));
    // A hostile event text is one line without control characters.
    std::fs::write(files::dir(d.path()).join("connector-state.json"),
        "{\"relay\":{\"event\":\"closed 4412 x\\u001b[2J\\nfix: lies\",\"code\":4412,\"at\":5}}").unwrap();
    let out = relay_show(d.path()).unwrap();
    assert!(!out.contains('\u{1b}') && out.lines().filter(|l| l.starts_with("fix:")).count() == 1, "{out}");
    assert!(out.contains("retries every 60 s"), "{out}");
}

#[test]
fn a_bare_token_file_has_unknown_id_and_expiry() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("t");
    std::fs::write(&p, format!("{}\n", dat_org::token::new_token("oaaaaaaaaaaaa"))).unwrap();
    let tf = read_token_arg(&p).unwrap();
    let out = relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
    assert!(out.contains("can't be checked here") && out.contains("4411"), "a bare line is taken with a warning: {out}");
    assert!(relay_show(d.path()).unwrap().contains("token id and expiry unknown"));
    // A JSON file without a handle: the same warning, from relay token too.
    let out = relay_token(d.path(), &dat_org::wire::TokenFile { handle: None, ..token_file(None) }).unwrap();
    assert!(out.contains("can't be checked here"), "{out}");
    // A machine token's file names its handle: no warning.
    assert!(!relay_token(d.path(), &token_file(None)).unwrap().contains("can't be checked here"));
    std::fs::write(&p, "not a token").unwrap();
    assert!(read_token_arg(&p).is_err());
}

#[test]
fn an_expired_or_foreign_token_file_is_refused_before_storing() {
    let d = tempfile::tempdir().unwrap();
    let past = dat_org::wire::TokenFile { expires_at: Some(crate::db::now() - 1), ..token_file(None) };
    let e = relay_init(d.path(), "wss://relay.example", false, Some(&past)).unwrap_err().to_string();
    assert!(e.contains("expired"), "{e}");
    assert!(files::relay(d.path()).unwrap().is_none());
    let foreign = dat_org::wire::TokenFile { org_id: Some("obbbbbbbbbbbb".into()), ..token_file(None) };
    let e = relay_init(d.path(), "wss://relay.example", false, Some(&foreign)).unwrap_err().to_string();
    assert!(e.contains("org"), "{e}");
    assert!(files::relay(d.path()).unwrap().is_none());
    relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
    let before = files::relay(d.path()).unwrap().unwrap();
    assert!(relay_token(d.path(), &past).is_err() && relay_token(d.path(), &foreign).is_err());
    assert_eq!(files::relay(d.path()).unwrap().unwrap().token, before.token, "nothing stored");
    let p = d.path().join("past.json");
    std::fs::write(&p, serde_json::to_vec(&past).unwrap()).unwrap();
    assert!(read_token_arg(&p).is_err());
}

#[test]
fn force_onto_ws_with_a_token_says_how_to_drop_it() {
    let d = tempfile::tempdir().unwrap();
    relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
    let e = relay_init(d.path(), "ws://relay.example", true, None).unwrap_err().to_string();
    let path = files::dir(d.path()).join("relay.json");
    assert!(e.contains(&format!("remove {}", path.display())) && e.contains("relay init"), "{e}");
    // As it says: without relay.json, a token-free relay on ws:// is R1's.
    std::fs::remove_file(&path).unwrap();
    relay_init(d.path(), "ws://relay.example", false, None).unwrap();
}

#[test]
fn delete_the_token_file_but_not_stdin() {
    assert_eq!(token_file_note(Path::new("-")), None);
    assert_eq!(token_file_note(Path::new("/tmp/m.json")).as_deref(), Some("delete /tmp/m.json: the token now lives in relay.json"));
}

/// An old `dat worker pair`, paused before its cleanup while the next one wrote its code,
/// leaves that code alone.
#[test]
fn an_old_pairs_cleanup_leaves_a_newer_code_alone() {
    let d = tempfile::tempdir().unwrap();
    let p = |secret: &str| files::Pending { secret: secret.into(), exp: i64::MAX, replace: false };
    files::write_pending(d.path(), &p("old")).unwrap();
    let old = RemovePending { root: d.path(), secret: "old".into() };
    files::write_pending(d.path(), &p("new")).unwrap();
    drop(old);
    assert_eq!(files::pending(d.path(), 0).map(|p| p.secret).as_deref(), Some("new"));
    drop(RemovePending { root: d.path(), secret: "new".into() });
    assert!(files::pending(d.path(), 0).is_none(), "its own code goes with it");
}

/// A yes waits past the code's end for its commit, but not once its attempt was withdrawn.
#[test]
fn only_a_live_yes_extends_the_wait() {
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut d = Deadline { end, yes: None };
    assert_eq!(d.until(), end);
    let t = end - Duration::from_secs(1);
    d.said_yes(1, t);
    assert_eq!(d.until(), t + YES_GRACE);
    d.ended(2);
    assert_eq!(d.until(), t + YES_GRACE, "another attempt's end changes nothing");
    d.ended(1);
    assert_eq!(d.until(), end, "a yes to a withdrawn attempt doesn't extend the wait");
    d.said_yes(3, t);
    d.prompt();
    assert_eq!(d.until(), end, "a new prompt means the yes'd attempt ended");
}
