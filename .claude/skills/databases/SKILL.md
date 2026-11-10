---
name: databases
description: Database design, queries, migrations, store choice and review for web apps, games and agent tooling - data modelling (conceptual/logical/physical, normalization vs denormalization, keys incl. UUIDv7, constraints, JSON columns, soft deletes, temporal data, multi-tenancy), indexing (B-tree, GIN, BRIN, partial, covering), EXPLAIN plans, N+1, ORMs vs SQL, transactions, isolation levels and anomalies, locking, idempotency keys, keyset pagination, connection pooling, zero-downtime migrations (expand/contract), RLS and least privilege, backups/PITR, and which store per use case (Postgres/Supabase, SQLite/D1/Durable Objects/Turso, Redis/KV, DuckDB/ClickHouse, pgvector, FTS, queues with SKIP LOCKED, event sourcing, local-first/CRDTs). Also keeps coding agents away from destructive prod queries. Distills Codd, Date, Stonebraker & Pavlo, Gray, Berenson et al., Helland, Kleppmann, Bailis, Kingsbury/Jepsen, Abadi, Winand, Karwin, the PostgreSQL docs and wiki, Benita, Fittl/pganalyze, Leach, Morling, Momjian, Kerstiens, Supabase, the SQLite team, Ben Johnson, Turso, Cloudflare D1/DO, DuckDB, ClickHouse, pgvector, Greg Young, Neward, strong_migrations, squawk and the ORM/schema-evolution studies. Use for "database design", "schema", "data model", "design the tables", "index", "slow query", "EXPLAIN", "query plan", "N+1", "migration", "zero downtime", "transaction", "isolation level", "race condition in DB", "deadlock", "idempotency", "pagination", "Postgres", "SQLite", "D1", "Durable Objects storage", "Supabase", "RLS", "which database", "should I use Redis/Mongo", "vector search", "pgvector", "full-text search", "event sourcing", "queue in Postgres", "backup", "agent touched prod".
argument-hint: "[design|query|migrate|choose|review]"
---

# Databases

Core idea: **the database is the last line of defence for your data's truth.** Model relations with keys and constraints so bad states can't be stored (Codd; Date; Bailis 2015), keep each transaction inside one entity and make everything across entities idempotent (Helland), index for the queries you actually run and prove it with the plan (Winand; Fittl), and change schemas in small reversible steps (strong_migrations). Default to Postgres, or SQLite on the edge, until a measured limit says otherwise (Stonebraker & Pavlo 2024).

Detail: `references/people.md` (who said what), `references/postgres.md` (types, indexes, isolation, locks, pooling, RLS, migration table), `references/sqlite.md` (SQLite, D1, Durable Objects, Turso, Litestream), `references/use-cases.md` (choosing a store). KB: `C:\Users\martin\Desktop\projects\databases-kb\` (cheatsheet, checklists, debates, glossary, templates: schema review, zero-downtime playbook, AGENTS.md DB-safety block, Postgres starter). Notes: `C:\Users\martin\Desktop\projects\research_notes\Databases\` (`_synthesis.md`, `expert_skills.md`). Report: `C:\Users\martin\Desktop\projects\reports\Databases.md`. If you change a rule here, update the KB too.

Siblings, don't duplicate:
- `code-design` `model`: domain types and aggregates in code. This skill owns how they land in tables.
- `agentic-web-dev` `harden`: checks authz on a vibe-coded app; RLS detail lives here (`references/postgres.md` RLS).
- `agentic-engineering`: the working loop and harness; this skill supplies the DB-safety rules for AGENTS.md.
- `ponytail`: smallest change. A constraint or index is usually the small change.
- `software-architecture`: service/module boundaries, monolith vs services, sagas and event-driven design, API versioning, failure rules (timeouts, retries). Here: only where data lives and how it stays consistent (outbox table, idempotency keys, transactions).

## Inputs (gather first)
- Engine + version + host (Postgres 18? Supabase plan/pooler? SQLite/D1/DO? ORM or query builder?). Read the schema/migrations folder and AGENTS.md.
- Top read and write paths with rough volume, and which invariants must never break (money, stock, uniqueness, permissions).
- **Which database the agent is connected to.** If it might be prod: stop and use read-only (see "Agents and prod data").

## Modes

### `design`: new schema or change to the model
1. **Access patterns first.** Write the 5-10 main queries/writes and invariants before tables (Winand; Kleppmann).
2. **Normalise the source of truth** to 3NF; denormalise only as a derived copy with one writer and a rebuild path (generated column, trigger, materialised view, projection) (Codd/Date; Kleppmann derived data).
3. **Keys:** `bigint generated always as identity` inside one DB; UUIDv7 (`uuidv7()` PG 18+) for client/edge-generated, multi-DB or public IDs; v4 when creation time must not leak; never use IDs as secrets (RFC 9562; Supabase skill). UNIQUE on natural keys too (Karwin "ID Required").
4. **Constraints for every invariant:** NOT NULL by default (Date), FK with explicit `ON DELETE`, UNIQUE (partial for soft-deleted rows), CHECK for ranges/enums that change rarely, exclusion or `WITHOUT OVERLAPS` (PG 18) for bookings/periods. App validation is for messages only (Bailis 2015).
5. **Types:** `timestamptz`, `text` + CHECK, `numeric` for money (or integer cents), `jsonb` (not `json`) for genuinely variable attributes you don't join or constrain, `boolean`, identity (PG wiki "Don't Do This"; Kerstiens). Never EAV, comma lists, tag1/tag2/tag3 or one FK column pointing at many tables (Karwin).
6. **Time and history:** `created_at`/`updated_at timestamptz`; half-open ranges `[from, to)` (PG wiki); append-only ledger/audit tables for money and anything you must explain later (Helland "accountants don't use erasers").
7. **Deletes:** real delete by default; need undo → status/`deleted_at` + partial unique indexes + purge job; need audit → `DELETE ... RETURNING` into a `deleted_record` jsonb archive (Leach 2022).
8. **Multi-tenancy:** pool = `tenant_id` on every row + RLS + composite indexes leading with `tenant_id`; silo = database per tenant (D1/Turso/DO) when isolation, per-tenant restore or size limits matter (AWS SaaS; D1 limits).
9. **Names:** lower snake_case, no quoted identifiers, consistent singular/plural, FK = `<table>_id` (PG wiki).
10. Write it as a migration with the starter template (KB `templates\postgres-starter.sql`) and run `review`.

### `query`: slow query, N+1, EXPLAIN, pagination, transactions
1. **Find the expensive queries** by total time in `pg_stat_statements`, not by hunch (Fittl).
2. **`EXPLAIN (ANALYZE, BUFFERS)`** on realistic data and parameters; on DML wrap in `BEGIN; ... ROLLBACK;` (it executes). Read the slowest node and estimate-vs-actual rows (Fittl; PG docs).
3. **Index from the query:** equality columns first, then range/sort; one index serving WHERE + ORDER BY + LIMIT; `INCLUDE` for index-only scans; partial for hot subsets; GIN for jsonb/arrays/FTS; BRIN for huge append-only time columns; build `CONCURRENTLY` (Winand; PG docs). Drop unused/duplicate indexes (Karwin "Index Shotgun").
4. **N+1 / over-fetching:** batch with `IN`/`ANY`/joins or the ORM's eager loading; select only needed columns; paginate every list (Yang 2018). In-process SQLite tolerates N+1 (Johnson); networked DBs don't.
5. **Keyset pagination:** `WHERE (created_at, id) < ($1, $2) ORDER BY created_at DESC, id DESC LIMIT n` + index on `(created_at, id)`; no OFFSET on growing tables (Winand).
6. **Transactions:** keep them short, no network calls inside (Leach; PG docs). Classify each write: single row → default is fine; check-then-write across rows (double booking, "last admin", balance) → constraint, `SELECT ... FOR UPDATE` (Postgres) / `BEGIN IMMEDIATE` (SQLite), or Serializable **with a retry loop on SQLSTATE 40001** (Berenson 1995; PG docs; Jepsen). Postgres Repeatable Read = snapshot isolation and allows write skew; MySQL RR can lose updates (Jepsen 2020, 2023).
7. **Atomic updates beat read-modify-write:** `UPDATE ... SET n = n + 1 ... RETURNING`, `INSERT ... ON CONFLICT DO UPDATE` (Jepsen MySQL: read-then-write "can silently lose updates").
8. **Idempotency:** any write triggered by a client retry, webhook or queue gets an idempotency key with a UNIQUE constraint stored in the same transaction (Leach; Helland; Morling idempotent consumer).
9. **Pooling:** serverless/edge → transaction-mode pooler (Supavisor 6543 / PgBouncer / Hyperdrive); turn off prepared statements on shared transaction poolers; no session state (`SET`, advisory session locks, LISTEN) across transactions (Supabase docs).
10. Change one thing, re-run EXPLAIN, compare. Report before/after timings.

### `migrate`: schema change on a live DB
Full table: `references/postgres.md` "Zero-downtime migrations"; playbook: KB `templates\zero-downtime-migration.md`.
1. **Expand → migrate → contract** for renames, type changes, splits: add new, dual-write, backfill in batches, switch reads, then drop old in a later deploy (strong_migrations).
2. Every migration starts with `SET lock_timeout = '5s'` (or the project's value) and a statement timeout; retry on lock timeout instead of queueing behind traffic (squawk `require-lock-timeout`; strong_migrations).
3. Indexes `CREATE/DROP INDEX CONCURRENTLY`, in their own non-transactional migration; check for and drop `INVALID` indexes after failures (PG docs; Benita).
4. FK/CHECK: `ADD ... NOT VALID`, then `VALIDATE CONSTRAINT` separately. NOT NULL on an existing column: CHECK NOT VALID → VALIDATE → `SET NOT NULL` → drop CHECK. Unique: unique index concurrently → `ADD CONSTRAINT ... USING INDEX` (strong_migrations).
5. Code first for removals: stop reading/writing the column, deploy, then drop (strong_migrations).
6. Read the SQL the ORM generates (`sqlmigrate`, `drizzle-kit generate`, `prisma migrate diff`) before applying; create the new index before dropping the old (Benita).
7. Lint with squawk (raw SQL) or strong_migrations (Rails) in CI; run the migration on a copy/branch with prod-like size first.
8. SQLite/D1: `ALTER TABLE` is limited; use the create-new-table → copy → drop → rename recipe inside one transaction, with `foreign_keys` handled (`references/sqlite.md`).

### `choose`: "which database", "should I add Redis/Mongo/a vector DB"
Use `references/use-cases.md`. Rules:
1. **Default:** Postgres (Supabase) for one shared multi-user dataset; SQLite family on Cloudflare: D1 for per-app/per-tenant relational data ≤ 10 GB, a Durable Object per room/match/document for real-time state (Helland entity; Cloudflare docs).
2. **Add a store only for a measured limit:** analytics scans → DuckDB (in-process) or ClickHouse; search relevance/typo tolerance/facets beyond Postgres FTS → dedicated engine; hot cache/rate limits/sessions → KV/Redis; vectors → pgvector first (Stonebraker & Pavlo; pgvector).
3. **KV and document stores** only when the data really is one key → one blob; anything with fields you filter or relate wants tables (S&P 2024: "dangerous to use a KV store in a complex application").
4. **Distributed/replicated reads:** state the PACELC trade-off: what a normal request gives up (latency vs consistency) (Abadi). D1 replicas → Sessions API with bookmarks; Turso embedded replicas → reads local, writes remote.
5. **Event sourcing / CQRS:** only for a bounded part with real audit/temporal needs; never the whole system (Young).
6. **Local-first/CRDTs:** collaborative/offline editing; keep money, stock and uniqueness on a server authority (Kleppmann et al. 2019).
7. Write the decision as a short ADR: need, options, chosen, the limit that would make you switch.

### `review`: schema, migration or data-access PR
Use KB `templates\schema-review-checklist.md`. Order (most expensive first), each finding with `file:line`, rule, source, fix:
1. **Prod safety:** destructive statements, missing WHERE, migration that rewrites/locks a big table, secrets/service keys in client or agent config.
2. **Integrity:** invariants without constraints, app-only uniqueness, missing FKs, nullable-by-default columns (Bailis; Karwin).
3. **Concurrency:** check-then-write without lock/constraint/serializable, read-modify-write, side effects outside the transaction, dual writes, no idempotency on retried paths (Jepsen; Leach; Morling).
4. **Access control:** RLS on, forced, per-operation policies with `WITH CHECK`, `(select auth.uid())`, indexed policy columns, tested as other user and anon (Supabase).
5. **Migration safety:** the `migrate` rules; squawk output (squawk; strong_migrations).
6. **Performance:** N+1, unpaginated lists, OFFSET, missing FK/filter indexes, SELECT *, functions on indexed columns (Yang 2018; Winand).
7. **Types/naming:** Don't-Do-This list, Karwin antipatterns, SQLite quirks.
Use `engineering:code-review` alongside for general bugs.

## Agents and prod data (all modes, non-negotiable)
- **Never run destructive or write SQL against production** (DROP, TRUNCATE, DELETE/UPDATE, `migrate reset`, `db push --force`) from an agent. Write the statement, explain it, and let the human run it (Replit incident, July 2025).
- Agents connect to a **local, branch or dev database**. For prod evidence use a **read-only role** with a statement timeout, scoped to one project, manual approval on (Supabase MCP guide; Postgres MCP restricted mode). Prefer plans/stats (EXPLAIN, pg_stat_statements, pganalyze Workbooks) over row data.
- **Never give an agent a service-role/secret key** or a `bypassrls` role, and never on a session that also reads user-submitted text (Supabase MCP leak, 2025; Willison "lethal trifecta").
- Before any migration on a shared DB: confirm target (`select current_database(), inet_server_addr()`), confirm a fresh backup/PITR point exists.
- Put these rules in the repo's AGENTS.md (KB `templates\agents-md-db-safety.md`).

## What agents get wrong (check your own output)
- App-level "check if exists then insert" instead of UNIQUE + `ON CONFLICT` (Bailis 2015).
- `timestamp`/`varchar(255)`/`float` money/`serial`/`json` defaults; uuid v4 PKs on big tables (PG wiki; Supabase skill).
- Non-concurrent `CREATE INDEX`, `ADD COLUMN ... NOT NULL` with validation in one step, in-place renames (squawk).
- OFFSET pagination, N+1 in loops, `SELECT *` (Winand; Yang 2018).
- Trusting Repeatable Read; no 40001 retry; network calls inside transactions (Jepsen; PG docs).
- RLS with only `USING`, bare `auth.uid() = user_id`, policies on unindexed columns (Supabase).
- SQLite without STRICT/`foreign_keys`; `await` between related Durable Object writes (SQLite docs; Cloudflare skill).
- Claiming a backup exists without a restore test (PG docs).

## Review checklist (pass/fail)
- [ ] Every invariant enforced by a constraint; natural keys UNIQUE; FKs everywhere.
- [ ] PK type chosen on purpose; Don't-Do-This types absent.
- [ ] Hot queries have matching indexes, verified with EXPLAIN (ANALYZE, BUFFERS); FK and policy columns indexed.
- [ ] Keyset pagination; no N+1 on request paths.
- [ ] Cross-row invariants: constraint, lock, or Serializable + 40001 retry.
- [ ] Retried writes idempotent; jobs/events via same-transaction enqueue/outbox.
- [ ] Migration: expand/contract, CONCURRENTLY, NOT VALID→VALIDATE, lock_timeout, linter clean.
- [ ] RLS on + forced, per-operation policies with WITH CHECK, tested as second user and anon.
- [ ] Pooler mode fits runtime; prepared statements off on shared transaction pooler.
- [ ] PITR on and a restore rehearsed.
- [ ] Agent has no write path to prod and no service key.
