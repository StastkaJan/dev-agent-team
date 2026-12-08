use super::*;

#[tokio::test]
async fn a_worker_whose_images_are_not_this_laptops_is_not_ready() {
    let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let docker = crate::worker::testing::labelled_docker(bin.path());
    let _d = daemon::spawn_reporting(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into(), &docker).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
    let base = set(&["dat/agent-base", "dat/proxy"]);
    let ready = |needed: std::collections::BTreeSet<String>| {
        let r = &r;
        async move { r.images_ready(Duration::from_secs(5), &needed).await.unwrap() }
    };
    assert_eq!(ready(base.clone()).await, None, "no images/ here: nothing to judge");
    crate::worker::testing::laptop_with_images(laptop.path());
    let mut labels = crate::worker::stale::expected(laptop.path(), "w");
    labels.insert("dat/agent-base".into(), "0123456789abcdef".into());
    labels.remove("dat/egress");
    crate::worker::testing::set_labels(bin.path(), &labels);
    let why = ready(base.clone()).await.expect("stale");
    assert_eq!(why, "images out of date on w (dat/agent-base) — run `dat worker setup w`", "dat/egress isn't needed");
    assert_eq!(ready(set(&["dat/egress"])).await.as_deref(), Some("images out of date on w (dat/egress) — run `dat worker setup w`"));
    assert_eq!(ready(set(&["dat/box"])).await, None);
    let all = set(crate::worker::status::SETUP_IMAGES);
    assert_eq!(crate::worker::stale::load(laptop.path(), "w", &all, false).as_deref(),
        Some("images out of date on w (dat/egress, dat/agent-base) — run `dat worker setup w`"), "the whole list is kept for `dat hosts`");
    // Setup rebuilt them: the answer stands for a while, then the worker is asked again.
    crate::worker::testing::set_labels(bin.path(), &crate::worker::stale::expected(laptop.path(), "w"));
    assert_eq!(ready(base.clone()).await.as_deref(), Some(why.as_str()));
    tokio::time::sleep(IMAGES_FRESH).await;
    assert_eq!(ready(base.clone()).await, None);
    assert_eq!(crate::worker::stale::load(laptop.path(), "w", &all, false), None);
}

#[tokio::test]
async fn a_worker_without_docker_is_unknown_and_its_verdict_stays() {
    let (laptop, _worker, _d, r) = pair().await; // the test daemon has no Docker
    crate::worker::testing::laptop_with_images(laptop.path());
    crate::worker::stale::save(laptop.path(), "w", &["dat/agent-base".into()]);
    let why = r.images_ready(Duration::from_secs(5), &set(&["dat/agent-base"])).await.unwrap();
    assert_eq!(why.as_deref(), Some("couldn't check the images on w: its Docker isn't answering"));
    assert!(crate::worker::stale::load(laptop.path(), "w", &set(&["dat/agent-base"]), false).is_some(), "not saved over");
}

/// A worker that answers the handshake, then each status ask with the next of `answers`
/// (`None`: refused as busy).
async fn status_worker(dir: &Path, answers: Vec<Option<Value>>) -> PathBuf {
    let sock = dir.join("status.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let answers = Arc::new(Mutex::new(std::collections::VecDeque::from(answers)));
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let answers = answers.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let reply = match proto::decode(&l) {
                        Ok(Msg::Hello { .. }) => Msg::Ok(json!({"version": proto::VERSION, "worker": "s"})),
                        Ok(Msg::Status(a)) => {
                            let id = a["id"].as_u64().unwrap();
                            match answers.lock().unwrap().pop_front().flatten() {
                                Some(mut c) => {
                                    c["id"] = json!(id);
                                    Msg::Capacity(c)
                                }
                                None => Msg::Capacity(json!({"id": id, "error": "status: two answers are being prepared already; ask again"})),
                            }
                        }
                        Ok(Msg::Ping(n)) => Msg::Pong(n),
                        _ => continue,
                    };
                    if proto::write_msg(&mut w, &reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    sock
}

#[tokio::test]
async fn a_busy_worker_is_asked_again_and_else_its_last_answer_stands() {
    let tmp = tempfile::tempdir().unwrap();
    crate::worker::testing::laptop_with_images(tmp.path());
    let fresh = {
        let labels = crate::worker::stale::expected(tmp.path(), "s");
        let checks: Vec<Value> = labels.keys().map(|i| json!({"name": format!("Image {i}"), "ok": true, "detail": "present"})).collect();
        json!({"docker": "28.0.0", "arch": std::env::consts::ARCH, "images": labels, "checks": checks})
    };
    let needed = set(&["dat/agent-base"]);
    // Refused once, then answered.
    let sock = status_worker(tmp.path(), vec![None, Some(fresh.clone()), None, None]).await;
    let r = RemoteExecutor::new("s", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    assert_eq!(r.images_ready(Duration::from_secs(5), &needed).await.unwrap(), None);
    // Refused twice: the last answer stands, however old.
    tokio::time::sleep(IMAGES_FRESH).await;
    assert_eq!(r.images_ready(Duration::from_secs(5), &needed).await.unwrap(), None);
    // With no answer yet, two refusals are an error.
    let other = tempfile::tempdir().unwrap();
    crate::worker::testing::laptop_with_images(other.path());
    let sock = status_worker(other.path(), vec![None, None]).await;
    let r = RemoteExecutor::new("s", other.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    let e = r.images_ready(Duration::from_secs(5), &needed).await.unwrap_err();
    assert!(format!("{e:#}").contains("ask again"), "{e:#}");
}
