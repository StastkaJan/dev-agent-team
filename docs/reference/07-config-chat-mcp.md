# Configuration, profiles, settings, credentials, chat and MCP

How dat reads its configuration and secrets, how Settings writes them back, how Chat
talks to model providers, and how agents reach MCP servers through the `dat-mcp` gateway.

## High level

All configuration lives in one bundle root (`--root`, `DAT_ROOT`, the current
directory, or the checkout the binary was built in; see `Cli` in
`crates/dat/src/main.rs`). Team conventions sit in `profiles/<name>/` (in Git). Personal
changes sit in `config/local/<name>/` (gitignored) and are deep-merged on top, so a
shared profile stays clean. Every secret sits in one gitignored `.env` file. Runtime
state and generated files sit in `data/`.

The CLI (`dat`) is the only reader and writer. `dat serve`, one-off commands and the
desktop app all go through it: the app spawns `dat settings`, `dat chat`, `dat mcp ...`
with JSON on stdin (`crates/api/src/cli.rs`, documented in
[06-desktop-app.md](06-desktop-app.md)). Secrets enter through stdin and
are never returned to the UI.

Chat sends one message per request either to an OpenAI-compatible HTTP API (OpenAI,
Gemini, Mistral, ...) or, for Claude and Codex subscriptions, to a throwaway hardened
agent container running `claude -p` or `codex exec`. MCP servers (Loki, Jira, ...) are
reached only through the `dat-mcp` container, which alone holds their credentials and
enforces per-job grants, argument limits, result caps, redaction and audit.

```mermaid
flowchart LR
  subgraph Sources["config sources"]
    ENV[".env (secrets, 0600)"]
    PROF["profiles/NAME (team, Git)"]
    LOCAL["config/local/NAME (personal overlay)"]
    CFG["config/agents.yaml, active_profile, credentials.yaml"]
    DATA["data/ (state.db, repos, mcp, worktrees)"]
  end
  subgraph Consumers
    SERVE["dat serve"]
    CLI["dat CLI commands"]
    APP["desktop app via dat CLI"]
  end
  subgraph External
    CLAUDE["Claude API (subscriptions)"]
    OAI["OpenAI-compatible LLM APIs"]
    MCPUP["MCP upstream servers"]
    OAUTH["OAuth authorization servers"]
    GIT["GitHub, GitLab, Bitbucket, Jira"]
  end
  ENV --> CLI
  PROF --> CLI
  LOCAL --> CLI
  CFG --> CLI
  DATA --> CLI
  APP --> CLI
  SERVE --> CLI
  CLI --> CLAUDE
  CLI --> OAI
  CLI --> GW["dat-mcp gateway container"]
  GW --> MCPUP
  GW --> OAUTH
  CLI --> GIT
```

## Concepts

| Term | Meaning in code |
|---|---|
| Bundle root | Folder with `profiles/default/profile.yaml`; holds `.env`, `config/`, `profiles/`, `prompts/`, `schemas/`, `data/`. |
| Profile | `profiles/<name>/` with `profile.yaml`, optional `repos.yaml`, `mcp.yaml`, `templates/`. Loaded as `profile::Profile`. |
| Active profile | `DAT_PROFILE` env var, else `config/active_profile`, else `default` (`profile::active_name`). |
| Overlay (local layer) | `config/local/<name>/{profile,repos,mcp}.yaml`; only the difference from the team file. Merged by `profile::merge`. |
| Repo entry | One key of `repos.yaml`, deserialized as `profile::Repo` (vcs, project, base, commands, stack, mcp, ...). |
| Checkout (source) | Git repository worktrees are created from: `source:`, else `vcs_defaults.source_dir/<repo>`, else a managed bare clone in `data/repos/`. |
| Credential | A model login: `CLAUDE_TOKEN_<ID>` or `CODEX_TOKEN_<ID>` in `.env` (`config::Credential`). |
| Provider token | `GITHUB_TOKEN` / `GITLAB_TOKEN` in `.env`, else the `gh` / `glab` CLI login (`config::provider_token`). |
| Secret | Any `.env` key Settings may write: `SECRET_KEYS`, chat provider keys, `CLAUDE_TOKEN_*`, `CODEX_TOKEN_*`, `MCP_*`. |
| Chat provider | Subscription (`claude`, `codex`; run in a container) or OpenAI-compatible API (`chat::PROVIDERS`). |
| MCP server | Entry in `mcp.yaml` `servers:` (`dat_core::mcp::ServerCfg`): URL, auth, tools listed for use. |
| Tool listing | `servers.<s>.tools.<t>`: only listed tools can ever be granted. Options: `read_only`, `write`, `deny_args`, `limits`. |
| Exposable | A listed tool the upstream marks `readOnlyHint: true`, or that mcp.yaml marks `read_only` or `write`. |
| Grant | `data/mcp/grants/<key>.json` (`dat_core::mcp::Grant`): job, role, server to tools, `max_calls`, `expires`. The key is the bearer token the agent sends. |
| Limits | Per-tool numeric arg clamps and a time-range window applied to agent calls (`limits::apply`). |
| Cap | Whole-result byte limit (`max_result_bytes`, default 65536) with redaction first (`cap::cap`). |
| Prefetch set | `mcp.yaml` `prefetch.<set>`: fixed tool calls dat runs before a job; results go to `/job/input.json` as `mcp_prefetch`. |
| Host token | `data/mcp/etc/host.token`; bearer for the gateway's host API on `127.0.0.1:8781`. |
| Agent listener | The gateway's agent port 8080: `dat-mcp:8080` on `dat-agents` for local agents, and published on `127.0.0.1:8782` for calls from worker agents (`mcp::AGENT_PORT`). |
| Worker grant | `data/mcp/worker/<id>.json` (`mcp::WorkerGrant`): a worker job's key, tools, budget and per-server deadline, kept on the laptop. Its grant file exists only from the job's start until revoke. The run records only `<id>`. |
| Forwarder | `dat-mcp forward` (`forward.rs`) in container `dat-mcp-fwd-<root id>` on a worker: the endpoint worker agents call. Holds no config, grant or secret. |

## Components

```mermaid
flowchart TB
  subgraph ConfigLayer["config, profile, settings"]
    CONF["config.rs: agents.yaml, .env, credentials, provider tokens"]
    PRO["profile/: layered profile + repos, checkouts"]
    SET["settings/: read, apply actions, save_secret, doctor"]
  end
  subgraph Chat["chat"]
    CH["chat.rs: providers, reply"]
    CHC["compatible: SSE to /chat/completions"]
    CHS["subscription: docker run claude or codex"]
  end
  subgraph McpHost["MCP host side"]
    MCPRS["mcp/: load, validate, add, allow_tools"]
    LIFE["ensure_gateway, reload, health"]
    GR["grant_for, chat_grant, sweep"]
    PF["prefetch, login_start, login_finish"]
    WGR["worker_grant, bind, activate, revoke"]
    CORE["core/src/mcp.rs: shared types, Fwd wire"]
  end
  subgraph WorkerFwd["worker forwarding mode (04-workers.md)"]
    FWD["forward.rs dat-mcp forward on the worker"]
    WD["worker daemon mcp_fwd routes"]
    RL["laptop mcp_relay"]
  end
  subgraph Gateway["mcp-gateway container dat-mcp"]
    AAPI["agent_api :8080 per-server MCP endpoint (127.0.0.1:8782 on the host)"]
    HAPI["host_api :8781 healthz reload tools prefetch oauth"]
    ST["state: gateway.json, secrets.json, upstreams"]
    LIM["limits"]
    CAP["cap + Redactor"]
    AUD["audit JSONL"]
    UP["upstream: rmcp client per server"]
    OA["oauth: login + token file store"]
  end
  SET --> PRO
  SET --> CONF
  SET --> MCPRS
  CH --> CHC
  CH --> CHS
  CHS --> CONF
  CHS --> PRO
  CHS --> LIFE
  CHS --> GR
  MCPRS --> CORE
  LIFE --> HAPI
  PF --> HAPI
  GR -.files.-> AAPI
  WGR -.files.-> AAPI
  FWD -->|"fwd.sock line"| WD
  WD -->|"mcp_call over the worker RPC"| RL
  RL -->|"POST 127.0.0.1:8782/S"| AAPI
  RL --> WGR
  AAPI --> LIM
  AAPI --> UP
  AAPI --> CAP
  AAPI --> AUD
  HAPI --> ST
  HAPI --> OA
  ST --> UP
  UP --> OA
```

## Module reference

### crates/dat/src/config.rs

Responsibility: `config/agents.yaml`, `.env` parsing, the credential list, Codex
ChatGPT login refresh, VCS provider tokens and the Git credential helper.

- `Workspace` [crates/dat/src/config.rs:9](../../crates/dat/src/config.rs#L9): `mode` (`ro`/`rw`/`none`, default `ro`), `readonly`, `writable`.
- `RawAgent` [config.rs:135](../../crates/dat/src/config.rs#L135): all-optional so `defaults:` and per-role entries merge field by field.
- `Agent` [config.rs:151](../../crates/dat/src/config.rs#L151): resolved role. `mcp` is `(server, tool)` pairs, `prefetch`, `mcp_max_calls` are `#[serde(default)]` so older laptops can send agents to workers.
- `load_agents` [config.rs:193](../../crates/dat/src/config.rs#L193): defaults `image=dat/agent-base`, `prompt=prompts/<role>.md`, `output_schema=schemas/<role>.json`, `timeout_secs=1200`, `max_turns=60`, `mcp_max_calls=30`. An `egress` list whose entries all start with `+` extends the default list; otherwise it replaces it. Each `mcp` entry must be `server:tool`.
- `Credential` [config.rs:243](../../crates/dat/src/config.rs#L243): `id`, `kind` (default `subscription`), `max_concurrent` (2), `reserve_for_human`, `enabled` (true), `codex` (set on load, not serialized).
- `Credential::token` [config.rs:270](../../crates/dat/src/config.rs#L270): the one secret for an agent container as `(VAR, value)`. `stored` [config.rs:293](../../crates/dat/src/config.rs#L293) picks the variable: Codex + `codex-chatgpt:` prefix to `CODEX_AUTH_JSON`, Codex otherwise `CODEX_API_KEY`, Claude `sk-ant-api*` to `ANTHROPIC_API_KEY`, else `CLAUDE_CODE_OAUTH_TOKEN`.
- `Credential::token_var` [config.rs:281](../../crates/dat/src/config.rs#L281): same variable without refreshing (safe for checks that may be killed).
- `CLAUDE_PREFIX` / `CODEX_PREFIX` [config.rs:310](../../crates/dat/src/config.rs#L310), `token_id` [config.rs:314](../../crates/dat/src/config.rs#L314), `token_key` [config.rs:439](../../crates/dat/src/config.rs#L439): `CLAUDE_TOKEN_SUB_A` maps to id `sub-a`.
- `codex_id` [config.rs:336](../../crates/dat/src/config.rs#L336): one id must not exist as both Claude and Codex key.
- `chatgpt_auth` [config.rs:342](../../crates/dat/src/config.rs#L342): decodes the base64url auth.json, refreshes when the access token expires within `MIN_TOKEN_SECS` (6 h, [config.rs:327](../../crates/dat/src/config.rs#L327)), writes the new login back with `save_secret`, and blanks `refresh_token` in the container copy. Serialized by an in-process mutex only.
- `refresh_chatgpt` [config.rs:369](../../crates/dat/src/config.rs#L369): `curl` to `https://auth.openai.com/oauth/token`, body on stdin, own process group.
- `chatgpt_usage` [config.rs:395](../../crates/dat/src/config.rs#L395): reads 5 h / weekly windows from `chatgpt.com/backend-api/wham/usage`, headers on stdin.
- `is_codex` [config.rs:430](../../crates/dat/src/config.rs#L430): model starts with `gpt-` or contains `codex`. `api_hosts` [config.rs:435](../../crates/dat/src/config.rs#L435): egress hosts per model.
- `secrets` [config.rs:444](../../crates/dat/src/config.rs#L444) and `parse_env` [config.rs:453](../../crates/dat/src/config.rs#L453): `KEY=VALUE`, `#` comments, surrounding quotes stripped; a missing `.env` is empty.
- `load_credentials` [config.rs:464](../../crates/dat/src/config.rs#L464): `config/credentials.yaml` if present (enabled entries only), else every `CLAUDE_TOKEN_*` / `CODEX_TOKEN_*` key with defaults.
- `provider_token` [config.rs:579](../../crates/dat/src/config.rs#L579): `GITHUB_TOKEN`/`GITLAB_TOKEN`, else `gh auth token --hostname <host>` / `glab config get token --host <host>`.
- `git_auth` [config.rs:596](../../crates/dat/src/config.rs#L596): username `x-access-token` (GitHub), `oauth2` (GitLab), `BITBUCKET_EMAIL` (Bitbucket, token from `.env` only).
- `git_credential` [config.rs:607](../../crates/dat/src/config.rs#L607): `dat git-credential` helper; answers `get` only for `protocol=https` and the configured host.

### crates/dat/src/profile/

Responsibility: profile and repository model, layering, validation, checkout resolution.

- `Tracker` [profile/mod.rs:20](../../crates/dat/src/profile/mod.rs#L20), `VcsDefaults` [profile/mod.rs:40](../../crates/dat/src/profile/mod.rs#L40), `PlanReview` [profile/mod.rs:55](../../crates/dat/src/profile/mod.rs#L55), `Profile` [profile/mod.rs:95](../../crates/dat/src/profile/mod.rs#L95), `Remote` [profile/remote.rs:6](../../crates/dat/src/profile/remote.rs#L6), `RelayCfg` [profile/mod.rs:136](../../crates/dat/src/profile/mod.rs#L136) (Debug redacts `secret`), `PrRules` [profile/mod.rs:148](../../crates/dat/src/profile/mod.rs#L148), `ReviewRules` [profile/mod.rs:158](../../crates/dat/src/profile/mod.rs#L158), `Layout` [profile/repo.rs:4](../../crates/dat/src/profile/repo.rs#L4), `Commands` [profile/repo.rs:49](../../crates/dat/src/profile/repo.rs#L49), `Stack` [profile/boxes.rs:6](../../crates/dat/src/profile/boxes.rs#L6), `Boxes` [profile/boxes.rs:113](../../crates/dat/src/profile/boxes.rs#L113), `Worker` [profile/worker.rs:6](../../crates/dat/src/profile/worker.rs#L6), `Repo` [profile/repo.rs:65](../../crates/dat/src/profile/repo.rs#L65). Field tables are in [Configuration reference](#configuration-reference). Stack and worker semantics: [03-stacks-and-boxes.md](03-stacks-and-boxes.md), [04-workers.md](04-workers.md), relay: [05-remote-and-relay.md](05-remote-and-relay.md).
- `merge` [profile/mod.rs:188](../../crates/dat/src/profile/mod.rs#L188): maps merge recursively, other values replace, `null` deletes the key.
- `diff` [profile/mod.rs:209](../../crates/dat/src/profile/mod.rs#L209): smallest overlay that turns `base` into `want`; removed keys become `null`.
- `overlay_dir` [profile/mod.rs:231](../../crates/dat/src/profile/mod.rs#L231), `layered` [profile/mod.rs:236](../../crates/dat/src/profile/mod.rs#L236): returns `(team, team+overlay)` for one file. Missing files read as empty mappings (`read_yaml` [profile/mod.rs:243](../../crates/dat/src/profile/mod.rs#L243)).
- `active_name` [profile/mod.rs:251](../../crates/dat/src/profile/mod.rs#L251).
- `load` [profile/mod.rs:277](../../crates/dat/src/profile/mod.rs#L277): see [Profile load flow](#profile-load-and-overlay-merge).
- `Repo::check_stack` [profile/repo.rs:150](../../crates/dat/src/profile/repo.rs#L150): exactly one of `compose`/`dockerfile`; `compose` needs `service`; no `setup_host` with a stack; relative `files` and contexts; `cache` and `agent_shell` need `compose`.
- `Repo::remote` [profile/repo.rs:202](../../crates/dat/src/profile/repo.rs#L202): `project`, else `<workspace>/<name>`.
- `Repo::base_branch` [profile/repo.rs:206](../../crates/dat/src/profile/repo.rs#L206): `base`, else the checkout's default branch.
- `Repo::ensure_source` [profile/repo.rs:211](../../crates/dat/src/profile/repo.rs#L211): clones a managed bare repo on first use (see [Checkout resolution](#checkout-resolution)).
- `Repo::managed_source` [profile/repo.rs:285](../../crates/dat/src/profile/repo.rs#L285): `data/repos/<vcs>[/<host>-<port>]/<remote>.git`; the host part only when `api_url` is set.
- `Repo::source_path` [profile/repo.rs:295](../../crates/dat/src/profile/repo.rs#L295) expands `~/`; `expand` [profile/repo.rs:304](../../crates/dat/src/profile/repo.rs#L304) replaces `{src}` / `{tests}`; `has_uat` [profile/repo.rs:341](../../crates/dat/src/profile/repo.rs#L341): `uat` not null and not `none`.
- `Profile::template` [profile/mod.rs:358](../../crates/dat/src/profile/mod.rs#L358): `profiles/<p>/templates/<name>`, else `profiles/default/templates/<name>`. `render` [profile/mod.rs:370](../../crates/dat/src/profile/mod.rs#L370): `{{name}}` substitution.
- `check_from_file` [profile/boxes.rs:73](../../crates/dat/src/profile/boxes.rs#L73): `files: {from}` must be a regular file with mode 0600 or 0400.
- `parse_bytes` [profile/boxes.rs:134](../../crates/dat/src/profile/boxes.rs#L134): `512m`, `1.5g`, bytes.
- `home_dirs` [profile/remote.rs:54](../../crates/dat/src/profile/remote.rs#L54): `HOME` plus the passwd home when they differ.

### crates/dat/src/settings/

Responsibility: what the Settings tab reads and writes, secret storage, package install,
config revision hash, and `dat doctor`.

- `SECRET_KEYS` [settings/mod.rs:9](../../crates/dat/src/settings/mod.rs#L9): `GITHUB_TOKEN`, `GITLAB_TOKEN`, `BITBUCKET_EMAIL`, `BITBUCKET_TOKEN`, `JIRA_EMAIL`, `JIRA_TOKEN`. `chat_keys` [settings/mod.rs:27](../../crates/dat/src/settings/mod.rs#L27) adds each `chat::PROVIDERS` key.
- `identifier` [settings/mod.rs:31](../../crates/dat/src/settings/mod.rs#L31): `[A-Za-z0-9_-]+`, used for profile and repo names.
- `atomic_write` [settings/mod.rs:37](../../crates/dat/src/settings/mod.rs#L37): temp file in the same dir, fsync, rename; `private` forces 0600, else keeps the old mode (default 0644).
- `settings_lock` [settings/workers.rs:150](../../crates/dat/src/settings/workers.rs#L150): `flock` on `data/settings.lock`, shared by the app, the CLI and `flow/`.
- `read` [settings/mod.rs:80](../../crates/dat/src/settings/mod.rs#L80): JSON for the Settings tab: profile list, tracker, `review_auto`, repos, `overrides` (`has_overrides` [settings/workers.rs:134](../../crates/dat/src/settings/workers.rs#L134)), secrets as `{key, configured}` only, installed packages.
- `apply` [settings/apply.rs:52](../../crates/dat/src/settings/apply.rs#L52): actions `save`, `profile`, `doctor`, `reset`, `overlay`, `secret`, `install`, `remove`, `skill`, `workers`, `workers-save`. See [Settings flows](#settings-read-save-and-secret-storage).
- `validate_api` [settings/apply.rs:38](../../crates/dat/src/settings/apply.rs#L38): HTTPS, host, no userinfo, query or fragment.
- `save_secret` [settings/secret.rs:3](../../crates/dat/src/settings/secret.rs#L3): allowed key set, value trimmed and unquoted, single line without quotes; empty value deletes the key; `.env` rewritten 0600; keeps `config/credentials.yaml` in sync for credential keys.
- `install` / `install_checkout` [settings/install.rs:3](../../crates/dat/src/settings/install.rs#L3), [settings/install.rs:45](../../crates/dat/src/settings/install.rs#L45): shallow `--no-checkout` clone with hooks off and `protocol.file.allow=never`, then copies only `package.json`, `_common.md`, `triage.md`, `work.md`, `review.md` (regular blobs up to 1 MB), validates in staging, records `source.json`. Engine must be `single_agent`; ids are never overwritten. Package format: [02-agent-runtime.md](02-agent-runtime.md).
- `workers_read` / `workers_save` [settings/workers.rs:158](../../crates/dat/src/settings/workers.rs#L158), [settings/workers.rs:262](../../crates/dat/src/settings/workers.rs#L262), `splice_workers` [settings/workers.rs:174](../../crates/dat/src/settings/workers.rs#L174), `verify_splice` [settings/workers.rs:214](../../crates/dat/src/settings/workers.rs#L214): rewrite only the `workers:` block of the local `profile.yaml`, guarded by a revision digest. Details in [04-workers.md](04-workers.md).
- `revision` [settings/mod.rs:200](../../crates/dat/src/settings/mod.rs#L200): hash of `config/active_profile`, `config/agents.yaml`, `config/credentials.yaml`, `.env`, the default, team and local `profile.yaml` and `repos.yaml`. `flow/` reloads when it changes.
- `doctor` [settings/doctor.rs:77](../../crates/dat/src/settings/doctor.rs#L77), `doctor_workers` [settings/doctor.rs:33](../../crates/dat/src/settings/doctor.rs#L33), helpers `tmux_row` [settings/doctor.rs:50](../../crates/dat/src/settings/doctor.rs#L50), `mcp_doctor_scope` [settings/doctor.rs:67](../../crates/dat/src/settings/doctor.rs#L67), `agent_shell_rows` [settings/doctor.rs:5](../../crates/dat/src/settings/doctor.rs#L5), `box_memory_check` [settings/doctor.rs:21](../../crates/dat/src/settings/doctor.rs#L21), `prepare_subnets` [settings/subnets.rs:3](../../crates/dat/src/settings/subnets.rs#L3), `cidr_overlap` [settings/subnets.rs:25](../../crates/dat/src/settings/subnets.rs#L25).

### crates/dat/src/chat.rs

Responsibility: list chat providers and stream one reply.

- `PROVIDERS` [chat.rs:17](../../crates/dat/src/chat.rs#L17): `(id, name, base URL, .env key)` for openai, gemini, mistral, groq, xai, deepseek, openrouter, ollama (`http://localhost:11434/v1`, no key).
- `SUBSCRIPTIONS` [chat.rs:192](../../crates/dat/src/chat.rs#L192): `claude` (models `opus`, `sonnet`, `haiku`) and `codex` (suggested `gpt-*` models); any model id can be typed.
- `Request` [chat.rs:29](../../crates/dat/src/chat.rs#L29): `provider`, `model`, `system`, `thinking` (`off|low|medium|high`), `mcp` (server names, Claude only), `messages`, `credential` (optional subscription id), `skills_off` (skill ids left out).
- `providers` [chat.rs:61](../../crates/dat/src/chat.rs#L61): subscriptions with their credentials (from `agent_term::list`), then each API provider; a provider with a key (or keyless) gets `GET <base>/models` with a 5 s timeout.
- `reply` [chat.rs:92](../../crates/dat/src/chat.rs#L92): last message must be `user`; dispatches to `subscription` or `compatible`.
- `compatible` [chat.rs:102](../../crates/dat/src/chat.rs#L102): `POST <base>/chat/completions` with `stream: true`, `reasoning_effort` for `low|medium|high`, bearer from `.env`; parses `data:` lines, emitting `thinking` for `reasoning_content`/`reasoning` and `text` for `content`. 600 s client timeout.
- `checkout_all` [chat.rs:149](../../crates/dat/src/chat.rs#L149): base-branch worktrees of every profile repo in `data/worktrees/chat/<repo>` (`CHAT_WORK` [chat.rs:143](../../crates/dat/src/chat.rs#L143)), created with `git::prepare`, refreshed with `git::restart` when the `.git` file's mtime is older than 600 s. Failures skip the repo.
- `transcript` [chat.rs:182](../../crates/dat/src/chat.rs#L182): single message as is, else `<user>`/`<assistant>` tagged history.
- `next` [chat.rs:201](../../crates/dat/src/chat.rs#L201): a chosen subscription once (must match Claude vs Codex), else `agent_term::automatic` over the untried ones (reserved-for-human first).
- `docker_args` [chat.rs:217](../../crates/dat/src/chat.rs#L217): starts from `runner::base_args` (read-only, cap-drop, `dat-agents` network, proxy), mounts `/work` (chat worktrees), `/refs/<repo>`, `/config/profiles` and `/config/local`, and on Claude each skill at `/tmp/.claude/skills/<id>` (`:` becomes `-`; `$HOME` is `/tmp`) with the `Skill` tool added, all `:ro`.
- `skills` [chat.rs:290](../../crates/dat/src/chat.rs#L290): `skills/<name>/SKILL.md` (id `<name>`, source `dat`) and each chat checkout's `.claude/skills/<name>` (id `<repo>:<name>`). Skips entries that resolve outside their checkout, lack `SKILL.md` or have names outside `[A-Za-z0-9_.-]`; reads `description:` from the frontmatter. Listed by `dat chat --skills`; `subscription` filters out `skills_off` on each request ([chat.rs:381](../../crates/dat/src/chat.rs#L381)).
- `notes` [chat.rs:319](../../crates/dat/src/chat.rs#L319), `CONFIG_NOTE` [chat.rs:334](../../crates/dat/src/chat.rs#L334), `SKILL_NOTE` [chat.rs:343](../../crates/dat/src/chat.rs#L343): tells the model where repos and settings are, to propose changes as a fenced block with info string `dat-config:<file>`, and to write skills as `dat-skill:<name>`.
- `codex_prompt` [chat.rs:349](../../crates/dat/src/chat.rs#L349): Codex has no system prompt flag, so system and notes lead the prompt in `<instructions>`.
- `subscription` [chat.rs:358](../../crates/dat/src/chat.rs#L358): see [Chat flow](#chat-request-routing-and-streaming).

### crates/dat/src/mcp/

Responsibility: dat side of the gateway: merged `mcp.yaml`, validation, server add and
tool listing, gateway container lifecycle, grants, prefetch, health, OAuth login.

- `Gateway` trait [mcp/mod.rs:10](../../crates/dat/src/mcp/mod.rs#L10) (`ready`, `prefetch`), real one `Docker` [mcp/mod.rs:19](../../crates/dat/src/mcp/mod.rs#L19); tests swap in `worker::testing::FakeGateway`. `prepare` [mcp/mod.rs:41](../../crates/dat/src/mcp/mod.rs#L41): job start for flow and `dat run`: `load`, `resolve_tools`, `ready` (start the gateway, health of every needed server, `on_health` per server), `McpUnavailable` if any is down, prefetch into `input`. Returns `(cfg, tools)` only for a role with `mcp:` entries; a prefetch-only role gets no grant.
- `load` [mcp/mod.rs:65](../../crates/dat/src/mcp/mod.rs#L65): `layered(.., "mcp.yaml")`; a relative `ca_file` resolves to `config/local/<p>/<f>` if present else `profiles/<p>/<f>`.
- `resolve_tools` [mcp/mod.rs:79](../../crates/dat/src/mcp/mod.rs#L79): role `server:tool` refs to a server to tools map; `*` = every listed tool; unknown server, tool or prefetch set is an error naming the role.
- `add` [mcp/mod.rs:99](../../crates/dat/src/mcp/mod.rs#L99): writes a server with empty `tools` to the personal `mcp.yaml`; `bearer` stores the token as `MCP_<NAME>_TOKEN` via `save_secret`; `oauth` writes `auth: {oauth: {}}`.
- `upstream_tools` [mcp/mod.rs:129](../../crates/dat/src/mcp/mod.rs#L129): `GET /tools/<server>` on the host API.
- `allow_tools` [mcp/mod.rs:135](../../crates/dat/src/mcp/mod.rs#L135): replaces the whole `tools` map of a server in the personal file; servers only in the team file cannot be edited here.
- `chat_grant` [mcp/mod.rs:152](../../crates/dat/src/mcp/mod.rs#L152): every listed tool of the chosen servers, `max_calls: 100`, expires in 900 s.
- `grant_for` [mcp/mod.rs:289](../../crates/dat/src/mcp/mod.rs#L289): per job attempt; `max_calls = mcp_max_calls`, expires `timeout_secs + 300` s.
- `write_grant` [mcp/mod.rs:279](../../crates/dat/src/mcp/mod.rs#L279), `grant_path` [mcp/mod.rs:165](../../crates/dat/src/mcp/mod.rs#L165), `sweep_expired_grants` [mcp/mod.rs:463](../../crates/dat/src/mcp/mod.rs#L463) (skips `.tmp`; also drops worker grant records past `expires`, or never started after 7 days).
- Worker grants: `WorkerGrant` [mcp/mod.rs:302](../../crates/dat/src/mcp/mod.rs#L302) (`Debug` leaves out the key; `deadlines` = server `timeout_secs` + 30 s). `worker_grant` [mcp/mod.rs:355](../../crates/dat/src/mcp/mod.rs#L355) writes a new key and record `g<16 hex>` (0600) and no grant file. `probe_grant` [mcp/mod.rs:362](../../crates/dat/src/mcp/mod.rs#L362): `dat worker check`'s probe, every listed tool, one call, live at once. `bind_worker_grant` [mcp/mod.rs:388](../../crates/dat/src/mcp/mod.rs#L388) ties a record to one op. `activate_worker_grant` [mcp/mod.rs:401](../../crates/dat/src/mcp/mod.rs#L401) sets `expires` = start + `timeout_secs` + 300 once, and writes the grant file while unexpired. `revoke_worker_op` [mcp/mod.rs:421](../../crates/dat/src/mcp/mod.rs#L421) / `revoke_worker_grant` [mcp/mod.rs:441](../../crates/dat/src/mcp/mod.rs#L441) delete the grant file, then the record; a record whose file could not go stays for a later revoke.
- `validate` [mcp/mod.rs:169](../../crates/dat/src/mcp/mod.rs#L169): server names, bearer key present in `.env`, `timeout_secs < 60`, readable PEM `ca_file`, prefetch entries refer to listed tools.
- Constants [mcp/mod.rs:198](../../crates/dat/src/mcp/mod.rs#L198): container `dat-mcp`, egress network `dat-mcp-out`, host API `http://127.0.0.1:8781`. `AGENT_PORT` 8782 and `agent_endpoint` [mcp/mod.rs:204](../../crates/dat/src/mcp/mod.rs#L204), [mcp/mod.rs:206](../../crates/dat/src/mcp/mod.rs#L206); `LAYOUT` "2" [mcp/mod.rs:212](../../crates/dat/src/mcp/mod.rs#L212): a gateway with another `dat.mcp.layout` label is `outdated` like one of another image [mcp/mod.rs:222](../../crates/dat/src/mcp/mod.rs#L222).
- `gateway_args` [mcp/mod.rs:230](../../crates/dat/src/mcp/mod.rs#L230): `--read-only --cap-drop ALL no-new-privileges --memory 512m --cpus 1 --user <uid:gid> --restart unless-stopped`, labels `dat.mcp.image=<id>` and `dat.mcp.layout=2`, `-p 127.0.0.1:8781:8781`, `-p 127.0.0.1:8782:8080`, mounts `etc:ro`, `grants:ro`, `oauth:rw`, `audit:rw`. No `-e`: secrets come from files.
- `host_token` [mcp/mod.rs:268](../../crates/dat/src/mcp/mod.rs#L268) creates `etc/host.token` (32 chars, 0600) once; `read_host_token` [mcp/mod.rs:264](../../crates/dat/src/mcp/mod.rs#L264) never creates it.
- `lock` [mcp/mod.rs:549](../../crates/dat/src/mcp/mod.rs#L549): `flock` on `data/mcp/.lock`, taken on the blocking pool.
- `resolved_config` [mcp/mod.rs:599](../../crates/dat/src/mcp/mod.rs#L599), `resolve_relative` [mcp/mod.rs:520](../../crates/dat/src/mcp/mod.rs#L520): prefetch args `now` and `-<duration>` become absolute times in the tool's `time_range.unit`; `ca_file` becomes `<server>.ca.pem`.
- `ensure_gateway` [mcp/mod.rs:612](../../crates/dat/src/mcp/mod.rs#L612): see [Gateway lifecycle](#gateway-start-and-reload).
- `call_timeout` [mcp/mod.rs:674](../../crates/dat/src/mcp/mod.rs#L674): 10 s, 60 s for `/oauth/`, 300 s for `/prefetch/`. `reload` [mcp/mod.rs:697](../../crates/dat/src/mcp/mod.rs#L697): 20 tries, 250 ms apart.
- `health` [mcp/mod.rs:711](../../crates/dat/src/mcp/mod.rs#L711), `unhealthy` [mcp/mod.rs:720](../../crates/dat/src/mcp/mod.rs#L720), `settle` / `needed_health` [mcp/mod.rs:727](../../crates/dat/src/mcp/mod.rs#L727), [mcp/mod.rs:741](../../crates/dat/src/mcp/mod.rs#L741): poll every 500 ms up to 15 s while a needed server is `down: not connected yet`.
- `status` [mcp/mod.rs:747](../../crates/dat/src/mcp/mod.rs#L747): `dat mcp status`; never starts the gateway or creates files.
- `prefetch` [mcp/mod.rs:767](../../crates/dat/src/mcp/mod.rs#L767): rewrites `gateway.json` with fresh relative times and reloads under the lock, then `POST /prefetch/<set>` outside it.
- `parse_cb` [mcp/mod.rs:787](../../crates/dat/src/mcp/mod.rs#L787), `login_start` [mcp/mod.rs:824](../../crates/dat/src/mcp/mod.rs#L824), `login_finish` [mcp/mod.rs:834](../../crates/dat/src/mcp/mod.rs#L834): see [MCP server add and OAuth](#mcp-server-add-and-oauth-login).

### crates/core/src/mcp.rs

Types shared by dat and the gateway (serialized to `gateway.json` and grant files).

- `GatewayConfig` [crates/core/src/mcp.rs:9](../../crates/core/src/mcp.rs#L9), `ServerCfg` [core/src/mcp.rs:18](../../crates/core/src/mcp.rs#L18), `ToolCfg` [core/src/mcp.rs:116](../../crates/core/src/mcp.rs#L116), `Limits` [core/src/mcp.rs:133](../../crates/core/src/mcp.rs#L133), `NumLimit` [core/src/mcp.rs:142](../../crates/core/src/mcp.rs#L142), `TimeRange` [core/src/mcp.rs:150](../../crates/core/src/mcp.rs#L150), `TimeUnit` [core/src/mcp.rs:160](../../crates/core/src/mcp.rs#L160), `PrefetchEntry` [core/src/mcp.rs:164](../../crates/core/src/mcp.rs#L164). All `deny_unknown_fields`: a typo fails the load.
- `Auth` [core/src/mcp.rs:44](../../crates/core/src/mcp.rs#L44) via `AuthWire` [core/src/mcp.rs:64](../../crates/core/src/mcp.rs#L64): `{bearer: KEY}` or `{oauth: {...}}`; both, or a null value, is an error.
- `Grant` [core/src/mcp.rs:174](../../crates/core/src/mcp.rs#L174).
- `valid_key` [core/src/mcp.rs:184](../../crates/core/src/mcp.rs#L184): `[A-Za-z0-9-]+`, for grant keys, job ids, server names (they become file names).
- `parse_duration` [core/src/mcp.rs:189](../../crates/core/src/mcp.rs#L189): `45s`, `30m`, `6h`, `7d`.
- Worker forwarding wire: `FwdRequest { server, headers, body }` and `FwdReply { status, headers, body }` (base64 bodies; `Debug` hides headers and body) [core/src/mcp.rs:204](../../crates/core/src/mcp.rs#L204), [core/src/mcp.rs:213](../../crates/core/src/mcp.rs#L213). `FWD_SOCKET` `fwd.sock`, `FWD_BODY_MAX` 16 MiB, `FWD_LINE_MAX` (base64 body + 64 KiB) [core/src/mcp.rs:232](../../crates/core/src/mcp.rs#L232)-[core/src/mcp.rs:236](../../crates/core/src/mcp.rs#L236).
- `fwd_request_header` (`authorization`, `content-type`, `accept`, `mcp-*`) and `fwd_reply_header` (`content-type`, `mcp-*`) [core/src/mcp.rs:239](../../crates/core/src/mcp.rs#L239), [core/src/mcp.rs:245](../../crates/core/src/mcp.rs#L245); `bearer` [core/src/mcp.rs:251](../../crates/core/src/mcp.rs#L251).
- JSON-RPC error codes for the agent: `OUTCOME_UNKNOWN` -32001 (sent, then the connection broke; never retried), `NOT_MADE` -32002, `REFUSED` -32003 [core/src/mcp.rs:256](../../crates/core/src/mcp.rs#L256)-[core/src/mcp.rs:260](../../crates/core/src/mcp.rs#L260); `rpc_error` answers with the request's `id` or null [core/src/mcp.rs:266](../../crates/core/src/mcp.rs#L266).

### crates/mcp-gateway/src/main.rs and lib.rs

- `main` [crates/mcp-gateway/src/main.rs:2](../../crates/mcp-gateway/src/main.rs#L2): `umask 077` first, then `State::load` from `DAT_MCP_ETC` (`/etc/dat-mcp`), `DAT_MCP_GRANTS` (`/grants`), `DAT_MCP_OAUTH` (`/oauth`), `DAT_MCP_AUDIT` (`/audit`); agent listener `0.0.0.0:8080`, host listener `0.0.0.0:8781`. First arg `forward` or `probe` runs `forward::main_forward` / `main_probe` instead, loading no config, grants, OAuth or audit [crates/mcp-gateway/src/main.rs:8](../../crates/mcp-gateway/src/main.rs#L8).
- `serve` [crates/mcp-gateway/src/lib.rs:19](../../crates/mcp-gateway/src/lib.rs#L19): both axum servers plus a probe loop over all upstreams every 60 s.

### crates/mcp-gateway/src/forward.rs

`dat-mcp forward` on a LAN worker: the endpoint its agents call, `http://dat-mcp-fwd-<root id>:8080/<server>` (container made by `worker::mcp_fwd`, see [04-workers.md](04-workers.md)). No policy and nothing stored.

- `Waits` [forward.rs:19](../../crates/mcp-gateway/src/forward.rs#L19): body 5 s, connect 5 s, send 10 s, answer 100 s (above the daemon's 95 s wait for the laptop).
- `router` / `router_with` [forward.rs:38](../../crates/mcp-gateway/src/forward.rs#L38), [forward.rs:42](../../crates/mcp-gateway/src/forward.rs#L42): route `/{server}`; `run` binds the listener [forward.rs:50](../../crates/mcp-gateway/src/forward.rs#L50).
- `forward` [forward.rs:67](../../crates/mcp-gateway/src/forward.rs#L67): non-POST 405, a server name failing `valid_key` 404, body over `FWD_BODY_MAX` 413, stalled body 408. Keeps only `fwd_request_header` headers, sends one `FwdRequest` line to the daemon socket and turns its `FwdReply` into the HTTP answer (`respond` keeps only `fwd_reply_header` headers [forward.rs:117](../../crates/mcp-gateway/src/forward.rs#L117)).
- `ask` [forward.rs:102](../../crates/mcp-gateway/src/forward.rs#L102): connect failure is `NotSent` (agent gets `NOT_MADE`); a stalled write, no reply line, or a garbled or over-long one is `Sent` (`OUTCOME_UNKNOWN`). Never retried.
- `probe` [forward.rs:127](../../crates/mcp-gateway/src/forward.rs#L127): `initialize` then `tools/list`, returns the tool count; `main_probe` reads the key from `DAT_MCP_KEY` only and prints `{"ok", "tools"|"error"}` [forward.rs:151](../../crates/mcp-gateway/src/forward.rs#L151). Used by `dat worker check`.
- `main_forward` [forward.rs:143](../../crates/mcp-gateway/src/forward.rs#L143): `--socket <path> [--listen <addr>]`, default listen `0.0.0.0:8080`.

### crates/mcp-gateway/src/state.rs

- `State` [state.rs:10](../../crates/mcp-gateway/src/state.rs#L10): config, secrets, host token, upstream map, grant store, call counters, audit.
- `reload` [state.rs:36](../../crates/mcp-gateway/src/state.rs#L36): reads `gateway.json`, `secrets.json`, `host.token`; builds a `TokenSource` per server; `ca_file` must be a bare file name in `etc/`. Unchanged upstreams (`Upstream::same`) are kept, new or changed ones are created and probed at once. A failed reload keeps the running state.
- `redactor` [state.rs:79](../../crates/mcp-gateway/src/state.rs#L79): every secret value, the host token, static and OAuth token values.

### crates/mcp-gateway/src/grants.rs

- `GrantStore` / `FileGrants` [grants.rs:8](../../crates/mcp-gateway/src/grants.rs#L8), `get` [grants.rs:19](../../crates/mcp-gateway/src/grants.rs#L19): reads `<key>.json` per request; invalid key, unparsable file or `expires <= now` means no grant.
- `Counters::take` [grants.rs:31](../../crates/mcp-gateway/src/grants.rs#L31): per-key call counter in memory (reset on gateway restart).

### crates/mcp-gateway/src/agent_api.rs

- `router` [agent_api.rs:237](../../crates/mcp-gateway/src/agent_api.rs#L237): route `/{server}`, rmcp streamable HTTP, stateless JSON responses, allowed hosts `dat-mcp`, `127.0.0.1`, `localhost`, request body up to `FWD_BODY_MAX` (16 MiB) [agent_api.rs:245](../../crates/mcp-gateway/src/agent_api.rs#L245). The bearer must pass `valid_key`, else 401.
- `list_tools` [agent_api.rs:94](../../crates/mcp-gateway/src/agent_api.rs#L94): no grant gives an empty list; otherwise upstream tools filtered to granted and listed and exposable; the mcp.yaml `description` overrides; `output_schema` dropped; `deny_args` stripped from the schema (`strip_denied` [agent_api.rs:30](../../crates/mcp-gateway/src/agent_api.rs#L30)). A listed tool that lost its read-only status is logged `tool_changed`.
- `call_tool` [agent_api.rs:114](../../crates/mcp-gateway/src/agent_api.rs#L114): see [Gateway request path](#mcp-gateway-request-path).
- `exposable` [agent_api.rs:25](../../crates/mcp-gateway/src/agent_api.rs#L25), `exposed_schema` [agent_api.rs:182](../../crates/mcp-gateway/src/agent_api.rs#L182): fail closed when the upstream tool list cannot be fetched.
- `run_call` [agent_api.rs:195](../../crates/mcp-gateway/src/agent_api.rs#L195): shared by agent calls and prefetch.
- Prompts, resources, completion and discover answer `method_not_found`.

### crates/mcp-gateway/src/host_api.rs

- `router` [host_api.rs:19](../../crates/mcp-gateway/src/host_api.rs#L19): `GET /healthz`, `POST /reload`, `GET /tools/{server}`, `POST /prefetch/{set}`, `POST /oauth/{server}/start`, `POST /oauth/{server}/finish`; all behind `authed` [host_api.rs:13](../../crates/mcp-gateway/src/host_api.rs#L13) (constant-time compare, `ct_eq` [host_api.rs:9](../../crates/mcp-gateway/src/host_api.rs#L9)).
- `healthz` [host_api.rs:34](../../crates/mcp-gateway/src/host_api.rs#L34): server to `ok` / `needs_login` / `down: <reason>` (redacted).
- `tools` [host_api.rs:42](../../crates/mcp-gateway/src/host_api.rs#L42): upstream offer with `read_only_hint`, not filtered by mcp.yaml.
- `prefetch` [host_api.rs:68](../../crates/mcp-gateway/src/host_api.rs#L68): runs each entry with role `prefetch:<set>:<role>`, exposure checked, agent limits skipped; result `{as: {ok, data|error}}`.

### crates/mcp-gateway/src/limits.rs

- `apply` [limits.rs:63](../../crates/mcp-gateway/src/limits.rs#L63): for each `limits.args` entry: default injected (note), integer check (strings accepted when the schema type is `string`), clamp to `max` (note). For `time_range`: defaults for missing start/end, `start > end` rejected, window longer than `max` cut to end at `end` (note); values written in the tool's unit and schema type.
- `read_time` [limits.rs:29](../../crates/mcp-gateway/src/limits.rs#L29), `MAX_ABS_NS` [limits.rs:27](../../crates/mcp-gateway/src/limits.rs#L27): instants bounded to about year 9999 so arithmetic cannot overflow.

### crates/mcp-gateway/src/cap.rs

- `cap` [cap.rs:11](../../crates/mcp-gateway/src/cap.rs#L11): joins text and embedded-resource text; other parts become `[dat-mcp: <type> part omitted]`; `structuredContent` only when there is no text; redacts, then truncates at a line boundary under `max` with a `truncated` note; prepends limit notes; keeps `isError`.
- `Redactor` [cap.rs:51](../../crates/mcp-gateway/src/cap.rs#L51), `new` [cap.rs:72](../../crates/mcp-gateway/src/cap.rs#L72): values of 8 bytes or more, plus base64, base64url and four percent-encoded forms, replaced with `[redacted]`.

### crates/mcp-gateway/src/audit.rs

- `Audit::write` [audit.rs:21](../../crates/mcp-gateway/src/audit.rs#L21): one JSON line per event in `audit/<job>.jsonl` with `ts`; calls with no valid job go to `_unknown.jsonl`, at most 60 lines per minute. One `write_all` per line on an `O_APPEND` file.

### crates/mcp-gateway/src/upstream.rs

- `Upstream` [upstream.rs:32](../../crates/mcp-gateway/src/upstream.rs#L32), `new` [upstream.rs:51](../../crates/mcp-gateway/src/upstream.rs#L51): reqwest client without redirects, optional extra CA; at most 4 concurrent calls (`Semaphore::new(4)`).
- `Health` [upstream.rs:14](../../crates/mcp-gateway/src/upstream.rs#L14): `Ok`, `Down(reason)`, `NeedsLogin`.
- `connect` [upstream.rs:94](../../crates/mcp-gateway/src/upstream.rs#L94): rmcp streamable HTTP client with `headers`, static bearer or OAuth `AuthClient`; refuses to dial while an OAuth server needs login.
- `tools` [upstream.rs:150](../../crates/mcp-gateway/src/upstream.rs#L150) (cached per session), `call` [upstream.rs:160](../../crates/mcp-gateway/src/upstream.rs#L160), both bounded by `timeout_secs`.
- `fail` [upstream.rs:124](../../crates/mcp-gateway/src/upstream.rs#L124), `schedule_reprobe` [upstream.rs:134](../../crates/mcp-gateway/src/upstream.rs#L134): a failure sets health and schedules one probe after `REPROBE_DELAY` (2 s, [upstream.rs:30](../../crates/mcp-gateway/src/upstream.rs#L30)).
- `probe` [upstream.rs:171](../../crates/mcp-gateway/src/upstream.rs#L171): drops the tool cache and lists again.

### crates/mcp-gateway/src/oauth.rs

- `OauthFile` [oauth.rs:44](../../crates/mcp-gateway/src/oauth.rs#L44): `oauth/<server>.json` with pinned metadata, client, credentials, confirmed origins and RFC 8707 `resource`.
- `FileStore` [oauth.rs:82](../../crates/mcp-gateway/src/oauth.rs#L82), `save` [oauth.rs:100](../../crates/mcp-gateway/src/oauth.rs#L100): rmcp credential store with write-through; a refresh result is discarded when a login replaced the file meanwhile. `file_lock` [oauth.rs:73](../../crates/mcp-gateway/src/oauth.rs#L73) serializes refresh and login per file. `write_atomic` [oauth.rs:55](../../crates/mcp-gateway/src/oauth.rs#L55): 0600.
- `OauthServer::needs_login` [oauth.rs:138](../../crates/mcp-gateway/src/oauth.rs#L138): no file, rejected, or expired token without refresh token. `observe` [oauth.rs:151](../../crates/mcp-gateway/src/oauth.rs#L151) marks `invalid_client`/`unauthorized_client`, or auth-required without refresh token, as rejected.
- `auth_client` [oauth.rs:183](../../crates/mcp-gateway/src/oauth.rs#L183): uses pinned metadata, so no discovery after login.
- `start` [oauth.rs:232](../../crates/mcp-gateway/src/oauth.rs#L232), `finish` [oauth.rs:276](../../crates/mcp-gateway/src/oauth.rs#L276): see [OAuth flow](#mcp-server-add-and-oauth-login).

### profiles/, config/, .env.example, scripts

- `profiles/default/profile.yaml`: commented base for every profile. Team profiles are not tracked (`.gitignore`, ADR 0029); tracked: `profiles/e2e` (local tracker, sandbox repos `calc`, `calcstack`, `mcp.yaml` with a Loki fixture and `log_snapshot` prefetch set).
- `config/agents.yaml`: roles; `log_checker` uses `mcp: ["loki:*"]`, `prefetch: log_snapshot`, `mcp_max_calls: 30`.
- `config/active_profile`, `config/local/<profile>/`, optional `config/credentials.yaml`.
- `.env.example`: `CLAUDE_TOKEN_SUB_A`, `JIRA_EMAIL`/`JIRA_TOKEN`, `BITBUCKET_EMAIL`/`BITBUCKET_TOKEN`, `GITHUB_TOKEN`, `GITLAB_TOKEN`.
- `scripts/credentials-add.sh [--claude|--codex] <id>`: runs `claude setup-token` in `dat/agent-base` under `script`, extracts the `sk-ant-oat...` token (`scripts/extract_token.py`), or for `--codex` runs `codex login --device-auth` and stores `codex-chatgpt:<base64url auth.json>`. Writes `.env` with `umask 077` and `chmod 600`.
- `scripts/credentials-test.sh <id>`: one haiku call with that token, prints quota windows (`scripts/quota_summary.py`).
- `scripts/mcp-spike.sh`: Claude CLI against a Python stub MCP server (`tests/fixtures/mcp-stub/stub.py`) aliased `dat-mcp`.
- `scripts/mcp-gateway-probe.sh`: real Claude CLI to a throwaway `dat/mcp` gateway with hand-written `etc/` and grant, against the Loki fixture.
- `scripts/mcp-e2e.sh [--gateway-tests]`: brings up the Loki fixture; `--gateway-tests` runs `cargo test -p dat-mcp --test gateway loki_fixture`; full mode builds `dat/mcp`, appends `MCP_LOKI_TOKEN` to `.env` if absent, runs `DAT_PROFILE=e2e dat run log_checker` and checks output, `mcp_prefetch` in `input.json` and audit statuses.

## Flows

### Profile load and overlay merge

```mermaid
flowchart TD
  A["active_name: DAT_PROFILE or config/active_profile or default"] --> B["read profiles/default/profile.yaml"]
  A --> C["layered profile.yaml: team + config/local overlay"]
  B --> D{"workers or remote in default or team layer?"}
  C --> D
  D -- yes --> E["error: belongs in config/local"]
  D -- no --> F["merge default with team+local, set name"]
  F --> G["deserialize Profile, check boxes and workers"]
  G --> H["layered repos.yaml: team + local"]
  H --> I["per repo: check_stack, default workspace and source_dir"]
  I --> J["relative source joined to bundle root"]
  J --> K{"checkout present and vcs not local?"}
  K -- present or local --> L["keep source"]
  K -- missing --> M["source = managed_source in data/repos"]
```

Three layers for `profile.yaml` (default, team, local), two for `repos.yaml` and
`mcp.yaml` (team, local). `workers:` and `remote:` are refused outside the local layer.
Refs: `load` [profile/mod.rs:277](../../crates/dat/src/profile/mod.rs#L277), `merge` [profile/mod.rs:188](../../crates/dat/src/profile/mod.rs#L188), `layered` [profile/mod.rs:236](../../crates/dat/src/profile/mod.rs#L236).

### Checkout resolution

```mermaid
flowchart TD
  S["Repo.source after load"] --> P{"HEAD or .git exists?"}
  P -- yes --> USE["use it"]
  P -- no --> Q{"under data/repos and not existing?"}
  Q -- no --> ERR["error: repository checkout is missing"]
  Q -- yes --> H["host from api_url, else github.com, gitlab.com, bitbucket.org"]
  H --> T{"git_auth has a token?"}
  T -- yes --> HTTPS["https://host/remote.git with dat git-credential helper"]
  T -- no --> SSH["git@host:remote.git with BatchMode ssh"]
  HTTPS --> CL["git clone --bare into temp dir, hooks off, 120 s timeout"]
  SSH --> CL
  CL --> CFG["store helper in local git config, no token"]
  CFG --> MV["rename into place"]
```

`local` repos never get a managed clone. The token is fetched by the helper per Git
call (`dat --root R git-credential --provider P --host H`), so it is never in argv or
Git config. Refs: `ensure_source` [profile/repo.rs:211](../../crates/dat/src/profile/repo.rs#L211), `managed_source` [profile/repo.rs:285](../../crates/dat/src/profile/repo.rs#L285), `git_credential` [config.rs:607](../../crates/dat/src/config.rs#L607).

### Settings read, save and secret storage

```mermaid
sequenceDiagram
  participant UI as App Settings
  participant CLI as dat settings
  participant FS as config/local and .env
  UI->>CLI: dat settings (no action)
  CLI->>FS: profile::load, secrets
  CLI-->>UI: JSON with secrets as key and configured only
  UI->>CLI: --action save, JSON on stdin
  CLI->>CLI: check profile name, tracker kind, URLs, repo names
  CLI->>FS: take data/settings.lock
  CLI->>CLI: build wanted profile.yaml and repos.yaml, validate both
  CLI->>CLI: refuse repo change with unfinished runs
  CLI->>FS: write diff vs team file, or delete overlay file
  UI->>CLI: --action secret, key and value on stdin
  CLI->>FS: rewrite .env 0600, sync credentials.yaml
```

- `save` keeps unknown YAML of each repo entry (commands, stack, ...), normalizes a pasted GitLab URL into `project` + `api_url`, names new repos from the project slug, and resets `source`/`base` when the remote changed.
- `profile` writes `config/active_profile`; refused when `DAT_PROFILE` is set or any run is unfinished.
- `reset` deletes `config/local/<p>/` but keeps non-empty `workers:` and `remote:` blocks (rewritten 0600 if `remote` is present).
- `overlay` (from Chat) replaces one whole personal file (`profile.yaml`, `repos.yaml`, `mcp.yaml`) and rolls back if the profile no longer loads or new MCP validation problems appear.
- `remove` refuses bundled `team`/`opus-light` and packages used by unfinished runs.
Refs: `apply` [settings/apply.rs:52](../../crates/dat/src/settings/apply.rs#L52), `save_secret` [settings/secret.rs:3](../../crates/dat/src/settings/secret.rs#L3).

### Credential lookup order

```mermaid
flowchart LR
  subgraph Model["model logins"]
    M1["config/credentials.yaml present?"] -- yes --> M2["enabled ids, token from .env"]
    M1 -- no --> M3["every CLAUDE_TOKEN_ and CODEX_TOKEN_ key"]
  end
  subgraph Hosted["GitHub and GitLab"]
    G1["GITHUB_TOKEN or GITLAB_TOKEN in .env"] -- empty --> G2["gh auth token or glab config get token"]
  end
  subgraph Jira
    J1["JIRA_EMAIL + JIRA_TOKEN"] -- missing --> J2["acli CLI login"]
  end
  subgraph Bitbucket
    B1["BITBUCKET_EMAIL + BITBUCKET_TOKEN"] -- missing --> B2["bkt CLI login"]
  end
  subgraph MCP
    X1["auth bearer: MCP_NAME_TOKEN in .env"]
    X2["auth oauth: data/mcp/oauth/NAME.json"]
  end
```

Process environment variables are not read for these; `.env` is the only file source.
Managed Git clones use the same token (Bitbucket `.env` only), else SSH. Jira and
Bitbucket fallbacks live in [`tracker.rs:84`](../../crates/dat/src/tracker.rs#L84) and [`vcs.rs:43`](../../crates/dat/src/vcs.rs#L43) (covered in
[01-orchestrator.md](01-orchestrator.md)). [`gates.rs:143`](../../crates/dat/src/gates.rs#L143) passes the provider token
to `setup_host` as `GITHUB_TOKEN`/`GITLAB_TOKEN`. Refs: `load_credentials` [config.rs:464](../../crates/dat/src/config.rs#L464), `provider_token` [config.rs:579](../../crates/dat/src/config.rs#L579), `git_auth` [config.rs:596](../../crates/dat/src/config.rs#L596).

### dat doctor checks

```mermaid
flowchart TD
  D0["git --version"] --> D1["tmux 2.9 or newer, else warn or fail"]
  D1 --> D2["docker info"]
  D2 --> D3["Docker version, agent network"]
  D3 --> D4["images: agent-base, proxy, mcp if servers, repo images, box, egress"]
  D4 --> D5{"any stack repos?"}
  D5 -- yes --> D6["sysbox runtime, worktrees mount nosuid nodev, subnet overlap, box memory, agent_shell rows, preload images"]
  D5 -- no --> D7["setup_host warnings"]
  D6 --> D7
  D7 --> D8["MCP config valid, role refs, oauth file per oauth server"]
  D8 --> D9["usable model credentials count"]
  D9 --> D10["Jira, GitHub, GitLab, Bitbucket login method"]
  D10 --> D11["local repos have a checkout"]
  D11 --> D12["doctor_workers: per LAN worker status"]
```

Each row is `{name, ok, warn?, detail}`; `dat doctor` prints `ok`, `warn` or `FIX` and
exits 1 if any row is not ok. CLI logins (`acli`, `bkt`) are only checked for presence;
`gh`/`glab` tokens are actually read. MCP rows appear only when the active profile's
`mcp.yaml` has servers or fails to parse. Refs: `doctor` [settings/doctor.rs:77](../../crates/dat/src/settings/doctor.rs#L77), `mcp_doctor_scope` [settings/doctor.rs:67](../../crates/dat/src/settings/doctor.rs#L67), `Cmd::Doctor` in [`main.rs:479`](../../crates/dat/src/main.rs#L479).

### Chat request routing and streaming

```mermaid
flowchart TD
  R["dat chat, Request JSON on stdin"] --> L{"last message from user?"}
  L -- no --> X["error"]
  L -- yes --> P{"provider is claude or codex?"}
  P -- no --> C1["compatible: POST base/chat/completions stream"]
  C1 --> C2["SSE data lines to text and thinking events"]
  P -- yes --> S1["checkout_all repos + refs + config mounts"]
  S1 --> S2{"mcp servers and Claude?"}
  S2 -- yes --> S3["ensure_gateway, needed_health, chat_grant"]
  S2 -- no --> S4["pick subscription: chosen or automatic"]
  S3 --> S4
  S4 --> S5["proxy allow file, docker run agent-base with token var"]
  S5 --> S6["prompt on stdin, parse stream-json or codex JSON"]
  S6 --> S7{"quota or auth error?"}
  S7 -- yes, not chosen --> S4
  S7 -- no --> S8["done: text, credential, cost_usd, usage"]
```

```mermaid
sequenceDiagram
  participant App
  participant Dat as dat chat
  participant Ctr as chat container
  participant API as Claude or OpenAI API
  App->>Dat: Request JSON on stdin
  Dat->>Dat: write data/proxy/allow/KEY with model hosts
  Dat->>Ctr: docker run -i, token in env by name
  Dat-->>App: started event with container name
  Dat->>Ctr: transcript on stdin, then close
  Ctr->>API: via dat-proxy
  Ctr-->>Dat: stream-json lines
  Dat-->>App: text and thinking delta events
  Dat->>Dat: pool::apply quota signals, save cred state
  Dat-->>App: done line with text, credential, cost, usage
```

- Claude: `--tools` empty with no repos (1 turn, 20 with MCP), else `Read,Grep,Glob,Bash,Agent` with 40 turns; thinking budget `MAX_THINKING_TOKENS` 0/4000/16000/32000; `--setting-sources user`, `--no-session-persistence`, `--strict-mcp-config` when MCP is used.
- Codex: `codex exec --json --ephemeral --dangerously-bypass-approvals-and-sandbox`, `model_reasoning_effort` for low/medium/high, prompt from stdin; only whole `item.completed` messages are emitted; cost is `null`.
- A retry on another subscription emits `reset` first. Whole history is resent each turn. Each read is bounded by 600 s.
- `_cleanup` removes the container, the proxy allow file and the chat grant on drop.
Refs: `reply` [chat.rs:92](../../crates/dat/src/chat.rs#L92), `subscription` [chat.rs:358](../../crates/dat/src/chat.rs#L358), `docker_args` [chat.rs:217](../../crates/dat/src/chat.rs#L217), `compatible` [chat.rs:102](../../crates/dat/src/chat.rs#L102), `Cmd::Chat` in [`main.rs:625`](../../crates/dat/src/main.rs#L625).

### Chat settings proposal

```mermaid
sequenceDiagram
  participant Model as Chat model
  participant App
  participant Dat as dat settings
  Model-->>App: fenced block dat-config:repos.yaml
  App->>Dat: --action overlay, file and content
  Dat->>Dat: parse YAML, lock, problems before
  Dat->>Dat: write config/local/P/file
  Dat->>Dat: profile::load and mcp::validate
  alt loads and no new problems
    Dat-->>App: settings read JSON
  else fails
    Dat->>Dat: restore old file or delete
    Dat-->>App: error, file not changed
  end
```

The model sees `/config/profiles` and `/config/local` read-only; `.env` is never mounted
or writable through this action. Refs: `CONFIG_NOTE` [chat.rs:334](../../crates/dat/src/chat.rs#L334), overlay action [settings/apply.rs:254](../../crates/dat/src/settings/apply.rs#L254).

A `dat-skill:<name>` block works the same way with action `skill` ([settings/apply.rs:378](../../crates/dat/src/settings/apply.rs#L378)): name must be letters, digits, `-`, `_`; content needs frontmatter with `description:` and at most 64 KiB; a symlinked `skills/<name>` is refused. It writes `skills/<name>/SKILL.md` (tracked, shared once committed) with no rollback, and Claude chats mount it from the next message.

### MCP server add and OAuth login

```mermaid
flowchart TD
  A["dat mcp add NAME --url U --auth none, bearer or oauth"] --> B{"name valid, url http or https, not existing"}
  B -- bearer --> C["token from stdin to .env as MCP_NAME_TOKEN"]
  B -- oauth --> D["auth: oauth with empty settings"]
  B -- none --> E["no auth"]
  C --> F["config/local/P/mcp.yaml, tools empty, dir 0700, file 0600"]
  D --> F
  E --> F
  F --> G["ensure_gateway, best effort"]
  G --> H["dat mcp tools NAME: upstream offer with read_only_hint"]
  H --> I["dat mcp allow NAME t1 !t2: replace tools, ! asserts read_only"]
  I --> J["ensure_gateway reload"]
```

```mermaid
sequenceDiagram
  participant User
  participant Dat as dat mcp login
  participant GW as dat-mcp host API
  participant AS as Authorization server
  Dat->>Dat: ensure_gateway, bind 127.0.0.1 random port
  Dat->>GW: POST /oauth/S/start with redirect_uri
  GW->>AS: metadata discovery, dynamic client registration unless client_id
  GW-->>Dat: origins and authorize_url
  Dat->>User: show origins, ask unless --yes-origins matches
  Dat->>User: open browser at authorize_url
  User->>AS: log in and consent
  AS-->>Dat: GET /cb with code, state, iss
  Dat->>GW: POST /oauth/S/finish with code, state, iss, accepted_origins
  GW->>GW: origins and state must match
  GW->>AS: code exchange under file lock
  GW->>GW: write oauth/S.json 0600, reload
  Dat->>Dat: close mcp login inbox item
```

The callback waits up to 5 minutes; each socket read 5 s. `--origins-only` prints the
origins and exits (used by the app before confirming). Later refreshes go through the
rmcp `FileStore` inside the gateway. Refs: `add` [mcp/mod.rs:99](../../crates/dat/src/mcp/mod.rs#L99), `allow_tools` [mcp/mod.rs:135](../../crates/dat/src/mcp/mod.rs#L135), `login_start` [mcp/mod.rs:824](../../crates/dat/src/mcp/mod.rs#L824), `login_finish` [mcp/mod.rs:834](../../crates/dat/src/mcp/mod.rs#L834), `start` [oauth.rs:232](../../crates/mcp-gateway/src/oauth.rs#L232), `finish` [oauth.rs:276](../../crates/mcp-gateway/src/oauth.rs#L276).

### Gateway start and reload

```mermaid
flowchart TD
  A["ensure_gateway, flock data/mcp/.lock"] --> B["ensure dat-agents and dat-mcp-out networks"]
  B --> C["copy ca_file to etc/S.ca.pem"]
  C --> D["write etc/gateway.json and etc/secrets.json, bearer keys only"]
  D --> E["host_token once"]
  E --> F{"dat/mcp image id present?"}
  F -- no --> X["error: see dat doctor"]
  F -- yes --> G{"image or layout label differs?"}
  G -- yes, live grants --> H["write restart_pending, keep old container"]
  G -- yes, no grants --> I["docker rm -f dat-mcp"]
  G -- no --> J["keep"]
  H --> K["create or start container"]
  I --> K
  J --> K
  K --> L["network connect alias dat-mcp to dat-agents"]
  L --> M["POST /reload, up to 20 tries"]
  M --> N{"no live grants and DNS lookup fails?"}
  N -- yes --> O["docker restart, reconnect, reload"]
  N -- no --> P["done"]
```

The agent port 8080 is reachable on `dat-agents` and, for worker calls relayed by this
laptop, published on `127.0.0.1:8782`; the host port is published on `127.0.0.1:8781`. A
gateway made by an older dat (no `dat.mcp.layout=2`, so no 8782) is recreated like an
outdated image, once no grant is live. Upstream traffic leaves via `dat-mcp-out`, not via dat-proxy.
Refs: `ensure_gateway` [mcp/mod.rs:612](../../crates/dat/src/mcp/mod.rs#L612), `gateway_args` [mcp/mod.rs:230](../../crates/dat/src/mcp/mod.rs#L230), `State::reload` [state.rs:36](../../crates/mcp-gateway/src/state.rs#L36).

### Job MCP preparation and grant

```mermaid
flowchart TD
  A["role mcp + repo mcp entries merged in flow/"] --> B{"any mcp or prefetch?"}
  B -- no --> Z["no MCP"]
  B -- yes --> C["mcp::prepare: load + resolve_tools"]
  C --> D["Gateway.ready: ensure_gateway, needed_health"]
  D --> F{"all ok?"}
  F -- no --> G["inbox mcp_down or mcp_login per server, McpUnavailable error"]
  F -- yes --> H["prefetch set into input.json mcp_prefetch (on the laptop, worker jobs too)"]
  H --> L{"live mcp entries?"}
  L -- no --> Z2["no grant, no key"]
  L -- "yes, local" --> I["grant_for: random key, data/mcp/grants/KEY.json"]
  I --> J["docker run with DAT_MCP_KEY, --mcp-config http://dat-mcp:8080/S"]
  L -- "yes, worker" --> W["worker_grant: record data/mcp/worker/ID.json, no grant file yet"]
  W --> W2["RemoteExecutor: relay.register, JobSpec.worker_mcp key and servers"]
  W2 --> W3["worker: --mcp-config http://dat-mcp-fwd-ROOT:8080/S"]
```

Codex models cannot use MCP ([`runner/launch.rs:88`](../../crates/dat/src/runner/launch.rs#L88)). The finalize step clears MCP. The serve
loop sweeps expired grants and closes inbox items once health is ok again
([`flow/job.rs:534`](../../crates/dat/src/flow/job.rs#L534), `mcp_recheck`). A worker job's grant file
is written when the worker reports the job started (`{"mcp": "started"}`), so its expiry runs from
the start, not the queueing. Refs: `mcp_prepare` in [`flow/job.rs:520`](../../crates/dat/src/flow/job.rs#L520), the grant choice [`flow/job.rs:332`](../../crates/dat/src/flow/job.rs#L332), `prepare` [mcp/mod.rs:41](../../crates/dat/src/mcp/mod.rs#L41), `grant_for` [mcp/mod.rs:289](../../crates/dat/src/mcp/mod.rs#L289), `worker_grant` [mcp/mod.rs:355](../../crates/dat/src/mcp/mod.rs#L355), runner args in [02-agent-runtime.md](02-agent-runtime.md).

### MCP gateway request path

```mermaid
sequenceDiagram
  participant Agent as Claude CLI in agent container
  participant AA as agent_api /S
  participant G as grants dir
  participant Up as upstream S
  participant Au as audit
  Agent->>AA: tools/call with Bearer KEY
  AA->>AA: KEY passes valid_key else 401
  AA->>G: read KEY.json, check expires
  alt no grant
    AA->>Au: no_grant to _unknown.jsonl
    AA-->>Agent: error, MCP access ended
  else tool not in grant or mcp.yaml
    AA->>Au: denied
    AA-->>Agent: error, tool not available
  else allowed
    AA->>Up: tools/list, cached
    AA->>AA: exposable check, fail closed
    AA->>AA: Counters.take max_calls else budget
    AA->>AA: deny_args reject, limits apply
    AA->>Up: tools/call within timeout_secs
    Up-->>AA: result
    AA->>AA: redact then cap, prepend notes
    AA->>Au: ok with args, bytes, truncated, ms
    AA-->>Agent: text result
  end
```

Statuses written: `no_grant`, `denied`, `budget`, `rejected`, `upstream_error`, `ok`,
`tool_changed`. The whole call is bounded by the server's `timeout_secs` (default 50 s);
on timeout the agent gets "unavailable, retry at most once", or "authorization expired"
when the server needs login. Refs: `call_tool` [agent_api.rs:114](../../crates/mcp-gateway/src/agent_api.rs#L114), `run_call` [agent_api.rs:195](../../crates/mcp-gateway/src/agent_api.rs#L195), `apply` [limits.rs:63](../../crates/mcp-gateway/src/limits.rs#L63), `cap` [cap.rs:11](../../crates/mcp-gateway/src/cap.rs#L11).

Worker forwarding mode: an agent on a LAN worker reaches the same `agent_api` through three hops.
The gateway sees a normal request on `127.0.0.1:8782` with the grant's key; everything above
then applies unchanged. Full sequence with blobs and failures: [04-workers.md](04-workers.md#mcp-call-from-an-agent-on-a-worker).

```mermaid
sequenceDiagram
  participant Ag as Agent on worker
  participant Fw as dat-mcp forward
  participant Dm as worker daemon mcp_fwd
  participant Rl as laptop mcp_relay
  participant AA as agent_api via 127.0.0.1:8782
  Ag->>Fw: POST /S with Bearer KEY
  Fw->>Dm: FwdRequest line on fwd.sock
  Dm->>Dm: route by KEY, server check, 4 in flight
  Dm->>Rl: mcp_call over the worker RPC
  Rl->>Rl: op grant, one Authorization equal to its key, server, live and unexpired
  Rl->>AA: POST /S with only the grant key
  AA-->>Rl: HTTP answer
  Rl-->>Dm: mcp_reply
  Dm-->>Fw: FwdReply line
  Fw-->>Ag: HTTP answer
```

Refs: `forward` [forward.rs:67](../../crates/mcp-gateway/src/forward.rs#L67), `Routes::handle` [mcp_fwd.rs:253](../../crates/dat/src/worker/mcp_fwd.rs#L253), `Relay::answer` [mcp_relay.rs:120](../../crates/dat/src/worker/mcp_relay.rs#L120).

### Prefetch

```mermaid
sequenceDiagram
  participant Dat as dat mcp::prefetch
  participant GW as host API
  participant Up as upstream
  Dat->>Dat: lock, resolve now and -7d into tool units
  Dat->>GW: write gateway.json, POST /reload
  Dat->>Dat: unlock
  Dat->>GW: POST /prefetch/SET with job and role, 300 s
  loop each entry
    GW->>Up: exposed_schema check, then call without agent limits
    Up-->>GW: result, redacted and capped
  end
  GW-->>Dat: as to ok and data, or error
```

Prefetch skips `deny_args`, arg limits and the call budget, but not exposure, cap,
redaction or audit (`via: prefetch`). Refs: `prefetch` [mcp/mod.rs:767](../../crates/dat/src/mcp/mod.rs#L767), `prefetch` [host_api.rs:68](../../crates/mcp-gateway/src/host_api.rs#L68).

## Configuration reference

### profile.yaml (`Profile`)

| Key | Type, default | Meaning |
|---|---|---|
| `name` | set by loader | Profile directory name. |
| `app_packages` | list, default `app_packages::defaults` | App features (`coding`, `reviews`, `chat`). |
| `tracker.kind` | required | `jira` or `local`. |
| `tracker.base_url` | `""` | Jira URL (HTTPS enforced by Settings save). |
| `tracker.jql` | `""` | Issues the team works on. |
| `tracker.backlog_jql` | `""` | "My tickets" list. |
| `tracker.local_dir` | `data/local/issues` | `local` tracker folder of `<KEY>.yaml`. |
| `tracker.trigger_keyword` | required | Comment keyword that starts a run. |
| `tracker.comment_on_pr` | false | Comment on the ticket when the PR is created. |
| `vcs_defaults.branch` | required | Branch template, `{{issue_key}}`. |
| `vcs_defaults.workspace` | `""` | Default repo `workspace`. |
| `vcs_defaults.source_dir` | none | Default `source` = `<dir>/<repo>`. |
| `vcs_defaults.draft_until_uat` | true | PR stays draft until UAT for repos with `uat`. |
| `vcs_defaults.review_before_pr` | true | Stop in LOCAL_REVIEW before pushing. |
| `plan_review.max_chunks` | required | Plan chunk limit. |
| `plan_review.label` | `""` | Issue label for plan review. |
| `pr.required_fields`, `pr.required_sections` | `[]` | PR body requirements. |
| `review.auto` | false | Start every new review request automatically. |
| `review.min_rounds` / `max_rounds` | 2 / 4 | Review rounds. |
| `review.max_nits` | 2 | Nits kept in the draft review. |
| `review.comment_prefix` | `"🤖 Claude: "` | Prefix of team-drafted comments. |
| `review.self_review` | true | AI review of the team's own branch. |
| `boxes.memory_budget` | half of RAM | Total box memory, e.g. `16g`. |
| `boxes.max` | 2 | Max boxes at once (at least 1). |
| `workers.<name>` | local layer only | `ssh`, `root`, `jobs` (3), `drain`, `command`; see 04. |
| `remote.listen`, `max_terminals` (8), `relay {url, secret}`, `agent_terminal_dirs` | local layer only | Phone access; see 05. |

### repos.yaml (`Repo`, one entry per repo name)

| Key | Default | Meaning |
|---|---|---|
| `vcs` | required | `github`, `gitlab`, `bitbucket`, `local`. |
| `project` | `""` | `owner/repo` or GitLab namespace path; else `<workspace>/<name>`. |
| `api_url` | `""` | Self-hosted REST base URL; also picks the clone host. |
| `workspace` | `vcs_defaults.workspace` | Bitbucket workspace. |
| `source` | resolved at load | Checkout; relative to bundle root, `~/` expanded. |
| `base` | `master` | Base branch; empty means the checkout's default branch. |
| `layout.src` / `layout.tests` | `src` / `tests` | Substituted for `{src}`, `{tests}` in agent workspace paths. |
| `image` | `dat/agent-base` | Toolchain image for gates. |
| `commands.setup_host`, `setup`, `test`, `lint`, `typecheck`, `build` | none | Gate commands; `setup_host` runs on the host with the Git token. |
| `commands.setup_host_in_reviews` | unset | `true`: a PR review runs `setup_host` too, in the PR's checkout. Otherwise it stores "checks not run"; `false` also silences the doctor row (ADR 0042). |
| `pr` | empty | Per-repo `PrRules`. |
| `uat` | null | `none` or a map (deploy, testing_url, ...). |
| `egress` | `[]` | Extra allowlisted hosts for agents and gates. |
| `hosts` | `[]` | `name=ip` lines for the gate container. |
| `stack` | none | Sysbox box config (`compose`/`dockerfile`, `service`, `files`, `agent_shell`, `memory` 8g, `cpus` 4, `max_boxes` 2, `network` proxy/open, `cache`, ...); see 03. |
| `mcp` | `[]` | `server:tool` or `server:*` added to every non-finalize agent of a run on this repo. |

### mcp.yaml (`GatewayConfig`, team + local layer)

| Key | Default | Meaning |
|---|---|---|
| `servers.<s>.url` | required | Upstream MCP streamable-HTTP URL. |
| `servers.<s>.auth` | none | `{bearer: ENV_KEY}` or `{oauth: {scopes: [], client_id: null}}`. |
| `servers.<s>.headers` | `{}` | Extra request headers. |
| `servers.<s>.max_result_bytes` | 65536 | Cap after redaction. |
| `servers.<s>.timeout_secs` | 50 | Per call; doctor fails at 60 or more. |
| `servers.<s>.ca_file` | none | Extra PEM CA; relative to the profile dir. |
| `servers.<s>.tools.<t>.description` | none | Overrides the upstream description. |
| `...tools.<t>.write` / `read_only` | false | Operator marks the tool exposable. |
| `...tools.<t>.deny_args` | `[]` | Stripped from schema, rejected in agent calls. |
| `...tools.<t>.limits.args.<a>` | none | `{max, default}` integer clamp. |
| `...tools.<t>.limits.time_range` | none | `{start, end, unit: rfc3339/s/ms/ns, max, default}`. |
| `prefetch.<set>[]` | none | `{as, server, tool, args}`; args may use `now` and `-<duration>`. |

### config/agents.yaml (`RawAgent` / `Agent`)

`defaults:` plus `agents.<role>:` with `image`, `model` (required somewhere), `prompt`,
`tools`, `workspace {mode, readonly, writable}`, `egress` (`+host` extends),
`timeout_secs` (1200), `max_turns` (60), `output_schema`, `mcp` (`server:tool`),
`prefetch` (set name), `mcp_max_calls` (30).

### config/credentials.yaml (optional)

`credentials: [{id, kind: subscription, max_concurrent: 2, reserve_for_human: false, enabled: true}]`.
When present it is the pool; when absent every model key in `.env` is used.

### .env keys

| Key | Read by |
|---|---|
| `CLAUDE_TOKEN_<ID>` | Claude subscription (`sk-ant-oat...`) or API key (`sk-ant-api...`). |
| `CODEX_TOKEN_<ID>` | `codex-chatgpt:<b64url auth.json>` ChatGPT login, or an OpenAI API key. |
| `GITHUB_TOKEN`, `GITLAB_TOKEN` | Hosted VCS, managed clones, `setup_host` env. |
| `BITBUCKET_EMAIL`, `BITBUCKET_TOKEN` | Bitbucket API and managed clones. |
| `JIRA_EMAIL`, `JIRA_TOKEN` | Jira tracker. |
| `OPENAI_API_KEY`, `GEMINI_API_KEY`, `MISTRAL_API_KEY`, `GROQ_API_KEY`, `XAI_API_KEY`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY` | Chat API providers. |
| `MCP_<NAME>_TOKEN` (any `MCP_*`) | Bearer secrets copied to `data/mcp/etc/secrets.json` when referenced. |

Environment variables read by code: `DAT_ROOT`, `DAT_PROFILE`, `HOME`; in the gateway
`DAT_MCP_ETC`, `DAT_MCP_GRANTS`, `DAT_MCP_OAUTH`, `DAT_MCP_AUDIT`.

## Data

| Path | Written by | Notes |
|---|---|---|
| `.env` | `save_secret`, `credentials-add.sh`, `chatgpt_auth` refresh | 0600, atomic rename. |
| `config/active_profile` | settings `profile` | Plain name. |
| `config/local/<p>/profile.yaml`, `repos.yaml` | settings `save`, `reset`, `overlay`, `workers-save`, `remote_cli` | Diff vs team file; `remote:` writes are 0600. |
| `config/local/<p>/mcp.yaml` | `mcp::add`, `allow_tools`, settings `overlay` | `mcp/` writes 0600 in a 0700 dir; `overlay` keeps the mode. |
| `config/credentials.yaml` | `save_secret` (keeps ids in sync) | Only if it already exists. |
| `data/settings.lock` | `settings_lock` | flock. |
| `data/repos/<vcs>[/<host-port>]/<remote>.git` | `ensure_source` | Bare managed clones. |
| `skills/<name>/SKILL.md` | settings `skill` (Chat "Save skill") | Tracked; chat mounts every skill not in `skills_off`. |
| `data/worktrees/chat/<repo>` | `chat::checkout_all` | Base-branch worktrees, branch `dat-chat`. |
| `data/proxy/allow/<key>` | chat, runner | Per-container egress allowlist; removed on cleanup. |
| `data/mcp/.lock` | `mcp::lock` | flock. |
| `data/mcp/etc/{gateway.json,secrets.json,host.token,<s>.ca.pem}` | `ensure_gateway`, `prefetch` | 0600 in 0700 dir; mounted `:ro`. |
| `data/mcp/grants/<key>.json` | `grant_for`, `chat_grant`, `activate_worker_grant` | 0600; swept when expired; a worker job's is deleted at revoke. |
| `data/mcp/worker/<id>.json` | `worker_grant`, `probe_grant`, `bind_worker_grant`, `activate_worker_grant` | 0600 `WorkerGrant` record with the key; the run's `RemoteOp.mcp_grant` names only `<id>`. Swept when expired, or 7 days after creation if never started. |
| `data/mcp/oauth/<s>.json` | gateway only | 0600 (umask 077 + explicit mode). |
| `data/mcp/audit/<job>.jsonl`, `_unknown.jsonl` | gateway only | Append-only. |
| `data/mcp/restart_pending` | `ensure_gateway` | New image id waiting for grants to expire. |
| `packages/<id>/` | settings `install` | Manifest, prompts, `source.json`. |

DB (`data/state.db`): chat writes credential state (`db::save_cred_state`, quota
signals via `pool::apply`); MCP preparation opens/closes `inbox` items with keys
`mcp:<server>` and kinds `mcp_down`, `mcp_login`; settings reads `issues` to block
changes under unfinished runs. Schema: [01-orchestrator.md](01-orchestrator.md).

## Limits and failure modes

- Unknown keys in `profile.yaml` and `repos.yaml` are ignored (no `deny_unknown_fields` on `Profile`/`Repo`), except inside `stack` and `workers`. `mcp.yaml` rejects unknown keys.
- `settings::revision` does not hash any `mcp.yaml`; a changed mcp.yaml is picked up at the next `ensure_gateway` (job start, chat, `dat mcp` commands), not by the serve reload.
- The `overlay` action does not check unfinished runs before changing repos (marked `ponytail:` in code).
- Two dat processes refreshing the same ChatGPT login at once can collide (in-process mutex only).
- `provider_token` silently returns `None` when `gh`/`glab` is missing or not logged in.
- Chat resends the full history every turn; a reply is cut after 600 s. Concurrent chats may race on the same chat worktree; the loser keeps a stale copy.
- A chosen chat subscription is tried once; out of quota means an error, not a fallback.
- Chat MCP is Claude only and every listed tool of each chosen server is granted (100 calls, 15 min).
- One `dat-mcp` container per machine. A second checkout gets 401 on `/reload` (different host token), see `scripts/mcp-e2e.sh`.
- Gateway call counters live in memory; a gateway restart resets budgets.
- An upstream whose tool list cannot be fetched denies every call (fail closed). A tool that drops its read-only hint disappears unless marked `read_only`/`write`.
- Redaction skips secrets shorter than 8 bytes.
- `_unknown.jsonl` drops lines beyond 60 per minute.
- A new `dat/mcp` image, or an older gateway layout without 8782, is applied only once no grant is live (`restart_pending`); until then worker calls fail with "not made".
- Worker forwarding: request and reply bodies up to 16 MiB (`FWD_BODY_MAX`; 413 above), 4 calls in flight per job on both sides, a call is never resent: a break after it left gives the agent `OUTCOME_UNKNOWN` (-32001). The forwarder waits 100 s for the daemon, the daemon 95 s for the laptop, the laptop the server's `timeout_secs` + 30 s.
- OAuth: refresh after a newer login is discarded; `invalid_client`, `unauthorized_client`, or auth required without refresh token sets `needs_login`; the gateway stops dialing until `dat mcp login`.
- Settings `save` refuses: profile changed since load, unknown tracker, non-HTTPS or credentialed URLs, duplicate or invalid repo names, remote not `a/b`, repo change with unfinished runs.

## Tests

Run with `cargo test -p dat` and `cargo test -p dat-mcp`.

- `config.rs` `secrets_tests`: `.env` parsing and credential discovery, ChatGPT login copy without refresh token, `token_var` never refreshes, usage mapping.
- `profile/` tests: layering and render, workers and remote only in the local layer, worker validation (shared fixture `tests/fixtures/workers/cases.json`), stack validation, `from` file permissions, byte sizes, repo JSON round trip.
- `settings/` tests: workers splice and revision guard, secrets private and not echoed (`secrets_are_private_not_echoed_and_cannot_inject_other_keys`), save preserves repo commands, reset keeps workers and remote, lock ordering, GitLab URL normalization, chat overlay rollback, credential pool sync, package installer, doctor tmux/MCP/box rows, subnet overlap.
- `chat.rs` tests: transcript format, subscription choice and rotation, hardened `docker run` args for Claude, Codex and MCP, Codex prompt.
- `mcp/` tests: add/allow/chat grant, OAuth callback parsing, resolve and validate, layered mcp.yaml, hardened gateway args, grant sweep, relative prefetch times, RFC 3339, host token 0600, `ca_file` resolution, `settle`, read-only `status`.
- `crates/core/src/mcp.rs` tests: spec example parse, auth wire forms and rejections, JSON round trip, forwarder headers, error ids and `Debug` hiding the key (`forwarder_wire_and_errors` [core/src/mcp.rs:277](../../crates/core/src/mcp.rs#L277)).
- `mcp/` worker grant tests: recorded first and live only from the job's start, revoke keeps a record whose grant file won't go, unknown server refused, records swept (`a_worker_grant_is_recorded_first_and_lives_only_from_the_jobs_start` and following); `an_older_gateway_layout_is_outdated`.
- Gateway unit tests: `grants.rs`, `audit.rs`, `cap.rs` (truncation, redaction forms), `limits.rs` (defaults, clamps, units, overflow).
- `crates/mcp-gateway/tests/gateway.rs` (with `tests/fake`): grants enforced, exposure and `deny_args`, upstream down, fail closed, host listener auth, OAuth login/refresh/needs_login, reprobe, timeout bound, bad `ca_file`, agent listener body limit (`agent_listener_takes_requests_up_to_the_forwarders_limit` [gateway.rs:110](../../crates/mcp-gateway/tests/gateway.rs#L110)); `loki_fixture` needs `DAT_MCP_FIXTURE_URL` (`scripts/mcp-e2e.sh --gateway-tests`).
- `crates/mcp-gateway/tests/forward.rs`: allowed headers only, 405/404/408/413 answered by the forwarder itself, a daemon that hangs up, never reads, or sends a garbled, unterminated or over-long line gives `OUTCOME_UNKNOWN`, `probe` counts tools ([forward.rs:44](../../crates/mcp-gateway/tests/forward.rs#L44)-[forward.rs:173](../../crates/mcp-gateway/tests/forward.rs#L173)). Worker-side routing and relay tests are listed in [04-workers.md](04-workers.md#tests).
- Manual: `scripts/mcp-e2e.sh`, `scripts/mcp-gateway-probe.sh`, `scripts/mcp-spike.sh`, `scripts/credentials-test.sh`.

## Doc drift

- `.env.example` and README ("an agent container gets exactly one secret, its Claude token ... as `CLAUDE_CODE_OAUTH_TOKEN`"): code may pass `ANTHROPIC_API_KEY`, `CODEX_API_KEY` or `CODEX_AUTH_JSON` instead, and MCP jobs also get `DAT_MCP_KEY` (a grant key, not an upstream secret). `.env.example` also omits `CODEX_TOKEN_*`, chat provider keys and `MCP_*_TOKEN`.
- `docs/HOW_IT_WORKS.md` Checkouts: managed clone path is `data/repos/<vcs>/<owner>/<repo>.git` only without `api_url`; with it the path gains a `<host>-<port>` segment.
- `docs/HOW_IT_WORKS.md` Configuration layers: lists only `profile.yaml`/`repos.yaml`; `mcp.yaml` is layered the same way but is not in the reload hash.
- `profiles/default/profile.yaml` sets `plan_review.multi_repo` and `findings.nit_batch_threshold`; no struct field reads them, so they are silently ignored.
- `docs/features/chat.md` does not mention Codex (ChatGPT) subscriptions, MCP servers in chat, or settings proposals (`dat-config:` blocks). In code, `CONFIG_NOTE` says secrets are set under "Settings -> Connections" while doctor messages say "Settings → Secrets".
