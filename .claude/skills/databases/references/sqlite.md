# SQLite family reference: SQLite, D1, Durable Objects, Turso, Litestream

Sources: `C:\Users\martin\Desktop\projects\research_notes\Databases\sqlite_edge_analytics.md`, `expert_skills.md` §4. All Cloudflare numbers as of 2026-11-07 (check the limits pages before relying on them).

## When SQLite fits (SQLite "Appropriate Uses")
- Data on the same host as the app, low writer concurrency, < ~1 TB. "SQLite competes with fopen()."
- Websites < 100K hits/day are fine (conservative). One writer at a time per file; writes take ms, so writers queue.
- Not over network filesystems (WAL needs shared memory).

## Per-connection setup (SQLite docs: WAL, quirks, transactions)
```sql
PRAGMA journal_mode = WAL;      -- persistent; readers don't block the writer
PRAGMA foreign_keys = ON;       -- off by default, per connection
PRAGMA busy_timeout = 5000;     -- wait instead of failing immediately
PRAGMA synchronous = NORMAL;    -- common WAL pairing (durability trade-off: last txns may roll back on power loss)
```
- Tables `STRICT` (3.37+); `NOT NULL` on non-integer PKs; `id INTEGER PRIMARY KEY` (no AUTOINCREMENT unless IDs must never be reused).
- Booleans 0/1; dates as ISO-8601 text or Unix integer, one format per DB.
- Single quotes for strings (double quotes = identifiers; misspelled ones silently become strings).
- Read-then-write transactions: `BEGIN IMMEDIATE` (DEFERRED upgrade "will fail with SQLITE_BUSY" if another connection wrote).
- Watch checkpoint starvation: if a reader is always open the WAL grows without bound.
- The `synchronous = NORMAL` line is common practice, not quoted from the WAL page: UNVERIFIED as an official recommendation.

## Schema changes in SQLite / D1
`ALTER TABLE` supports add/rename/drop column (with limits). For type changes, constraints or column reorder: in one transaction `PRAGMA foreign_keys=OFF` (outside the txn) → `CREATE TABLE new_t (...) STRICT` → `INSERT INTO new_t SELECT ... FROM t` → `DROP TABLE t` → `ALTER TABLE new_t RENAME TO t` → recreate indexes/triggers → `PRAGMA foreign_key_check` → `PRAGMA foreign_keys=ON` (SQLite "ALTER TABLE" docs procedure; not re-read this pass). D1: use `wrangler d1 migrations create/apply`; apply to `--local` and a preview DB before `--remote`.

## Cloudflare D1
- Limits: 10 GB/DB (Paid), 500 MB Free; up to 1M DBs/account (Paid); 1,000 queries per Worker invocation; 2 MB row; 100 KB statement; Time Travel 30 days (Paid).
- **Single-threaded per DB**: ~1,000 q/s at 1 ms, ~10 q/s at 100 ms. Keep queries indexed and short; use `db.batch([...])` to cut round trips (batch runs as a transaction).
- Scale by **database per tenant/user/app** rather than one huge DB.
- **Read replicas** only via the Sessions API: `env.DB.withSession(bookmarkOrConstraint)`; `"first-primary"` when the first read must be fresh, `"first-unconstrained"` when slight staleness is fine; return `session.getBookmark()` to the client (e.g. `x-d1-bookmark`) for read-your-writes across requests.
- Restore: Time Travel (`wrangler d1 time-travel restore`) to a point in the last 30 days. Rehearse on a copy.

## Durable Objects (SQLite backend)
- One object = one entity/room/match/document = one serial scope (Helland). Route with `idFromName`/`getByName`. **No single global object**; shard hot keys (Cloudflare skill).
- Limits: 10 GB per object (Paid), ~1,000 req/s soft limit per object, 2 MB row, 100 columns.
- Schema: `CREATE TABLE IF NOT EXISTS` / versioned migrations in the constructor inside `ctx.blockConcurrencyWhile()`; never per request or across `fetch()`. Track version with a `_meta(version)` row or `PRAGMA user_version` (our pattern, UNVERIFIED as official advice).
- Writes: `ctx.storage.sql.exec(sql, ...bindings)` with `?` params; multi-statement atomicity via `ctx.storage.transactionSync(() => {...})` (sync callback; `BEGIN` not allowed in `exec`). No `await` between related writes. Write storage before updating in-memory state.
- Output gates hold outgoing messages until writes are durable; deploys restart objects, so persist all real state.
- PITR 30 days: `getBookmarkForTime(t)` → `onNextSessionRestoreBookmark(b)` → `ctx.abort()`; keep the returned undo bookmark.
- Delete fully: `deleteAll()` + `deleteAlarm()`.
- Cross-object operations: messages with idempotency keys, never assume atomicity across objects.

## Turso / libSQL
- Embedded replicas: reads local, writes to the primary; read-your-writes on the writing replica; others after `sync()`/`syncInterval`. Needs a filesystem (not Workers). Writes billed in 4 kB frames.
- `BEGIN CONCURRENT` (MVCC, Rust rewrite) is beta: design for single-writer anyway.

## Litestream (Ben Johnson)
- Single-node app + SQLite + continuous WAL replication to S3; restore by replay (minutes). No automatic failover; not for serverless/rolling deploys. Test restore regularly.
