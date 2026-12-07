<!-- scripts/eval_summary.py --db data/state.db 2026-10-19 2026-11-14, read 2026-12-04 at 19a24ae -->
# Runs created 2026-10-19 .. 2026-11-14: 48

| Track | Runs | Without escalation | Escalations | Cost median / total |
|---|---|---|---|---|
| issue | 8 | 1 | 47 | $13.29 / $187 |
| review | 40 | 26 | 30 | $1.31 / $144 |

Checks answered with changes: 22

## Escalations by cause
| Cause | issue | review |
|---|---|---|
| connection/cli | 3 | 3 |
| connection/transport | 6 | 20 |
| ran out of turns | 1 | 0 |
| wrong or missing repo | 5 | 0 |
| package or config | 3 | 5 |
| red check | 12 | 0 |
| setup or push | 3 | 2 |
| agent gave up | 13 | 0 |
| other | 1 | 0 |

## Connection escalations before / after 7a65a17 (2026-11-10)
- connection/cli before: 6
- connection/transport after: 13
- connection/transport before: 13

## Ran out of turns (role, model of its last job)
- code_reviewer claude-opus-5-5: 1
  (turns used vs max_turns: not recorded in job_finished yet)

## Cost by state
- REVIEW_LOOP: $134.02
- CHUNKS: $60.47
- PLANNING: $44.61
- ESCALATED: $32.29
- CODE_REVIEW: $26.92
- MY_REVIEW: $9.56
- PLAN_REVIEW: $8.89
- PR_DRAFT: $7.64
- LOCAL_REVIEW: $5.63
- NEEDS_INFO: $0.65
- WAITING_QUOTA: $0.31
- TRIAGE: $0.15
- REVIEW_WATCH: $0.00

## Cost by role
- code_reviewer: $118.85
- lead: $84.46
- gap_hunter: $27.87
- verifier: $25.16
- implementer: $19.85
- test_author: $18.18
- manager: $10.79
- test_reviewer: $10.13
- chunk_reviewer: $10.11
- refiner: $2.80
- manager_tiebreak: $2.52
- scout: $0.38
- pr_writer: $0.02
- ?: $0.00
- codex_reviewer: $0.00

## Size per track
- issue -: 8
- review -: 40

## Cause rule matched
- connection/transport: 26 (dial tcp|dns error|ECONNRESET|error sending request|connection reset|connection error|timed out|tcp connect error|SendRequest|network is unreachable)
- agent gave up: 13 (\b(blocked|failed \(timed_out)|attempt limit|re-entered \d+ times)
- red check: 12 (tests? (still )?(pass|fail)|lint still failing|typecheck|gate failure|CI failure|disputing the tests)
- package or config: 8 (^package \S+:|workspace path|need a Claude model|unknown field|profile)
- connection/cli: 6 (^(bkt|acli|glab) .*(dial tcp|lookup|connection|timeout|EOF))
- wrong or missing repo: 5 (no repo chosen|wrong repo|isn'?t in (the checked-out repo|/work)|not in /work|/work is (the )?wrong|code (this|the) (task|ticket) (depends on|needs).*(isn'?t|aren'?t))
- setup or push: 5 (setup failed|docker pull|git (push|fetch)|husky)
- other: 1 (-)
- ran out of turns: 1 (ran out of turns)

## Escapes (ADR 0032)
no `pushed`/`merged` events recorded yet
