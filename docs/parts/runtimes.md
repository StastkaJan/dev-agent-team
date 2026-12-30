# Sandboxed runtimes

VISION part 5.

## Responsibility
Give one job an isolated place to work, with exactly the files, tools, network and secrets its
role needs, on whichever compute unit it was placed. A runtime kind declares what it provides;
workflows ask for capabilities, not mechanics.

```rust
struct RuntimeSpec {
    kind: Kind,                         // Repo | Box | OwnSiteCrawl | WebCrawl | Chat
    image: ImageRef,                    // pinned digest
    mounts: Vec<Mount>,                 // worktree rw/ro, /job, /kb, assets
    egress: Allowlist,                  // hosts; default deny
    tools: Vec<String>,                 // agent CLI tools allowed
    gateway_grants: Vec<Grant>,         // MCP tools incl. knowledge
    limits: Limits,                     // cpu, memory, wall clock
    env: Vec<(EnvName, String)>,        // repo `env` (ADR 0028); reserved names unrepresentable
    secrets: Vec<SecretRef>,            // box-only dev files and `secret_env` for gates/box; model credential is injected by the proxy
}
```

Not built (2026-12-30): the proxy injecting the model credential (it is in the job's environment,
[ADR 0012](../adr/0012-accepted-risk-model-channel.md)) and refusing foreign keys; the mirror
serves only the private registries a repo declares.

## Kinds
| Kind | Provides | Egress | Mounts |
|---|---|---|---|
| `repo` | Worktree of the run's branch | Model API via the proxy (credential injected, foreign keys refused); registries only through the read-only caching mirror | Worktree (rw for implementer, ro for reviewers), `/job` |
| `box` | `repo` + the project's docker compose stack running, agent shell into it | Same + stack-internal network | Same + stack volumes, box-only secrets (dev/test only) |
| `own-site-crawl` | Headless browser pointed at the project's site (preview/UAT URL or the box's app), or real pages served the run's build (`uat.local`) | That site, or the profile's `uat.local.page_hosts` + `uat.allow_hosts`; model API | `/job`; worktree read-only if the role needs both; `uat` in `local` mode: mount `built` |
| `web-crawl` | Headless browser for the open web | Allowlist per job, or broad web with **no private mounts** | `/job` only, never repo or kb |
| `chat` | Read-only repos, scratch dir | Model API | Repos ro, scratch rw |

`web-crawl` never has private code: it reads untrusted pages, so it must not also hold private
data (threat model #2). Exception: the roles that write code may open the ticket's own site with a
writable worktree ([ADR 0040](../adr/0040-implementer-opens-the-site.md)), an accepted risk. Results come back as JSON for another job to use. The `uat` role's
staging mode runs here with an allowlist and the repo skill's text in the job input, never a
mount ([ADR 0030](../adr/0030-browser-check-both-tracks.md)).

**Agent terminal:** from Terminals the member can open an interactive Claude or Codex in a
`repo`-like runtime (same hardening, proxy and mounts as an implementer, the chosen folder at
`/work`) inside a named session. It is the member's own tool: no intents, no gates.

## Mounts per role
| Mode | `/work` | Used by |
|---|---|---|
| `rw` | Worktree read-write, the role's read-only sub-paths mounted read-only | `implementer` (`{tests}` ro), `test_author` (`{src}` ro), `lead` |
| `ro` | Worktree read-only, the role's writable sub-paths read-write | reviewers, `scout`, `manager`, `verifier` |
| `none` | No worktree, no refs | `log_checker`, crawl roles |
| `built` | Only the build output directory, read-only; no refs | `uat` in `local` mode |

Every role with a worktree also gets the common git dir read-only and `/refs/<repo>` (read-only
checkouts of the profile's other repos). `{src}` and `{tests}` come from the repo's `layout`.

**Layout** (from `main`, 2026-11-11): directories (`{src: src, tests: tests}`, the default; the
mounts enforce the split) or tests beside the code (`{src: '.', tests: '**/*_test.go'}`). A glob
can't be a mount, so after each job (and each `dat-box` call) the guard puts back the role's
changes to the other role's files (edits, new files, deletions, renames, at any depth) and the
role's next job gets the redacted `put_back` list. The implementer's `.gitignore` edits stay only
when they can't make git ignore anything (negations, comments, removed rules). Limit: the
`test_author` writes only files matching the glob, so fixtures outside it (`testdata/`, a config a
test loads) go through the implementer via the plan. The guard treats the tree as untrusted:
every git call on it is time-bounded, and FIFO `.gitignore`/`.gitattributes` files are removed
first so git can't block; a killed command's index lock is cleared.

## Box
A `box` is a container under Sysbox (`sysbox-runc`) running its own `dockerd`, one per run, with
the worktree at `/work` and the repo's compose stack (or Dockerfile image) inside; gates run as
`compose exec`. Sysbox is Linux-only, so a compute unit offers `box` only when Sysbox is present
(Linux, or WSL2 when `dat doctor`'s Sysbox probe starts a test box); other units take `repo` and `chat` jobs.

| Topic | Rule (from `main`) |
|---|---|
| Network | Internal network per box. `proxy` (default): uplink is the egress proxy with a per-box key and allowlist. `open`: an egress container NATs to the internet, dropping private ranges and host addresses. `open` is set only in the profile's repo entry and is listed in the review evidence ([ADR 0020](../adr/0020-box-open-network-mode.md), threat model #24) |
| Admission | Box memory against `boxes.memory_budget` (default half of RAM) and `boxes.max` (2); no fit → wait, polled every 15 s, give up after 2 h; never fits → escalation |
| Setup | Preload images (copy from the host, or build in the box when the branch changed the context), `prepare`, compose up; a `ready` marker written last; boxes without it are never reused |
| Failures | Branch-caused setup failure → failed gate `box` the agent fixes; machine-side failure → escalation |
| Secrets | `files:` mounts git-ignored dev/test files read-only (threat model #1) |
| Variables | Repo `env` and `secret_env` set in `prepare`, compose and every gate `exec`; agent jobs get `env` only ([ADR 0028](../adr/0028-per-repo-env-variables.md)) |
| Private registries | Declared as `registries:` in the profile's repo entry; the mirror holds the read-only token and serves them only to that repo's jobs; the box sees the mirror URL without a token. Git dependencies are not supported ([ADR 0023](../adr/0023-private-registries-via-mirror.md), threat model #25) |
| Sweeps | After setup and every gate: `chown` `/work` back to the member and drop setuid/setgid; a setuid file left after a sweep fails the step |
| Teardown | When the run leaves gate states; reaper every 60 s; a dirty worktree after teardown gets a fixer box, else escalation |
| Cache | Per-repo inner Docker cache volumes, leased to one box at a time |
| Timeouts | Gate 3600 s then kill by marker; compose up 900 s; image load 1800 s |

**Agent box shell** (`stack.agent_shell: true`): the job gets a socket; `dat-box` in the image
sends one shell command per call, run in the box under the same lock as gates, output redacted
and capped (1 MiB). Afterwards the guard restores any file under the role's read-only paths the
command changed.

## Gates
Deterministic checks run as code in the `repo`/`box` runtime: `test`, `lint`, `typecheck`,
`build` from the repo's profile entry, never from files the agent edited. Red-test check before
implementation (tests must fail first) when the repo has a test gate. `setup` (and `setup_host`,
on the machine, 900 s cap) reruns only when the dependency stamp changes, so an agent editing a
manifest triggers it. Agents get the last 6000 bytes of gate output; gate errors are scrubbed of
mounted secret values. Repos without a stack run gates in a gate container behind the proxy.

The command comes from the profile, but it still runs repo files (package.json scripts, test and
CI config, lockfiles). An agent edit to any file a gate executes becomes a **local-review
finding** the member sees before approving (threat model #12).

## Lifecycle
1. Placement picks a compute unit ([compute-units.md](compute-units.md)).
2. Worktree created or synced on that unit; base SHA recorded.
3. Runtime started in a named session; job input written to `/job/input.json`.
4. Output parsed and validated against the role's schema (untrusted input).
5. Runtime removed; worktree kept until the run ends (+ 7 days after Done, then a `cleanup` effect).

## Agent CLI invocation
One function in the runner builds the agent command from the role definition; nothing else
assembles CLI arguments (the same command builder the secrets-not-in-argv test covers). Model ID
and effort are not secrets, so they go on the command line.

| CLI | Command | Status |
|---|---|---|
| Claude | `claude -p --model <role.model> --effort <role.effort> --output-format stream-json --verbose` | Confirmed 2026-11-15 on Claude Code 2.1.316: `--model` takes a full model ID, `--effort` takes `low`…`max` |
| Codex | `codex exec -m <role.model> -c model_reasoning_effort=<mapped>` | Unconfirmed; the M1 CLI spike settles the flags and the effort mapping |

- **No fallback model.** The runner never passes `--fallback-model` or an alias. An overloaded or
  unavailable model fails the job into the normal retry and `quota` handling; it never runs on
  another model.
- **Effort mapping:** one table in the runner maps the role's `effort` to each CLI's levels.
  `package check` refuses an `effort` the role's CLI has no level for; nothing is rounded silently.
- **Stream checks** (Claude stream fields confirmed 2026-11-15):
  - `system/init.model` and every `assistant` event's `message.model` must equal `role.model`.
    A mismatch fails the job; its output is never parsed or stored as a result.
  - `system/init` also lists `mcp_servers`, `plugins`, `skills` and `agents`. Each must equal what
    the job was given (gateway grants, pinned skills, approved hooks). Anything extra fails the
    job at `init`, before its first tool call.
  - The models in `result.modelUsage` go to `usage`; the CLI may list helper models there, so
    they are recorded, not checked.
  - The stream doesn't report the effort it applied (only `per_turn_effort_active`), so
    `jobs.effort` records the requested value.

## Port from `main`
`runner/` (job runs, stream parsing), `stack/` (boxes, compose overrides, egress, admission
limits), `boxshell/`, `gates.rs`, `crates/proxy`, `git/` (worktrees), `agent_term.rs`, `images/`, `dat doctor`'s box
checks (Sysbox registered, `nosuid,nodev` worktree mount, budget fit, preload images present).
Split `stack.rs` along naming / admit / egress / images / compose.

## Decisions (decided 2026-11-10)
- Browser: Playwright in an image, ported from `main`'s `agent-playwright`.
- A crawl against a deployed preview or staging build (`own-site-crawl` or `web-crawl`) starts only once CI is green on that SHA.
