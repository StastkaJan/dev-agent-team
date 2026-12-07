# Key people behind the databases skill

Full cited notes: `C:\Users\martin\Desktop\projects\research_notes\Databases\` (`foundations.md`, `practitioners.md`, `sqlite_edge_analytics.md`, `research_and_critics.md`, `expert_skills.md`, `_synthesis.md`). KB: `C:\Users\martin\Desktop\projects\databases-kb\people.md`. Report: `C:\Users\martin\Desktop\projects\reports\Databases.md`. COI = vendor/commercial interest.

## Foundations
- **E.F. Codd** — *A Relational Model of Data for Large Shared Data Banks* (CACM 1970, doi:10.1145/362384.362685). Data independence: apps query relations, not storage paths. Method: relations + keys, normalise to remove update anomalies.
- **C.J. Date** — *SQL and Relational Theory* 3rd ed. (2015). Nulls/3VL are a bad answer to missing data. Method: NOT NULL by default; decompose so absence = no row.
- **Michael Stonebraker & Andy Pavlo** — *What Goes Around Comes Around... And Around...* (SIGMOD Record 2024). Every challenger converges back to relational + SQL; vector indexes are "a feature"; ORMs good for prototyping, query directly for the rest. COI: Stonebraker founded DB companies.
- **Jim Gray** — *The Transaction Concept* (VLDB 1981). Transactions as the unit of correctness; keep them short.
- **Berenson, Bernstein, Gray, Melton, O'Neil & O'Neil** — *A Critique of ANSI SQL Isolation Levels* (SIGMOD 1995). Snapshot isolation allows write skew. Method: pick isolation by the anomaly to prevent.
- **Pat Helland** — *Life beyond Distributed Transactions* (CIDR 2007), *Immutability Changes Everything* (CIDR 2015). Transactions can't span entities; messages are at-least-once so receivers must be idempotent; "the truth is the log".
- **Martin Kleppmann** — *Designing Data-Intensive Applications* 2nd ed. with Riccomini (2026); *Local-first software* (Onward! 2019). Derived data from logs; local-first's seven ideals and CRDT limits.
- **Peter Bailis** — *Feral Concurrency Control* (SIGMOD 2015), *HATs* (VLDB 2014). App-level validations race: 67 Rails apps, uniqueness needs a DB constraint.
- **Kyle Kingsbury (Jepsen)** — analyses of PostgreSQL 12.3 (2020), MySQL 8.0.34 (2023), RDS PostgreSQL 17.4 (2025). Test the guarantee, don't trust the label.
- **Daniel Abadi** — *Consistency Tradeoffs in Modern Distributed Database System Design* (IEEE Computer 2012). PACELC: else-latency-vs-consistency matters on every request.

## Practitioners
- **Markus Winand** — *Use The Index, Luke*, modern-sql.com. Index from the query (equality → range/sort); keyset pagination, never OFFSET.
- **Bill Karwin** — *SQL Antipatterns Vol. 1* (2022). Catalogue: Jaywalking, EAV, Polymorphic Associations, Keyless Entry, Index Shotgun, float money...
- **PostgreSQL docs + wiki** — isolation/retry on 40001, SKIP LOCKED for queues only, index types, CREATE INDEX CONCURRENTLY, PG 18 features, "Don't Do This".
- **Haki Benita** — hakibenita.com (2022-2026). Review ORM migration SQL; concurrent index ops; partial FK indexes; `FOR NO KEY UPDATE`.
- **Lukas Fittl / pganalyze** — pg_stat_statements → EXPLAIN (ANALYZE, BUFFERS) → variants; Workbooks + MCP for agents. COI: vendor.
- **Brandur Leach** — *Idempotency Keys* (2017), *Postgres Job Queues & Failure By MVCC* (2015), *Soft Deletion Probably Isn't Worth It* (2022), River. Atomic phases + recovery points; long transactions kill queues; archive table instead of `deleted_at`.
- **Gunnar Morling** — *Outbox pattern* (Debezium 2019). Same-transaction outbox + CDC; idempotent consumers.
- **Bruce Momjian** — *MVCC Unmasked*, lock manager talks. Understand MVCC bloat and locks. COI: EDB.
- **Craig Kerstiens** — Citus/Crunchy posts. Use rich types (timestamptz, jsonb + GIN). COI: vendor.
- **Supabase team** — RLS guide, connection guide, agent-skills, MCP security guide. FORCE RLS, WITH CHECK, `(select auth.uid())`, transaction pooler without prepared statements, read-only scoped MCP. COI: vendor.
- **Andrew Kane** — strong_migrations (MIT): the dangerous-operation → safe-recipe table; also pgvector.
- **Squawk authors** — Postgres migration linter (79 rules): require lock_timeout, concurrent index, NOT VALID.

## Builders (SQLite, edge, analytics)
- **SQLite team (D. Richard Hipp)** — Appropriate Uses, WAL, Quirks. "Competes with fopen()"; one writer; STRICT, foreign_keys, BEGIN IMMEDIATE.
- **Ben Johnson** — Litestream; *I'm All-In on Server-Side SQLite* (2022). In-process queries make N+1 cheap; single node + S3 WAL replication; no failover.
- **Turso (Glauber Costa, Pekka Enberg)** — embedded replicas; Rust rewrite with BEGIN CONCURRENT (beta). COI: vendor.
- **Cloudflare D1 / Durable Objects teams** — limits, Sessions API, SQLite-backed DOs, transactionSync, PITR; `durable-objects` skill. COI: vendor.
- **DuckDB (Mühleisen & Raasveldt)** — in-process columnar OLAP. **ClickHouse** — columnar OLAP at scale. COI: vendors.
- **pgvector (Andrew Kane)** — HNSW vs IVFFlat; filtered search needs iterative scans.
- **Greg Young** — CQRS/ES; whole-system ES is an anti-pattern (DDD Europe 2016, via InfoQ).

## Research and critics
- **Yang, Yan, Subramaniam, Lu, Cheung** — ICSE 2018: 9 ORM anti-patterns from >200 issues in 12 Rails apps; median 2x fix speed-up.
- **Qiu, Li, Su** — FSE 2013: schemas change constantly and drive code changes.
- **Pavlo & Aslett** — *What's Really New with NewSQL?* (2016): engineering, not new theory.
- **RFC 9562** (2024) — UUIDv7 preferred; better index locality; UUIDs aren't secrets.
- **Ted Neward** — *The Vietnam of Computer Science* (2006): ORM as quagmire.
- **Stephan Schmidt** — *Just use Postgres for everything*; limits: **Uber/Evan Klitzke** (2016), **Recall.ai** LISTEN/NOTIFY (2025).
- **Agent incidents** — Replit prod DB deletion (July 2025); Supabase MCP leak via prompt injection (General Analysis; Willison, July 2025).
