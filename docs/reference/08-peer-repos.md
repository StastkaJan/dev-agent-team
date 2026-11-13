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
committed and pushed). The box itself is one trust domain: anything running in it can write every
checkout mounted there.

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
| `ref` | The peer branch the run follows (read-only) or its MR target (writable). Empty means the repo's base branch, written back at the first checkout ([flow.rs:1914](../../crates/dat/src/flow.rs#L1914) `resolve_peer`). |
| `sha` | The commit the peer's checkout is at; set at checkout, moved at refresh points. |
| read-only peer | `state == None`. A detached worktree `data/worktrees/peers/<repo>/<key>`, never committed or pushed. |
| writable peer | `state == Some(RepoState)` ([flow.rs:226](../../crates/dat/src/flow.rs#L226)); writable ⇔ `state.is_some()` ([peers.rs:213](../../crates/dat/src/peers.rs#L213) `is_writable`). Same worktree path, now on the run branch `profile.branch(key)`. |
| `rw` | `--peer <repo>:rw` or `peers: <repo>:rw`: pre-marked writable; the switch happens at the first plan approval anyway. |
| `readonly` | `readonly: <repo>` answered: the peer stays read-only for the rest of the run; a chunk naming it is rejected. |
| `peers_fixed` | Set by `--peer`, `--no-peers` or a `peers:` answer: the refiner no longer chooses. |
| chunk repo | `chunk.repo` in the manager's plan, default the primary ([flow.rs:4528](../../crates/dat/src/flow.rs#L4528) `chunk_repo_of`); the running chunk's is `Ctx.chunk_repo` (`None` = primary). |
| work repo | The repo jobs and chunk gates work in now: `chunk_repo`, else the primary ([flow.rs:4523](../../crates/dat/src/flow.rs#L4523) `work_repo`). |
| `peers_green` | Peer shas at the last all-green Green gate of the primary: what "Tested with" reports. |
| frozen repo | A writable repo whose MR is merged or closed (`RepoState.merged/closed`): no chunk, rebase, push or gate for it afterwards ([flow.rs:296](../../crates/dat/src/flow.rs#L296) `active_repos`). |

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

- State: `Ctx.peers`, `peers_fixed`, `peers_green`, `chunk_repo` [flow.rs:143](../../crates/dat/src/flow.rs#L143); `RepoState` [flow.rs:226](../../crates/dat/src/flow.rs#L226); `Ctx::repos` (primary first, then writable peers) [flow.rs:276](../../crates/dat/src/flow.rs#L276), `active_repos` [flow.rs:296](../../crates/dat/src/flow.rs#L296).
- Choosing: triage passes `peer_repos` to the refiner [flow.rs:2077](../../crates/dat/src/flow.rs#L2077); `refiner_peers` [flow.rs:2055](../../crates/dat/src/flow.rs#L2055); `answer_peers` [flow.rs:1820](../../crates/dat/src/flow.rs#L1820); `answer_readonly` [flow.rs:1843](../../crates/dat/src/flow.rs#L1843); `set_peers` (the only writer after the start; a changed set tears the box down and resets baselines) [flow.rs:1871](../../crates/dat/src/flow.rs#L1871); the answers are parsed in `waiting_for_me` [flow.rs:1771](../../crates/dat/src/flow.rs#L1771).
- Checkouts: `resolve_peer` [flow.rs:1914](../../crates/dat/src/flow.rs#L1914), `ensure_peer_checkouts` [flow.rs:1941](../../crates/dat/src/flow.rs#L1941), `checkout_peers_on_worker` [flow.rs:1978](../../crates/dat/src/flow.rs#L1978), `refresh_peers` [flow.rs:2004](../../crates/dat/src/flow.rs#L2004), `sync_peers` [flow.rs:3236](../../crates/dat/src/flow.rs#L3236).
- Planning: `repos_json` (each repo's role for the manager) [flow.rs:2287](../../crates/dat/src/flow.rs#L2287), `check_plan_repos` [flow.rs:4535](../../crates/dat/src/flow.rs#L4535), `plan_repos` [flow.rs:4568](../../crates/dat/src/flow.rs#L4568), `switched` [flow.rs:4577](../../crates/dat/src/flow.rs#L4577), `refuse_writable` [flow.rs:2371](../../crates/dat/src/flow.rs#L2371), `plan_review_card` [flow.rs:2309](../../crates/dat/src/flow.rs#L2309).
- The switch: `make_writable` [flow.rs:2386](../../crates/dat/src/flow.rs#L2386), called first in `chunks` [flow.rs:2343](../../crates/dat/src/flow.rs#L2343); `red_baseline_note` [flow.rs:4583](../../crates/dat/src/flow.rs#L4583).
- Work repo: `work` (errs for a read-only repo) [flow.rs:1019](../../crates/dat/src/flow.rs#L1019), `work_opt` [flow.rs:1029](../../crates/dat/src/flow.rs#L1029), `enter_chunk_repo` / `set_chunk_repo` [flow.rs:4502](../../crates/dat/src/flow.rs#L4502), `work_repo` [flow.rs:4523](../../crates/dat/src/flow.rs#L4523), `add_peer_context` [flow.rs:4476](../../crates/dat/src/flow.rs#L4476), `writable_worktrees` [flow.rs:4518](../../crates/dat/src/flow.rs#L4518).
- Gates: `gate_spec` (checked-out peers only) [flow.rs:2841](../../crates/dat/src/flow.rs#L2841), `gate_spec_for` [flow.rs:2865](../../crates/dat/src/flow.rs#L2865), `run_gate_in` (sets `peers_green`, prefixes `moved_note`) [flow.rs:2881](../../crates/dat/src/flow.rs#L2881), `event_gate_in` [flow.rs:2910](../../crates/dat/src/flow.rs#L2910), `green_everywhere` [flow.rs:3550](../../crates/dat/src/flow.rs#L3550).
- Commits: `checkpoint` (commits in the job's worktree, fetches that repo back from a worker) [flow.rs:3172](../../crates/dat/src/flow.rs#L3172), `fetch_back` [flow.rs:3181](../../crates/dat/src/flow.rs#L3181).
- Publish: `rebase` [flow.rs:3572](../../crates/dat/src/flow.rs#L3572), `pr_draft` [flow.rs:3636](../../crates/dat/src/flow.rs#L3636), `publish_all` [flow.rs:3703](../../crates/dat/src/flow.rs#L3703), `linked` [flow.rs:3757](../../crates/dat/src/flow.rs#L3757), `publish_repo` [flow.rs:3771](../../crates/dat/src/flow.rs#L3771), `mr_for` [flow.rs:3787](../../crates/dat/src/flow.rs#L3787), `with_tested_with` [flow.rs:44](../../crates/dat/src/flow.rs#L44), `linked_body` [flow.rs:53](../../crates/dat/src/flow.rs#L53), `pr_monitor_all` [flow.rs:4098](../../crates/dat/src/flow.rs#L4098).
- Cleanup: `drop_safe_peer_branches` [flow.rs:516](../../crates/dat/src/flow.rs#L516), used by `drop_peer_branches` after DONE [flow.rs:902](../../crates/dat/src/flow.rs#L902) and by a re-run's `enqueue_with_package` [flow.rs:550](../../crates/dat/src/flow.rs#L550).
- Workers: `check_remote_peers` [flow.rs:703](../../crates/dat/src/flow.rs#L703).

### Other files

- [runner.rs:118](../../crates/dat/src/runner.rs#L118) `peer_checkouts` and the read-only `/peers/<repo>` mounts [runner.rs:204](../../crates/dat/src/runner.rs#L204).
- [stack.rs:195](../../crates/dat/src/stack.rs#L195) `Checkout`, [stack.rs:239](../../crates/dat/src/stack.rs#L239) `box_run_args` (every checkout mounted read-write in the box, [stack.rs:264](../../crates/dat/src/stack.rs#L264)), [stack.rs:934](../../crates/dat/src/stack.rs#L934) `target_peer`, [stack.rs:1400](../../crates/dat/src/stack.rs#L1400) `check_peers`, [stack.rs:1446](../../crates/dat/src/stack.rs#L1446) `refresh_peer`, [stack.rs:1542](../../crates/dat/src/stack.rs#L1542) `shell_checkout`, [stack.rs:1804](../../crates/dat/src/stack.rs#L1804) `checkouts`.
- [boxshell/mod.rs:724](../../crates/dat/src/boxshell/mod.rs#L724): `dat-box --repo` picks the checkout and its default service; [boxshell/mod.rs:106](../../crates/dat/src/boxshell/mod.rs#L106) tells agents about it.
- [agent_term.rs:112](../../crates/dat/src/agent_term.rs#L112): a terminal opens in a writable peer's worktree only ([agent_term.rs:123](../../crates/dat/src/agent_term.rs#L123) `writable_peer`).
- [main.rs:157](../../crates/dat/src/main.rs#L157) `dat start --peer/--no-peers`, [main.rs:1526](../../crates/dat/src/main.rs#L1526) `start_peers` (`:rw` refused for a light package), [main.rs:1509](../../crates/dat/src/main.rs#L1509) `gate_peers` (`dat stack gate --peer <repo>=<worktree>`).
- Workers: [executor.rs:86](../../crates/dat/src/executor.rs#L86) `PeerCheckout`, [executor.rs:767](../../crates/dat/src/executor.rs#L767) `prepare_peer_worktrees`, [executor.rs:892](../../crates/dat/src/executor.rs#L892) `refresh_peer`; daemon ops [daemon.rs:1725](../../crates/dat/src/worker/daemon.rs#L1725) `refresh_peer`, [daemon.rs:1735](../../crates/dat/src/worker/daemon.rs#L1735) `prepare_peer_worktrees`, gate peer checks [daemon.rs:1884](../../crates/dat/src/worker/daemon.rs#L1884), peer worktree ownership [daemon.rs:1457](../../crates/dat/src/worker/daemon.rs#L1457); `VERSION = 6` [proto.rs:17](../../crates/dat/src/worker/proto.rs#L17).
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
| Job in a primary chunk (rw role) | `/work` rw, the role's read-only layout paths mounted ro or put back | `/peers/<repo>` ro | `/peers/<repo>` ro | mounts ([runner.rs:183](../../crates/dat/src/runner.rs#L183), [runner.rs:204](../../crates/dat/src/runner.rs#L204)) |
| Job in a peer chunk (rw role) | not mounted as a checkout; read at its run branch through `/refs/<primary>` | `/peers/<repo>` ro | its own worktree is `/work` rw; other writable peers `/peers/<repo>` ro | mounts; `work` errs for a repo without state ([flow.rs:1019](../../crates/dat/src/flow.rs#L1019)) |
| Read-only roles (scout, manager, reviewers) | `/work` ro | `/peers/<repo>` ro | `/peers/<repo>` ro | mounts |
| Every job with a workspace | `/refs/<repo>` ro: every configured repo's git data | same | same | mounts |
| Commands through `dat-box` (in the box) | `/work` rw | `/peers/<repo>` rw | `/peers/<repo>` rw | nothing per repo: the box mounts every checkout read-write ([stack.rs:264](../../crates/dat/src/stack.rs#L264)); the shell guard covers only the job's own worktree |
| Box services (compose) | rw | rw | rw | same |
| Gates | run the target repo's `commands` in its checkout and project | health-checked before each gate | own Setup/Tests/Green gates | `GateSpec.target` ([stack.rs:934](../../crates/dat/src/stack.rs#L934)) |
| Commits and push | the run branch | never | its run branch | flow: `checkpoint` commits only the job's worktree, `publish_*` pushes only repos with `RepoState` |
| Agent terminal (`dat term`) | yes | refused | allowed | [agent_term.rs:112](../../crates/dat/src/agent_term.rs#L112) |

Details:

- `peer_checkouts` finds the run's peer checkouts beside the job's worktree on disk
  (`<worktrees>/peers/*/<key>`, excluding the job's own), so the same rule works on a laptop and a
  worker and needs no protocol change. From a peer's worktree it lists the other peers; the primary
  is never under `/peers` ([runner.rs:118](../../crates/dat/src/runner.rs#L118)).
- The job input of a peered run lists the other repos with a `read` command
  (`git -C /refs/<repo> show <at>:<path>`): read-only peers at their `sha`, writable peers and (in a
  peer chunk) the primary at their run branch, or on a worker at their last fetched-back commit
  (`synced_sha`) ([flow.rs:4476](../../crates/dat/src/flow.rs#L4476)). `prompts/_common.md` and
  `prompts/manager.md` point at `/peers/<repo>` instead, for roles without Bash.
- The box shell's guard snapshots and restores only the job's target worktree
  (`Target::job_wt`). A `dat-box --repo <other>` command can change another checkout; a read-only
  peer's change is undone at the next refresh point (a dirty peer is reset), a change in the primary
  or a writable peer stays in that worktree, where the repo's next job checkpoint (`commit_all`) can pick it up.
- Flow checks, not mounts, decide which repo may change at all: `check_plan_repos` rejects a chunk
  naming a repo not in the run, a peer kept `readonly` by request, or a frozen repo; `refuse_writable`
  rejects a peer chunk for a light package or a run continuing an existing MR. Both run on every
  manager plan (one retry with the reason as feedback, then the step fails) and again at the switch
  ([flow.rs:2264](../../crates/dat/src/flow.rs#L2264), [flow.rs:2391](../../crates/dat/src/flow.rs#L2391)).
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
or triage ([flow.rs:1820](../../crates/dat/src/flow.rs#L1820)). A writable peer can't be dropped or moved to
another branch; the refusal says to answer `readonly: <repo>` before approval or stop the run.
`readonly: <repo>` works in `PLAN_REVIEW` and `ESCALATED`; on a writable peer with no commits yet
(a red Setup at the switch) it detaches the worktree and drops `state`
([flow.rs:1843](../../crates/dat/src/flow.rs#L1843)).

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
  ([flow.rs:3362](../../crates/dat/src/flow.rs#L3362)). Changing repo clears the put-back note.
  Planning, the scout and the manager always work in the primary.
- Refresh points: chunk start, a light round, self-review and after a rebase (pinned by
  `peers_refresh_only_at_the_refresh_points`, [flow.rs:7154](../../crates/dat/src/flow.rs#L7154)). A
  refresh moves each read-only peer whose branch moved or whose checkout isn't clean; writable peers
  are skipped ([flow.rs:2004](../../crates/dat/src/flow.rs#L2004)). A failed fetch keeps the commit and logs
  `peer_fetch_failed`; a failed refresh forgets `sha`, so the next point redoes the checkout.
- Before each gate the box checks every peer project; a down service gets one `up -d`, still down
  fails as a box failure naming the peer, never as the chunk's code.
- Every `gate` event of a peered run carries `peers: {repo: sha}`, and `repo` when there are
  writable peers. A green primary gate records `peers_green`; a failing gate after a peer moved since
  then starts with `<repo> moved <from>→<to> since the last green gate`
  ([flow.rs:2881](../../crates/dat/src/flow.rs#L2881)).
- With writable peers, every active repo's Green gate runs before code review, after a rebase and
  before the push; red sends the run to planning with `[<repo>]` feedback
  ([flow.rs:3550](../../crates/dat/src/flow.rs#L3550)).

### Push, MRs and cleanup

- `rebase` moves each active writable repo onto its newest MR target (the primary's base or
  continued PR branch, a peer's `ref`); a gone peer target escalates before anything moves; a
  conflict names the repo's worktree ([flow.rs:3572](../../crates/dat/src/flow.rs#L3572)).
- Without writable peers `pr_draft` is the single-repo path, plus "Tested with" in the MR body and
  the tracker comment ([flow.rs:3657](../../crates/dat/src/flow.rs#L3657), [flow.rs:4051](../../crates/dat/src/flow.rs#L4051)).
- With writable peers `publish_all` handles each active repo whose head moved past `base_sha`
  (a repo with no commits gets no MR), primary first: `pr_writer` in that repo, squash and push with
  its own lease, then an open MR found by source branch or a new one onto its target. Each step is
  saved, so a retry resumes. Last, every MR not `linked` gets its body with **Related MRs**,
  **Merge order** (from the plan) and **Tested with** (read-only peers only)
  ([flow.rs:3703](../../crates/dat/src/flow.rs#L3703), [flow.rs:3757](../../crates/dat/src/flow.rs#L3757)).
- `pr_ready_all` marks each MR ready and posts one tracker comment listing every MR, the merge order
  and the read-only peers it was tested with ([flow.rs:4009](../../crates/dat/src/flow.rs#L4009)).
  `pr_monitor_all` freezes a repo whose MR merged or closed and replans on new comments, naming the
  repo; DONE once no MR is open ([flow.rs:4098](../../crates/dat/src/flow.rs#L4098)).
- Branches: after DONE, and when a finished key is enqueued again, each writable peer's local run
  branch is deleted if the remote has it (head at `pushed_sha`/`remote_tip`) or its MR merged or
  closed, after detaching a worktree still on it; one with unpushed work is kept with a
  `peer_branch_kept` event ([flow.rs:516](../../crates/dat/src/flow.rs#L516)). A worker run's branches live on
  the worker and go with its worktrees. Peer worktrees are removed with the run's worktree
  (`forget`, [executor.rs:818](../../crates/dat/src/executor.rs#L818)).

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
- Flow: `chunk_repos_are_checked` [flow.rs:5749](../../crates/dat/src/flow.rs#L5749), `agents_are_told_where_to_read_each_peer` [flow.rs:5726](../../crates/dat/src/flow.rs#L5726), `gates_record_their_peers_and_a_failure_after_a_move_says_so` [flow.rs:5674](../../crates/dat/src/flow.rs#L5674), `refresh_skips_a_writable_peer` [flow.rs:6033](../../crates/dat/src/flow.rs#L6033), `approving_a_plan_with_a_peer_chunk_makes_it_writable` [flow.rs:6064](../../crates/dat/src/flow.rs#L6064), `rebase_moves_every_writable_repo_then_runs_every_gate` [flow.rs:6216](../../crates/dat/src/flow.rs#L6216), `publish_opens_one_linked_mr_per_repo` [flow.rs:6299](../../crates/dat/src/flow.rs#L6299), `publish_resumes_after_the_first_mr_without_a_duplicate` [flow.rs:6329](../../crates/dat/src/flow.rs#L6329), `readonly_answer_replans_without_the_repo` [flow.rs:6771](../../crates/dat/src/flow.rs#L6771), `an_existing_pr_run_cannot_make_a_peer_writable` [flow.rs:6896](../../crates/dat/src/flow.rs#L6896), `peers_go_to_a_worker_like_any_run` [flow.rs:5454](../../crates/dat/src/flow.rs#L5454).
- Mounts: `runner.rs` peer mount test around [runner.rs:1463](../../crates/dat/src/runner.rs#L1463); box: `box_run_args_mount_each_peer_and_its_files_read_only` [stack.rs:3173](../../crates/dat/src/stack.rs#L3173).
- Worker: a peered run on a worker in process and in `scripts/worker-loopback-e2e.sh`; sandbox e2e with a writable peer on Haiku (`dat-sandbox-e2e`).

## Doc drift

- The peer repos spec (§7) says agents read peers only through `/refs/<repo>`; since the runner fix they also get the checkouts read-only at `/peers/<repo>`, and the prompts point there. The job input's `peers_note` still says "no new mount" and gives `/refs` read commands ([flow.rs:4497](../../crates/dat/src/flow.rs#L4497)).
- The spec's refresh points list "before verify"; the code refreshes at chunk start, light rounds, self-review and rebase.
- Doc comments on `GateSpec.peers` ([executor.rs:124](../../crates/dat/src/executor.rs#L124)) and `Target.peers` ([stack.rs:925](../../crates/dat/src/stack.rs#L925)) still say peers run on this machine only; protocol 6 carries them to workers.
- With writable peers, `pr_writer` in `publish_all` gets no `done_chunks`, unlike the single-repo `pr_draft`.
