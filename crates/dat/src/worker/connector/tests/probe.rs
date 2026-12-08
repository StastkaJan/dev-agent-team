use super::*;

/// No daemon behind the connector: it closes without a welcome, a typed `NoWelcome`.
#[tokio::test]
async fn no_daemon_is_a_typed_no_welcome() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    std::fs::remove_file(connector_socket_path(w.root.path())).unwrap();
    let e = w.open(&laptop, &w.endpoints(true, false)).await.err().unwrap();
    assert!(e.downcast_ref::<link::NoWelcome>().is_some(), "{e:#}");
}

/// A laptop with an older code while a newer one is pending hears that, not a dropped link.
#[tokio::test]
async fn an_older_code_is_refused_in_words() {
    let w = PairedWorker::start(true).await;
    let (_s, old) = session(&w, 300).await;
    let _new = cli::make_code(w.root.path(), &opts(false), crate::db::now()).unwrap();
    let e = pair(&old, &Keypair::generate(), "laptop").await.unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("newer `dat worker pair`")), "{e:#}");
}

/// A running daemon that doesn't speak this protocol is reported, never waited on silently
/// and never restarted for the owner.
#[tokio::test]
async fn a_running_older_daemon_is_reported_not_waited_on() {
    let d = tempfile::tempdir().unwrap();
    cli::relay_init(d.path(), "ws://127.0.0.1:9", false, None).unwrap();
    let daemon = crate::worker::testing::old_daemon(d.path(), 2);
    assert!(matches!(probe_daemon(d.path()).await, DaemonSeen::Speaks(2, _)));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tuning = Tuning { daemon_poll: Duration::from_millis(50), ..Tuning::default() };
    let e = tokio::time::timeout(Duration::from_secs(10), serve(d.path(), Listen::Bound(vec![l]), tuning)).await.expect("serve ends").unwrap_err();
    let e = e.to_string();
    assert!(e.contains("an older dat worker daemon is running for this root") && e.contains("systemctl --user restart dat-worker"), "{e}");
    daemon.abort();
    let _ = daemon.await;
    let none = tempfile::tempdir().unwrap();
    assert_eq!(probe_daemon(none.path()).await, DaemonSeen::Absent);
}

/// A controllers.json that can't be read admits nobody, severs the admitted, and the
/// owner's command hears the error; readable again, the laptop is admitted again.
#[tokio::test]
async fn an_unreadable_controllers_file_fails_closed_and_says_so() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    let file = files::dir(w.root.path()).join(files::CONTROLLERS);
    std::fs::write(&file, b"{not json").unwrap();
    let e = tokio::time::timeout(Duration::from_secs(20), ctl::notify_changed(w.root.path())).await.unwrap().unwrap_err();
    assert!(e.to_string().contains("controllers.json"), "{e:#}");
    assert!(c.recv_eventually_none().await, "the admitted connection was severed");
    let e = w.open(&laptop, &w.endpoints(false, true)).await.err().unwrap();
    assert!(e.chain().any(|x| x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
    std::fs::remove_file(&file).unwrap();
    w.admit(&laptop, "laptop").await;
    w.open(&laptop, &w.endpoints(false, true)).await.expect("admitted once the file reads again");
}

/// connector-ctl.sock is bound before controllers.json is first read: a `controllers rm`
/// while the connector waits for its daemon is one more refresh, never "not running".
#[tokio::test]
async fn controllers_changed_is_answered_while_the_connector_waits_for_its_daemon() {
    let d = tempfile::tempdir().unwrap();
    cli::relay_init(d.path(), "ws://127.0.0.1:9", false, None).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = d.path().to_path_buf();
    let h = tokio::spawn(async move { serve(&root, Listen::Bound(vec![l]), Tuning { daemon_poll: Duration::from_millis(50), ..Tuning::default() }).await });
    eventually(|| files::ctl_path(d.path()).exists()).await;
    let told = tokio::time::timeout(Duration::from_secs(10), ctl::notify_changed(d.path())).await.unwrap();
    assert!(told.unwrap(), "the waiting connector refreshed");
    assert!(!h.is_finished());
    h.abort();
    let _ = h.await;
}

#[tokio::test]
async fn cancel_principal_without_a_daemon_is_none() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(cli::cancel_principal(d.path(), &proto::key_principal(&[1; 32])).await.unwrap(), None);
    let w = PairedWorker::start(false).await;
    assert_eq!(cli::cancel_principal(w.root.path(), &proto::key_principal(&[1; 32])).await.unwrap(), Some(0));
}

// R2c Task 6: a connector that runs the updater (decision 23, spec §9.4 "Crash recovery").
