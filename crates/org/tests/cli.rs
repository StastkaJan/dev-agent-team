//! The `dat-org` binary on a temp database: the operator's `admin` commands and `serve` on loopback.
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

const BIN: &str = env!("CARGO_BIN_EXE_dat-org");

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn run(args: &[&str]) -> Out {
    let o = Command::new(BIN).args(args).output().expect("run dat-org");
    Out {
        ok: o.status.success(),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn admin(db: &Path, args: &[&str]) -> Out {
    let db = db.to_str().unwrap();
    let mut all = vec!["admin", "--db", db];
    all.extend_from_slice(args);
    run(&all)
}

/// The value after `<key> ` on a line of `out`.
fn field(out: &str, key: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key} ")))
        .unwrap_or_else(|| panic!("no {key:?} in {out}"))
        .trim()
        .to_string()
}

fn temp_db() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("org.db");
    (dir, db)
}

/// Creates `acme`; returns (org id, token).
fn create_acme(db: &Path) -> (String, String) {
    let o = admin(db, &["--create", "create-org", "acme"]);
    assert!(o.ok, "{}", o.stderr);
    (field(&o.stdout, "org"), field(&o.stdout, "token"))
}

#[test]
fn create_org_prints_the_token_once_and_list_orgs_shows_it() {
    let (_d, db) = temp_db();
    let o = admin(&db, &["--create", "create-org", "acme"]);
    assert!(o.ok, "{}", o.stderr);
    let org = field(&o.stdout, "org");
    let token = field(&o.stdout, "token");
    assert!(org.starts_with('o') && org.len() == 13, "{org}");
    assert!(token.starts_with(&format!("dat_org_{org}_")), "{token}");
    assert!(field(&o.stdout, "token-id").starts_with('t'));
    assert!(!o.stderr.contains(&token), "the token only on stdout");
    let l = admin(&db, &["list-orgs"]);
    assert!(l.ok, "{}", l.stderr);
    let row = l
        .stdout
        .lines()
        .find(|r| r.contains("acme"))
        .unwrap_or_else(|| panic!("{}", l.stdout));
    let cols: Vec<&str> = row.split('\t').collect();
    assert_eq!(
        (cols[0], cols[1], cols[3]),
        (org.as_str(), "acme", "1"),
        "{row}"
    );
    assert!(!l.stdout.contains("dat_org_") && !l.stderr.contains("dat_org_"));
    // The name is unique.
    assert!(!admin(&db, &["create-org", "acme"]).ok);
}

#[test]
fn reset_admins_by_name_prints_a_fresh_handle() {
    let (_d, db) = temp_db();
    let (org, old) = create_acme(&db);
    let o = admin(&db, &["reset-admins", "acme"]);
    assert!(o.ok, "{}", o.stderr);
    assert!(
        field(&o.stdout, "handle").starts_with("admin-reset-"),
        "{}",
        o.stdout
    );
    let new = field(&o.stdout, "token");
    assert!(new.starts_with("dat_org_") && new != old);
    let d = dat_org::Db::open(&db).unwrap();
    let now = dat_org::clock::system_clock()();
    let refused = d
        .tx_now(|tx| dat_org::rules::authenticate(tx, &old, now))
        .unwrap_err();
    assert_eq!(refused.status, 401);
    let c = d
        .tx_now(|tx| dat_org::rules::authenticate(tx, &new, now))
        .unwrap();
    assert!(c.is_admin() && c.org == org);
    // By id too.
    assert!(admin(&db, &["reset-admins", &org]).ok);
    assert!(!admin(&db, &["reset-admins", "globex"]).ok);
}

#[test]
fn quotas_set_and_show() {
    let (_d, db) = temp_db();
    create_acme(&db);
    let o = admin(&db, &["quotas", "acme", "--set", "rooms_per_org=40"]);
    assert!(o.ok, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["rooms_per_org"], 40);
    let shown: serde_json::Value =
        serde_json::from_str(&admin(&db, &["quotas", "acme"]).stdout).unwrap();
    assert_eq!(shown, v);
    let bad = admin(&db, &["quotas", "acme", "--set", "rooms=3"]);
    assert!(!bad.ok);
    for name in [
        "rooms_per_token",
        "rooms_per_org",
        "room_rate",
        "room_burst",
    ] {
        assert!(bad.stderr.contains(name), "{}", bad.stderr);
    }
    // The change is audited.
    let d = dat_org::Db::open(&db).unwrap();
    let n: i64 = d
        .tx_now(|tx| {
            Ok(tx.query_row(
                "SELECT COUNT(*) FROM audit WHERE kind = 'org.quotas'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn quotas_are_validated() {
    let (_d, db) = temp_db();
    create_acme(&db);
    for (set, name) in [
        ("room_rate=0", "room_rate"),
        ("room_burst=1000", "room_burst"),
        ("rooms_per_org=4294967296", "rooms_per_org"),
        ("rooms_per_token=0", "rooms_per_token"),
    ] {
        let o = admin(&db, &["quotas", "acme", "--set", set]);
        assert!(!o.ok, "{set}");
        assert!(o.stderr.contains(name), "{set}: {}", o.stderr);
    }
    // One bad value refuses the whole command.
    assert!(
        !admin(
            &db,
            &[
                "quotas",
                "acme",
                "--set",
                "rooms_per_org=40",
                "--set",
                "room_rate=0"
            ]
        )
        .ok
    );
    let shown: dat_org::wire::RelayQuotas =
        serde_json::from_str(&admin(&db, &["quotas", "acme"]).stdout).unwrap();
    assert_eq!(shown, dat_org::wire::RelayQuotas::default());
}

#[test]
fn delete_org_needs_yes() {
    let (_d, db) = temp_db();
    let (org, _) = create_acme(&db);
    let d = dat_org::Db::open(&db).unwrap();
    // Some usage and a second org that must survive.
    d.tx_now(|tx| {
        let t: String =
            tx.query_row("SELECT id FROM tokens WHERE org = ?1", [&org], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO usage VALUES ('r1', ?1, 'AAAAAA', '2026-11-06', ?2, 1, 1, 1)",
            [&t, &org],
        )?;
        Ok(())
    })
    .unwrap();
    drop(d);
    assert!(admin(&db, &["create-org", "globex"]).ok);
    assert!(!admin(&db, &["delete-org", "acme"]).ok);
    assert!(admin(&db, &["list-orgs"]).stdout.contains("acme"));
    let o = admin(&db, &["delete-org", "acme", "--yes"]);
    assert!(o.ok, "{}", o.stderr);
    let l = admin(&db, &["list-orgs"]).stdout;
    assert!(!l.contains("acme") && l.contains("globex"), "{l}");
    let d = dat_org::Db::open(&db).unwrap();
    for table in ["tokens", "handles", "audit", "usage"] {
        let n: i64 = d
            .tx_now(|tx| {
                Ok(tx.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE org = ?1"),
                    [&org],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(n, 0, "{table}");
    }
    assert!(!admin(&db, &["delete-org", "acme", "--yes"]).ok, "gone");
}

#[test]
fn relay_key_is_0600_and_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("relay.key");
    let p = path.to_str().unwrap();
    let o = run(&["admin", "relay-key", p]);
    assert!(o.ok, "{}", o.stderr);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let text = std::fs::read_to_string(&path).unwrap();
    let key = text.strip_suffix('\n').unwrap();
    assert_eq!(key.len(), 43);
    assert!(key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    assert!(
        !o.stdout.contains(key) && !o.stderr.contains(key),
        "never printed"
    );
    let again = run(&["admin", "relay-key", p]);
    assert!(!again.ok);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn an_id_shaped_org_name_is_refused() {
    let (_d, db) = temp_db();
    let o = admin(&db, &["--create", "create-org", "oaaaaaaaaaaaa"]);
    assert!(!o.ok);
    assert!(!o.stdout.contains("dat_org_"));
}

#[test]
fn admin_refuses_a_missing_database_without_create() {
    let (_d, db) = temp_db();
    for args in [
        &["list-orgs"][..],
        &["create-org", "acme"],
        &["reset-admins", "acme"],
        &["quotas", "acme"],
        &["delete-org", "acme", "--yes"],
    ] {
        let o = admin(&db, args);
        assert!(!o.ok, "{args:?}: {}", o.stdout);
        assert!(
            o.stderr.contains("no database") && o.stderr.contains("--create"),
            "{args:?}: {}",
            o.stderr
        );
        assert!(!db.exists(), "{args:?} created the file");
    }
    create_acme(&db);
    assert!(admin(&db, &["list-orgs"]).stdout.contains("acme"));
}

#[test]
fn version_is_answered() {
    let o = run(&["--version"]);
    assert!(o.ok);
    assert!(o.stdout.contains(env!("CARGO_PKG_VERSION")), "{}", o.stdout);
}

/// `serve` on loopback: returns the child (killed on drop), its base url and its stderr.
async fn serve(
    db: &Path,
    key_file: Option<&Path>,
) -> (
    tokio::process::Child,
    String,
    BufReader<tokio::process::ChildStderr>,
) {
    let mut cmd = tokio::process::Command::new(BIN);
    cmd.args([
        "serve",
        "--listen",
        "127.0.0.1:0",
        "--db",
        db.to_str().unwrap(),
    ]);
    if let Some(k) = key_file {
        cmd.args(["--relay-key-file", k.to_str().unwrap()]);
    }
    let mut child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut first = String::new();
    tokio::time::timeout(Duration::from_secs(20), err.read_line(&mut first))
        .await
        .expect("serve printed its address")
        .unwrap();
    let addr = first
        .trim()
        .strip_prefix("dat-org listening on ")
        .unwrap_or_else(|| panic!("{first}"))
        .to_string();
    (child, format!("http://{addr}"), err)
}

/// Kills the child and returns everything else it wrote to stderr.
async fn stop(
    mut child: tokio::process::Child,
    mut err: BufReader<tokio::process::ChildStderr>,
) -> String {
    child.kill().await.unwrap();
    let mut rest = String::new();
    let _ = err.read_to_string(&mut rest).await;
    rest
}

async fn get(url: &str, bearer: &str) -> u16 {
    reqwest::Client::new()
        .get(url)
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn serve_answers_on_loopback() {
    let (dir, db) = temp_db();
    let (_, token) = create_acme(&db);
    let key_file = dir.path().join("relay.key");
    assert!(run(&["admin", "relay-key", key_file.to_str().unwrap()]).ok);
    let key = std::fs::read_to_string(&key_file).unwrap();
    let key = key.trim();
    let (child, url, err) = serve(&db, Some(&key_file)).await;
    assert_eq!(get(&format!("{url}/v1/whoami"), &token).await, 200);
    assert_eq!(get(&format!("{url}/v1/relay/admission"), key).await, 200);
    assert_eq!(get(&format!("{url}/v1/relay/admission"), "nope").await, 401);
    let log = stop(child, err).await;
    assert!(!log.contains(key), "the key is never logged: {log}");
    assert!(!log.contains(&token), "{log}");
    assert!(!log.contains("no relay key"), "{log}");
    assert!(!log.contains("127.0.0.1"), "no request lines: {log}");
}

#[tokio::test]
async fn serve_without_a_relay_key_says_so_once_and_answers_404() {
    let (_dir, db) = temp_db();
    let (_, token) = create_acme(&db);
    let (child, url, err) = serve(&db, None).await;
    assert_eq!(get(&format!("{url}/v1/relay/admission"), &token).await, 404);
    assert_eq!(get(&format!("{url}/v1/relay/admission"), "").await, 404);
    let log = stop(child, err).await;
    assert_eq!(
        log.matches("no relay key: the relay endpoints answer 404")
            .count(),
        1,
        "{log}"
    );
}

#[tokio::test]
async fn serve_refuses_an_empty_relay_key_file() {
    let (dir, db) = temp_db();
    let key_file = dir.path().join("relay.key");
    std::fs::write(&key_file, "  \n").unwrap();
    let o = tokio::process::Command::new(BIN)
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--db",
            db.to_str().unwrap(),
        ])
        .args(["--relay-key-file", key_file.to_str().unwrap()])
        .kill_on_drop(true)
        .output();
    let o = tokio::time::timeout(Duration::from_secs(20), o)
        .await
        .expect("exits")
        .unwrap();
    assert!(!o.status.success());
}
