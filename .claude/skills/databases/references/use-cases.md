# Choosing a store per use case

Default: **Postgres** (Supabase) for one shared dataset, **SQLite family** (D1, Durable Objects, Turso) on Cloudflare/edge and per-tenant data. Add another store only for a measured limit (Stonebraker & Pavlo 2024; "just use Postgres" with its limits: Uber 2016, Recall.ai 2025). Sources: `C:\Users\martin\Desktop\projects\research_notes\Databases\` (all clusters). KB version with more prose: `C:\Users\martin\Desktop\projects\databases-kb\practices\choosing-a-store.md`.

| Use case | Default | Switch when | Watch out |
|---|---|---|---|
| Web app / SaaS OLTP | Postgres (Supabase), RLS for tenants | > one primary's write capacity, multi-region writes → read replicas, then sharding/distributed SQL (Citus, CockroachDB, Spanner-likes) | pooling mode, long transactions |
| Small site / client site | SQLite or D1 (one DB) | many concurrent writers, data > 10 GB on D1 | D1 single-threaded; STRICT + foreign_keys |
| Multiplayer room / match / doc state | Durable Object per room with SQLite storage | > ~1,000 req/s on one object → shard the room | no global object; persist before broadcast |
| Per-tenant isolation | D1/Turso/DO database per tenant (silo) or Postgres `tenant_id` + RLS (pool) | cross-tenant analytics → copy to DuckDB/ClickHouse | migrations must run across N databases |
| Agent tooling (Rust/TS CLI) state | SQLite file (rusqlite/SQLx), WAL | multi-machine sharing → Postgres or Turso | one writer; `BEGIN IMMEDIATE` |
| Sessions, rate limits, hot cache | Postgres/D1 first; Workers KV for read-mostly config; Redis/Valkey for sub-ms counters | measured latency/QPS need | KV is eventually consistent; cache invalidation; never the source of truth |
| Job queue | Postgres table + `FOR UPDATE SKIP LOCKED`, transactional enqueue (River pattern); Cloudflare Queues on Workers | sustained high volume, fan-out to many consumers → broker (Kafka/SQS/Queues) via outbox | MVCC bloat, long transactions (Leach) |
| Events to other systems | Outbox table + CDC/poller (Morling) | — | idempotent consumers |
| Audit / ledger / history | append-only table (+ `deleted_record` archive) | full event sourcing for one bounded domain with temporal queries (Young) | ES everywhere is an anti-pattern |
| Analytics / dashboards / telemetry | Postgres views/materialised views on small data; DuckDB in-process on exports/Parquet | billions of rows, real-time ingest → ClickHouse | don't run heavy analytics on the OLTP primary |
| Time series | Postgres + BRIN on time + partitioning by time (TimescaleDB extension optional) | very high ingest → ClickHouse | retention via dropping partitions |
| Full-text search | Postgres FTS (`tsvector` + GIN), `pg_trgm` for fuzzy | typo tolerance, facets, relevance tuning at scale → Meilisearch/Typesense/Elasticsearch | sync via outbox/CDC |
| Vector / RAG | pgvector HNSW in the same Postgres; Cloudflare Vectorize on Workers | > tens of millions of vectors or recall/latency limits → dedicated engine (measure first) | filtered recall: `hnsw.iterative_scan`, partial indexes; `halfvec`; 2,000-dim index limit for `vector` |
| Hybrid search | FTS + vector in one SQL query, rank fusion | — | same tokenizer/embedding model at query time |
| Graph (friends, permissions trees) | Postgres recursive CTEs, `ltree`, adjacency tables (S&P: OLTP graph in RDBMS) | deep multi-hop analytics → in-memory graph lib or graph DB | Karwin "Naive Trees" |
| Documents / flexible attributes | `jsonb` column + GIN next to relational columns | — | don't put FKs or invariants inside jsonb |
| Files / blobs | object storage (R2/S3) + metadata row | — | Karwin "Phantom Files": keep row and object consistent |
| Offline-first / collaborative editing | local-first with CRDTs (Automerge/Yjs) + server for auth/backup (Kleppmann et al. 2019) | — | no money/stock/uniqueness via CRDT; history growth; schema migration across versions |
| Read-heavy global reads | D1 read replicas (Sessions API), Turso embedded replicas, Postgres read replicas | — | PACELC: stale reads unless bookmark/primary (Abadi); RDS Multi-AZ replicas weaker than SI (Jepsen 2025) |

## Consistency questions to answer before choosing (Abadi; Kleppmann; Jepsen)
1. What must never be wrong (money, stock, uniqueness)? → single primary, constraints, serializable or locks.
2. Can a read be stale, for how long, and must a user see their own write? → session guarantees / bookmarks / read from primary.
3. What happens on retry or duplicate delivery? → idempotency keys.
4. Where does the data physically live vs the user (latency)? → edge replica or DO near users.
5. How will you restore it, and how long does that take? → PITR window, rehearsed.
