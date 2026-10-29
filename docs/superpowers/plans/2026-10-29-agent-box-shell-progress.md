# Agent box shell: progress and how to resume

Status as of 2026-10-29: paused. Tasks 1–6 are done and reviewed. Task 7 is partly done: the client is committed but not reviewed. Tasks 8–10 and the final whole-branch review have not started. Draft PR: #15.

Spec: `docs/superpowers/specs/2026-10-29-agent-box-shell-design.md`
Plan: `docs/superpowers/plans/2026-10-29-agent-box-shell.md`

## How to resume

1. Work in a separate git worktree, not the main checkout. The main checkout's branch gets switched while long work runs. Commands:
   `git worktree add ../dev-agent-team-agent-box-shell feat/agent-box-shell` (or reuse the existing one)
2. Execute the plan with superpowers:subagent-driven-development from **Task 7**:
   - Task 7's client (`images/agent-base/dat-box`, `dat-box.test.mjs`, Dockerfile COPY) is committed. It needs its task review, and then the Rust wiring listed below.
   - Before Task 1 of a new run, copy the "Rulings" section below into the new SDD ledger. The rulings bind later tasks: Task 7's rulings 1–6, and the shutdown/restore contract.
3. Run tests with `cargo test -p dat -- --skip worker::images`. A pre-existing flaky test in `crates/dat/src/worker/images.rs`, around line 473, hangs the full suite: its fake `docker` runs `cat > ctx.tar` with stdin left open. Run box tests with `DAT_BOX_TESTS=1 cargo test -p dat shell_ -- --test-threads=1` in `network: open` mode. Proxy-mode box tests only work from the checkout whose `data/proxy` dat-proxy mounts.
4. Commits on this branch use `Mr Ceperka <johnnychudomsky@gmail.com>` with the `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` trailer. No global git identity is set on the dev machine.

## Task 7: what is left

Done (cc7d7b4 before the rebase): the `dat-box` node client covers the wire protocol, `--service`, `--timeout`, `--help`, and exit codes 124/125/2. It never half-closes the socket, and `DAT_BOX_CAP` caps the timeout. The 7 node tests pass. The `dat/agent-base` image has not been rebuilt.

Not done:
- `boxshell::shell_allowed(repo, agent, state)`. It returns true only when all of these hold: the repo has `agent_shell`, `needs_box(state)` is true, the role's tools include Bash, its egress is not empty, and its workspace mode is not `none`.
- `boxshell::stack_note(repo, services, shell)`, added to the system prompt next to `refs_note` (runner.rs). It goes to every repo with `stack:` and any role that has a workspace.
- `ShellSpec.writable` (serde default), and `guard::take(.., except)` via `:(exclude)` pathspecs. `mode: ro` roles guard the whole worktree except their `writable` paths. QA writes `{tests}/qa`. Test: `whole_tree_except_writable`.
- `JobSpec.shell: Option<ShellSpec>` (serde default) and `Job.box_socket`. `docker_args` mounts the socket dir at `/run/dat:ro`, sets `BASH_DEFAULT_TIMEOUT_MS=600000` and `BASH_MAX_TIMEOUT_MS=1800000`, and sets `DAT_BOX_CAP=600` for Codex models.
- In flow.rs `agent_job`: decide eligibility, fill `shell` (built from `gate_spec`, plus the expanded readonly/writable lists), and raise `timeout_secs` to at least 2700.
- In `LocalExecutor::agent_job`: the socket is `<root>/data/jobs/<job_id>.box/box.sock`, in a 0700 dir. Run `Gateway::start` **before** the container starts. Run `shutdown().await` after the container exits and **before** returning the outcome. A restore failure fails the job. A restart failure is only logged; make `shutdown` tell the two apart.
- An integration test that drives a real `Gateway` (with a fake runner) through the node client.
- Watch the unix socket path limit (108 bytes) for long roots and job ids.

## Ledger (verbatim from the SDD run)

Includes the pre-flight scan, every ruling made for the user, the deferred minor findings for the final review, and the per-task commit ranges. Commit hashes are from before the rebase onto main; the subjects are unchanged.

# SDD ledger — plan: docs/superpowers/plans/2026-10-29-agent-box-shell.md
Branch: feat/agent-box-shell (from feat/codex-agents 089865d). Groundwork commits cc93276, da8f06b.
Git identity for commits (user's choice): GIT_AUTHOR/COMMITTER = "Mr Ceperka <johnnychudomsky@gmail.com>"; trailer Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>.
Spec: docs/superpowers/specs/2026-10-29-agent-box-shell-design.md

## Pre-flight scan
| Pair / task | Produces vs consumes | Finding |
|---|---|---|
| T1↔T2 | T1 Stack::patterns()/mapped()/check_from_file → T2 resolve_files(&Stack) | consistent; T2 re-changes readers T1 switched to patterns() — fine |
| T2↔T3 | box_files → Vec<(PathBuf src, String rel)> → redact::secrets | consistent (src = from file for mapped) |
| T3↔T5 | T5 "Consumes LineRedactor" | conflict: T5's shell() streams raw bytes; redaction is T6's job |
| T4↔T6 | guard::take/Snapshot::restore | consistent |
| T5↔T6 | stack::shell/ShellResult → T6 run injection uses `ShellCall` | gap: ShellCall never defined |
| T6↔T7 | ShellSpec, Gateway::start(sock, job_id, Target, ShellSpec) | consistent; T7 builds Target from GateSpec like LocalExecutor::gate |
| T7↔T8 | JobSpec.shell: Option<ShellSpec> | consistent |
| T1↔T9 | check_from_file used by doctor | consistent |
| T1 self | tests vs code | consistent |
| T2 self | consistent |
| T3 self | consistent |
| T4 self | consistent |
| T5 self | Consumes line contradicts its own signature (no redactor param) | see ruling |
| T6 self | ShellCall undefined | see ruling |
| T7 self | socket dir data/jobs/<id>.box, mounted at /run/dat → client default /run/dat/box.sock | consistent |
| T8 self | consistent |
| T9 self | consistent |
| T10 self | manual acceptance, no commits | consistent |

Ruling: T5 does no redaction; its "Consumes: LineRedactor" line is void; T6 redacts the stream — spec §5.2 puts redaction before output reaches an agent, which is the gateway — cost if wrong: none, redaction still happens in T6.
Ruling: define `pub struct ShellCall { pub target: stack::Target, pub service: Option<String>, pub command: String, pub timeout: Duration, pub on_out: Box<dyn FnMut(&[u8]) + Send> }` in boxshell; run injection = `Arc<dyn Fn(ShellCall) -> Pin<Box<dyn Future<Output = Result<ShellResult>> + Send>> + Send + Sync>` — plan named but never defined it — cost if wrong: a signature tweak in T6 only.

## Progress
Task 1: dispatched (base da8f06b, implementer sonnet)
Task 1: implemented 002b655 (DONE_WITH_CONCERNS: no separate RED run; one flaky fake-docker test hang, passed on rerun); review dispatched (sonnet)
Task 1: minor (deferred): mapped() with unset HOME turns ~/x into relative x; relative `from` accepted — carried into Task 2 (require absolute from after ~ expansion)
Task 1: minor (deferred): duplicate path between Mapped and Pattern not rejected
Task 1: minor (deferred): glob test covers only `*` (code checks *?[)
Task 1: minor (deferred): stack.rs box_files allocates patterns() just to test emptiness
Task 1: minor (deferred): no separate RED run (process)
Task 1: complete (commits da8f06b..002b655, review clean)
Task 2: dispatched (base 002b655, implementer sonnet; carries absolute-from ruling)
Task 2: implemented a060a51 (DONE_WITH_CONCERNS: no RED output recorded); review dispatched
Task 2: minor (deferred): repo with only {path, from} entries still requires a `source` checkout (ignore check uses worktree) — confirm intent in final review
Task 2: minor (deferred): symlinked `from` accepted (metadata follows symlinks); TOCTOU between check and read
Task 2: minor (deferred): mapped `path` with `..`/absolute not guarded in resolver (check_stack relative() check covers patterns() — verify in final review)
Task 2: minor (deferred): no RED run recorded
Task 2: complete (commits 002b655..a060a51, review clean)
Task 3: dispatched (base a060a51, implementer sonnet)
Task 3: implemented d93fc02 (DONE_WITH_CONCERNS: partial RED; box_files re-run per gate can fail gate after command; parser splits at first =/:; implementer pkill'd hung cargo — serve unaffected). Note: a fake-docker test hung in T1 and T3 runs — flaky, for final review
Task 3: Ruling: redact the full gate output, then tail (plan said "redact the tail") — spec §5.2 requires no secret fragment reach the agent; tail-first can cut a secret mid-value — cost if wrong: negligible CPU on large outputs
Task 3: minor (deferred): single-line/minified JSON values keep trailing `"}` so not redacted (e.g. service-account JSON) — final review should triage, likely must-fix
Task 3: minor (deferred): multi-line values (PEM) only first line collected; comment lines yield secrets (over-redaction)
Task 3: minor (deferred): box_files error after gate command fails the gate (fail-closed) — conscious choice to confirm
Task 3: minor (deferred): test temp dir fixed name, test placement, mod order, keep() cases untested
Task 3: fix round 1/5 (1 addressed, 0 open; commits d93fc02..f0683fc)
Task 3: minor (deferred): redact now runs on uncapped gate output, O(secrets × output)
Task 3: complete (commits a060a51..f0683fc, review clean)
Task 4: dispatched (base f0683fc, implementer sonnet; added symlink test + absent-before-take rule)
Moved to worktree dev-agent-team-agent-box-shell after user switched main checkout to main (12:3x). Task 4 attempt 1 killed before commit; partial files removed from main checkout. Ledger copied here; old copy in main checkout is stale.
Task 4: re-dispatch in worktree (base f0683fc)
Task 4: implemented bf23dbb (DONE; non-UTF-8 path errors; dirs/submodules not tracked); review dispatched
Task 4: Ruling: ignore-rule bypass (plan-mandated finding) must be fixed — restore lists files under the TAKE-TIME ignore rules: snapshot records every ignore-rule file that can affect read-only paths (.gitignore at root, in ancestors of each read-only path, and anywhere under read-only paths; plus `git rev-parse --git-path info/exclude`); restore temporarily puts take-time contents back for the listing, then reinstates current content for files outside read-only paths; ignore files under read-only paths are always guarded (even if they ignore themselves) — spec §4.4 intent — cost if wrong: extra code in guard.rs, a legit root .gitignore edit is never reverted (only swapped during listing)
Task 4: Ruling: restore must not abort on the first error (chmod 000 bypass) — treat unreadable/unstatable entries as changed, continue restoring everything else, return a combined error at the end listing failures — promoted from Minor: it is a bypass of the same guard — cost if wrong: slightly more code
Task 4: minor (deferred): empty dirs left after removing new files; non-UTF-8 names fail closed; readonly entries interpreted as pathspecs (--literal-pathspecs); test gaps (type swap, rm -rf, spaces); import order
Task 4: fix round 1/5 (2 addressed, 0 open; commits bf23dbb..71e688c)
Task 4: minor (deferred): unreadable/dir-replaced outside rule file deleted on put-back; listing failure returns before fixing known paths (fallback to snapshot keys); whole mode walks ignored trees for .gitignore (I/O); info/exclude shared across linked worktrees, briefly rewritten; core.excludesFile not covered
Task 4: complete (commits f0683fc..71e688c, review clean)
Task 5: dispatched (base 71e688c, implementer sonnet; rulings: no redaction here, reuse exec_timeout pieces, ensure-failure→Err, drop kills, open-mode box tests)
Task 5: implemented 6ac29ab (DONE_WITH_CONCERNS: proxy box test env-only failure in worktree; Drop kill blocks thread up to 60s; exit None on signal); review dispatched (opus)
Task 5: Ruling: Task 6 also moves shell's drop-time cleanup into a spawned tokio task (lock moved into the guard; kill_gate with its restart fallback, then settle_sweep, then release lock; eprintln on failure; blocking fallback when no runtime) — the gateway's disconnect path is exactly this drop, global constraint "a disconnected client kills its command" — cost if wrong: Task 6 slightly larger
Task 5: minor (deferred): timeout path drains 1s before kill, kill note discarded; exec_args_for_another_service "db" assertion weak; guard armed before spawn succeeds
Task 5: complete (commits 71e688c..6ac29ab, review clean)
Task 6: dispatched (base 6ac29ab, implementer opus; rulings 1-8 in dispatch: ShellCall def, async drop cleanup, redaction, progress lines, restore-error handling, queueing, socket 0600, protocol robustness)
Task 6: full-suite run hung 80 min on fake docker 'noop' (tmp script) — killed test PIDs 882376/887326; flaky hang recurring (T1,T3,T6) → final review must find the test
Task 6: implemented d77eebf (DONE_WITH_CONCERNS: no half-close in client; restore races in-flight kill on disconnect; background writer after sh exit bypasses restore; non-reading client stalls timeout; start_with takes Target)
Task 6: Ruling: per-job baseline replaces per-call snapshot — Gateway::start takes one guard::take of the role's read-only paths (under the gateway mutex); every call restores against that baseline afterwards; new `pub async fn shutdown(self)` (called by the executor after the agent container exits, before the job outcome returns/host commits — Task 7/8 wire it) restarts the compose services that received calls (`compose restart <svc>` via the box, kills any leftover/escaped process, DAT_GATE marker is escapable), then takes lock_key and does a final restore; Drop without shutdown does a best-effort spawned version — spec §4.4 (implementer must not change tests via the shell); per-call snapshot can't catch delayed writers — cost if wrong: a service restart at the end of every shell-using job (aym app re-runs composer install on start, fast with vendor present); an agent's own legit background processes don't survive job end (acceptable)
Task 6: Ruling: gateway-wide tokio Mutex held from call start through restore (lock order: gateway mutex → lock_key); after a disconnect, restore only after re-acquiring lock_key (the spawned cleanup releases it after kill+sweep) — Critical/Important findings 1,2 — cost if wrong: calls serialize slightly longer
Task 6: Ruling: overall per-call deadline = timeout + 30 s grace around the whole call incl. client writes; expiry treated as disconnect — finding 4 / "max 1800 s" — cost if wrong: none
Task 6: Ruling: guard::restore reports restored paths even on partial failure (return (Vec<String>, Option<anyhow::Error>) or error carrying paths) — finding 5 / ruling 5 — cost if wrong: small signature change in guard.rs
Task 6: minor (deferred): take/restore sync I/O on tokio worker (spawn_blocking); read_request without timeout; comment for kill not running at runtime shutdown
Task 6: fix round 1 implemented 4e07adc (also fixed O(n^2) LineRedactor on newline-free output). NOTE for Task 7: mode:ro roles with writable paths (qa: writable {tests}/qa) — whole-tree guard would revert legit writes; ShellSpec must exclude writable paths
Task 6: fix round 1/5 (5 addressed, 2 new open — outer call timeout counts lock wait + box start-up; final write unbounded while holding turn; commits d77eebf..4e07adc)
Task 6: minor (deferred): aborted calls emit no box_exec (covered by box_shell_closed); `services` recorded before the call runs (extra restart, Err on typo service)
Task 6: minor (deferred, out of scope): Out::push forced flush can split a secret, `held` not reset after forced flush — final review should triage
Task 6: fix round 2/5 (2 addressed, 0 open; commits 4e07adc..5f95bce)
Task 6: minor (deferred): stalled_client test non-deterministic about path; read_request has no timeout
Task 6: complete (commits 6ac29ab..5f95bce, review clean)
Task 7: Ruling: mode:ro roles guard the whole worktree EXCEPT their `writable` paths (qa: {tests}/qa) — extend guard::take with `except: &[String]` (git `:(exclude)` pathspecs) and ShellSpec with `writable: Vec<String>`; rw roles guard their `readonly` paths — otherwise qa's legit writes are reverted — cost if wrong: small guard API change
Task 7: Ruling: Gateway::start before the agent container starts; Gateway::shutdown().await after it exits and before agent_job returns; a restore failure in shutdown fails the job (tampered read-only files must never be committed); a restart failure alone is logged (eprintln + it's in the event) and does not fail the job — cost if wrong: an occasional failed job on box trouble
Task 7: dispatched (base 5f95bce, implementer opus; rulings 1-6 in dispatch)
Task 7: PARTIAL cc7d7b4 (dat-box client + tests + Dockerfile only; Rust wiring not done, unreviewed). User asked to stop and open a PR; remaining: Task 7 wiring, Tasks 8-10, final review
PAUSED 2026-10-29: rebased onto origin/main (old pre-merge codex commit 089865d dropped; backup branch backup/agent-box-shell-pre-rebase), pushed, draft PR #15. Resume at Task 7 wiring (client cc7d7b4 done, unreviewed), then Tasks 8-10, final review.
