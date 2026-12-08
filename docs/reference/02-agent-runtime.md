# Agent runtime: containers, egress, prompts, schemas, packages

How one agent call becomes a throwaway Docker container running `claude -p` (or `codex exec`), what it can see and reach, and how its output comes back.

## High level

Every model call in dat is a **job**: one `docker run --rm` of an agent image on the internal network `dat-agents`. The container gets a read-only `/job/input.json`, the role's prompt as an appended system prompt, the role's JSON schema as `--json-schema`, and one credential in one env variable. Its only way out is `dat-proxy`, an HTTP CONNECT proxy that reads a per-job allowlist file. The CLI's `stream-json` stdout is written to `data/jobs/<id>/stream.jsonl`, parsed line by line for rate-limit windows, API errors, cost and tokens, and the final `structured_output` becomes the job's result.

Which prompt, schema, model, tools, mounts and egress a role gets comes from `config/agents.yaml` (the built-in `team` engine) or from a workflow **package** with the `single_agent` engine (`packages/<id>/`). The orchestrator (`flow/`, `review/`, see [01-orchestrator.md](01-orchestrator.md)) decides *when* to call a role and what to do with the result; this page covers *how* the call runs.

The runtime is deliberately thin: no host-side JSON-schema validation (the Claude CLI enforces `--json-schema`), no in-container secrets besides the model credential, and every resource (container, allowlist file, MCP grant, box freeze) is released by a `Drop` guard so cancellation never leaks access.

```mermaid
flowchart LR
  Orch["Orchestrator (flow/ / review/)"] -->|"role + input JSON"| Exec["Executor (local or worker)"]
  Exec --> Runner["runner/"]
  Runner -->|"docker run"| Agent["Agent container (claude / codex)"]
  Runner -->|"writes allowlist"| Allow[("data/proxy/allow/KEY")]
  Agent -->|"CONNECT via HTTPS_PROXY"| Proxy["dat-proxy"]
  Proxy -->|"reads"| Allow
  Proxy -->|"443 / 80"| API["Claude API / OpenAI API / registries"]
  Agent -->|"stream-json stdout"| Runner
  Runner -->|"stream.jsonl"| Jobs[("data/jobs/ID")]
  Runner -->|"Outcome"| Exec
  Agent -.->|"optional"| MCP["dat-mcp gateway (07-config-chat-mcp.md)"]
  Agent -.->|"optional /run/dat socket"| Box["box shell (03-stacks-and-boxes.md)"]
```

## Concepts

- **Role** — a named agent kind (`implementer`, `code_reviewer`, `lead`, ...). Maps to one `Agent` value: image, model, prompt file, tools, workspace mode, egress, timeout, max turns, schema, MCP tools.
- **Agent** (`config::Agent`) — the resolved role config handed to the runner. [`config.rs:151`](../../crates/dat/src/config.rs#L151).
- **Job** — one container run for one role call. Id `<issue key>-<role>-<8 hex>` ([`flow/job.rs:229`](../../crates/dat/src/flow/job.rs#L229)), container name `dat-<job id>`, directory `data/jobs/<job id>/`.
- **Engine** — `team` (multi-role workflow with `config/agents.yaml`) or `single_agent` (one lead per stage, prompts from a package).
- **Package** — a directory `packages/<id>/` with `package.json` and, for `single_agent`, `triage.md`, `work.md`, `review.md`, `_common.md`.
- **Selection** — the package id + version + reviewer flags pinned into a run's context; a version change blocks resume.
- **Workspace mode** — `rw`, `ro` or `none`; how the run's worktree is mounted at `/work`, plus `readonly` / `writable` sub-path overlays.
- **refs** — read-only git dirs of every profile repository mounted at `/refs/<repo>`.
- **peers** — a peered run's peer checkouts beside the job's worktree, read-only at `/peers/<repo>`, so roles without Bash can read a peer's code; only the peers the job names (`Job.peers`, from `JobSpec.peers`) (`peer_checkouts` in [runner/](../../crates/dat/src/runner/)).
- **Egress allowlist** — hosts a job may reach through `dat-proxy`, one per line in `data/proxy/allow/<proxy key>`; `*.example.com` matches subdomains only.
- **Proxy key** — random 32-hex string, used as proxy username; names the allowlist file.
- **stream-json** — `claude -p --output-format stream-json --verbose` line protocol; Codex equivalent is `codex exec --json`.
- **Signal** — what `parse_line` extracts from one stream line: `RateLimit`, `ApiError`, `Result`, `Usage`, `Other`.
- **Outcome** — the runner's result: structured output, error kind, cost, tokens, per-model usage, timeout and max-turns flags.
- **Envelope** — most schemas require `{status, summary, payload}`; `status: "blocked"` makes the orchestrator escalate.
- **Finalize** — a cheap tool-less follow-up job asking the model to turn its prose final report into the structured output.
- **Strict schema** — OpenAI structured-output form of a schema (all properties required, nullable optionals, maps as key/value lists), used for Codex.
- **Box freeze** — pausing the run's stack box while the agent container is created, so a symlink swap cannot redirect a bind mount.

## Components

```mermaid
flowchart TB
  subgraph Config["Role config"]
    AY["config/agents.yaml"]
    PK["packages/ID/package.json + stage .md"]
    PR["prompts/ROLE.md + _common.md"]
    SC["schemas/ROLE.json"]
  end
  subgraph DatCrate["crates/dat"]
    CF["config.rs load_agents / Credential"]
    PKG["packages.rs Package.agent"]
    FL["flow/ agent_job (retry loop)"]
    EX["executor/ run_agent"]
    RU["runner/"]
  end
  subgraph Core["crates/core"]
    ST["stream.rs parse_line / classify / quota"]
    IN["install.rs installed_root"]
    SQ["schema.rs SQLite DDL"]
  end
  subgraph Images["images/"]
    AB["agent-base"]
    AP["agent-playwright"]
    PXI["proxy"]
    MC["mcp"]
    BX["box / egress (03)"]
  end
  PXS["crates/proxy dat-proxy"]
  AY --> CF
  PK --> PKG
  CF --> FL
  PKG --> FL
  FL --> EX
  EX --> RU
  RU -->|"load_prompt"| PR
  RU -->|"load_prompt"| SC
  RU --> ST
  RU -->|"docker run"| AB
  RU -->|"docker run"| AP
  RU -->|"ensure_network"| PXI
  PXI -.->|"built from"| PXS
  IN -.->|"copies prompts, schemas, profiles"| Config
```

## Module reference

### crates/dat/src/runner/

One job = one container. Builds `docker run` args, manages the network and proxy, reads the stream.

- `Job` — inputs of one run: id, agent, worktree, job dir, token `(var, value)`, model override, proxy key, refs, box socket, MCP. [`runner/mod.rs:17`](../../crates/dat/src/runner/mod.rs#L17)
- `McpJob` — per-attempt MCP key, server list, `endpoint` (`None` = `http://dat-mcp:8080`; a worker job's is the worker's forwarder, set by the worker daemon) and `grant` (a worker job's grant record id on the laptop). `base` and `host` (for `NO_PROXY`). [`runner/mod.rs:35`](../../crates/dat/src/runner/mod.rs#L35), [`runner/mod.rs:50`](../../crates/dat/src/runner/mod.rs#L50), [`runner/mod.rs:55`](../../crates/dat/src/runner/mod.rs#L55)
- `ContainerCleanup` — `Drop` runs `docker rm -f`, deletes the allowlist file and the MCP grant; for a job with an `endpoint` (on a worker) there is no local grant file to delete, the laptop revokes it. [`runner/mod.rs:63`](../../crates/dat/src/runner/mod.rs#L63), [`runner/launch.rs:99`](../../crates/dat/src/runner/launch.rs#L99)
- Constants: `NETWORK = "dat-agents"`, `PROXY = "dat-proxy"` [`runner/mod.rs:79`](../../crates/dat/src/runner/mod.rs#L79); `CODEX_START` shell wrapper writing `CODEX_AUTH_JSON` to `$HOME/.codex/auth.json` [`runner/mod.rs:82`](../../crates/dat/src/runner/mod.rs#L82); `TASK` user prompt [`runner/mod.rs:84`](../../crates/dat/src/runner/mod.rs#L84).
- `refs` — clones/fetches every profile repo in parallel; failures are skipped or left stale. [`runner/workspace.rs:5`](../../crates/dat/src/runner/workspace.rs#L5)
- `worktree_git_dir` — common git dir from the worktree pin, never from the agent-writable `.git` file. [`runner/workspace.rs:25`](../../crates/dat/src/runner/workspace.rs#L25)
- `refs_note` — system-prompt paragraph telling the agent how to read `/refs`. [`runner/workspace.rs:49`](../../crates/dat/src/runner/workspace.rs#L49)
- `base_args` — hardening shared with probes: `--rm --init`, host uid:gid, `HOME=/tmp`, `--read-only`, `/tmp` tmpfs 1g, `--cap-drop ALL`, `no-new-privileges`, 4g memory, 2 CPUs, 512 pids, label `dat.job`, network `dat-agents`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `HTTP(S)_PROXY=http://<key>:x@dat-proxy:3128`. [`runner/command.rs:8`](../../crates/dat/src/runner/command.rs#L8)
- `docker_args` — pure function; all mount and CLI flag rules. [`runner/command.rs:75`](../../crates/dat/src/runner/command.rs#L75)
- `Outcome` — `output, is_error, error, text, cost_usd, tokens, models, timed_out, max_turns`. [`runner/mod.rs:114`](../../crates/dat/src/runner/mod.rs#L114)
- `load_prompt` — role prompt + sibling `_common.md` + MCP untrusted-data note; schema as text. [`runner/mod.rs:145`](../../crates/dat/src/runner/mod.rs#L145)
- `check_workspace` — sub-paths must be relative, no `..`, no `:`/`,`, no symlink component. [`runner/workspace.rs:84`](../../crates/dat/src/runner/workspace.rs#L84)
- `TOKEN_VARS` / `check_token_var` — the only four env names a token may use. [`runner/redact.rs:5`](../../crates/dat/src/runner/redact.rs#L5)
- `redact` — replaces the token in each stream line with `<redacted>`; `redact_mcp_key` does the same for the job's MCP key in stream lines and the stderr tail. [`runner/redact.rs:13`](../../crates/dat/src/runner/redact.rs#L13), [`runner/stream.rs:21`](../../crates/dat/src/runner/stream.rs#L21)
- `root_id`, `root_labels`, `root_match` — `dat.root` / `dat.root-id` labels so two dat roots on one Docker keep their containers apart. [`runner/root.rs:19`](../../crates/dat/src/runner/root.rs#L19), [`runner/root.rs:43`](../../crates/dat/src/runner/root.rs#L43), [`runner/root.rs:63`](../../crates/dat/src/runner/root.rs#L63)
- `run` — `load_prompt` + `run_with`. [`runner/mod.rs:161`](../../crates/dat/src/runner/mod.rs#L161)
- `FREEZE` — limits: each docker call 15 s, start 30 s, unpause 30 s, pull 15 min. [`runner/freeze.rs:16`](../../crates/dat/src/runner/freeze.rs#L16)
- `thaw_stranded` — unpauses this root's paused boxes no live freeze holds. [`runner/freeze.rs:44`](../../crates/dat/src/runner/freeze.rs#L44)
- `ensure_image` — pulls a missing agent image before any freeze. [`runner/freeze.rs:100`](../../crates/dat/src/runner/freeze.rs#L100)
- `BoxFreeze` — pauses the run's `dat-box-<key>`; `Drop` unpauses. [`runner/freeze.rs:117`](../../crates/dat/src/runner/freeze.rs#L117)
- `Starting` — `Drop` removes a half-started container before the box thaws. [`runner/freeze.rs:175`](../../crates/dat/src/runner/freeze.rs#L175)
- `wait_started` — polls `docker inspect` until running/exited or the run process ends. [`runner/freeze.rs:197`](../../crates/dat/src/runner/freeze.rs#L197)
- `run_with` / `run_with_docker` — the main sequence (see Flows). [`runner/launch.rs:5`](../../crates/dat/src/runner/launch.rs#L5), [`runner/launch.rs:69`](../../crates/dat/src/runner/launch.rs#L69)
- `egress` — swaps API hosts for the model family. [`runner/command.rs:194`](../../crates/dat/src/runner/command.rs#L194)
- `strict_schema` / `from_strict` — Codex schema conversion and back. [`runner/schema.rs:4`](../../crates/dat/src/runner/schema.rs#L4), [`runner/schema.rs:40`](../../crates/dat/src/runner/schema.rs#L40)
- `read` — appends to `stream.jsonl`, parses signals, enforces `timeout_secs`. [`runner/stream.rs:80`](../../crates/dat/src/runner/stream.rs#L80)
- `probe` — `haiku`, 1 turn, no tools, prompt `ok`; reads rate-limit events of a credential; 120 s limit. [`runner/launch.rs:151`](../../crates/dat/src/runner/launch.rs#L151)
- `allow_dir`, `mcp_grant_path`, `random_key` (16 bytes from `/dev/urandom`, hex). [`runner/launch.rs:178`](../../crates/dat/src/runner/launch.rs#L178), [`runner/launch.rs:183`](../../crates/dat/src/runner/launch.rs#L183), [`runner/mod.rs:171`](../../crates/dat/src/runner/mod.rs#L171)
- `internal_network_args`, `MIN_DOCKER = 28` — `--internal` networks with isolated IPv4/IPv6 gateways. [`runner/network.rs:12`](../../crates/dat/src/runner/network.rs#L12), [`runner/network.rs:35`](../../crates/dat/src/runner/network.rs#L35)
- `proxy_run_args` — `dat-proxy` read-only, caps dropped, IP forwarding off, `<root>/data/proxy/allow` at `/allow:ro`. [`runner/network.rs:64`](../../crates/dat/src/runner/network.rs#L64)
- `proxy_allow_problem` / `proxy_action` / `proxy_needs_recreate` — keep, create or refuse an existing `dat-proxy`. [`runner/network.rs:82`](../../crates/dat/src/runner/network.rs#L82), [`runner/network.rs:117`](../../crates/dat/src/runner/network.rs#L117), [`runner/network.rs:129`](../../crates/dat/src/runner/network.rs#L129)
- `ensure_agents_network` — creates `dat-agents`, migrates a non-isolated one when only the proxy is attached. [`runner/network.rs:146`](../../crates/dat/src/runner/network.rs#L146)
- `ensure_network` — under `data/.network.lock`: network, proxy, reconnect box networks, DNS probe (15 s) with restart. [`runner/network.rs:191`](../../crates/dat/src/runner/network.rs#L191)
- `job_dir` — creates `data/jobs/<id>/input.json`. [`runner/mod.rs:177`](../../crates/dat/src/runner/mod.rs#L177)

Invariants: the token value never appears in argv (passed via the `docker` process env, `-e VAR` only); the MCP key the same (`-e DAT_MCP_KEY`); every container carries `dat.job` and root labels; the box is never thawed while the agent container can still resolve mounts.

### crates/dat/src/packages.rs

Local workflow bundles. Engines are host code; package files are configuration.

- `Engine { Team, SingleAgent }`, `Capability { Ticket, Review }`. [`packages.rs:9`](../../crates/dat/src/packages.rs#L9), [`packages.rs:13`](../../crates/dat/src/packages.rs#L13)
- `Package` — `id, version, name, description, engine, capabilities, model, subagents, codex_model`; `deny_unknown_fields`. [`packages.rs:17`](../../crates/dat/src/packages.rs#L17)
- `Selection` — `id, version, subagents, claude (default true), codex`. [`packages.rs:34`](../../crates/dat/src/packages.rs#L34)
- `validate_id` — `[a-z0-9-]+`. [`packages.rs:49`](../../crates/dat/src/packages.rs#L49)
- `load` — validates metadata; `team` engine reserved for id `team`; `single_agent` needs a model and the stage files its capabilities need. [`packages.rs:54`](../../crates/dat/src/packages.rs#L54)
- `create` — scaffolds from the embedded `packages/opus-light/*.md`, staged in a temp dir, then `create_dir` + `rename` so an existing package is never replaced. [`packages.rs:75`](../../crates/dat/src/packages.rs#L75)
- `list` — `team` first, then by name. [`packages.rs:111`](../../crates/dat/src/packages.rs#L111)
- `select` / `select_review` — capability, subagent, Claude/Codex reviewer checks. [`packages.rs:123`](../../crates/dat/src/packages.rs#L123), [`packages.rs:131`](../../crates/dat/src/packages.rs#L131)
- `Selection::package` — reload and refuse if the version changed. [`packages.rs:141`](../../crates/dat/src/packages.rs#L141)
- `Package::agent` — role to `Agent` for the single-agent engine (table below). [`packages.rs:150`](../../crates/dat/src/packages.rs#L150)

| role | stage file | schema | workspace | tools |
|---|---|---|---|---|
| `refiner` | `triage.md` | `refiner.json` | none | Read, Grep, Glob |
| `lead` | `work.md` | `pr_writer.json` | rw | Read, Grep, Glob, Edit, Write, Bash |
| `code_reviewer`, `codex_reviewer` | `review.md` | `code_reviewer.json` | ro | Read, Grep, Glob |

All single-agent roles: image `dat/agent-base`, egress `[api.anthropic.com]`, `timeout_secs` 2400, `max_turns` 120, model = package `model` (or `codex_model` for `codex_reviewer`). Helpers (`subagents`) only when the selection asks and the stage is not triage and the role is not Codex.

### crates/dat/src/config.rs (role part)

- `Workspace { mode (default "ro"), readonly, writable }`. [`config.rs:9`](../../crates/dat/src/config.rs#L9)
- `load_agents` — merges each entry over `defaults` field by field; prompt defaults to `prompts/<role>.md`, schema to `schemas/<role>.json`, image `dat/agent-base`, timeout 1200 s, max turns 60, `mcp_max_calls` 30. Egress: all-`+host` entries extend the default list, plain entries replace it. [`config.rs:193`](../../crates/dat/src/config.rs#L193), [`config.rs:203`](../../crates/dat/src/config.rs#L203)
- `is_codex` — model starts with `gpt-` or contains `codex`. [`config.rs:430`](../../crates/dat/src/config.rs#L430)
- `api_hosts` — Codex: `api.openai.com`, `chatgpt.com`; Claude: `api.anthropic.com`. [`config.rs:435`](../../crates/dat/src/config.rs#L435)
- `Credential::token` / `stored` — picks the env var from the `.env` value: `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` (`sk-ant-api` prefix), `CODEX_API_KEY`, `CODEX_AUTH_JSON` (ChatGPT login). [`config.rs:270`](../../crates/dat/src/config.rs#L270), [`config.rs:298`](../../crates/dat/src/config.rs#L298)

Settings and credential storage are documented in [07-config-chat-mcp.md](07-config-chat-mcp.md).

### crates/proxy/src/main.rs (dat-proxy)

Tokio TCP server on `0.0.0.0:3128` (`LISTEN`), allowlists in `/allow` (`ALLOW_DIR`).

- `Request { host, port, key, forward }`. [`main.rs:15`](../../crates/proxy/src/main.rs#L15)
- `port_allowed` — CONNECT only to 443, plain HTTP only to 80. [`main.rs:24`](../../crates/proxy/src/main.rs#L24)
- `parse` — `CONNECT host:port`, or `GET`/`HEAD` with absolute `http://` URI (no userinfo, no IPv6 literal); key = Basic auth username; plain HTTP head rewritten to origin form, `Host` forced, proxy and hop headers dropped, `Connection: close`. Other methods get 405. [`main.rs:28`](../../crates/proxy/src/main.rs#L28)
- `allowed` — exact host match, or `*.domain` matching subdomains only (not the apex). [`main.rs:73`](../../crates/proxy/src/main.rs#L73)
- `allowlist` — key must be `[A-Za-z0-9-]+`; reads `<dir>/<key>`; missing file = deny all. [`main.rs:80`](../../crates/proxy/src/main.rs#L80)
- `AUTH_ROUNDS = 3` keep-alive 407 answers before a keyless client is closed; `HEAD_TIMEOUT = 30 s`; head buffer 8192 bytes. [`main.rs:108`](../../crates/proxy/src/main.rs#L108), [`main.rs:112`](../../crates/proxy/src/main.rs#L112)
- `handle_with` — decision at [`main.rs:118`](../../crates/proxy/src/main.rs#L118); logs `ALLOW`/`DENY` lines to stdout; tunnels with `copy_bidirectional` [`main.rs:165`](../../crates/proxy/src/main.rs#L165).

Note: the allowlist is re-read on every request, so deleting the file revokes access for new connections; established tunnels keep running until closed.

### crates/core/src/stream.rs

Parses one stream line into a `Signal`; shared by the orchestrator, worker and app.

- `RateLimitInfo` (`status`, `resetsAt`, `rateLimitType`, `utilization`, `unifiedWindows.{five_hour,seven_day}`). [`stream.rs:30`](../../crates/core/src/stream.rs#L30)
- `Tokens { input, output, cache_read, cache_write }` with `total()`. [`stream.rs:42`](../../crates/core/src/stream.rs#L42)
- `per_model` — `modelUsage` to `{model: {input, output, cache_read, cache_write, cost_usd}}`. [`stream.rs:66`](../../crates/core/src/stream.rs#L66)
- `Signal` enum. [`stream.rs:83`](../../crates/core/src/stream.rs#L83)
- `parse_line` — tries Codex events first, then Claude `rate_limit_event`, `assistant` with `is_api_error_message`, `result`. [`stream.rs:122`](../../crates/core/src/stream.rs#L122)
- `parse_codex` — `item.completed` agent_message = `Result` (last wins; text parsed as JSON object), `turn.completed` = `Usage` (input minus cached), `turn.failed` = `ApiError` with status from JSON body or `status NNN` text. [`stream.rs:155`](../../crates/core/src/stream.rs#L155)
- `quota` — `Rejected` = `Exhausted`; any window at or above `saturate_at` = `Saturating`. [`stream.rs:210`](../../crates/core/src/stream.rs#L210)
- `ErrorKind { Quota, Auth, Transient, Other }` and `classify`. [`stream.rs:232`](../../crates/core/src/stream.rs#L232), [`stream.rs:241`](../../crates/core/src/stream.rs#L241)

### crates/core/src/schema.rs, model.rs, install.rs

- `schema.rs` — not JSON schemas: the SQLite DDL (`issues`, `teams`, `jobs`, `events`, `credentials`, `quota_samples`, ...). The runner writes none of it; the orchestrator records `job_started` / `job_finished` events. [`schema.rs:4`](../../crates/core/src/schema.rs#L4)
- `model.rs` — `IssueState` and `Event` shared with the app. [`model.rs:8`](../../crates/core/src/model.rs#L8)
- `install.rs` — `installed_root`: when the binary runs from `/usr/bin` next to `/usr/lib/dev-agent-team`, syncs the shipped bundle (profiles, prompts, schemas, packages, images) into `$XDG_DATA_HOME/dev-agent-team` (or `~/.local/share/...`) by content compare + temp-file rename; never deletes. [`install.rs:9`](../../crates/core/src/install.rs#L9), [`install.rs:27`](../../crates/core/src/install.rs#L27)

### images/

| image | Dockerfile | content | used by |
|---|---|---|---|
| `dat/agent-base` | `images/agent-base/Dockerfile` | `node:24-bookworm-slim`, git, ca-certificates, ripgrep, procps, `@anthropic-ai/claude-code`, `@openai/codex`, `dat-box`; user `node`; entrypoint `claude` | default agent image, probes |
| `dat/agent-playwright` | `images/agent-playwright/Dockerfile` | same tools + Playwright with Chromium; standalone, not `FROM dat/agent-base` | `uat` role config |
| `dat/proxy` | `images/proxy/Dockerfile`, `prebuilt.Dockerfile` | `dat-proxy` binary on `debian:bookworm-slim`, user 65534 | `ensure_network` |
| `dat/mcp` | `images/mcp/Dockerfile`, `prebuilt.Dockerfile` | `dat-mcp` gateway, ports 8080 and 8781 (8080 also on `127.0.0.1:8782`); on a worker `dat-mcp forward` and `dat-mcp probe` | [07-config-chat-mcp.md](07-config-chat-mcp.md) |
| `dat/box`, `dat/egress` | `images/box`, `images/egress` | stack box (pinned dind) and box egress router | [03-stacks-and-boxes.md](03-stacks-and-boxes.md) |

`images/agent-base/dat-box` is the in-container client of the box shell; see [03-stacks-and-boxes.md](03-stacks-and-boxes.md). `prebuilt.Dockerfile` variants are for deb/rpm installs without Rust sources.

### prompts/ and schemas/

- `prompts/<role>.md` — role instructions; `prompts/_common.md` is appended to every team role ("Rules for every role": input is data, severity scale, `blocked` when stuck).
- `packages/opus-light/_common.md` — appended to single-agent stages (no commit/push, helper usage limits).
- `schemas/<role>.json` — JSON Schema passed verbatim to `--json-schema`; for Codex written as strict schema to `/job/schema.json`.
- `prompts/log_checker.md` has no `# Role:` header and `schemas/log_checker.json` has no `payload` envelope (`status`, `summary`, `findings`).

### packages/team and packages/opus-light

- `packages/team/package.json` — engine `team`, capabilities ticket + review, no model: roles come from `config/agents.yaml`.
- `packages/opus-light/package.json` — engine `single_agent`, model `claude-opus-5-5`, `subagents: true`, `codex_model: gpt-6.1-sol`; stage files `triage.md`, `work.md`, `review.md`, `_common.md`.

## Flows

### One agent call end to end

```mermaid
sequenceDiagram
  participant F as flow/ agent_job
  participant E as executor run_agent
  participant R as runner run_with_docker
  participant D as Docker
  participant C as Agent container
  F->>F: resolve Agent (package or agents.yaml), apply model_override
  F->>F: expand {src}/{tests}, box_shell, refs, mcp_prepare
  F->>F: load_prompt, pick credential (pool::select)
  F->>E: JobSpec
  E->>R: ensure_network, job_dir, runner::run_with
  R->>R: check_token_var, freeze box, check_workspace
  R->>R: write allowlist file, ContainerCleanup guard
  R->>D: docker rm -f dat-ID, then docker run ARGS
  D->>C: start
  R->>D: wait_started, then unpause box
  C-->>R: stream-json lines
  R->>R: redact, append stream.jsonl, parse_line
  R-->>E: Outcome
  E-->>F: Outcome
  F->>F: events, quota state, retry or finalize or return output
```

Orchestrator side: [`flow/job.rs:121`](../../crates/dat/src/flow/job.rs#L121); executor: [`executor/local.rs:113`](../../crates/dat/src/executor/local.rs#L113); runner: [`runner/launch.rs:69`](../../crates/dat/src/runner/launch.rs#L69). `requester_instructions` from the run context are injected into the input [`flow/job.rs:123`](../../crates/dat/src/flow/job.rs#L123). Box shell raises `timeout_secs` to at least 2700 [`flow/gates.rs:31`](../../crates/dat/src/flow/gates.rs#L31). On success the output gets `_job` (the job id) so callers can find the transcript [`flow/job.rs:447`](../../crates/dat/src/flow/job.rs#L447).

### docker args and mounts per role

```mermaid
flowchart TD
  A["base_args (hardening, proxy env, token var)"] --> B["root labels from job_dir"]
  B --> C["/job ro"]
  C --> M{"workspace.mode"}
  M -->|"rw"| RW["/work rw + readonly sub-paths ro"]
  M -->|"ro"| RO["/work ro + writable sub-paths rw"]
  M -->|"none"| NO["no /work, no refs, no git dir"]
  RW --> G["common git dir ro at its host path"]
  RO --> G
  G --> RF["/refs/REPO ro for each profile repo"]
  RF --> BS{"box socket?"}
  NO --> BS
  BS -->|"yes"| BSY["/run/dat ro + Bash timeouts or DAT_BOX_CAP"]
  BS -->|"no"| SA
  BSY --> SA{"subagents?"}
  SA -->|"yes"| SAY["CLAUDE_CODE_SUBAGENT_MODEL env, Agent tool, dat-lead / dat-helper agents"]
  SA -->|"no"| CX
  SAY --> CX{"is_codex(model)?"}
  CX -->|"yes"| CXY["sh -c CODEX_START codex exec --json --output-schema /job/schema.json"]
  CX -->|"no"| CL["claude -p TASK --model --json-schema --tools --max-turns N+1 --append-system-prompt"]
  CL --> MC{"mcp?"}
  MC -->|"yes"| MCY["--mcp-config BASE/SERVER --strict-mcp-config (BASE dat-mcp:8080 or the worker forwarder)"]
```

[`runner/command.rs:75`](../../crates/dat/src/runner/command.rs#L75). Claude flags: `--output-format stream-json --verbose`, `--permission-mode bypassPermissions`, `--no-session-persistence`, `--setting-sources user`. `--max-turns` is `max_turns + 1` because returning the structured output is itself a tool turn. With subagents, the lead agent's tool list must include `StructuredOutput`, else it ends with prose. The refs note is appended to the role prompt only when refs are mounted.

### Token and subscription injection

```mermaid
flowchart LR
  ENV[".env CLAUDE_TOKEN_ID / CODEX_TOKEN_ID"] --> ST["Credential::stored picks variable"]
  ST --> TK["Credential::token (ChatGPT login refreshed to JSON)"]
  TK --> CH["check_token_var: one of TOKEN_VARS"]
  CH --> DP["docker process env VAR=value"]
  DP --> AR["docker run -e VAR (name only)"]
  AR --> CT["container env"]
  CT -->|"Codex ChatGPT"| AJ["CODEX_START writes HOME/.codex/auth.json and unsets var"]
  CT --> RD["stream lines: redact(value)"]
```

[`config.rs:270`](../../crates/dat/src/config.rs#L270), [`runner/redact.rs:5`](../../crates/dat/src/runner/redact.rs#L5), [`runner/mod.rs:82`](../../crates/dat/src/runner/mod.rs#L82), [`runner/redact.rs:13`](../../crates/dat/src/runner/redact.rs#L13). The allowlist is limited to `TOKEN_VARS` because the variable is set on the host's `docker` process, where names like `LD_PRELOAD` or `DOCKER_HOST` would be code execution. Pool selection and credential state are in [01-orchestrator.md](01-orchestrator.md).

### Egress allowlist and proxy CONNECT decision

```mermaid
flowchart TD
  W["runner: egress(agent.egress, model)"] --> F["write data/proxy/allow/KEY"]
  F --> RQ["client request to dat-proxy:3128"]
  RQ --> H{"head within 30 s?"}
  H -->|"no"| X0["close"]
  H -->|"yes"| P{"CONNECT / GET / HEAD parse ok?"}
  P -->|"no"| X1["405"]
  P -->|"yes"| K{"Basic auth key?"}
  K -->|"no, round 3 or less"| X2["407 keep-alive, read again"]
  K -->|"no, after 3 rounds"| X3["407 close"]
  K -->|"yes"| PT{"port 443 CONNECT or 80 plain?"}
  PT -->|"no"| X4["403"]
  PT -->|"yes"| AL{"allowlist file for key lists host?"}
  AL -->|"no"| X4
  AL -->|"yes, CONNECT"| T["200, tunnel bytes both ways"]
  AL -->|"yes, GET/HEAD"| G["send rewritten head, copy response back"]
```

[`runner/command.rs:194`](../../crates/dat/src/runner/command.rs#L194) swaps `api.anthropic.com` for the model's API hosts when any API host is listed (an empty list stays empty). Proxy decision [`main.rs:148`](../../crates/proxy/src/main.rs#L148). MCP traffic bypasses the proxy via `NO_PROXY=<endpoint host>` (`dat-mcp`, or `dat-mcp-fwd-<root id>` on a worker) [`runner/command.rs:138`](../../crates/dat/src/runner/command.rs#L138). `ContainerCleanup` deletes the file when the job ends or is cancelled.

### Network and proxy setup (ensure_network)

```mermaid
flowchart TD
  L["lock data/.network.lock"] --> N{"dat-agents exists?"}
  N -->|"no"| NC["require Docker 28+, create --internal isolated gateway"]
  N -->|"yes, isolated"| PX
  N -->|"yes, not isolated"| O{"other containers on it?"}
  O -->|"yes"| WARN["warn, keep"]
  O -->|"no"| RC["disconnect proxy, rm, recreate"]
  NC --> PX
  RC --> PX
  WARN --> PX
  PX["inspect dat-proxy state and /allow mount"] --> PA{"proxy_action"}
  PA -->|"Refuse"| ERR["error: another root owns dat-proxy"]
  PA -->|"Create"| CR["rm -f, run dat/proxy, connect dat-agents and box networks"]
  PA -->|"Keep"| DNS
  CR --> DNS["getent hosts api.anthropic.com within 15 s"]
  DNS -->|"fails"| RS["docker restart dat-proxy"]
```

[`runner/network.rs:191`](../../crates/dat/src/runner/network.rs#L191). Called before every local job by `run_agent` [`executor/local.rs:115`](../../crates/dat/src/executor/local.rs#L115), which also heals proxy DNS after a laptop network change. Recreation is decided from static config (`running` and `ip_forward=0`), never from a failing exec.

### Box freeze, start and timeouts/kill

```mermaid
sequenceDiagram
  participant R as runner
  participant D as Docker
  participant B as dat-box-KEY
  R->>D: image inspect (pull if missing, 15 min)
  R->>D: inspect box state
  R->>D: pause box (arm BoxFreeze first)
  R->>R: check_workspace, create bind sources
  R->>D: rm -f dat-ID
  R->>D: docker run (Starting guard)
  R->>D: inspect until running, 30 s limit
  alt not started
    R->>D: rm -f, wait run process, rm -f again
    R->>D: unpause box
    R->>R: error
  else started
    R->>D: unpause box
    R->>R: read stream until EOF or timeout_secs
    opt timeout
      R->>D: docker kill dat-ID
    end
  end
  R->>D: ContainerCleanup rm -f on drop
```

The freeze only happens when the worktree name is a valid stack key, i.e. the run has a box. Limits from `FREEZE` [`runner/freeze.rs:16`](../../crates/dat/src/runner/freeze.rs#L16); read timeout [`runner/stream.rs:16`](../../crates/dat/src/runner/stream.rs#L16) (`timeout_secs`, default 1200, single-agent 2400, box shell 2700 minimum). A timed-out job gets `timed_out = true, is_error = true` and no `ErrorKind` set by the timeout itself. `thaw_stranded` [`runner/freeze.rs:44`](../../crates/dat/src/runner/freeze.rs#L44) repairs boxes left paused by a crashed dat.

### Stream parsing and usage accounting

```mermaid
flowchart TD
  L["stdout line"] --> RD["redact token"] --> TR["append stream.jsonl"] --> PL["parse_line"]
  PL --> CX{"Codex event type?"}
  CX -->|"item.completed agent_message"| RES
  CX -->|"turn.completed"| US["Usage tokens"]
  CX -->|"turn.failed"| AE
  CX -->|"no"| CL{"Claude type"}
  CL -->|"rate_limit_event"| RL["RateLimit"]
  CL -->|"assistant api error"| AE["ApiError, classify"]
  CL -->|"result"| RES["Result: is_error, subtype, cost, structured_output, modelUsage"]
  RL --> CB["on_line callback: pool::apply updates credential state"]
  AE --> CB
  RES --> OUT["Outcome fields"]
  US --> OUT
  AE --> OUT
```

[`runner/stream.rs:80`](../../crates/dat/src/runner/stream.rs#L80), [`stream.rs:122`](../../crates/core/src/stream.rs#L122), [`pool.rs:66`](../../crates/dat/src/pool.rs#L66). Claude's `Result` overrides a preceding `ApiError`; Codex ends on `turn.failed`. `subtype == "error_max_turns"` sets `max_turns`. For Codex the runner converts the output with `from_strict`, sets `models = {model: tokens + cost_usd 0}` [`runner/launch.rs:140`](../../crates/dat/src/runner/launch.rs#L140). `is_error` without a kind becomes `ErrorKind::Other`. `classify` order: CLI kind `rate_limit`/`authentication_failed`, then 429/"usage limit", 401/"not logged in", server error kinds, 5xx and network strings.

### Output check, retry and repair

```mermaid
flowchart TD
  O["Outcome"] --> Q{"error Quota or Auth?"}
  Q -->|"yes"| RQ["reset worktree to checkpoint, drop sticky, next credential"]
  Q -->|"no"| T{"Transient and retries left (3)?"}
  T -->|"yes"| RT["reset, sleep 30/60/90 s, retry"]
  T -->|"no"| B{"output.status == blocked?"}
  B -->|"yes"| BL["bail: role blocked"]
  B -->|"no"| OK{"structured output and not error?"}
  OK -->|"yes"| CM["commit wip(role) if writes, set sticky, return output"]
  OK -->|"no"| FN{"no output but prose text, not finalize?"}
  FN -->|"yes"| FZ["checkpoint, finalize job: tools Read only, mode none, max_turns 2"]
  FN -->|"no"| MT{"max_turns?"}
  MT -->|"yes"| OT["checkpoint, OutOfTurns"]
  MT -->|"no"| FL["bail: role failed"]
```

[`flow/job.rs:424`](../../crates/dat/src/flow/job.rs#L424) onward; finalize setup [`flow/job.rs:144`](../../crates/dat/src/flow/job.rs#L144). There is no host-side schema validation: the CLI enforces `--json-schema` and returns `structured_output`; a run that ends in prose is repaired by the finalize call. The attempt loop runs at most `creds + 3` times, then `NoQuota`. Details of checkpoints and read-only path restore are in [01-orchestrator.md](01-orchestrator.md).

### Package resolution: which prompt, schema and model a role gets

```mermaid
flowchart TD
  C["ctx.package Selection?"] -->|"none"| AY["agents.yaml role entry"]
  C -->|"yes"| SP["Selection::package: reload, version must match"]
  SP --> EN{"engine"}
  EN -->|"team"| AY
  EN -->|"single_agent"| PA["Package::agent(role, subagents)"]
  AY --> MO
  PA --> MO["model_override (dat serve --model) wins"]
  MO --> EX["expand {src} {tests} from repo layout"]
  EX --> MCP["append repo mcp entries"]
  MCP --> LP["load_prompt: prompt + sibling _common.md + MCP note"]
  LP --> SN["append box stack note"]
```

[`flow/job.rs:121`](../../crates/dat/src/flow/job.rs#L121), [`packages.rs:150`](../../crates/dat/src/packages.rs#L150), [`config.rs:193`](../../crates/dat/src/config.rs#L193), [`profile/repo.rs:304`](../../crates/dat/src/profile/repo.rs#L304), [`runner/mod.rs:145`](../../crates/dat/src/runner/mod.rs#L145). `_common.md` is taken from the prompt's directory, so team roles get `prompts/_common.md` and package stages get `packages/<id>/_common.md`. The schema is always from `schemas/`.

### Image build and install

```mermaid
flowchart LR
  U["scripts/update.sh"] -->|"changed or missing"| AB["docker build -t dat/agent-base images/agent-base"]
  U --> AP["docker build -t dat/agent-playwright"]
  U --> PX["docker build -f images/proxy/Dockerfile -t dat/proxy ."]
  DOC["Settings doctor (settings/)"] -->|"suggests fix command"| AB
  DOC -->|"no Cargo.toml: prebuilt.Dockerfile"| PX
  RUN["runner ensure_image"] -->|"pull if missing"| REG["registry"]
  PKG["deb/rpm"] --> IR["install::installed_root syncs bundle to ~/.local/share"]
```

[`update.sh:33`](../../scripts/update.sh#L33), [`settings/doctor.rs:107`](../../crates/dat/src/settings/doctor.rs#L107), [`runner/freeze.rs:100`](../../crates/dat/src/runner/freeze.rs#L100), [`install.rs:9`](../../crates/core/src/install.rs#L9). dat does not build agent images itself; a missing image fails the doctor check with the build command. `ensure_image` only runs for box runs (before freezing); otherwise `docker run` pulls implicitly. Worker image builds are in [04-workers.md](04-workers.md).

## Roles

Team engine roles come from `config/agents.yaml` (defaults: `dat/agent-base`, egress `api.anthropic.com`, 1200 s, 60 turns, tools Read/Grep/Glob, workspace ro).

| role | model | prompt | schema | key output fields | workspace / extra | called from |
|---|---|---|---|---|---|---|
| refiner | opus | `prompts/refiner.md` | `refiner.json` | `ready`, `repo`, `peers[]` (`{repo, ref?}`), `acceptance_criteria`, `questions`, `fields`, `existing_pr` | ro (no worktree yet) | `triage` [`flow/triage.rs:23`](../../crates/dat/src/flow/triage.rs#L23) |
| scout | opus, 30 turns | `prompts/scout.md` | `scout.json` | `files[]`, `reuse`, `commands`, `risks` | ro | `planning` [`flow/planning.rs:98`](../../crates/dat/src/flow/planning.rs#L98) |
| manager | opus | `prompts/manager.md` | `manager.json` | `approach`, `size`, `chunks[]` (each may name its `repo`), `merge_order`, `merge_reason`, `risks`; input has `done_chunks` on a replan and `repos` in a peered run | ro | `planning` [`flow/planning.rs:89`](../../crates/dat/src/flow/planning.rs#L89) |
| manager_tiebreak | opus, 20 turns | `prompts/manager_tiebreak.md` | `manager_tiebreak.json` | `decision` (author/reviewer), `instruction` | ro | `implement` [`flow/review_loop.rs:70`](../../crates/dat/src/flow/review_loop.rs#L70), `review_loop` [`flow/review_loop.rs:159`](../../crates/dat/src/flow/review_loop.rs#L159) |
| test_author | opus | `prompts/test_author.md` | `test_author.json` | `tests_written`, `responses[]` | rw, `{src}` ro; +npm, +packagist; also gets `fix_by: test_author` findings and implementer disputes of gate failures ([`flow/review_loop.rs:104`](../../crates/dat/src/flow/review_loop.rs#L104), [`flow/review_loop.rs:148`](../../crates/dat/src/flow/review_loop.rs#L148)) | `chunks` [`flow/chunks.rs:302`](../../crates/dat/src/flow/chunks.rs#L302), [`flow/review_loop.rs:75`](../../crates/dat/src/flow/review_loop.rs#L75) |
| test_reviewer | opus | `prompts/test_reviewer.md` | `test_reviewer.json` | `verdict`, `findings[]`, `withdrawn` | ro | `review_loop` via [`flow/chunks.rs:341`](../../crates/dat/src/flow/chunks.rs#L341) |
| implementer | opus | `prompts/implementer.md` | `implementer.json` | status `dispute`, `files_changed`, `responses[]`, `dispute` | rw, `{tests}` ro; +npm, +packagist | `implement` [`flow/review_loop.rs:63`](../../crates/dat/src/flow/review_loop.rs#L63), [`flow/review_loop.rs:100`](../../crates/dat/src/flow/review_loop.rs#L100) |
| chunk_reviewer | opus | `prompts/chunk_reviewer.md` | `chunk_reviewer.json` | `verdict`, `findings[]` (a finding may set `fix_by: test_author`), `withdrawn` | ro | `review_loop` via [`flow/chunks.rs:354`](../../crates/dat/src/flow/chunks.rs#L354) |
| code_reviewer | opus | `prompts/code_reviewer.md` | `code_reviewer.json` | `findings[]` (severity, file, line, claim, evidence, suggestion) | ro | `self_review` [`review/self_review.rs:67`](../../crates/dat/src/review/self_review.rs#L67), `review_loop_rounds` [`review/rounds.rs:6`](../../crates/dat/src/review/rounds.rs#L6) |
| gap_hunter | opus | `prompts/gap_hunter.md` | `code_reviewer.json` (override) | as code_reviewer | ro | `review_loop_rounds` rounds 1+ [`review/rounds.rs:45`](../../crates/dat/src/review/rounds.rs#L45) |
| verifier | opus, 20 turns | `prompts/verifier.md` | `verifier.json` | `real`, `relevant`, `duplicate_of`, `severity`, `file`, `line`, `comment`, `reason` | ro | `self_review` [`review/self_review.rs:113`](../../crates/dat/src/review/self_review.rs#L113), `verify_round` [`review/rounds.rs:221`](../../crates/dat/src/review/rounds.rs#L221) |
| pr_writer | haiku, 15 turns | `prompts/pr_writer.md` | `pr_writer.json` | `title`, `summary`, `changes`, `testing`, `sections`; input has `done_chunks` (single-repo runs) | ro | `pr_draft` [`flow/pr.rs:65`](../../crates/dat/src/flow/pr.rs#L65) |
| log_checker | opus | `prompts/log_checker.md` | `log_checker.json` | `status` (ok/findings/monitoring_gap), `findings[]` (no payload envelope) | none, tools Read, MCP `loki:*`, prefetch `log_snapshot` | no production caller (tests and `scripts/mcp-e2e.sh` only) |
| qa, pentester, uat, curator | see yaml | none on disk | none on disk | — | configured only | not called |

Single-agent engine roles (`packages/<id>`):

| role | prompt | schema | called from |
|---|---|---|---|
| refiner | `triage.md` | `refiner.json` | `triage` [`flow/triage.rs:23`](../../crates/dat/src/flow/triage.rs#L23) (same call, package wins) |
| lead | `work.md` | `pr_writer.json` | `light_work` [`flow/step.rs:303`](../../crates/dat/src/flow/step.rs#L303) |
| code_reviewer | `review.md` | `code_reviewer.json` | `light_review` [`review/rounds.rs:143`](../../crates/dat/src/review/rounds.rs#L143) |
| codex_reviewer | `review.md` (package `codex_model`) | `code_reviewer.json` | `light_review` [`review/rounds.rs:143`](../../crates/dat/src/review/rounds.rs#L143), skipped without a Codex credential |

`dat run ROLE --input FILE` ([`main.rs:795`](../../crates/dat/src/main.rs#L795)) runs a single role from `agents.yaml` for testing.

## Data

| path | written by | content |
|---|---|---|
| `data/jobs/<id>/input.json` | `runner::job_dir` | pretty JSON input, mounted at `/job` ro |
| `data/jobs/<id>/schema.json` | `run_with_docker` (Codex only) | strict schema |
| `data/jobs/<id>/stream.jsonl` | `runner::read` | redacted raw stream, appended across credential retries |
| `data/proxy/allow/<key>` | `run_with_docker`, `probe` | allowed hosts; deleted on job end |
| `data/mcp/grants/<key>.json` | MCP grant (07) | deleted by `ContainerCleanup` (local jobs; a worker job's grant lives on the laptop and is revoked there) |
| `data/root-id` | `root_id` | random root id for container labels |
| `data/.network.lock` | `ensure_network` | flock file |
| `data/jobs/<id>.box/box.sock` | executor `open_shell` (`box_socket_dir`) | box shell socket, its dir mounted at `/run/dat` (03) |

DB: the runner writes nothing. `flow/` writes `events` rows `job_started` (`role`, `credential`) and `job_finished` (`role`, `credential`, `error`, `timed_out`, `cost_usd`, `tokens`, `models`, `output`, `op`) and saves credential state from the signals (`credentials` table). Reviewers' transcripts are read back by `review/` (`files_read`, [`review/findings.rs:76`](../../crates/dat/src/review/findings.rs#L76)) from `stream.jsonl`.

## Limits and failure modes

- Docker older than 28: `dat-agents` cannot be created with isolated gateways; jobs fail with a clear message.
- A non-isolated legacy `dat-agents` with other containers attached stays in place with a warning until it is free.
- A `dat-proxy` mounting another root's allowlist dir is refused, not replaced: every job on that root fails until the dirs are shared or the proxy removed.
- Proxy DNS goes stale after a network change; healed by the per-job `getent` probe and restart.
- Plain HTTP only GET/HEAD on port 80; HTTPS only CONNECT on 443. Anything else (SSH, git over other ports, POST over HTTP) is denied.
- Agent container start must finish within 30 s while a box is frozen, else the job fails.
- Read timeout kills the container; work in an `rw` worktree is checkpointed or reset by the orchestrator.
- Codex models cannot use helper subagents or MCP (`run_with_docker` errors).
- `max_turns` hit: checkpoint and `OutOfTurns` error.
- Credential errors: `Quota`/`Auth` retry on the next credential; `Transient` up to 3 times with 30/60/90 s waits.
- Workspace sub-path that is a symlink, absolute, contains `..`, `:` or `,`: job refused.
- Package version changed under a running selection: resume refused until the version is restored.
- Resource caps per container: 4 GiB memory, 2 CPUs, 512 pids, 1 GiB `/tmp`.
- Only one dat root per Docker host owns `dat-proxy`.

## Tests

- [`runner/tests/mod.rs:1`](../../crates/dat/src/runner/tests/mod.rs#L1) — `docker_args` mount rules (rw/ro/none, refs, git dir pin, box socket), Codex args, strict schema round trip, helper agents, prompt + `_common.md`, workspace path checks, token redaction, proxy args and ownership, network isolation, box freeze ordering with a fake docker script, stranded thaw, root id, MCP key not in argv.
- MCP wiring: worker forwarder URL and `NO_PROXY` ([`runner/tests/command.rs:370`](../../crates/dat/src/runner/tests/command.rs#L370)), a worker job's MCP key kept out of transcript and result ([`runner/tests/launch.rs:153`](../../crates/dat/src/runner/tests/launch.rs#L153)), an `agents.yaml` prompt with a live-call instruction keeps `_common.md` and the MCP note ([`runner/tests/command.rs:258`](../../crates/dat/src/runner/tests/command.rs#L258)).
- [`packages.rs:175`](../../crates/dat/src/packages.rs#L175) — scaffold, selection validation, version pinning, run contexts keep their package.
- [`main.rs:187`](../../crates/proxy/src/main.rs#L187) — parsing, plain HTTP rewrite, ports, allowlist matching, idle drop, 407 retry on one socket, key path tricks.
- [`install.rs:50`](../../crates/core/src/install.rs#L50) — bundle sync keeps user files.
- [`pool.rs:166`](../../crates/dat/src/pool.rs#L166) — signal application to credential state.
- `crates/dat/src/flow/tests/` around `app.agent("W-1", ...)` — retry, finalize, resume with scripted agents.

Run:

```sh
cargo test -p dat runner::
cargo test -p dat packages::
cargo test -p dat-proxy
cargo test -p dat-core
```

End-to-end on the local sandbox: the `dat-sandbox-e2e` skill (profile `e2e`, Haiku).

## Doc drift

- `docs/ARCHITECTURE.md` §4.1 lists mounts `kb/` at `/kb` and the profile at `/profile`; code mounts only `/job`, `/work`, the worktree's common git dir, `/refs/<repo>`, `/peers/<repo>` and `/run/dat`.
- §4.1 uses `timeout: 20m`; the real key is `timeout_secs` (default 1200). Its `defaults.image` comment says "php, common toolchains"; `dat/agent-base` has node, git, ripgrep, procps, claude and codex only.
- §4.2 says invalid output gets "one retry with the validation error". The code does not validate on the host. A run that ends in prose gets one tool-less finalize call instead.
- §4.2 shows an input envelope (`job_id`, `role`, `task`, `context`) and severities `minor` and `{finding_id, real, relevant, reason}` for the verifier. The real inputs are flat, role-specific objects, severities are `blocker`/`major`/`nit`, and the verifier payload also has `duplicate_of`, `severity`, `file`, `line` and `comment`.
- The §4 table lists `qa`, `pentester`, `uat` and `curator` as working agents, with egress for `uat` and the pentester. They are configured in `agents.yaml` but have no prompt or schema file and nothing calls them. The `pr_writer` schema is `{title, summary, changes, testing, sections}`, not `{title, body}`.
