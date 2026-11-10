# Postgres reference (for the `databases` skill)

Sources: `C:\Users\martin\Desktop\projects\research_notes\Databases\practitioners.md`, `foundations.md`, `expert_skills.md`. Version baseline: PostgreSQL 18 (released 2025-09-25). Supabase projects may run an older major version: check `select version();`.

## Types (PG wiki "Don't Do This"; Kerstiens; squawk)
| Use | Not | Why |
|---|---|---|
| `timestamptz` | `timestamp` (even "for UTC") | zone-aware arithmetic, DST |
| `text` (+ `CHECK (length(x) <= n)`) | `char(n)`, reflexive `varchar(255)` | same speed; padding and arbitrary limits |
| `numeric(12,2)` or integer cents | `money`, `float`/`real` | rounding, locale (Karwin "Rounding Errors") |
| `bigint generated always as identity` | `serial`, `int` PK | permissions/dependency quirks; int overflow (squawk `prefer-bigint-over-int`) |
| `uuid` + `uuidv7()` (PG 18) | uuid as `text`; v4 PK on big tables | binary storage, index locality (RFC 9562; Supabase skill) |
| `jsonb` + GIN | `json` | indexable, binary (strong_migrations; Kerstiens) |
| `NOT EXISTS (...)` | `NOT IN (subquery)` | a NULL makes NOT IN return nothing |
| `ts >= a AND ts < b` | `BETWEEN` on timestamps | double-counts the boundary |
| lower snake_case | Quoted/MixedCase | case folding |
| partitioning | table inheritance, rules | deprecated patterns |

## Index types (PG docs)
- **B-tree** (default): `=`, ranges, sorting, `IS NULL`, anchored `LIKE 'x%'`. Column order: equality → range/sort (Winand). PG 18 skip scan helps when leading columns are unfiltered, but don't design for it.
- **Partial**: `CREATE INDEX ... WHERE status = 'pending'`; `UNIQUE ... WHERE deleted_at IS NULL` for soft deletes; `WHERE fk IS NOT NULL` for sparse FKs (Benita: 6.4 MB → 32 kB).
- **Covering**: `INCLUDE (cols)` for index-only scans; costs index size, no dedup.
- **Expression**: `lower(email)`, `date_trunc('day', ts)`; query must use the same expression.
- **GIN**: jsonb (`@>`, `?`), arrays, `tsvector` FTS, `pg_trgm` for `ILIKE '%x%'`.
- **BRIN**: huge append-only tables where the column follows insertion order (events by time).
- **GiST**: ranges, geometry, exclusion constraints (`EXCLUDE USING gist (room_id WITH =, during WITH &&)`, needs `btree_gist`), or PG 18 `PRIMARY KEY (room_id, during WITHOUT OVERLAPS)`.
- **HNSW/IVFFlat** (pgvector): see `use-cases.md`.
- Always `CREATE INDEX CONCURRENTLY` on live tables: not in a transaction, one per table at a time; on failure it leaves an INVALID index that still costs writes: `DROP INDEX CONCURRENTLY` and retry. Find them: `select indexrelid::regclass from pg_index where not indisvalid;`.

## Reading a plan (Fittl; PG docs)
`EXPLAIN (ANALYZE, BUFFERS, VERBOSE) <query>;` (DML inside `BEGIN; ... ROLLBACK;`)
1. Find the node with the largest actual time (inclusive times; loops multiply).
2. Compare `rows=` estimate vs actual: off by 10x+ → stale stats (`ANALYZE tbl`), correlated columns (`CREATE STATISTICS`), or a function hiding the column.
3. `Seq Scan` on a big table with a selective filter → missing/unused index. `Rows Removed by Filter` large → index doesn't match the predicate.
4. `Buffers: shared read` high → cold cache/IO; `hit` high but slow → CPU/too many rows.
5. `Sort ... external merge Disk` → `work_mem` or an index that provides the order.
6. Nested Loop with a large outer side → missing index on the inner join key.
Find candidates first: `select query, calls, total_exec_time, mean_exec_time from pg_stat_statements order by total_exec_time desc limit 20;`

## Isolation and locking (PG docs; Berenson 1995; Jepsen)
- Default **Read Committed**: each statement sees a fresh snapshot. Lost update possible with read-modify-write in app code → use atomic `UPDATE ... SET x = x + 1`, `SELECT ... FOR UPDATE`, or `ON CONFLICT`.
- **Repeatable Read** = snapshot isolation: no non-repeatable reads, but **write skew** allowed (two transactions each check "someone else is on call", both leave). Update conflicts raise 40001.
- **Serializable** (SSI): prevents anomalies; aborts with SQLSTATE `40001`. Wrap the *whole* transaction in a retry loop (3-5 tries, jittered backoff). Declare `READ ONLY` where possible; keep transactions short.
- Row locks: `FOR UPDATE` (blocks FK inserts on referencing rows), `FOR NO KEY UPDATE` (lets referencing inserts proceed: Benita), `FOR UPDATE OF tbl` to avoid locking joined tables, `NOWAIT`, `SKIP LOCKED` (queues only: "inconsistent view").
- Advisory locks: `pg_advisory_xact_lock(key)` for app-level mutexes (transaction-scoped is pooler-safe; session-scoped isn't).
- Deadlocks: lock rows in a consistent order (e.g. by id).
- Guards: `idle_in_transaction_session_timeout`, `statement_timeout`, alert on long transactions (they block VACUUM: Leach 2015).

## Idempotency keys (Leach 2017)
```sql
create table idempotency_keys (
  id bigint generated always as identity primary key,
  user_id bigint not null references users(id),
  idempotency_key text not null,
  request_hash text not null,          -- same key + different params → 409
  locked_at timestamptz,
  recovery_point text not null default 'started',
  response_code int, response_body jsonb,
  created_at timestamptz not null default now(),
  unique (user_id, idempotency_key)
);
```
Insert-or-fetch the key in the same transaction as the first phase; concurrent duplicate → 409; finished → replay stored response; reap after 24-72 h.

## Queue in Postgres (PG docs; River; Leach)
```sql
-- enqueue inside the business transaction (River "transactional enqueue")
insert into jobs (kind, args, run_at) values ('send_welcome', jsonb_build_object('user_id', $1), now());
-- worker claim
with next as (
  select id from jobs where state = 'available' and run_at <= now()
  order by run_at, id limit 10 for update skip locked)
update jobs set state = 'running', attempted_at = now(), attempts = attempts + 1
from next where jobs.id = next.id returning jobs.*;
```
Partial index `on jobs (run_at, id) where state = 'available'`. Keep transactions short; delete or archive finished jobs; monitor dead tuples. Outbox for events to other systems: `outbox(id uuid, aggregate_type, aggregate_id, type, payload jsonb)` + CDC or a poller; consumers dedupe by event id (Morling).

## Pooling (Supabase docs)
- Long-lived server: direct or session pooler, app-side pool sized to cores, not hundreds.
- Serverless/edge (Workers, Vercel, Lambda): transaction-mode pooler (Supavisor 6543, PgBouncer, Cloudflare Hyperdrive). No session state across transactions; on Supabase's shared pooler turn off prepared statements (`prepare: false` postgres.js/Drizzle; `pgbouncer=true` Prisma; `statement_cache_size=0` asyncpg). PgBouncer ≥ 1.21 supports protocol-level prepared statements.
- Migrations and `pg_dump`: direct connection.

## RLS (Supabase docs; Supabase agent-skills) — deep source for `agentic-web-dev` `harden`
1. `alter table t enable row level security; alter table t force row level security;` on every table in an exposed schema (FORCE so the owner is bound too).
2. Revoke default grants; grant per role. "Adding policies doesn't take those grants back."
3. One policy per operation, always `to authenticated` (or `anon` only for public data).
4. `USING` = which existing rows; `WITH CHECK` = what new/updated rows may look like. Write both for UPDATE; UPDATE also needs a SELECT policy.
5. `(select auth.uid()) is not null and (select auth.uid()) = user_id` — subselect runs once per statement; bare `auth.uid()` is null for anon.
6. Index every policy column as the leading column (tenant_id, user_id). Composite PK `(team_id, user_id)` doesn't index `user_id`.
7. Membership checks via `security definer` functions with `set search_path = ''`, in a non-exposed schema, EXECUTE revoked from public.
8. Test as user A, user B and anon (SQL: `set local role authenticated; set local request.jwt.claims = '{"sub":"..."}';`).
9. Secret/service-role keys bypass RLS: server-side only, never in the browser or an agent tool.

## Zero-downtime migrations (strong_migrations; squawk; PG docs; Benita)
Preamble in every migration: `set lock_timeout = '5s'; set statement_timeout = '15min';` (tune; retry on timeout).
| Change | Safe recipe |
|---|---|
| Add column | nullable or with constant default (fast since PG 11); volatile default → add, set default, backfill |
| Add NOT NULL to existing | `add constraint c check (col is not null) not valid;` → `validate constraint c;` → `alter column set not null;` → drop c (PG 18 also: `NOT NULL ... NOT VALID`) |
| Add FK / CHECK | `... not valid;` then `validate constraint` in a separate migration |
| Add unique | `create unique index concurrently` → `add constraint ... unique using index` |
| Add index | `create index concurrently` in a non-transactional migration |
| Rename column/table, change type | expand/contract: add new → dual-write (app or trigger) → backfill in batches → switch reads → stop writes → drop old later |
| Remove column | stop using in code, deploy, then drop |
| Backfill | batches of 1-10k by PK range, commit each, sleep between, outside the migration transaction |
| Enum value rename | add new value, handle both, backfill, (drop old impossible: prefer text + CHECK or lookup table for changing lists, Karwin "31 Flavors") |
Lint: `squawk migrations/*.sql` in CI. Test on a branch/copy with prod-like volume.

## Backups (PG docs)
PITR = base backup + continuous WAL archive. Test archiving before the first base backup; monitor it; after a restore, inspect the data. Keep several backup sets; config files separately. Managed (Supabase PITR add-on, RDS, Neon): still rehearse a restore into a scratch project each quarter and time it.
