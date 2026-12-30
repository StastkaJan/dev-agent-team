# Run host selection: any Flow run on a chosen machine

Status: draft for review, 2026-11-02. Builds on LAN workers
(`2026-10-27-lan-workers-design.md`, "the workers spec" below) and the MCP gateway.
Reviewed against `origin/main` e5bff2a, with a second opinion from Codex (gpt-6.1-sol).

## 1. Goal

Every Flow run can run on a chosen machine: this laptop ("local") or a configured LAN worker.
That covers issue runs, ticket-less runs (`dat start-chat`), PR reviews and any workflow
package run. The machine comes from a per-repo or profile default, and a run started by hand can
override it.

Today only issue runs can be pinned (`dat start --on`, `flow.rs:245-296`). PR reviews always
check out locally (`review.rs:384-386`), self-review is skipped on workers (`review.rs:233-234`),
and roles with MCP servers or prefetch refuse workers (`flow.rs:548-551`).

**Not in scope:**
- chat replies (`chat.rs`) and agent terminals, which stay local;
- automatic, capacity-based placement (the workers spec's Plan 3, §7.2);
- moving a run after it has a worktree (the workers spec's §8 migration).

The config grammar leaves room for both of the last two later.

## 2. Decisions

| Topic | Decision |
|---|---|
| Which runs | Flow runs only. |
| How the host is chosen | Defaults (repo, then profile), with a per-run override. No automatic placement. |
| Worker unavailable | Wait, then Inbox with Retry and a host picker. Never fall back to another machine silently. |
| Moving a run | Allowed until the run has a worktree on its machine. |
| Reviews on a worker | One worktree, owned by the run's machine. PR diffs are computed on the laptop from pinned SHAs ("B′", §5). |
| MCP on a worker | Prefetch first (§6.1). Then live calls as request/reply over the worker RPC, with grants owned by the laptop (§6.2). |

## 3. Choosing the host

### 3.1 Configuration (local layer only)
```yaml
# config/local/<profile>/profile.yaml
run_on: local          # profile default; `local` when unset
# config/local/<profile>/repos.yaml
atlas:
  run_on: desk-pc      # overrides the profile default for this repo
```
- **Values:** `local`, or the name of a configured worker. Plan 3 may later add `any` or
  `workers`.
- **The local layer only.** `run_on` names machines, so it's refused in the team profile layer
  **and** the team repo layer, before the layers are merged. A teammate's worker name must never
  break someone else's profile load.
- **The worker name `local` is reserved.** `dat worker add` refuses it, and profile load names
  an existing worker called `local` with a rename hint (`Worker::check`, `profile.rs:406-409`,
  accepts it today).
- **Removing a worker** (`workers_save`, `settings.rs:300-319`) is refused while a `run_on`
  default names it or it has pending cleanup (§5.6). The error says which.

### 3.2 The run's record
- **`ctx.host: Option<Host>`**, with `Host::Local | Host::Worker(name)`, is the only field that's
  set. `None` means "not decided yet".
- **`ctx.worker`** keeps its meaning for executor selection, recovery and the settings checks
  (`flow.rs:1231-1235`, `flow.rs:2015`, `settings.rs:304-306`). It's written only from `ctx.host`,
  in one helper (`set_host`), and nothing else writes it.
- **`ctx.host_choice: HostChoice`**, with `Explicit(Host) | Default`, records the starter's intent.
- **Upgrade:** a ctx without `host` gets `Worker(w)` from its recorded `worker`, or `Local`, with
  `host_choice = Explicit`. New defaults never apply to runs that already exist.

### 3.3 Resolution, in two steps
1. **At enqueue:**
   - **What's stored:** `host_choice` is set. Explicit choices are checked (the worker exists and
     isn't draining) and `ctx.host` is set at once.
   - **Paths covered:** every enqueue path goes through one helper, under the settings lock and in
     an IMMEDIATE transaction, as `start_on` does today (`flow.rs:258-265`). That means CLI start,
     `start-chat`, `dat review`, the app's start buttons, tracker pickup, trigger comments
     (`flow.rs:1901`) and the review poller (`review.rs:800`).
2. **When the repo is known, before the first worktree:**
   - **Choice `Default`:** the host becomes the repo's `run_on`, else the profile's, else local.
   - **Why two steps:** issue runs and ticket-less runs have no repo at enqueue
     (`flow.rs:222-234`); the refiner picks it (`flow.rs:1056-1073`).
   - **Jobs before that point** (the refiner) run on the explicit host, else the profile default.
     They have no worktree, so changing host after them costs nothing.

Each resolution writes a `placed` event with the machine and the reason: `--on`, `repo default`,
`profile default`, `reviews stay local` (a PR review whose default is a worker, until Plan 2) or
`upgrade`.

### 3.4 Starting a run with a host
- **CLI:** `--on <worker|local>` on `dat start`, `dat start-chat` and `dat review`.
- **App:** a Host dropdown wherever a run is started (My tickets, Reviews, Workflows, chat "hand
  to team"). Its first entry is "Default (<resolved name>)", and it sends `Default`, not the
  resolved name, so the repo default can still apply in step 2.

### 3.5 Worker unavailable: `WAITING_HOST`
- **When:** a step that needs the run's worker finds it unreachable or draining.
- **What's stored:** the run enters `WAITING_HOST` with `{resume_state, wait_started_at}`, kept
  separately from `prev_state`.
- **Checking again:** a short reachability probe (a handshake with a 10 s timeout) runs every
  minute. It does *not* go through the 15-minute connection retry inside a call
  (`worker/remote.rs:510-543`), so the two waits don't add up.
- **Escalation:** after `host_wait` (default 15 min) the run goes to the Inbox with **Retry**
  (which starts a new wait) and, while the run has no worktree, a **host picker**. Retry resumes
  exactly `resume_state`, never the generic predecessor (`flow.rs:1036-1048`).
- **Not waiting:** an invalid key, an unsupported host setup (`flow.rs:282-306`) or a protocol
  mismatch escalate at once, with their own reason.
- **Laptop-only steps never wait.** `MY_REVIEW`, `REVIEW_WATCH` and posting don't need a worker.
- **Draining:** a draining worker takes no new runs. Runs already placed there keep going.
- **Losing the worker after the worktree exists** means waiting on the same host. The picker is
  disabled, with the reason shown.

### 3.6 Moving a run before it has a worktree
- **Where:** the Inbox card, the run detail, and `dat move <key> --on <host>`.
- **How:** each writes a row to a new `move_requests` table, like `stop_requests`. The stepper
  applies it between steps:
  1. it settles or cancels the old host's op (a remote refiner job, for example);
  2. it clears host-specific settled state;
  3. it calls `set_host`, sets `host_choice = Explicit` and writes a `moved` event.
- **Why a request:** the stepper keeps ctx in memory across awaits and overwrites the record
  (`flow.rs:842`, `flow.rs:883-885`), so writing ctx directly would race it.
- **Refused** with "already has work on <host>" once a worktree exists, or while a worktree
  creation is in flight. A creation intent is stored before `prepare_worktree` is sent, so an
  uncertain result counts as "has a worktree" until it's reconciled.

## 4. Large payloads over the worker RPC (blob transfer)

RPC lines are capped at 4 MiB (`worker/proto.rs:16`). Job inputs carry diffs, and `GitOut::Text`
returns a whole patch (`executor.rs:347`). Both can exceed the cap and keep reconnecting
instead of failing.

- **A general blob transfer, in both directions:**
  - **Upload:** `BlobPut{id, size, sha256}` followed by `Chunk`s, then an ack once the digest
    checks. A partial upload is deleted on disconnect or after an idle timeout.
  - **Download:** results larger than 1 MiB come back as a blob reference and are fetched with
    the same framing.
  - **Size cap:** 256 MiB per blob. Over that, the error is explicit.
- **Agent jobs:** `JobSpec.input` is uploaded first. The agent op starts only with a complete,
  digest-checked input. A retry before launch re-uploads; resuming after launch keeps the same op
  and never re-uploads.
- **Credentials** never go into blob metadata or names.
- **Protocol:** the version is bumped. The handshake already refuses any other version
  (`worker/daemon.rs:557-562`), so laptop and worker update together, as they do today.

## 5. PR reviews and self-review on any host

### 5.1 One worktree, owned by the run's machine
`ctx.worktree` is always a path on `ctx.host`. Worker runs never get a laptop worktree. All PR
diff reads happen on the laptop from pinned commits (§5.3). Only issue-run self-review reads the
worktree, through the executor (§5.4).

### 5.2 Preparing a review pass
`review_context` stops changing state piece by piece (`review.rs:376-421`) and works with a
**pending pass**:
1. **Fetch and pin on the laptop.** `fetch_pr(source, key, gen, provider_ref, dest)` fetches into
   the source that `ensure_source` returned. A managed bare clone, a configured checkout and a
   no-origin fixture are all supported, as `checkout_pr` supports them today (`git.rs:335-345`).
   - **Refs:** `refs/dat/<key>/<gen>/head` and `/base` are pinned, and `/since` too when
     `last_reviewed != head` and `last_reviewed` is an ancestor (`review.rs:387`, unchanged).
   - **Generation:** `gen` is a counter per run.
2. **Record the pending pass** `{gen, head, dest, merge_base, since}` in ctx and save it. Round
   state isn't reset yet.
3. **Settle** any pending op of the previous pass.
4. **`sync_code([head, merge_base, since?])`** on the run's executor. Locally this does nothing.
5. **`prepare_worktree`** in the new **detached** mode:
   - It checks out a SHA the machine already has and never contacts the forge (local
     `prepare`/`restart` fetch a branch today, `git.rs:189-201`).
   - It moves an existing checkout (`git::prepare` returns early today, `git.rs:139-147`).
   - It asserts that HEAD equals `head`.
6. **Activate:** make the pending pass the current one, reset round state, and write the
   `review_pass` event.

A retry finishes the *same* pending pass. A force-push in the meantime is noticed by the watch
and starts a new pass afterwards. A pass never mixes heads.

PR-review roles must not be writable. A package that configures one is refused at package load,
because the job path would commit for a writable role (`flow.rs:518`, `flow.rs:696-698`).

### 5.3 PR diffs on the laptop (`review_snapshot`)
- **The module:** a small `review_snapshot` takes `{source, head, merge_base, since}` and returns:
  - the full PR diff (`diff_refs`, `git.rs:298-301`);
  - the changed files, from a new `changed_files_refs`;
  - with `since`, the incremental diff and files.
- **Callers:** the team loop (`review.rs:434-436`), light review (`review.rs:505-506`), posting
  anchors (`review.rs:713-715`) and the app's Code review pane (§5.5) all use it. Local and worker
  runs share it.
- **Filtering stays per caller.** The team review drops ignored files; light review doesn't.
  Both keep today's behaviour.
- **No disk cache.** The pinned SHAs make every read reproducible. An in-memory cache per pass is
  fine. Posting and the Code review pane never need the worker.
- **Existing runs** with a laptop worktree read their recorded `r.head` and `merge_base` through
  the same module, so there's no second review engine. Their worktree is removed by the normal
  cleanup when they end.

### 5.4 Issue-run self-review on a worker
- **`GitOp::ChangedFiles{base}`** gets a typed result: local dispatch, daemon validation
  (`worker/daemon.rs:964-972`) and a helper on `dyn Executor`.
- **`App::self_review`** reads `head`, `diff` and `changed_files` through `self.executor(ctx)`.
  The `ctx.worker` skip goes away.
- **Order:** all reads happen *before* `ctx.self_review.take()`, so a failed RPC can't lose the
  state (`review.rs:239-252`). `pushed_sha.or(base_sha)`, invalidation per head and the
  one-auto-fix rule (`review.rs:240-245`, `review.rs:330-339`) stay as they are.
- **Large diffs** come back through the blob transfer (§4).

### 5.5 The app's Code review pane
`crates/api/src/review.rs:35-37` refuses worker runs. Instead:
- **PR reviews** read from `review_snapshot`. The pane labels whether it shows the full PR diff or
  the incremental one.
- **Issue runs** read the fetched-back `refs/dat/run/<key>` on the laptop (`flow.rs:1455-1469`)
  against `pushed_sha` or `base_sha`. That shows the last checkpoint, labelled as such.

The display size bound stays as it is (`crates/api/src/review.rs:64-90`).

### 5.6 Lifecycle and cleanup
- **No gates for review runs.** They never call `ensure_worktree`'s setup or baseline gates
  (`flow.rs:1166-1177`), and they need no boxes (`flow.rs:186-188`).
- **`settle_remote` by state:**

  | State | On recovery |
  |---|---|
  | `REVIEW_CONTEXT`, `REVIEW_LOOP` | Settle the pending op before preparing or using the checkout. |
  | `MY_REVIEW`, `REVIEW_WATCH`, `WAITING_HOST` | Never contact the worker. |

  A successfully prepared review checkout is marked as settled.
- **Cleanup when the run ends** (done, stop, PR closed):
  - **Intent first:** the end state and a row in a new `cleanup` table `(key, gen, host, worker
    root)` are written in one transaction. The state change never waits for the worker.
  - **Separate loop:** a cleanup loop, apart from the box reaper and its one-day horizon
    (`flow.rs:310`, `flow.rs:324`), cancels any remaining ops, then calls `forget(key)` and drops
    the matching `refs/dat/<key>/<gen>/*`.
  - **Key reuse:** review keys are reused (`review.rs:75-92`). A new run with the same key on the
    same machine therefore finishes pending cleanup *before* `prepare_worktree`, so an old forget
    can't delete the new checkout.
  - **Issue runs** keep their worktree at DONE, because requested changes can resume them
    (`flow.rs:877-881`). Automatic removal applies to PR reviews only.

### 5.7 Shallow history on workers
Workers fetch 20 commits deep at first (`executor.rs:24`), and the sync only fetches missing
tips (`worker/daemon.rs:1265-1275`). The laptop never needs worker history for review logic.
Agents get head, merge base and `since`. Their prompt states that history beyond those may be
missing, and names the endpoints to diff against. Real deepening stays a later item.

## 6. MCP on workers

Policy stays on the laptop: grants, tool lists, upstream credentials, OAuth and audit.

### 6.1 Prefetch-only roles (first)
- **What changes:** the refusal at `flow.rs:549-551` no longer applies to roles with prefetch and
  no `mcp` tools.
- **How it runs:** `mcp_prepare` runs prefetch on the laptop and puts the result in the job input
  (sent through §4). The job gets no MCP descriptor, no grant and no forwarder.
- **Model:** prefetch-only roles don't need a Claude model (`runner.rs:672` is about live MCP).

### 6.2 Live MCP calls: request/reply over the RPC
```
job ──http://dat-mcp-fwd-<rootid>:8080/<server>──▶ worker forwarder (dat/mcp image, `forward` mode)
    ──unix socket in data/worker/mcp/──▶ worker daemon
    ──RPC McpCall{req_id, op, server, headers, body}──▶ laptop RemoteExecutor
    ──check op ↔ grant──▶ gateway agent listener (127.0.0.1:8782 → container 8080) ──▶ reply
```
- **Why request/reply:** the gateway's agent router is stateless and JSON-only (no sessions,
  JSON responses; `agent_api.rs:237-243`). One request and one reply per call is enough, with
  no byte streams and no half-close handling. A streaming mode would be a negotiated capability
  later.
- **Gateway port:** the gateway gets a loopback-only published port for the **agent** listener
  (8782 → 8080). Port 8781 (host control, host token, `host_api.rs:19-30`) is never used for
  worker traffic. The laptop sends `Host: 127.0.0.1`, which is already allowed
  (`agent_api.rs:242`).
- **Job descriptor:**
  - **What travels:** `JobSpec.mcp` stays laptop-only (`executor.rs:56-59`). A new serializable
    `WorkerMcp{key, servers, endpoint}` travels instead, without grant policy or upstream config.
  - **On the worker:** the daemon validates it, and the runner builds `DAT_MCP_KEY` and
    `--mcp-config` from it.
  - **Redaction:** the key is redacted in worker events, results and errors (today only the
    model login is, `worker/daemon.rs:951-953`, `worker/daemon.rs:1118-1123`).
- **Routing:**
  - **On the worker:** before starting the container, the daemon registers a route
    `{connection, op, job, key}`. The forwarder hands each request to the daemon, which resolves
    the bearer key to exactly one route and sends `McpCall` on that route's laptop connection
    only. An unknown key is refused on the worker.
  - **On the laptop:** each request is checked against the op's recorded grant. A mismatch is
    refused and logged with IDs only, never the Authorization header or the body.
- **Grant lifecycle (laptop):**
  - **Recorded before Start:** `RemoteOp` records the grant ID before Start.
  - **Expiry:** it starts when the worker reports the job started, not while the job is queued
    (`mcp.rs:211-215` starts it at creation today).
  - **Revoked** on a confirmed finish, a stop, or a failed start, which also removes the routes.
  - **Laptop restart:** the route authorization is restored *before* `resume_job`
    (`flow.rs:1381-1389`), with the same key, expiry and budget. A new grant only ever goes to a
    new attempt.
- **No retries and no replay:**
  - **On transport failure:** a disconnect or timeout returns a JSON-RPC error saying "outcome
    unknown" to the agent. The call is never resubmitted automatically, and writes can't be
    undone.
  - **Not logged:** MCP traffic never goes into the durable op event log.
- **Limits:** at most 4 requests in flight per job. Bodies larger than 1 MiB use §4. The deadline
  is the gateway's own timeout plus 30 s (`mcp.rs:123-124`). Requests are handled off the RPC
  reader task (`worker/daemon.rs:1214-1222`, `worker/remote.rs:31-35`), and during a disconnect
  they fail promptly instead of waiting out the reconnect window.
- **Forwarder:**
  - **Naming:** the container is named per worker root, `dat-mcp-fwd-<root id>`, with that alias
    on the worker's job network. It never claims `dat-mcp`, so a machine running both local dat
    and a worker keeps its real gateway (`mcp.rs:145`, `mcp.rs:305-306`).
  - **Mounts:** it mounts only `data/worker/mcp/`, not the control socket directory.
  - **Ensuring it runs:** it's started idempotently when an MCP job starts, with labels for owner,
    mode and image, and recreated when the image changes, without interrupting unrelated live
    jobs.
- **Setup:**
  - **Image:** `dat/mcp` joins `SETUP_IMAGES` (`worker/status.rs:30`) and `setup::context_for`
    (`worker/setup.rs:63-75`), through the prebuilt-binary path (`images/mcp/prebuilt.Dockerfile`)
    with an architecture check.
  - **Forward mode:** it branches before `State::load` (`mcp-gateway/src/main.rs:5-9`), so it
    mounts no config, OAuth or grants.
  - **Check:** `dat worker check` runs a grant-scoped probe all the way through to the laptop.
- **Job-start check:** placement is advisory. The job start re-checks forwarder readiness, because
  repo MCP entries are added there (`flow.rs:497-504`).
- **What the worker sees:** no grant files, no policy and no upstream config. The bearer key does
  pass through its job setup and request buffers, as a capability that expires with the attempt.

## 7. Related fixes, before this work

These two are bugs on `main` today, independent of hosts:
1. **Posting to a PR that has moved.** `post_review` checks only whether the PR is closed
   (`review.rs:708-715`). GitHub posts against the current head and GitLab against the latest
   diff version (`hosted_vcs.rs:322-346`), so findings for H1 can land on H2.
   - **Fix:** pass the reviewed head and diff version into posting, and refuse a stale submission
     while keeping the drafts. Where the provider supports it, bind the request to the revision.
     Bitbucket's limits are documented (`vcs.rs:311-317`).
2. **Lost submissions.** `take_reviews` closes the answered Inbox rows *before* posting
   (`flow.rs:785-796`, `review.rs:758-761`), so a forge outage drops your comments and verdict.
   - **Fix:** store a pending submission (snapshot identity, edited comments, verdict) and close
     the row only after the posting outcome is saved. Keep the per-comment retry records
     (`review.rs:727-733`).

## 8. Delivery

| Plan | Contents |
|---|---|
| 0 | §7: the posting and submission fixes, as two small PRs. |
| 1 | §3: `run_on`, `ctx.host`, two-step resolution, `--on` everywhere, Host dropdowns, `WAITING_HOST`, `move_requests`. |
| 2 | §4 and §5: blob transfer and protocol bump, pending passes, `review_snapshot`, detached prepare, `GitOp::ChangedFiles`, Code review pane, cleanup table. |
| 3a | §6.1: prefetch-only roles on workers. |
| 3b | §6.2: live MCP calls. |

## 9. Testing

- **Unit:**
  - host resolution (every precedence case, upgrade, `Default` against explicit);
  - `run_on` refused in the team layers;
  - reserved `local`;
  - worker removal refused while referenced;
  - the `WAITING_HOST` state machine and Retry resuming exactly `resume_state`;
  - `move_requests` applied only between steps and refused after creation intent;
  - `review_snapshot` matching today's triple-dot results (with and without origin, provider
    head refs);
  - `fetch_pr` pins per generation;
  - detached prepare moving an existing checkout;
  - blob put/get with digest mismatch and partial cleanup;
  - `WorkerMcp` redaction;
  - an MCP route refusing an unknown key and a mismatched op.
- **Worker tests** (in-process daemon, as in `worker/testing.rs`):
  - a review pass on a worker producing the same drafts as locally;
  - a force-push after round one and before posting;
  - an incremental pass beyond depth 20;
  - a dropped connection and a daemon restart in the middle of a pass;
  - posting and watching with the worker gone;
  - self-review on a worker returning to Planning once;
  - a diff above 4 MiB;
  - a key reused after a stop with cleanup pending;
  - two laptops on one worker;
  - local dat and a worker on the same Docker;
  - a grant expiring while the job is queued;
  - a laptop restart with a live MCP job;
  - a write whose reply is lost (the agent sees "outcome unknown", no resubmission).
- **End to end:** the `dat-sandbox-e2e` skill, on the PR review track, with the run placed on a
  loopback worker.
