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
    secrets: Vec<SecretRef>,            // box-only dev files; model credential is injected by the proxy
}
```

## Kinds
| Kind | Provides | Egress | Mounts |
|---|---|---|---|
| `repo` | Worktree of the run's branch | Model API via the proxy (credential injected, foreign keys refused); registries only through the read-only caching mirror | Worktree (rw for implementer, ro for reviewers), `/job` |
| `box` | `repo` + the project's docker compose stack running, agent shell into it | Same + stack-internal network | Same + stack volumes, box-only secrets (dev/test only) |
| `own-site-crawl` | Headless browser pointed at the project's site (preview/UAT URL or the box's app) | That site + model API | `/job`; worktree read-only if the role needs both |
| `web-crawl` | Headless browser for the open web | Allowlist per job, or broad web with **no private mounts** | `/job` only, never repo or kb |
| `chat` | Read-only repos, scratch dir | Model API | Repos ro, scratch rw |

`web-crawl` never has private code: it reads untrusted pages, so it must not also hold private
data (threat model #2). Results come back as JSON for another job to use.

## Gates
Deterministic checks run as code in the `repo`/`box` runtime: `test`, `lint`, `typecheck`,
`build` from the repo's profile entry, never from files the agent edited. Red-test check before
implementation (tests must fail first) when the repo has a test gate.

The command comes from the profile, but it still runs repo files (package.json scripts, test and
CI config, lockfiles). An agent edit to any file a gate executes becomes a **local-review
finding** the member sees before approving (threat model #12).

## Lifecycle
1. Placement picks a compute unit ([compute-units.md](compute-units.md)).
2. Worktree created or synced on that unit; base SHA recorded.
3. Runtime started in a named session; job input written to `/job/input.json`.
4. Output parsed and validated against the role's schema (untrusted input).
5. Runtime removed; worktree kept until the run ends (+ retention, **(confirm)** 7 days after DONE).

## Port from `main`
`runner.rs` (job runs, stream parsing), `stack.rs` (boxes, compose overrides, egress, admission
limits), `boxshell/`, `gates.rs`, `crates/proxy`, `git.rs` (worktrees). Split `stack.rs` along
naming / admit / egress / images / compose.

## Open questions
- Browser: Playwright in an image (as `main`'s worker Playwright image) assumed.
- Does `own-site-crawl` against a deployed preview need VC CI evidence first? Assumed yes.
