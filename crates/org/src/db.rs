//! The SQLite file: pragmas, ordered migrations (`PRAGMA user_version`, decision 19) and transactions.
use crate::rules::Refusal;
use anyhow::{ensure, Context as _};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const SCHEMA_VERSION: i64 = 1;

/// `MIGRATIONS[i]` takes the schema from version `i` to `i + 1`.
const MIGRATIONS: [&str; SCHEMA_VERSION as usize] = [r#"
CREATE TABLE orgs (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, quotas TEXT NOT NULL);
CREATE TABLE handles (org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, handle TEXT NOT NULL, kind TEXT NOT NULL,
                      created_at INTEGER NOT NULL, recovered TEXT NOT NULL DEFAULT '[]', PRIMARY KEY (org, handle));
CREATE TABLE tokens (id TEXT PRIMARY KEY, org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, handle TEXT NOT NULL,
                     kind TEXT NOT NULL, scopes TEXT NOT NULL, hash TEXT NOT NULL UNIQUE, created_by TEXT NOT NULL,
                     created_at INTEGER NOT NULL, expires_at INTEGER, last_used_at INTEGER, revoked_at INTEGER,
                     FOREIGN KEY (org, handle) REFERENCES handles(org, handle) ON DELETE CASCADE);
CREATE INDEX tokens_handle ON tokens(org, handle);
CREATE TABLE audit (id INTEGER PRIMARY KEY AUTOINCREMENT, org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
                    at INTEGER NOT NULL, actor TEXT NOT NULL, kind TEXT NOT NULL, subject TEXT NOT NULL, detail TEXT NOT NULL);
CREATE INDEX audit_org_at ON audit(org, at);
CREATE TABLE usage (relay_id TEXT NOT NULL, token_id TEXT NOT NULL, room_prefix TEXT NOT NULL, day TEXT NOT NULL,
                    org TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE, bytes_in INTEGER NOT NULL, bytes_out INTEGER NOT NULL,
                    splices INTEGER NOT NULL, PRIMARY KEY (relay_id, token_id, room_prefix, day));
CREATE INDEX usage_org_day ON usage(org, day);
"#];

tokio::task_local! {
    /// The request's deadline (`Limits::request_timeout`), set by `serve` around each request.
    static DEADLINE: Instant;
}

/// Runs `f` with `deadline`: a transaction `f` starts with `Db::tx` after it is refused with 408 before it runs.
pub(crate) async fn with_deadline<F: std::future::Future>(deadline: Instant, f: F) -> F::Output {
    DEADLINE.scope(deadline, f).await
}

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    /// Opens (creating) the file: WAL, foreign_keys on, secure_delete on, busy_timeout 5 s, migrations to
    /// SCHEMA_VERSION.
    ///
    /// `secure_delete` zeroes deleted content instead of only marking its pages free, so a deleted org's rows
    /// don't stay readable in the file or its later backups (spec §7.5). It costs an extra write of each page a
    /// delete touches; at this service's size (deletes are retention and `delete-org`) that is negligible.
    pub fn open(path: &Path) -> anyhow::Result<Db> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Db::init(conn)
    }

    /// `open`, refusing a missing file instead of creating it (the operator's commands: a mistyped `--db` must not
    /// quietly start a new, empty database).
    pub fn open_existing(path: &Path) -> anyhow::Result<Db> {
        use rusqlite::OpenFlags;
        let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_CREATE;
        let conn = Connection::open_with_flags(path, flags)
            .with_context(|| format!("opening {}", path.display()))?;
        Db::init(conn)
    }

    fn init(mut conn: Connection) -> anyhow::Result<Db> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // An in-memory database answers "memory"; anything else must be WAL. Switching a new file to WAL can
        // answer SQLITE_BUSY at once, without the busy handler, while another process opens the same file
        // (`serve` and an operator's `admin --create` started together), so that step is retried for a while.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mode: String = loop {
            match conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0)) {
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::DatabaseBusy && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => break other?,
            }
        };
        ensure!(
            mode.eq_ignore_ascii_case("wal") || mode.eq_ignore_ascii_case("memory"),
            "journal_mode is {mode}, not wal"
        );
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "secure_delete", true)?;
        let on: bool = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        ensure!(on, "foreign keys could not be enabled");
        migrate(&mut conn)?;
        Ok(Db(Arc::new(Mutex::new(conn))))
    }

    /// Runs `f` in one IMMEDIATE transaction on a blocking thread; commits on Ok. Under a request deadline
    /// (`with_deadline`), a transaction that only gets the database after it is refused with 408 before `f` runs;
    /// one that got it in time runs to its end and its result is the answer, so a 408 always means nothing was
    /// done. The caller always waits for the result: dropping the wait would not stop the commit.
    pub async fn tx<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        let db = self.clone();
        let deadline = DEADLINE.try_with(|d| *d).ok();
        tokio::task::spawn_blocking(move || {
            db.tx_now(|tx| {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(Refusal {
                        status: 408,
                        ..Refusal::invalid("the request took too long")
                    });
                }
                f(tx)
            })
        })
        .await
        .map_err(|e| {
            eprintln!("dat-org: database task failed: {e}");
            Refusal::internal()
        })?
    }

    /// The same, synchronously (the admin CLI, tests).
    pub fn tx_now<T>(
        &self,
        f: impl FnOnce(&Transaction) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Copies the write-ahead log into the file and truncates it, so pages it held (deleted rows included) are
    /// gone from it. Returns false when a reader kept it from finishing; the next checkpoint does it then.
    pub fn checkpoint(&self) -> Result<bool, Refusal> {
        let conn = self.lock()?;
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        Ok(busy == 0)
    }

    /// A panic inside a transaction poisons the mutex; the transaction was rolled back by its drop during the
    /// unwind, so the connection is taken back (rolling back again if a transaction is somehow still open) instead
    /// of failing every later request.
    fn lock(&self) -> Result<MutexGuard<'_, Connection>, Refusal> {
        match self.0.lock() {
            Ok(conn) => Ok(conn),
            Err(poisoned) => {
                eprintln!("dat-org: a database transaction panicked; recovering the connection");
                let conn = poisoned.into_inner();
                self.0.clear_poison();
                if !conn.is_autocommit() {
                    conn.execute_batch("ROLLBACK")?;
                }
                Ok(conn)
            }
        }
    }
}

fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let from: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        (0..=SCHEMA_VERSION).contains(&from),
        "database schema version {from} is newer than this dat-org ({SCHEMA_VERSION})"
    );
    for (v, sql) in MIGRATIONS.iter().enumerate().skip(from as usize) {
        tx.execute_batch(sql)
            .with_context(|| format!("migration to schema version {}", v + 1))?;
        tx.pragma_update(None, "user_version", v as i64 + 1)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_opening_a_new_file_at_once_all_succeed() {
        // `dat-org serve` and an operator's `admin --create` may open a brand-new file together.
        for round in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("org.db");
            let opens: Vec<_> = (0..6)
                .map(|_| {
                    let p = path.clone();
                    std::thread::spawn(move || Db::open(&p).map(|_| ()))
                })
                .collect();
            for o in opens {
                o.join()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("round {round}: {e:#}"));
            }
        }
    }

    #[test]
    fn a_file_is_wal_with_foreign_keys_and_migrates_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("org.db");
        let db = Db::open(&path).unwrap();
        let (mode, fk, v): (String, bool, i64) = db
            .tx_now(|tx| {
                Ok((
                    tx.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
                    tx.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                    tx.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((mode.as_str(), fk, v), ("wal", true, SCHEMA_VERSION));
        drop(db);
        // Reopening doesn't run migration 1 again (it would fail on CREATE TABLE).
        let db = Db::open(&path).unwrap();
        let n: i64 = db
            .tx_now(|tx| Ok(tx.query_row("SELECT COUNT(*) FROM orgs", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 0);
        drop(db);
        let c = Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(c);
        assert!(Db::open(&path).is_err(), "a newer schema is refused");
    }

    #[test]
    fn a_refusal_rolls_back() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let r: Result<(), Refusal> = db.tx_now(|tx| {
            tx.execute("INSERT INTO orgs VALUES ('o1', 'n', 0, '{}')", [])?;
            Err(Refusal::internal())
        });
        assert!(r.is_err());
        let n: i64 = db
            .tx_now(|tx| Ok(tx.query_row("SELECT COUNT(*) FROM orgs", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn a_panic_in_a_transaction_rolls_back_and_later_ones_still_run() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let count = |db: &Db| -> i64 {
            db.tx_now(|tx| Ok(tx.query_row("SELECT COUNT(*) FROM orgs", [], |r| r.get(0))?))
                .unwrap()
        };
        let d = db.clone();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _ = d.tx_now(|tx| -> Result<(), Refusal> {
                tx.execute("INSERT INTO orgs VALUES ('o1', 'n', 0, '{}')", [])?;
                panic!("a bug inside a transaction");
            });
        }));
        assert!(caught.is_err());
        assert_eq!(count(&db), 0, "rolled back");
        // The same through `tx`: the blocking task panics, the request gets a 500, the next one runs.
        let r = db
            .tx(|tx| -> Result<(), Refusal> {
                tx.execute("INSERT INTO orgs VALUES ('o2', 'm', 0, '{}')", [])?;
                panic!("another bug");
            })
            .await;
        assert_eq!(r.unwrap_err().status, 500);
        db.tx(|tx| Ok(tx.execute("INSERT INTO orgs VALUES ('o3', 'k', 0, '{}')", [])?))
            .await
            .unwrap();
        assert_eq!(count(&db), 1);
    }

    #[tokio::test]
    async fn tx_runs_on_a_blocking_thread_and_commits() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.tx(|tx| Ok(tx.execute("INSERT INTO orgs VALUES ('o1', 'n', 0, '{}')", [])?))
            .await
            .unwrap();
        let n: i64 = db
            .tx(|tx| Ok(tx.query_row("SELECT COUNT(*) FROM orgs", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(n, 1);
    }
}
