# 0028. Per-repo environment variables

- Status: accepted (2026-12-04)
- Date: 2026-11-28
- Deciders: Jan Šťástka (agent-drafted)

## Context
Repos need environment variables to build, test and run their stack: plain config (`NODE_ENV`,
`DATABASE_URL` of the box's database, feature flags) and sometimes test credentials (a sandbox
payment key a test calls). Today a repo entry can only mount git-ignored dev/test secret files into
its box (`files:`, threat model #1). There is no way to set a variable, and none for `repo`-runtime
gates. Members work around it by committing `.env` files or editing gate commands.

## Decision drivers
- Q1 security: no tracker, VC, MCP, knowledge, registry or model credential in a runtime; job env
  is scrubbed (threat model #1).
- Gates run files the agent can edit (threat model #12), so anything a gate sees, the agent can
  read.
- One config layering (team → member → repo), as for every other setting.

## Considered options
1. Two maps in the profile's repo entry: `env` (plain values) and `secret_env` (references into the
   member's secret store, `dev_only` required), with different reach.
2. One `env` map whose values may be secret references, all treated alike.
3. Only `files:` (status quo): the repo reads a mounted dotenv file itself.

## Decision
Option 1. Option 2 would put test credentials in the agent's own env and blur which values the
UI may show. Option 3 doesn't cover `repo`-runtime gates and makes every repo write a dotenv loader.

Rules:
- **Source:** the profile's repo entry only (team profile, member profile, per-repo override; later
  wins, team-locked keys win). Never the worktree: `env:` in a worktree file is ignored, like
  gate commands (#4) and `registries:` (ADR 0023).
- **`env`** (plain): values in YAML, shown in the UI and listed in the review evidence. Applied to
  gate commands, box `prepare`/compose, and the env of agent jobs on that repo. The team profile
  may set them.
- **`secret_env`**: `NAME: { secret: <store key>, dev_only: true }`. `dev_only: true` is required;
  parsing refuses an entry without it. Values live in the member's secret store, never in the team
  profile or YAML. Applied to gate commands and the box only, **never** to the agent job's env;
  values join the redactor's secret list. Dev/test credentials only, as for box `files:`, because
  the agent can reach them through an edited gate file (#12).
- **Reserved names** are refused when the profile is parsed, with the reason: credentials dat owns
  (`ANTHROPIC_*`, `CLAUDE_*`, `OPENAI_*`, `CODEX_*`), proxy and mirror settings (`HTTP_PROXY`,
  `HTTPS_PROXY`, `NO_PROXY`, `ALL_PROXY` in any case, `NPM_CONFIG_REGISTRY`, `PIP_INDEX_URL`,
  `CARGO_REGISTRIES_*`, …), `DAT_*`, and the loader/runtime overrides `LD_PRELOAD`, `LD_LIBRARY_PATH`,
  `PATH`. The list lives in one place in code and has a test.
- **Missing secret:** a run whose repo lists a `secret_env` key absent from the store fails at start
  with the key name and the `dat creds`/Settings fix, before any job runs.
- **Saving** follows the usual rule: applied after current steps finish; a run sees the values its
  next job starts with.

## Consequences
- Good: repos configure themselves without committed `.env` files; `repo`-runtime gates get config.
- Good: reserved names stop a repo entry from steering model, proxy or registry traffic.
- Bad: test credentials are still reachable by the agent through gates (same residual as box
  `files:`); `dev_only` is a declaration, dat can't verify a key is really a test key.
- Bad: one more place values can come from; the Run detail shows the effective set (names, plain
  values, secret names only) so the member can see which layer won.

## Confirmation
Tests (threat model #1, #26): agent job env has every `env` key and no `secret_env` key; gate
env has both; a `secret_env` value in gate output is redacted; a `secret_env` entry without
`dev_only: true` and every reserved name are refused at parse with the reason; `env:` in a worktree
file is ignored; a run with a missing secret fails before its first job.
