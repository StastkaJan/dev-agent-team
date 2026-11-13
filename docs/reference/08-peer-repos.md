# Peer repos and their sandboxing

How one run works across several repositories: a primary repo plus peers whose stacks run in the same box, read-only or writable, and what each agent job can see and change.

## High level

A run always has one primary repo (`Ctx.repo`): it gets the run's worktree, branch and MR, as in a
single-repo run. A peer is another configured repo with a compose `stack:` that the run brings up
in its own box beside the primary's stack, sharing one inner Docker and its networks
([peers.rs:9](../../crates/dat/src/peers.rs#L9) `Peer`). The refiner picks the peers per ticket; the starter
(`dat start --peer/--no-peers`, the app's start dialog) and the requester (`peers:` answers) can
override the pick. Every run with peers pauses at plan review.

A peer starts **read-only**: a detached checkout at a recorded commit (`Peer.sha`), refreshed to its
branch's head only at refresh points, never committed. A plan chunk may name a peer in `repo`; when
the requester approves that plan, the peer becomes **writable** (`Peer.state` is set): it gets its
own run branch, worktree state, gates, push and MR, exactly like the primary's (`RepoState`). The
same plan approval is where a requester can still say `readonly: <repo>`.

The whole run (primary, read-only and writable peers) lives on one machine: this one or a LAN
worker. What stops an agent from changing a repo it shouldn't is partly mounts (what a job's
container sees and how) and partly flow checks (which repo a chunk may target, which repo gets
committed and pushed). The box mounts every checkout read-write, so services in it can write any of
them; a job's box shell puts every checkout but its target's back after each call.

```mermaid
flowchart LR
  REF["refiner: repo + peers"] --> TRI["triage: refiner_peers / set_peers"]
  ST["dat start --peer repo@branch:rw / --no-peers"] --> TRI
  ANS["answer peers: ... / readonly: repo"] --> TRI
  TRI --> CO["ensure_peer_checkouts: detached peer worktrees"]
  CO --> BOX["one box: /work + /peers/repo, one compose project each"]
  CO --> PL["planning: manager sees repos, chunks name repo"]
  PL --> CHK["check_plan_repos + refuse_writable"]
  CHK --> PR["PLAN_REVIEW (always with peers)"]
  PR -->|approve| SW["make_writable: run branch in each targeted peer"]
  SW --> CH["chunks: jobs and gates in the chunk's repo"]
  CH --> GE["green_everywhere, self-review per repo"]
  GE --> RB["rebase each writable repo onto its MR target"]
  RB --> PUB["publish_all: one linked MR per repo"]
  PUB --> MON["CI, ready, monitor every MR; merged/closed repos freeze"]
```

## Concepts

| Term | Meaning |
|---|---|
| primary | The run's repo (`Ctx.repo`); its per-repo state is `Ctx.main`, flattened into `Ctx` so old run records load unchanged ([flow.rs:204](../../crates/dat/src/flow.rs#L204)). Mounted at `/work` in the box. |
| peer | [peers.rs:9](../../crates/dat/src/peers.rs#L9) `Peer { repo, ref, sha, rw, readonly, state }` in `Ctx.peers`. Must be a configured repo with a compose `stack:`, a valid compose project name, not the primary, listed once; the primary needs a compose stack too ([peers.rs:128](../../crates/dat/src/peers.rs#L128) `validate`). |
| `ref` | The peer branch the run follows (read-only) or its MR target (writable). Empty means the repo's base branch, written back at the first checkout ([flow.rs:1920](../../crates/dat/src/flow.rs#L1920) `resolve_peer`). |
| `sha` | The commit the peer's checkout is at; set at checkout, moved at refresh points. |
| read-only peer | `state == None`. A detached worktree `data/worktrees/peers/<repo>/<key>`, never committed or pushed. |
| writable peer | `state == Some(RepoState)` ([flow.rs:230](../../crates/dat/src/flow.rs#L230)); writable ⇔ `state.is_some()` ([peers.rs:213](../../crates/dat/src/peers.rs#L213) `is_writable`). Same worktree path, now on the run branch `profile.branch(key)`. |
| `rw` | `--peer <repo>:rw` or `peers: <repo>:rw`: pre-marked writable; the switch happens at the first plan approval anyway. |
| `readonly` | `readonly: <repo>` answered: the peer stays read-only for the rest of the run; a chunk naming it is rejected. |
| `peers_fixed` | Set by `--peer`, `--no-peers` or a `peers:` answer: the refiner no longer chooses. |
| chunk repo | `chunk.repo` in the manager's plan, default the primary ([flow.rs:4554](../../crates/dat/src/flow.rs#L4554) `chunk_repo_of`); the running chunk's is `Ctx.chunk_repo` (`None` = primary). |
| work repo | The repo jobs and chunk gates work in now: `chunk_repo`, else the primary ([flow.rs:4549](../../crates/dat/src/flow.rs#L4549) `work_repo`). |
| `peers_green` | Peer shas at the last all-green Green gate of the primary: what "Tested with" reports. |
| frozen repo | A writable repo whose MR is merged or closed (`RepoState.merged/closed`): no chunk, rebase, push or gate for it afterwards ([flow.rs:300](../../crates/dat/src/flow.rs#L300) `active_repos`). |

## Components

```mermaid
flowchart TB
  subgraph Laptop["Run owner (dat serve)"]
    FL["flow.rs: Ctx, RepoState, Peer.state"]
    PE["peers.rs: parse, validate, from_refiner, tested_with"]
    MAIN["main.rs: start --peer, stack gate --peer"]
    REV["review.rs: self-review per writable repo"]
    API["crates/api review.rs: per-repo diffs"]
  end
  subgraph Exec["Executor (local or worker daemon)"]
    LE["LocalExecutor: prepare_peer_worktrees, refresh_peer, gate"]
    RUN["runner.rs: agent container mounts"]
    STK["stack.rs: Checkout list, box, check_peers, refresh_peer"]
    BS["boxshell: dat-box --repo"]
  end
  FL --> PE
  MAIN --> PE
  FL --> LE
  FL --> REV
  LE --> RUN
  LE --> STK
  BS --> STK
  API --> FL
```

- `peers.rs`: the model and pure helpers (parsing `--peer`/answers, validation, the refiner filter, worktree paths, "Tested with", the down check).
- `flow.rs`: every decision about peers: choosing them, checkouts and refreshes, which repo a chunk works in, the switch to writable, per-repo gates, rebase, publish, CI and monitoring.
- `stack.rs`: the box with one `Checkout` per repo ([stack.rs:195](../../crates/dat/src/stack.rs#L195)), gate targets, peer health and the in-box refresh. Box internals are in [03-stacks-and-boxes.md](03-stacks-and-boxes.md#peer-repos).
- `runner.rs`: which checkouts an agent container mounts, and how.
- `worker/daemon.rs`, `executor.rs`: peer worktrees and refreshes on a worker (protocol 6, [04-workers.md](04-workers.md)).

## Module reference

### crates/dat/src/peers.rs

- `Peer` [peers.rs:9](../../crates/dat/src/peers.rs#L9), `PeerArg` [peers.rs:26](../../crates/dat/src/peers.rs#L26), `parse_arg` (`repo[@branch][:rw]`) [peers.rs:33](../../crates/dat/src/peers.rs#L33).
- Answers: `parse_readonly` (`readonly: <repo>`) [peers.rs:53](../../crates/dat/src/peers.rs#L53), `parse_answer` (`peers: none` / `peers: a, b@x`) [peers.rs:83](../../crates/dat/src/peers.rs#L83), `cant_drop` (the refusal for a writable peer) [peers.rs:66](../../crates/dat/src/peers.rs#L66), `plan_line` (`MRs in: … · running only: …`) [peers.rs:72](../../crates/dat/src/peers.rs#L72).
- Validation: `name_ok` (compose project names) [peers.rs:95](../../crates/dat/src/peers.rs#L95), `check_known` [peers.rs:109](../../crates/dat/src/peers.rs#L109), `validate` [peers.rs:128](../../crates/dat/src/peers.rs#L128), `candidates` (what the refiner may pick) [peers.rs:144](../../crates/dat/src/peers.rs#L144).
- `from_refiner` [peers.rs:165](../../crates/dat/src/peers.rs#L165): a fixed set stays (an invalid one becomes a question); otherwise the refiner's valid picks, each dropped entry with why; a peer kept on the same branch keeps its checkout; a writable peer is never dropped or moved to another branch.
- Paths: `worktree` (`data/worktrees/peers/<repo>/<key>`) [peers.rs:221](../../crates/dat/src/peers.rs#L221), `worktree_beside` (the same beside a worker's primary worktree) [peers.rs:227](../../crates/dat/src/peers.rs#L227), `stale_worktrees` (real directories only) [peers.rs:232](../../crates/dat/src/peers.rs#L232).
- Reporting: `shas` [peers.rs:244](../../crates/dat/src/peers.rs#L244), `moved_note` [peers.rs:253](../../crates/dat/src/peers.rs#L253), `tested_with` [peers.rs:264](../../crates/dat/src/peers.rs#L264), `describe` [peers.rs:277](../../crates/dat/src/peers.rs#L277).
- Health: `peer_down` over `compose ps -a --format json` [peers.rs:309](../../crates/dat/src/peers.rs#L309).

### crates/dat/src/flow.rs

- State: `Ctx.peers`, `peers_fixed`, `peers_green`, `chunk_repo` [flow.rs:143](../../crates/dat/src/flow.rs#L143); `RepoState` [flow.rs:230](../../crates/dat/src/flow.rs#L230); `Ctx::repos` (primary first, then writable peers) [flow.rs:280](../../crates/dat/src/flow.rs#L280), `active_repos` [flow.rs:300](../../crates/dat/src/flow.rs#L300).
- Choosing: triage passes `peer_repos` to the refiner [flow.rs:2099](../../crates/dat/src/flow.rs#L2099); `refiner_peers` [flow.rs:2077](../../crates/dat/src/flow.rs#L2077); `answer_peers` [flow.rs:1825](../../crates/dat/src/flow.rs#L1825); `answer_readonly` [flow.rs:1848](../../crates/dat/src/flow.rs#L1848); `set_peers` (the only writer after the start; a changed set tears the box down, resets baselines and sets `peers_stale`) [flow.rs:1876](../../crates/dat/src/flow.rs#L1876); the answers are parsed in `waiting_for_me` [flow.rs:1776](../../crates/dat/src/flow.rs#L1776).
- Checkouts: `resolve_peer` [flow.rs:1920](../../crates/dat/src/flow.rs#L1920), `ensure_peer_checkouts` (prunes dropped peers' worktrees: locally from disk, on a worker once per `peers_stale` through `prepare_peer_worktrees`, even when no peer needs a checkout) [flow.rs:1949](../../crates/dat/src/flow.rs#L1949), `checkout_peers_on_worker` [flow.rs:2000](../../crates/dat/src/flow.rs#L2000), `refresh_peers` [flow.rs:2026](../../crates/dat/src/flow.rs#L2026), `sync_peers` [flow.rs:3258](../../crates/dat/src/flow.rs#L3258).
- Planning: `repos_json` (each repo's role for the manager) [flow.rs:2309](../../crates/dat/src/flow.rs#L2309), `check_plan_repos` [flow.rs:4561](../../crates/dat/src/flow.rs#L4561), `plan_repos` [flow.rs:4594](../../crates/dat/src/flow.rs#L4594), `switched` [flow.rs:4603](../../crates/dat/src/flow.rs#L4603), `refuse_writable` [flow.rs:2393](../../crates/dat/src/flow.rs#L2393), `plan_review_card` [flow.rs:2331](../../crates/dat/src/flow.rs#L2331).
- The switch: `make_writable` [flow.rs:2408](../../crates/dat/src/flow.rs#L2408), called first in `chunks` [flow.rs:2365](../../crates/dat/src/flow.rs#L2365); `red_baseline_note` [flow.rs:4609](../../crates/dat/src/flow.rs#L4609).
- Work repo: `work` (errs for a read-only repo) [flow.rs:1023](../../crates/dat/src/flow.rs#L1023), `work_opt` [flow.rs:1033](../../crates/dat/src/flow.rs#L1033), `enter_chunk_repo` / `set_chunk_repo` [flow.rs:4528](../../crates/dat/src/flow.rs#L4528), `work_repo` [flow.rs:4549](../../crates/dat/src/flow.rs#L4549), `add_peer_context` [flow.rs:4500](../../crates/dat/src/flow.rs#L4500), `writable_worktrees` [flow.rs:4544](../../crates/dat/src/flow.rs#L4544).
- Gates: `gate_spec` (checked-out peers only) [flow.rs:2863](../../crates/dat/src/flow.rs#L2863), `gate_spec_for` [flow.rs:2887](../../crates/dat/src/flow.rs#L2887), `run_gate_in` (sets `peers_green`, prefixes `moved_note`) [flow.rs:2903](../../crates/dat/src/flow.rs#L2903), `event_gate_in` [flow.rs:2932](../../crates/dat/src/flow.rs#L2932), `green_everywhere` [flow.rs:3572](../../crates/dat/src/flow.rs#L3572).
- Commits: `checkpoint` (commits in the job's worktree, fetches that repo back from a worker) [flow.rs:3194](../../crates/dat/src/flow.rs#L3194), `fetch_back` [flow.rs:3203](../../crates/dat/src/flow.rs#L3203).
- Publish: `rebase` [flow.rs:3594](../../crates/dat/src/flow.rs#L3594), `pr_draft` [flow.rs:3658](../../crates/dat/src/flow.rs#L3658), `publish_all` [flow.rs:3725](../../crates/dat/src/flow.rs#L3725), `linked` [flow.rs:3779](../../crates/dat/src/flow.rs#L3779), `publish_repo` [flow.rs:3793](../../crates/dat/src/flow.rs#L3793), `mr_for` [flow.rs:3809](../../crates/dat/src/flow.rs#L3809), `with_tested_with` [flow.rs:44](../../crates/dat/src/flow.rs#L44), `linked_body` [flow.rs:53](../../crates/dat/src/flow.rs#L53), `pr_monitor_all` [flow.rs:4120](../../crates/dat/src/flow.rs#L4120).
- Cleanup: `drop_safe_peer_branches` [flow.rs:520](../../crates/dat/src/flow.rs#L520), used by `drop_peer_branches` after DONE [flow.rs:906](../../crates/dat/src/flow.rs#L906) and by a re-run's `enqueue_with_package` [flow.rs:554](../../crates/dat/src/flow.rs#L554).
- Workers: `check_remote_peers` [flow.rs:707](../../crates/dat/src/flow.rs#L707).

### Other files

- [runner.rs:122](../../crates/dat/src/runner.rs#L122) `peer_checkouts` and the read-only `/peers/<repo>` mounts [runner.rs:208](../../crates/dat/src/runner.rs#L208).
- [stack.rs:195](../../crates/dat/src/stack.rs#L195) `Checkout`, [stack.rs:239](../../crates/dat/src/stack.rs#L239) `box_run_args` (every checkout mounted read-write in the box, [stack.rs:264](../../crates/dat/src/stack.rs#L264)), [stack.rs:934](../../crates/dat/src/stack.rs#L934) `target_peer`, [stack.rs:1400](../../crates/dat/src/stack.rs#L1400) `check_peers`, [stack.rs:1446](../../crates/dat/src/stack.rs#L1446) `refresh_peer`, [stack.rs:1542](../../crates/dat/src/stack.rs#L1542) `shell_checkout`, [stack.rs:1804](../../crates/dat/src/stack.rs#L1804) `checkouts`.
- [boxshell/mod.rs:804](../../crates/dat/src/boxshell/mod.rs#L804): `dat-box --repo` picks the checkout and its default service; [boxshell/mod.rs:106](../../crates/dat/src/boxshell/mod.rs#L106) tells agents about it.
- [agent_term.rs:112](../../crates/dat/src/agent_term.rs#L112): a terminal opens in a writable peer's worktree only ([agent_term.rs:123](../../crates/dat/src/agent_term.rs#L123) `writable_peer`).
- [main.rs:157](../../crates/dat/src/main.rs#L157) `dat start --peer/--no-peers`, [main.rs:1527](../../crates/dat/src/main.rs#L1527) `start_peers` (`:rw` refused for a light package), [main.rs:1510](../../crates/dat/src/main.rs#L1510) `gate_peers` (`dat stack gate --peer <repo>=<worktree>`).
- Workers: [executor.rs:90](../../crates/dat/src/executor.rs#L90) `PeerCheckout`, [executor.rs:773](../../crates/dat/src/executor.rs#L773) `prepare_peer_worktrees`, [executor.rs:898](../../crates/dat/src/executor.rs#L898) `refresh_peer`; daemon ops [daemon.rs:1725](../../crates/dat/src/worker/daemon.rs#L1725) `refresh_peer`, [daemon.rs:1735](../../crates/dat/src/worker/daemon.rs#L1735) `prepare_peer_worktrees`, gate peer checks [daemon.rs:1884](../../crates/dat/src/worker/daemon.rs#L1884), peer worktree ownership [daemon.rs:1457](../../crates/dat/src/worker/daemon.rs#L1457); `VERSION = 6` [proto.rs:17](../../crates/dat/src/worker/proto.rs#L17).
- Review: [review.rs:281](../../crates/dat/src/review.rs#L281) `self_review` (refresh point, one labelled diff per writable repo); `crates/api/src/review.rs` returns per-repo diffs for the app's repo switcher.

## Sandboxing and isolation

### What each job sees

```mermaid
flowchart LR
  subgraph Host["Run's machine: data/worktrees"]
    WP["KEY: primary worktree, run branch"]
    WR["peers/ro-repo/KEY: detached at sha"]
    WW["peers/rw-repo/KEY: run branch"]
    REFS["configured repos' git data"]
  end
  subgraph Job["Agent container, chunk in the primary"]
    J1["/work rw, layout paths ro"]
    J2["/peers/ro-repo ro"]
    J3["/peers/rw-repo ro"]
    J4["/refs/each-repo ro"]
    J5["/run/dat socket: dat-box"]
  end
  subgraph Job2["Agent container, chunk in rw-repo"]
    K1["/work rw = rw-repo"]
    K2["/peers/ro-repo ro"]
    K4["/refs/primary ro, read at the run branch"]
  end
  subgraph BoxC["Run's box: one dockerd"]
    B1["/work rw, project default"]
    B2["/peers/ro-repo rw, project ro-repo"]
    B3["/peers/rw-repo rw, project rw-repo"]
  end
  WP --> J1
  WR --> J2
  WW --> J3
  REFS --> J4
  WW --> K1
  WR --> K2
  REFS --> K4
  WP --> B1
  WR --> B2
  WW --> B3
  J5 -->|"dat-box --repo any checkout"| BoxC
```

| Who | Primary | Read-only peer | Writable peer | Enforced by |
|---|---|---|---|---|
| Job in a primary chunk (rw role) | `/work` rw, the role's read-only layout paths mounted ro or put back | `/peers/<repo>` ro | `/peers/<repo>` ro | mounts ([runner.rs:187](../../crates/dat/src/runner.rs#L187), [runner.rs:208](../../crates/dat/src/runner.rs#L208)) |
| Job in a peer chunk (rw role) | not mounted as a checkout; read at its run branch through `/refs/<primary>` | `/peers/<repo>` ro | its own worktree is `/work` rw; other writable peers `/peers/<repo>` ro | mounts; `work` errs for a repo without state ([flow.rs:1023](../../crates/dat/src/flow.rs#L1023)) |
| Read-only roles (scout, manager, reviewers) | `/work` ro | `/peers/<repo>` ro | `/peers/<repo>` ro | mounts |
| Every job with a workspace | `/refs/<repo>` ro: every configured repo's git data | same | same | mounts |
| Commands through `dat-box` (in the box) | `/work` rw | `/peers/<repo>` rw | `/peers/<repo>` rw | the box mounts every checkout read-write ([stack.rs:264](../../crates/dat/src/stack.rs#L264)); the gateway guards the target's read-only paths and puts every other checkout back whole after each call and at the close ([boxshell/mod.rs:597](../../crates/dat/src/boxshell/mod.rs#L597)) |
| Box services (compose) | rw | rw | rw | the same restore while a job's shell is open; between jobs nothing per repo |
| Gates | run the target repo's `commands` in its checkout and project | health-checked before each gate | own Setup/Tests/Green gates | `GateSpec.target` ([stack.rs:934](../../crates/dat/src/stack.rs#L934)) |
| Commits and push | the run branch | never | its run branch | flow: `checkpoint` commits only the job's worktree, `publish_*` pushes only repos with `RepoState` |
| Agent terminal (`dat term`) | yes | refused | allowed | [agent_term.rs:112](../../crates/dat/src/agent_term.rs#L112) |

Details:

- `peer_checkouts` finds the run's peer checkouts beside the job's worktree on disk
  (`<worktrees>/peers/*/<key>`, excluding the job's own), so the same rule works on a laptop and a
  worker. A run's jobs name their peers (`JobSpec.peers`, protocol 6), and only those are mounted:
  a checkout a dropped peer left on disk is not. From a peer's worktree it lists the other peers; the
  primary is never under `/peers` ([runner.rs:122](../../crates/dat/src/runner.rs#L122)).
- The job input of a peered run lists the other repos: each peer with its `path` (`/peers/<repo>`,
  the normal way to read it, also for roles without Bash) and a `read` command
  (`git -C /refs/<repo> show <at>:<path>`) for the committed revision: read-only peers at their
  `sha`, writable peers at their run branch, or on a worker at their last fetched-back commit
  (`synced_sha`). In a peer chunk the primary is listed too, with only `read`, at its run branch: it
  has no `/peers` checkout ([flow.rs:4500](../../crates/dat/src/flow.rs#L4500)). `prompts/_common.md` and
  `prompts/manager.md` say the same.
- The box shell's gateway guards the target's read-only paths (`Target::job_wt`) and, at its
  start, takes a whole-tree snapshot of every other checkout the box mounts (the primary in a peer
  chunk, every other peer). After each call, at the close and in a no-runtime drop, those go back
  to the job's start, tracked and untracked files; the call's `reverted` names them as
  `<repo>:<path>`. Each guarded checkout gets the shell marker, so after a crash the next gateway
  (or `settle_worktree` before a gate or git work) stops the box and resets it to HEAD; a failed
  close resets them all ([boxshell/mod.rs:212](../../crates/dat/src/boxshell/mod.rs#L212),
  [boxshell/mod.rs:332](../../crates/dat/src/boxshell/mod.rs#L332)). So a job's commands can't change another
  repo through the box, and a writable peer's next `commit_all` never adopts such a change. Box services writing a
  checkout between jobs are not covered; a read-only peer that is dirty is still reset at the next
  refresh point.
- Flow checks, not mounts, decide which repo may change at all: `check_plan_repos` rejects a chunk
  naming a repo not in the run, a peer kept `readonly` by request, or a frozen repo; `refuse_writable`
  rejects a peer chunk for a light package or a run continuing an existing MR. Both run on every
  manager plan (one retry with the reason as feedback, then the step fails) and again at the switch
  ([flow.rs:2286](../../crates/dat/src/flow.rs#L2286), [flow.rs:2413](../../crates/dat/src/flow.rs#L2413)).
  A chunk naming an ordinary read-only peer is not rejected: it is how a peer becomes writable,
  after the requester approved the plan that shows it.

### Local, worker, box

- **Local**: peer worktrees are made by the flow on the laptop (`git::prepare_detached` on the
  peer's managed clone), moved by `refresh_peer` through the local executor.
- **Worker**: the run is never split. The laptop resolves each peer's commit, ships it into the
  worker's bare clone (`sync_peers`), then the daemon makes or moves the peer worktrees
  (`prepare_peer_worktrees`, beside the worker's primary worktree) and refreshes them in the box
  (`refresh_peer` op). Each peer is checked like the primary (`check_remote_peers`: no
  `setup_host`), and the daemon checks every gate's peers (names, worktrees of the right repo, no
  `setup_host`, shipped `files:`, images). A writable peer's branch lives on the worker; its commits
  come back per repo into `refs/dat/run/<key>` of that repo's clone (`fetch_back`), and the laptop
  pushes. A worker still on an older protocol shows as incompatible until it is updated.
- **Box**: one box per run, one inner dockerd, one compose project per checkout (`-p <repo>` for
  peers), primary's network mode and admission, summed memory and cpus, union of egress, peer
  `files:` mounted read-only under `/peers/<repo>/<rel>`. See [03-stacks-and-boxes.md](03-stacks-and-boxes.md#peer-repos).

## Flows

### Choosing peers

```mermaid
flowchart TD
  S["dat start"] --> F{"--peer or --no-peers?"}
  F -- yes --> FX["Ctx.peers fixed, peers_fixed"]
  F -- no --> T["triage: refiner gets peer_repos"]
  FX --> T
  T --> RP["refiner_peers: from_refiner"]
  RP --> Q{"fixed set invalid?"}
  Q -- yes --> NI["question, NEEDS_INFO"]
  Q -- no --> SP["set_peers: same branch keeps its checkout; changed set tears the box down"]
  SP --> PLN["PLANNING"]
  NI --> A["answer peers: ... sets a fixed set"]
  A --> T
  PLN --> PRV["PLAN_REVIEW with peers and MRs line"]
  PRV -->|"peers: ..."| PLN
  PRV -->|"readonly: repo"| PLN
  PRV -->|approve| CHS["CHUNKS: make_writable"]
```

A `peers:` answer works in `NEEDS_INFO`, `PLAN_REVIEW` and `ESCALATED`; it validates the set, goes
through `set_peers`, sets `peers_fixed`, and returns to planning (plan review, escalated with a repo)
or triage ([flow.rs:1825](../../crates/dat/src/flow.rs#L1825)). A writable peer can't be dropped or moved to
another branch; the refusal says to answer `readonly: <repo>` before approval or stop the run.
`readonly: <repo>` works in `PLAN_REVIEW` and `ESCALATED`; on a writable peer with no commits yet
(a red Setup at the switch) it detaches the worktree and drops `state`
([flow.rs:1848](../../crates/dat/src/flow.rs#L1848)).

### A peered run, refiner to MR

```mermaid
sequenceDiagram
  participant R as refiner
  participant F as flow
  participant X as executor
  participant M as manager
  participant U as requester
  participant J as chunk jobs
  participant V as forge
  F->>R: issue, repos, peer_repos
  R-->>F: repo, peers
  F->>F: refiner_peers, set_peers
  F->>X: ensure_worktree, ensure_peer_checkouts
  X-->>F: worktrees, peer shas
  F->>X: Setup gate, Tests baseline in the primary
  F->>M: issue, brief, repos with roles, done_chunks
  M-->>F: chunks with repo, merge_order
  F->>F: check_plan_repos, refuse_writable
  F->>U: plan_review card, MRs in and running only
  U-->>F: approve
  F->>X: make_writable: refresh_peer, run branch at sha
  F->>X: peer Setup gate and Tests baseline
  loop each chunk
    F->>F: enter_chunk_repo
    F->>X: refresh_peers, read-only ones only
    F->>J: jobs with /work = chunk repo
    F->>X: red and green gates in the chunk repo
    F->>X: checkpoint in that worktree
  end
  F->>X: green_everywhere
  F->>X: self_review per writable repo
  F->>X: rebase each repo onto its target, refresh, green again
  F->>V: per repo: squash, push, find or create MR
  F->>V: update each body with Related MRs, Merge order, Tested with
  F->>V: CI, ready, one tracker comment, monitor each MR
```

### Peer lifecycle

```mermaid
stateDiagram-v2
  [*] --> chosen: refiner, --peer, peers answer
  chosen --> checked_out: ensure_peer_checkouts
  checked_out --> checked_out: refresh_peers moves sha
  checked_out --> readonly_kept: readonly answer
  checked_out --> writable: plan approved and chunk targets it, or rw
  writable --> writable: chunks commit on the run branch
  writable --> published: publish_repo, mr_for
  published --> frozen: MR merged or closed
  chosen --> [*]: dropped by peers answer
  checked_out --> [*]: dropped, worktree removed
  readonly_kept --> [*]: run done
  frozen --> [*]: run done, branch dropped
```

### Chunks and gates per repo

- `chunk` enters the chunk's repo at its first sub-step (`enter_chunk_repo`), then every job of the
  chunk gets that repo's worktree at `/work`, its layout and guard, and chunk gates run there
  ([flow.rs:3384](../../crates/dat/src/flow.rs#L3384)). Changing repo clears the put-back note.
  Planning, the scout and the manager always work in the primary.
- Refresh points: chunk start, a light round, self-review and after a rebase (pinned by
  `peers_refresh_only_at_the_refresh_points`, [flow.rs:7223](../../crates/dat/src/flow.rs#L7223)). A
  refresh moves each read-only peer whose branch moved or whose checkout isn't clean; writable peers
  are skipped ([flow.rs:2026](../../crates/dat/src/flow.rs#L2026)). A failed fetch keeps the commit and logs
  `peer_fetch_failed`; a failed refresh forgets `sha`, so the next point redoes the checkout.
- Before each gate the box checks every peer project; a down service gets one `up -d`, still down
  fails as a box failure naming the peer, never as the chunk's code.
- Every `gate` event of a peered run carries `peers: {repo: sha}`, and `repo` when there are
  writable peers. A green primary gate records `peers_green`; a failing gate after a peer moved since
  then starts with `<repo> moved <from>→<to> since the last green gate`
  ([flow.rs:2903](../../crates/dat/src/flow.rs#L2903)).
- With writable peers, every active repo's Green gate runs before code review, after a rebase and
  before the push; red sends the run to planning with `[<repo>]` feedback
  ([flow.rs:3572](../../crates/dat/src/flow.rs#L3572)).

### Push, MRs and cleanup

- `rebase` moves each active writable repo onto its newest MR target (the primary's base or
  continued PR branch, a peer's `ref`); a gone peer target escalates before anything moves; a
  conflict names the repo's worktree ([flow.rs:3594](../../crates/dat/src/flow.rs#L3594)).
- Without writable peers `pr_draft` is the single-repo path, plus "Tested with" in the MR body and
  the tracker comment ([flow.rs:3679](../../crates/dat/src/flow.rs#L3679), [flow.rs:4073](../../crates/dat/src/flow.rs#L4073)).
- With writable peers `publish_all` handles each active repo whose head moved past `base_sha`
  (a repo with no commits gets no MR), primary first: `pr_writer` in that repo, squash and push with
  its own lease, then an open MR found by source branch or a new one onto its target. Each step is
  saved, so a retry resumes. Last, every MR not `linked` gets its body with **Related MRs**,
  **Merge order** (from the plan) and **Tested with** (read-only peers only)
  ([flow.rs:3725](../../crates/dat/src/flow.rs#L3725), [flow.rs:3779](../../crates/dat/src/flow.rs#L3779)).
- `pr_ready_all` marks each MR ready and posts one tracker comment listing every MR, the merge order
  and the read-only peers it was tested with ([flow.rs:4031](../../crates/dat/src/flow.rs#L4031)).
  `pr_monitor_all` freezes a repo whose MR merged or closed and replans on new comments, naming the
  repo; DONE once no MR is open ([flow.rs:4120](../../crates/dat/src/flow.rs#L4120)).
- Branches: after DONE, and when a finished key is enqueued again, each writable peer's local run
  branch is deleted if the remote has it (head at `pushed_sha`/`remote_tip`) or its MR merged or
  closed, after detaching a worktree still on it; one with unpushed work is kept with a
  `peer_branch_kept` event ([flow.rs:520](../../crates/dat/src/flow.rs#L520)). A worker run's branches live on
  the worker and go with its worktrees. Peer worktrees are removed with the run's worktree
  (`forget`, [executor.rs:824](../../crates/dat/src/executor.rs#L824)).

## Data

| Where | What |
|---|---|
| `issues.ctx` | `peers: [{repo, ref, sha, rw?, readonly?, state?}]`, `peers_fixed`, `peers_green`, `chunk_repo`; the primary's `RepoState` fields at top level. |
| `data/worktrees/peers/<repo>/<key>` | Peer worktree, on the run's machine. |
| `data/boxes/<key>/state.json` | Box state with `peers: [{repo, wt, sha}]`, read by teardown and reuse. |
| `data/worker/files-peers/<key>/<repo>` | A peer's shipped `files:` on a worker. |
| events | `peers`, `peers_dropped`, `peer_checked_out`, `peer_updated`, `peer_fetch_failed`, `peer_status_failed`, `peer_writable`, `peer_readonly`, `gate {peers, repo?}`, `rebased {repo?}`, `pr {repo?}`, `pr_merged`/`pr_closed {repo}`, `done {merged, closed}`, `peer_branch_kept`. |

## Limits and failure modes

| Case | Result |
|---|---|
| Fixed peer set invalid (unknown repo, no compose stack, the primary itself, twice) | question to the requester; refiner picks that fail are dropped with a `peers_dropped` event |
| Peer branch gone at first checkout | escalation asking for `peers: <repo>@<branch>` or `peers: none` |
| Peer service down before a gate | one `up -d`, then a box failure naming the peer |
| Plan names an unknown, kept-read-only or frozen repo, or a writable chunk with a light package or an existing MR | plan rejected back to the manager once, then the step fails |
| Run branch already on the peer's remote, not an ancestor of the peer's sha | the switch fails naming the branch |
| Peer Setup red at the switch | step fails `<repo>: setup failed`; `readonly: <repo>` undoes the switch |
| Peer Tests baseline red | planning again with a note naming the repo |
| Dropping or re-branching a writable peer | refused (`cant_drop`) |
| A writable peer's MR target gone at rebase | escalation naming the repo |

## Tests

- `peers.rs` unit tests: parsing, validation, `from_refiner`, `tested_with`, `peer_down`.
- Flow: `chunk_repos_are_checked` [flow.rs:5789](../../crates/dat/src/flow.rs#L5789), `agents_are_told_where_to_read_each_peer` [flow.rs:5759](../../crates/dat/src/flow.rs#L5759), `gates_record_their_peers_and_a_failure_after_a_move_says_so` [flow.rs:5707](../../crates/dat/src/flow.rs#L5707), `refresh_skips_a_writable_peer` [flow.rs:6099](../../crates/dat/src/flow.rs#L6099), `approving_a_plan_with_a_peer_chunk_makes_it_writable` [flow.rs:6130](../../crates/dat/src/flow.rs#L6130), `rebase_moves_every_writable_repo_then_runs_every_gate` [flow.rs:6282](../../crates/dat/src/flow.rs#L6282), `publish_opens_one_linked_mr_per_repo` [flow.rs:6365](../../crates/dat/src/flow.rs#L6365), `publish_resumes_after_the_first_mr_without_a_duplicate` [flow.rs:6398](../../crates/dat/src/flow.rs#L6398), `readonly_answer_replans_without_the_repo` [flow.rs:6840](../../crates/dat/src/flow.rs#L6840), `an_existing_pr_run_cannot_make_a_peer_writable` [flow.rs:6965](../../crates/dat/src/flow.rs#L6965), `peers_go_to_a_worker_like_any_run` [flow.rs:5487](../../crates/dat/src/flow.rs#L5487).
- Flow: `dropping_a_peer_prunes_its_worktree_on_the_worker` [flow.rs:6068](../../crates/dat/src/flow.rs#L6068) (also `peers: none` at a refresh point).
- Mounts: `docker_args_mount_the_runs_peer_checkouts_read_only` (only the run's named peers) [runner.rs:1464](../../crates/dat/src/runner.rs#L1464); box shell: `a_call_cannot_change_another_checkout` [boxshell/mod.rs:1595](../../crates/dat/src/boxshell/mod.rs#L1595), `a_crashed_shell_leaves_no_change_in_another_checkout` [boxshell/mod.rs:1631](../../crates/dat/src/boxshell/mod.rs#L1631); box: `box_run_args_mount_each_peer_and_its_files_read_only` [stack.rs:3173](../../crates/dat/src/stack.rs#L3173).
- Worker: a peered run on a worker in process and in `scripts/worker-loopback-e2e.sh`; sandbox e2e with a writable peer on Haiku (`dat-sandbox-e2e`).

## Doc drift

- The peer repos spec (§7) says agents read peers only through `/refs/<repo>`; since the runner fix they also get the checkouts read-only at `/peers/<repo>`, which the job input (`path`), `prompts/_common.md` and `prompts/manager.md` name as the normal way to read them.
