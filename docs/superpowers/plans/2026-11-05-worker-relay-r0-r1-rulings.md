# Worker relay R0 and R1: rulings made during implementation

Every decision the controller took while executing plans R0 and R1a-R1d without asking. Each line: what was decided, why, and what it costs if wrong. Reviewed by Claude and Codex rounds as noted in each plan's history.

## R0

- The phone host keeps the old relay paths (/v1/host, /v1/phone); only worker code uses /v1/room and /v1/dial — the spec's "new code uses new paths" would break phones on older self-hosted relays — cost if wrong: a later one-line switch.
- On an allow-listed relay a data socket for an unlisted room gets 4403 instead of 4404 — plan-mandated, only reachable with a stale id — cost if wrong: a different logged close code.
- `cargo clippy -p dat -- -D warnings` already failed on ~48 rustc-1.96 lints in untouched code; only changed lines gate — cost if wrong: old lints linger.
- Close-code and backoff constants stay in server/mod.rs — the server still uses them all — cost if wrong: none.

## Release gate

- R2 is merged. R1 and R2 ship in the same release; no release before `keys.rs` holds the maintainer's key and the signing secrets exist (R2a decision 5).

## R1A

- implementers T1/T5 sonnet, T2-T4 opus (security/concurrency in a 2.9k-line daemon) — cost if wrong: only spend.
- worker_cli test HELLO const bumped 2→3 by implementer (not in brief) — required by VERSION=3; mechanical — cost if wrong: none.
- bare-hello-on-connector.sock refusal text changed to contain "via or admin" — brief text contradicted its own test — cost if wrong: wording only.
- unreadable meta.json — follow/cancel go on, start/blob_get error (plan-mandated, very unlikely, atomic writes) — parked — cost if wrong: an SSH op with corrupt meta stops deduping/serving its blob.
Task 4: review approved (0 Crit/Imp). Ruling: fix Minors 1-3 now (principals registered before awaits; cancelled count only removed ops; grant pushes the count it observed) — R1b revocation builds on them — cost if wrong: one extra round.
- I1 fixed both ways — bounded daemon tombstone (HELLO_TIMEOUT+30 s, not an indefinite deny list) AND an R1b contract (connector shutdown(Write)+drain to EOF before cancel_principal) — the tombstone keeps the daemon correct without trusting R1b — cost if wrong: an unpair+re-pair of the same laptop within ~35 s is refused once.
- parked — open_session holds `sessions` across tokio::spawn; on a closing runtime EndOnDrop could self-deadlock (hang at exit only) — cost if wrong: a rare hang during daemon shutdown.
- parked — other lock sites still .lock().unwrap(); a panic under a lock poisons it until restart — cost if wrong: daemon unusable until restart after an unrelated panic.

## R1B

- execution order 1,2,3,4,5,6,7 sequential — skill forbids parallel implementers — cost if wrong: wall-clock.
- carry R1a's tombstone + EOF-drain contract into T4/T5/T6 dispatches — plan predates R1a's final fixes; spec §5.5 intent (revoked key's ops cancelled) — cost if wrong: one extra review round.
- implementers T1/T2/T7 sonnet; T3-T6 opus (pumps, admission, pairing concurrency). Clippy: dat changed lines only; dat-remote fully clean.
- split test shrunk to 8 MiB/30 s (brief 32 MiB/10 s infeasible in debug snow) — reviewer agrees brief wording unworkable — cost if wrong: weaker deadlock discriminator.
- worker_cli help test changed to "no line starts with `relay `" (connector doc says "relay room") — reviewer confirms the separate git-pipe assertion still catches an alias leak — cost if wrong: a mid-line leak goes unnoticed.
- Task 4 deviations accepted (admit uses refresh not restart; one timeout_at deadline for dial+admission) — closer to the 10 s global — cost if wrong: none.
- a worker hostname that isn't a valid id (e.g. desk.lan) is sanitized into one for the pairing code, not refused — dotted hostnames are common; spec §5.2 names the worker by its name — cost if wrong: the code shows desk-lan instead of desk.lan.
- rekey cancels after notify (binding revocation order, spec §4.3) and also removes pairing.json (open code pins old key) — deviations from brief, reviewer approves — cost if wrong: none.
- plan-mandated "keep a differing dat-worker.service" overridden by spec §4.1 one-root-per-user — refuse when the kept unit names another --root, keep only for the same root — cost if wrong: an owner with a hand-edited unit must reconcile it.
- unpaired is sent right after remove+refresh (true = key removed); false/timeout = unknown — cost if wrong: laptop can't tell a slow cancel from success.
- keep the spec's 30 s connector ping; R1c's paired silence limit = 45 s (carry → R1c) — cost if wrong: a paired link declared dead at 25 s during a slow line.
- a running old (v2) daemon is detected and reported with the restart command, never restarted automatically (would kill jobs) — cost if wrong: owner runs one command.
- reload failure fails closed (Codex I1 overrides the earlier "fail open, doc it" deferral) — cost if wrong: a typo in controllers.json locks out every laptop until fixed (visible error).
- the connector hello's `worker` name uses the same derived valid id as the code and the paired reply — one name per worker for the laptop — carry → T6 — cost if wrong: laptops show desk-lan.

## R1C

- order 1,2,3,4,5,6,7 sequential — no parallel implementers — cost: wall-clock.
- implementers T1/T7 sonnet; T2-T6 opus (error contract, Flow integration, deadlines). Clippy: dat changed lines only; dat-remote fully clean. ENV: CARGO_HOME=/tmp/ch.
- Task 2 review Important 1 (plan-mandated `forgets` only matches the agent op id; a drain refusing box_files/blob_put before agent_job's start keeps a remote_op that was never created) is fixed in Task 4's executor — only it knows whether the agent op was started — cost if wrong: one fix round in T4.
- SSH/command workers also get the v3 refusal semantics (drain refusal on start = wait; forbidden: hello escalates at once) — spec §5.3 makes updating:/forbidden: apply to every session kind — cost if wrong: an SSH laptop waits instead of failing a stage during a worker drain.
- four concurrent 64 MiB uploads at the 1 Mbit/s floor miss their per-transfer scaled deadline (~2730 s needed vs 1365 s) — outside the published envelope; spec §12's claim (a fifth small upload waits then finishes) is what 7b asserts; record as a stated limit in docs — cost if wrong: parallel big uploads on a very slow link fail and retry.
- Claude I1 (failed job per refusal cycle) fixed in R1c Flow, not deferred to R1d — R1d builds its texts on it — cost if wrong: none.
- G3 deletes a refused start's own job_started row and job dir (first event deletion) rather than a refused marker — no incremental readers; a marker still adds rows — cost if wrong: an audit trail of refused starts is lost.
- G7 — the app's workers-save does the unpair itself and returns "unpaired": [{worker, outcome, message}]; save can block ~16 s per removed paired worker → R1d shows a pending state.
- G5 residual accepted as a stated limit (pre-encryption 4401 over the relay can still escalate; §7.1 availability-only) — cost if wrong: a hostile relay creates false Inbox escalations.
- liveness — the connector sends its own encrypted ping every 30 s on the down direction (spec §4.2 step 6, both ways), so the laptop's watchdog sees inbound bytes while its own pings are queued behind a long line — cost if wrong: one ping frame per 30 s per connection.

## R1D

- order 1,2,3,4 sequential; implementers sonnet for T1/T4, opus for T2/T3 (UI state + copy); screenshots via the dat-ui-screenshot skill where the brief asks for visual checks.
- plan-mandated argv form for --update-endpoints overridden — R1c decision 13 (codes never in argv); use `-` + stdin — cost if wrong: none.
- renaming a paired row must not unpair it — dat's workers-save counts a paired entry as dropped only if no saved row keeps the same key (fix at the source, protects every client) — cost if wrong: none.
- Task 4's task review folded into the R1d final review (Claude opus + Codex check docs against code/CLI) — docs-only change — cost if wrong: a doc error found one round later.
- a rename of a paired worker with pending cancels is refused with an actionable message (not migrated) — simplest safe option — cost if wrong: the owner waits for cancels to deliver before renaming.
- until R2, app/docs give the R1c Decision 10 loopback bootstrap, never a not-yet-existing command as an instruction — cost if wrong: none.
- dat's own texts naming `dat worker setup --local` stay — spec §14 ships R1 and R2 in the same release (release gate: R1 must not be released without R2) — cost if wrong: a build released early shows a missing command.
- N1 fixed by ordering (marker before DONE; guard checks runs then pending files) rather than a new intent record — cost if wrong: one more round.
- When a stopped run's worker cannot be resolved at all (entry removed by hand), the stop still completes — there is nowhere to queue the cancel and blocking would hang the run forever — cost if wrong: that job runs on until the 24 h abandonment.
