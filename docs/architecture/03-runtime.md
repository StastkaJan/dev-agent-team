# 03. Runtime scenarios

Each scenario lists the steps, who acts, and what is stored. "Code" means the orchestrator.

## S1. Ticket → PR (issue track, `full` route)

`quick` and `standard` routes replace the scout/manager jobs and the chunk loop with one `lead`
job plus gates, and run a lighter code review ([routes](../parts/workflows.md#routes)).

```mermaid
sequenceDiagram
  participant T as Tracker
  participant O as Orchestrator
  participant R as Runtime (job)
  participant M as Member
  participant V as VC host
  O->>T: poll assigned / @claude tickets
  O->>O: DETECTED → TRIAGE
  O->>R: refiner job (ticket JSON)
  R-->>O: ready? missing info? route
  alt missing info
    O->>M: interruption needs_info
    M-->>O: answer → TRIAGE again
  end
  O->>R: scout, manager, plan_reviewer jobs → plan
  O->>M: check plan_approve (if the package enables it)
  M-->>O: approve / correct
  loop per chunk
    O->>R: test_author → test_reviewer → implementer
    O->>O: gates (test, lint, typecheck, build)
    O->>R: chunk_reviewer
  end
  O->>R: code review roles
  opt route promoted (diff, must-read, gates, blocking finding)
    O->>O: → PLANNING on the heavier route, committed work kept
  end
  O->>M: check local_review (diff in app, nothing pushed)
  M-->>O: approve / request changes → PLANNING
  O->>V: push branch, open draft PR (intent from pr_writer)
  O->>V: wait for CI
  O->>M: check remote_review (PR ready)
  V-->>O: review feedback → PLANNING, or merged → DONE
  O->>T: write back (comment, link, status)
```

Stored at every step: state change + events + effects (outbox) in one transaction; job
input/output on disk; usage per job. A restart resumes from the stored state and runs pending
effects; each effect carries an idempotency key (the PR for a branch is found before one is
created).

## S2. Review request (review track)
1. VC connector lists PRs where the member is a reviewer; the member starts one (or `auto`).
2. `REVIEW_CONTEXT`: checkout at the PR head (read-only), gather description, linked ticket, CI.
3. `REVIEW_LOOP`: independent reviewer jobs with fresh context, findings merged and verified per
   finding; bounded rounds.
4. `MY_REVIEW` (user check): the member edits drafted comments in the app. Nothing is posted
   before submit.
5. Submit → VC connector posts; `REVIEW_WATCH` waits for new commits and offers a re-review.

## S3. Chat hands work to a workflow
1. Member asks in chat for a change ("fix the flaky test in orders-api").
2. Chat proposes a run: repo, package, short brief; the member confirms (one click).
3. Code creates a run with source `chat`, linked to the conversation; S1 continues from TRIAGE
   (or PLANNING on the package's lightest allowed route if the brief is complete).
4. Chat shows the run's state changes and user checks inline; answering in chat or the inbox is
   the same action.

## S4. Chat creates a workflow
1. Member describes a workflow; chat drafts a package (manifest, prompts, schemas).
2. Code runs `package check` (schema, roles exist, bounds set, tools allowed).
3. User check `asset_approve`: the member reads the diff of the package.
4. Install locally; optionally publish to the team catalogue (knowledge server).

## S5. Offload a job to another machine
1. Placement: the run's host choice (profile default, `--on`, or move) names a compute unit.
2. Code sends the job spec to that unit's daemon (LAN or relay). The daemon creates a named tmux
   session `dat/<run>/<job>` and starts the runtime in it.
3. The session streams output; the member can attach from Terminals.
4. Result returns to code; code acknowledges; the daemon keeps the session until ack (so a lost
   link never loses a result).
5. Unit unreachable → run suspends with reason `host`; code probes; resume, or the member moves it.

## S6. Suspend and resume
Any state can suspend: `quota` (no subscription left), `host` (machine away), `escalation`
(error, bound hit). One record: `{reason, resume_state, since, detail}`. Resume happens on its
trigger (quota back, host back, member answers `retry` or gives direction). `stop` ends the run
and cancels any live job on its machine.

## S7. Agent uses team knowledge
1. Job starts: code mounts the approved AI assets for this role and repo (pinned versions,
   recorded on the job). Hooks and MCP configs come only from this step.
2. During the job the agent calls gateway tools: `search_code`, `search_assets`, `get_asset`,
   `get_facts`. The gateway adds the member token, calls the knowledge server, audits the call.
3. Fetched skills and facts are recorded on the job (name + version) for replay.
