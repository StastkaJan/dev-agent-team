use super::*;

fn workers_bundle(local: &str) -> (tempfile::TempDir, Connection) {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), local, "{}\n");
    std::fs::write(tmp.path().join("config/active_profile"), "t").unwrap();
    let conn = crate::db::open(&tmp.path().join("data/state.db")).unwrap();
    (tmp, conn)
}

fn worker_row(name: &str, ssh: &str, root: &str) -> Value {
    json!({"name": name, "ssh": ssh, "root": root, "jobs": 3, "drain": false, "command": null})
}

#[test]
fn a_worker_a_run_on_default_names_stays() {
    let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\nrun_on: desk\n");
    let rev = || workers_read(tmp.path()).unwrap()["revision"].clone();
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
    assert!(e.contains("worker desk is the run_on default in config/local/t/profile.yaml"), "{e}");
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n").unwrap();
    std::fs::write(tmp.path().join("profiles/t/repos.yaml"), "atlas: {vcs: local}\n").unwrap();
    std::fs::write(tmp.path().join("config/local/t/repos.yaml"), "atlas: {run_on: desk}\n").unwrap();
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
    assert!(e.contains("config/local/t/repos.yaml: atlas"), "{e}");
    // A new address is fine: only removal is refused.
    workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("desk", "mrc@10.0.0.9", "~/w")]})).unwrap();
}

#[test]
fn splice_replaces_only_the_workers_block() {
    let b = "workers:\n  a:\n    root: /w\n";
    assert_eq!(splice_workers("", Some(b)), b);
    assert_eq!(splice_workers("# mine\n{}\n", Some(b)), format!("# mine\n{b}"));
    assert_eq!(splice_workers("boxes: {max: 1}", Some(b)), format!("boxes: {{max: 1}}\n{b}"));
    assert_eq!(splice_workers("workers: {x: {root: /x}}\nboxes: {max: 1}\n", Some(b)), format!("{b}boxes: {{max: 1}}\n"));
    assert_eq!(
        splice_workers("workers:\n  x:\n    root: /x\n\n  # about y\n  y: {root: /y}\n# about boxes\nboxes: {max: 1}\n", Some(b)),
        format!("{b}# about boxes\nboxes: {{max: 1}}\n")
    );
    assert_eq!(splice_workers("workers_old: 1\nworkers:\n  x: {root: /x}\n", None), "workers_old: 1\n");
    assert_eq!(splice_workers("# only workers\nworkers:\n  x: {root: /x}\n", None), "# only workers\n{}\n");
}

#[test]
fn workers_save_keeps_the_rest_of_the_local_file() {
    let local = "# my laptop\nboxes:\n  max: 1 # small box budget\nworkers:\n  old: {ssh: mrc@old.lan, root: ~/dat}\n# trailing note\nreview:\n  auto: true\n";
    let (tmp, conn) = workers_bundle(local);
    let path = tmp.path().join("config/local/t/profile.yaml");
    let repos = std::fs::read(tmp.path().join("profiles/t/repos.yaml")).unwrap();
    let default = std::fs::read(tmp.path().join("profiles/default/profile.yaml")).unwrap();
    let read = workers_read(tmp.path()).unwrap();
    assert_eq!(read["workers"][0]["name"], "old");
    assert_eq!(read["revision"], file_revision("t", &path).unwrap());
    let saved = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [
        {"name": "desk", "ssh": "mrc@desk.lan:2222", "root": "~/dat-worker", "jobs": 2, "drain": true, "command": null}]})).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# my laptop\nboxes:\n  max: 1 # small box budget\nworkers:\n"), "{text}");
    assert!(text.ends_with("# trailing note\nreview:\n  auto: true\n"), "{text}");
    assert!(!text.contains("old"), "{text}");
    let p = profile::load(tmp.path(), "t").unwrap();
    assert_eq!(p.workers["desk"], profile::Worker { ssh: Some("mrc@desk.lan:2222".into()), root: "~/dat-worker".into(), jobs: 2, drain: true, command: None, paired: None });
    assert_eq!(p.boxes.max, 1);
    assert!(p.review.auto);
    assert_eq!(saved["revision"], file_revision("t", &path).unwrap());
    // Only the local layer is written.
    assert_eq!(std::fs::read(tmp.path().join("profiles/t/repos.yaml")).unwrap(), repos);
    assert_eq!(std::fs::read(tmp.path().join("profiles/default/profile.yaml")).unwrap(), default);
    assert!(!tmp.path().join("profiles/t/profile.yaml").exists());
}

#[test]
fn a_paired_row_round_trips_and_takes_no_ssh() {
    let (tmp, conn) = workers_bundle("workers:\n  old: {ssh: mrc@old.lan, root: ~/dat}\n");
    let read = workers_read(tmp.path()).unwrap();
    let k = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let row = |extra: Value| {
        let mut r = json!({"name": "desk", "root": "/home/o/dat-worker", "jobs": 2, "drain": false, "paired": {"key": k, "direct": "192.168.1.20:7790"}});
        r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        r
    };
    let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [row(json!({"ssh": "mrc@desk"}))]})).unwrap_err());
    assert!(e.contains("take no `ssh` or `command`"), "{e}");
    workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [row(json!({}))]})).unwrap();
    let back = workers_read(tmp.path()).unwrap();
    assert_eq!(back["workers"][0]["paired"], json!({"key": k, "direct": "192.168.1.20:7790"}));
    let p = profile::load(tmp.path(), "t").unwrap();
    assert_eq!(p.workers["desk"].paired.as_ref().unwrap().direct.as_deref(), Some("192.168.1.20:7790"));
}

#[test]
fn a_file_changed_since_the_form_loaded_is_not_overwritten() {
    let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
    let read = workers_read(tmp.path()).unwrap();
    let path = tmp.path().join("config/local/t/profile.yaml");
    std::fs::write(&path, "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, jobs: 1}\n").unwrap();
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": []})).unwrap_err().to_string();
    assert_eq!(e, "config/local/t/profile.yaml changed outside the app — reload");
    assert!(std::fs::read_to_string(&path).unwrap().contains("jobs: 1"));
}

#[test]
fn a_file_created_or_deleted_since_the_form_loaded_is_not_overwritten() {
    let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
    let path = tmp.path().join("config/local/t/profile.yaml");
    let stale = "config/local/t/profile.yaml changed outside the app — reload";
    let read = workers_read(tmp.path()).unwrap();
    std::fs::remove_file(&path).unwrap();
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": []})).unwrap_err().to_string();
    assert_eq!(e, stale);
    assert!(!path.exists());
    let read = workers_read(tmp.path()).unwrap();
    assert_eq!((read["revision"].as_str(), read["exists"].as_bool()), (Some(workers_revision("t", None).as_str()), Some(false)));
    std::fs::write(&path, "boxes: {max: 1}\n").unwrap();
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": workers_revision("t", None), "workers": [worker_row("desk", "mrc@desk.lan", "~/w")]}))
        .unwrap_err().to_string();
    assert_eq!(e, stale);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "boxes: {max: 1}\n");
    // A missing file is created on save, with only the workers block.
    std::fs::remove_file(&path).unwrap();
    workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": workers_revision("t", None), "workers": [worker_row("desk", "mrc@desk.lan", "~/w")]})).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "workers:\n  desk:\n    ssh: mrc@desk.lan\n    root: ~/w\n    jobs: 3\n");
}

#[tokio::test]
async fn workers_save_validates_and_keeps_workers_with_runs() {
    let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
    let rev = || workers_read(tmp.path()).unwrap()["revision"].clone();
    let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("x", "nohost", "~/w")]})).unwrap_err());
    assert!(e.contains("worker x") && e.contains("user@host"), "{e}");
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("x", "a@b", "~/w"), worker_row("x", "a@c", "~/v")]})).unwrap_err().to_string();
    assert!(e.contains("two workers are named x"), "{e}");
    assert!(workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [], "extra": 1})).is_err(), "unknown fields are refused");
    conn.execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('K-1', 'IMPLEMENTING', 0, 0, '{\"worker\":\"desk\"}')", []).unwrap();
    for workers in [json!([]), json!([worker_row("desk", "mrc@desk.lan", "~/other")])] {
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": workers})).unwrap_err().to_string();
        assert!(e.contains("worker desk has 1 unfinished run"), "{e}");
    }
    // A new address and drain are fine with runs there.
    let mut row = worker_row("desk", "mrc@10.0.0.9", "~/w");
    row["drain"] = json!(true);
    workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [row]})).unwrap();
    let w = &profile::load(tmp.path(), "t").unwrap().workers["desk"];
    assert!(w.drain && w.ssh.as_deref() == Some("mrc@10.0.0.9"));
    // A finished review whose checkout on the worker isn't removed yet keeps it too.
    conn.execute("UPDATE issues SET state = 'DONE' WHERE key = 'K-1'", []).unwrap();
    conn.execute("INSERT INTO cleanup (key, gen, host, root, created_at) VALUES ('R-1', 1, 'desk', '~/w', 0)", []).unwrap();
    let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
    assert!(e.contains("worker desk has 1 pending cleanup"), "{e}");
    assert!(e.contains("dat worker rm desk --drop-cleanup"), "the way out is named: {e}");
    // A worker gone for good: removing it drops its cleanups, on request only, and says so.
    conn.execute("INSERT INTO cleanup (key, gen, host, root, created_at) VALUES ('R-2', 1, 'lab', '~/w', 0)", []).unwrap();
    // A checkout on lab whose op ran on desk: only the op is gone with desk.
    conn.execute("INSERT INTO cleanup (key, gen, host, root, op, op_worker, created_at) VALUES ('R-3', 1, 'lab', '~/w', 'op9', 'desk', 0)", []).unwrap();
    let e = crate::worker::cli::rm(tmp.path(), &conn, "desk", false).await.unwrap_err().to_string();
    assert!(e.contains("--drop-cleanup"), "{e}");
    crate::worker::cli::rm(tmp.path(), &conn, "desk", true).await.unwrap();
    assert!(!profile::load(tmp.path(), "t").unwrap().workers.contains_key("desk"));
    let left: Vec<(String, String, Option<String>, Option<String>)> = conn.prepare("SELECT key, host, op, op_worker FROM cleanup ORDER BY key").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(left, [("R-2".into(), "lab".into(), None, None), ("R-3".into(), "lab".into(), None, None)],
        "only desk's checkouts go; another machine's checkout stays, without desk's op");
    let ev: String = conn.query_row("SELECT json FROM events WHERE kind = 'cleanup_dropped'", [], |r| r.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&ev).unwrap(), json!({"worker": "desk", "count": 1, "ops_forgotten": 1}));
}

#[test]
fn workers_save_is_bound_to_the_profile_it_loaded() {
    let (tmp, conn) = workers_bundle("{}\n");
    let t_path = tmp.path().join("config/local/t/profile.yaml");
    let u_path = tmp.path().join("config/local/u/profile.yaml");
    std::fs::remove_file(&t_path).unwrap();
    let read = workers_read(tmp.path()).unwrap();
    assert_eq!(read["profile"], "t");
    // Missing or identical files of two profiles still have different revisions.
    assert_ne!(workers_revision("t", None), workers_revision("u", None));
    assert_ne!(workers_revision("t", Some(b"{}\n")), workers_revision("u", Some(b"{}\n")));
    assert_ne!(workers_revision("t", None), workers_revision("t", Some(b"")));
    std::fs::write(tmp.path().join("config/active_profile"), "u").unwrap();
    let stale = "config/local/u/profile.yaml changed outside the app — reload";
    let row = [worker_row("desk", "mrc@desk.lan", "~/w")];
    for profile in ["t", "u"] {
        let e = workers_save(tmp.path(), &conn, json!({"profile": profile, "revision": read["revision"], "workers": row})).unwrap_err();
        assert_eq!(e.to_string(), stale);
    }
    let e = workers_save(tmp.path(), &conn, json!({"revision": read["revision"], "workers": row})).unwrap_err();
    assert_eq!(e.to_string(), "invalid workers JSON at $.profile");
    assert!(!u_path.exists() && !t_path.exists());
    let read = workers_read(tmp.path()).unwrap();
    assert_eq!(read["profile"], "u");
    workers_save(tmp.path(), &conn, json!({"profile": "u", "revision": read["revision"], "workers": row})).unwrap();
    assert!(u_path.exists() && !t_path.exists());
}

#[test]
fn bad_workers_json_names_the_place_not_the_value() {
    let (tmp, conn) = workers_bundle("{}\n");
    let rev = workers_read(tmp.path()).unwrap()["revision"].clone();
    let mut row = worker_row("desk", "mrc@desk.lan", "~/w");
    let cases = [
        (json!({"profile": "t", "revision": rev, "workers": [{"jobs": "sk-SECRET"}]}), "$.workers[0]"),
        (json!({"profile": "t", "revision": rev, "workers": "sk-SECRET"}), "$.workers"),
        (json!({"profile": "t", "revision": rev, "workers": [], "sk-SECRET": 1}), "$"),
        (json!({"profile": "t", "revision": rev, "workers": [], "extra": "sk-SECRET"}), "$: unknown field"),
        (json!({"profile": "t", "revision": rev, "workers": [{"name": "desk", "root": "/w", "jobs": 1, "sk-SECRET": 1}]}), "$.workers[0]: unknown field"),
        (json!(["sk-SECRET"]), "$"),
    ];
    for (input, at) in cases {
        let e = format!("{:#}", workers_save(tmp.path(), &conn, input).unwrap_err());
        assert!(e.starts_with(&format!("invalid workers JSON at {at}")) && !e.contains("SECRET"), "{e}");
    }
    for (field, bad, at) in [("jobs", json!("sk-SECRET"), "jobs"), ("command", json!(["dat", 1, "sk-SECRET"]), "command"), ("ssh", json!(["sk-SECRET"]), "ssh")] {
        row[field] = bad;
        let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev, "workers": [row.clone()]})).unwrap_err());
        assert_eq!(e, format!("invalid workers JSON at $.workers[0].{at}"));
        row = worker_row("desk", "mrc@desk.lan", "~/w");
    }
}

#[test]
fn a_crlf_file_stays_crlf() {
    let (tmp, conn) = workers_bundle("boxes:\r\n  max: 1\r\nworkers:\r\n  old: {ssh: mrc@old.lan, root: /w}\r\nreview:\r\n  auto: true\r\n");
    let read = workers_read(tmp.path()).unwrap();
    workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": [worker_row("desk", "mrc@desk.lan", "~/w")]})).unwrap();
    let text = std::fs::read_to_string(tmp.path().join("config/local/t/profile.yaml")).unwrap();
    assert!(!text.replace("\r\n", "").contains('\n'), "{text:?}");
    assert!(text.starts_with("boxes:\r\n  max: 1\r\nworkers:\r\n  desk:\r\n") && text.ends_with("review:\r\n  auto: true\r\n"), "{text:?}");
    let p = profile::load(tmp.path(), "t").unwrap();
    assert!(p.review.auto && p.boxes.max == 1 && p.workers.contains_key("desk"));
    assert_eq!(splice_workers("a: 1\r\n", None), "a: 1\r\n");
    assert_eq!(splice_workers("# c\r\nworkers: {}\r\n", None), "# c\r\n{}\r\n");
}

#[test]
fn removing_the_last_worker_never_leaves_a_null_overlay() {
    // A null overlay replaces the whole profile: `profile::load` then fails.
    let (tmp, conn) = workers_bundle("---\n");
    assert!(profile::load(tmp.path(), "t").is_err());
    for local in ["---\nworkers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n", "%YAML 1.1\n---\nworkers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n"] {
        let path = tmp.path().join("config/local/t/profile.yaml");
        std::fs::write(&path, local).unwrap();
        let read = workers_read(tmp.path()).unwrap();
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": read["revision"], "workers": []})).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("{}\n"), "{text:?}");
        let p = profile::load(tmp.path(), "t").unwrap();
        assert!(p.workers.is_empty() && p.tracker.kind == "local");
    }
}

#[test]
fn layouts_the_splice_cannot_handle_are_refused_untouched() {
    let unsafe_edit = "can't change `workers:` in this file safely";
    let w = "{ssh: mrc@desk.lan, root: ~/w}";
    for (local, refused_by_verify) in [
        // Flow style whose closing brace sits at column 0.
        (format!("workers: {{\n  desk: {w}\n}}\nboxes: {{max: 1}}\n"), true),
        // An anchor on the block, used elsewhere.
        (format!("workers: &w\n  desk: {w}\nreview: {{auto: true}}\nextra: *w\n"), true),
        // A multi-line quoted string with a line that looks like a `workers:` key.
        ("note: \"one\nworkers: two\n  three\"\nboxes: {max: 1}\n".to_string(), true),
        // Several documents.
        (format!("workers:\n  desk: {w}\n---\nboxes: {{max: 1}}\n"), false),
    ] {
        let (tmp, conn) = workers_bundle(&local);
        let path = tmp.path().join("config/local/t/profile.yaml");
        let rev = file_revision("t", &path).unwrap();
        if refused_by_verify {
            // The file reads: only the parse-after check stops the save.
            assert_eq!(workers_read(tmp.path()).unwrap()["revision"], rev, "{local}");
        }
        let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev,
            "workers": [worker_row("lab", "mrc@lab.lan", "/srv/dat")]})).unwrap_err());
        assert_eq!(e.contains(unsafe_edit), refused_by_verify, "{local}: {e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), local);
    }
}

#[test]
fn digest_is_fnv1a() {
    assert_eq!(crate::worker::digest(b""), "cbf29ce484222325");
    assert_eq!(crate::worker::digest(b"a"), "af63dc4c8601ec8c");
}
