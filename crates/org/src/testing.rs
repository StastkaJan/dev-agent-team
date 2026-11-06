//! `TestOrg`: the real service in-process on loopback, for this crate's and other crates' tests (decision 18).
use crate::clock::TestClock;
use crate::rules::{self, Caller};
use crate::wire::{self, Kind, MintRequest};
use crate::{serve_until, Config, Db, Limits};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub const T0: i64 = 1_900_000_000;

pub struct TestOrg {
    /// `http://127.0.0.1:<port>`
    pub url: String,
    pub db: Db,
    /// Starts at `T0`.
    pub clock: TestClock,
    pub org_id: String,
    /// "acme"
    pub org_name: String,
    /// Handle "admin", store+admin.
    pub admin: wire::Minted,
    pub relay_key: String,
    _dir: tempfile::TempDir,
    /// `serve_with`'s, kept across `restart`.
    limits: Limits,
    /// `serve_until`'s accept loop; it owns a JoinSet of connection tasks, aborted with it (decision 21).
    task: JoinHandle<()>,
    /// Tells the accept loop to stop and to wait for every connection task to end.
    halt: Option<oneshot::Sender<()>>,
    addr: SocketAddr,
    usage_delay: Arc<Mutex<Duration>>,
}

impl TestOrg {
    /// `start_with` the default `Limits`.
    pub async fn start() -> TestOrg {
        TestOrg::start_with(Limits::default()).await
    }

    /// Serves through `serve_with`'s code (limits, timeouts and retention) with `limits`.
    pub async fn start_with(limits: Limits) -> TestOrg {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = Db::open(&dir.path().join("org.db")).expect("open the database");
        let clock = TestClock::new(T0);
        let admin = db
            .tx_now(|tx| rules::create_org(tx, "acme", "admin", T0))
            .expect("create org acme");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let mut o = TestOrg {
            url: format!("http://{addr}"),
            db,
            clock,
            org_id: admin.org_id.clone(),
            org_name: "acme".into(),
            admin,
            relay_key: new_relay_key(),
            _dir: dir,
            limits,
            task: tokio::spawn(async {}),
            halt: None,
            addr,
            usage_delay: Arc::new(Mutex::new(Duration::ZERO)),
        };
        o.spawn(listener);
        o
    }

    fn config(&self) -> Config {
        Config {
            db: self.db.clone(),
            relay_key: Some(self.relay_key.clone()),
            clock: self.clock.clock(),
        }
    }

    fn spawn(&mut self, listener: TcpListener) {
        let (cfg, limits, delay) = (self.config(), self.limits.clone(), self.usage_delay.clone());
        let (halt, halted) = oneshot::channel::<()>();
        self.halt = Some(halt);
        self.task = tokio::spawn(async move {
            let halted = async {
                let _ = halted.await;
            };
            if let Err(e) = serve_until(listener, cfg, limits, delay, halted).await {
                panic!("TestOrg: {e:#}");
            }
        });
    }

    fn admin_caller(&self) -> Caller {
        Caller {
            token_id: self.admin.id.clone(),
            org: self.admin.org_id.clone(),
            handle: self.admin.handle.clone(),
            kind: self.admin.kind,
            scopes: self.admin.scopes.clone(),
            expires_at: self.admin.expires_at,
        }
    }

    fn mint(&self, req: MintRequest) -> wire::Minted {
        let by = self.admin_caller();
        let now = self.clock.now();
        self.db
            .tx_now(|tx| rules::mint(tx, &by, &req, now))
            .expect("mint")
    }

    /// A machine token for `machine-<name>` (rules::mint as the admin).
    pub fn mint_machine(&self, name: &str, expires_at: Option<i64>) -> wire::Minted {
        self.mint(MintRequest {
            handle: format!("machine-{name}"),
            kind: Kind::Machine,
            admin: false,
            expires_at,
        })
    }

    pub fn mint_member(&self, handle: &str, admin: bool) -> wire::Minted {
        self.mint(MintRequest {
            handle: handle.into(),
            kind: Kind::Member,
            admin,
            expires_at: None,
        })
    }

    /// `n` member handles `<prefix>-<i>`, one token each (admins when `admin`), in one transaction: an
    /// inventory too big to list.
    pub fn mint_many(&self, prefix: &str, n: usize, admin: bool) {
        let by = self.admin_caller();
        let now = self.clock.now();
        self.db
            .tx_now(|tx| {
                for i in 0..n {
                    let req = MintRequest {
                        handle: format!("{prefix}-{i}"),
                        kind: Kind::Member,
                        admin,
                        expires_at: None,
                    };
                    rules::mint(tx, &by, &req, now)?;
                }
                Ok(())
            })
            .expect("mint many");
    }

    /// rules::revoke as the admin.
    pub fn revoke(&self, id: &str, compromised: bool) -> wire::Revoked {
        let by = self.admin_caller();
        let now = self.clock.now();
        self.db
            .tx_now(|tx| rules::revoke(tx, &by, id, compromised, now))
            .expect("revoke")
    }

    /// Makes the service unreachable (decision 21): drops the listener and aborts every accepted connection, so a
    /// client's warm keep-alive connection fails too. `restart` serves the same db on the same port again.
    pub async fn stop(&mut self) {
        // Only a running loop has `halt`; its task is awaited once.
        if let Some(halt) = self.halt.take() {
            let _ = halt.send(());
            let _ = (&mut self.task).await;
        }
    }

    pub async fn restart(&mut self) {
        self.stop().await;
        // Another test's socket can hold the port for a moment: retry with backoff, about 7 s in all.
        let mut wait = Duration::from_millis(5);
        let mut tries = 0;
        let listener = loop {
            match TcpListener::bind(self.addr).await {
                Ok(l) => break l,
                Err(_) if tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_millis(500));
                }
                Err(e) => panic!("bind {} again: {e}", self.addr),
            }
        };
        self.spawn(listener);
    }

    /// Every `POST /v1/relay/usage` answer waits `d` first (`Duration::ZERO`: off).
    pub fn set_usage_delay(&self, d: Duration) {
        *self.usage_delay.lock().unwrap_or_else(|e| e.into_inner()) = d;
    }
}

impl Drop for TestOrg {
    fn drop(&mut self) {
        // Dropping the loop drops its JoinSet, which aborts every connection.
        self.task.abort();
    }
}

/// 32 random bytes as base64url without padding (decision 12).
fn new_relay_key() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("os randomness");
    data_encoding::BASE64URL_NOPAD.encode(&b)
}
