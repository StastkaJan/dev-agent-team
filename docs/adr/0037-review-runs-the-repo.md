# 0037. A PR review runs the repo's checks once per pass; reviewers read the result

- Status: accepted (2026-12-07)
- Date: 2026-12-07
- Deciders: Jan Šťástka (agent-drafted from a chat on 2026-12-07, revised after two fresh reviews)
- Amends: [0030](0030-browser-check-both-tracks.md) decision 1 ("the review track does not run
  gates"), [workflows.md](../parts/workflows.md) (review track `ReviewContext`), the
  [run host spec](../superpowers/specs/2026-11-02-run-host-selection-design.md) "No gates for
  review runs", the [threat model](../architecture/06-threat-model.md), [parity.md](../parity.md).

## Context
**Review runs execute nothing.** The review track's checkout is a detached worktree at the pinned
PR head (`review_context` → `prepare_review_checkout`, `crates/dat/src/review.rs`). It has no
dependencies installed and runs no gates. The review roles `code_reviewer`, `gap_hunter` and
`verifier` have the default tools `[Read, Grep, Glob]` (`config/agents.yaml`). The only test
signal is the PR's CI status (`rv.ci`, passed to reviewers as `"ci"`).

**Reviewers try to run things anyway.** On 2026-12-07, about one in four `code_reviewer` jobs on
`video-player`, `billing-api` and the iframe repos called `Bash`: to run tests, to read `git log`,
or to check a peer repo. Every call failed with `No such tool available: Bash`. Nothing in the
prompt says the reviewer has no shell, so those turns are wasted, and a finding that a test run
would settle stays a guess.

**What a shell could do here is narrow.** The box shell implementers use (`dat-box`) runs only a
repo's *named* checks when the repo has no `stack:`. That is every repo of the team. A call runs the whole
`lint`, `typecheck`, `test` or `build` command, never a single test or an arbitrary command
(`stack_note`, `gates::check`). So a reviewer with a shell could only rerun the same whole checks.
Running them once per pass and handing every reviewer the result gives the same evidence. It needs
no Bash, no box state, no reaper change and no worktree guard.

**The gate already exists.** `GateKind::Green` (`gates::green`) runs `setup` and then `lint`,
`typecheck`, `test` and `build`, each one the repo configures. `setup` (`gates::setup`) runs
`commands.setup_host` on the host, then `commands.setup` in the repo's image. It skips both when
the `<wt>.setup-done` stamp matches the lockfiles. Check containers get the public registries list
plus `repo.egress`, and with `registries:` set, read access to the private registry through the
proxy mirror (`gates.rs`).

**Which repos of the team have checks** (its profile's `repos.yaml`):
- `video-player`: `setup`, `lint`, `test`, `build`.
- `billing-api`: `setup_host` (frontend dependencies), `setup`, `lint`, `typecheck`, `test`.
- `orders-api`: `setup_host`, `lint`, `test`.
- `atlas`: `setup_host`, `lint`, `typecheck`.

None has `stack:`. None of the other repos has checks.

## Decision
1. **`ReviewContext` runs the `Green` gate once per pass.** It runs on repos with any check
   command and no `stack:`. It runs after the checkout is prepared at the pass's head and before
   the pass is activated (the save that resets `rv` and logs `review_pass`). `setup_host` runs
   as it does for issue runs, with the app's secrets (chosen 2026-12-07, see the threat row). An
   incremental pass runs the checks again at its new head. A retry of `ReviewContext` before
   activation runs them again; the setup stamp keeps the setup part cheap.
2. **The result goes on the pass and to every reviewer.** `rv.checks` is a list of
   `{name, ok, tail}`: one entry per check that ran, the tail cut as the implementer's
   `gate_failure` tail is. `code_reviewer`, `gap_hunter` and `verifier` get it in their input as
   `"checks"` beside `"ci"`. The review prompts say: a red check is evidence, quote its name and
   tail in the finding; a green check doesn't prove the changed lines are tested. `MyReview`'s
   header shows the checks next to CI, with a red one flagged the same way as red CI.
3. **Failures don't escalate; outages still do.**
   - A failed or timed-out check (`GateResult.ok == false`, setup included) is a result. The pass
     goes on, and `rv.checks` holds it.
   - An error from the gate call itself (Docker down, a lost worker) follows `ReviewContext`'s
     usual retry and escalation, like a failed fetch.
4. **When checks don't run, `rv.checks` says why.** It holds one entry `{name: "checks", ok: null,
   tail: <reason>}`, which the prompt and `MyReview` show as "checks not run: <reason>". The
   reasons:
   - the repo has `stack:`. Running `stack:` repos' checks needs `ReviewContext` to be a box
     state; it waits until a profile repo with `stack:` is reviewed.
   - the run is on a worker and the repo has `setup_host`. A worker refuses `setup_host` repos
     (`check_gate` in the daemon), so the gate isn't sent.
   - the repo has no check commands. Then `checks` is left out and nothing is shown.
5. **Roles without `Bash` are told so, on both tracks.** A job whose role lacks `Bash` gets one
   line in its system prompt: "You have no shell: you can't run code, tests or git commands; don't
   call Bash." It no longer gets `stack_note`. Today read-only roles on `stack:` repos are told
   "failures come back to you as `gate_failure`" (`box_shell`, `flow.rs`), which is wrong for
   them. Roles with `Bash` are unchanged.
6. **Review roles keep their tools.** They get no `Bash`. Their workspace stays `ro`, and the
   checks run in check containers, not in the agent's container.

## Threat model row
| # | Threat | Response | Control | Check |
|---|---|---|---|---|
| new | A reviewed PR (a colleague's, or a compromised account's) changes `package.json` scripts, test config or a lockfile. The review's setup or checks execute that code | Mitigate in containers; accept for `setup_host` | `setup` and checks run in check containers: no secrets, egress = public registries + `repo.egress` (+ private registry read through the mirror, #1, #12). `setup_host` runs on the host with the app's secrets (e.g. the GitLab npm token), so a PR's install script can read them. Accepted on 2026-12-07 for the profile's internal repos. | Test: a review pass on a fixture PR whose `setup` reads `$HOME` and calls an unlisted host gets neither a secret nor a connection |

## Consequences
- Reviewers see red checks before they read the diff, and the verifier can keep a finding that
  a failing test backs.
- `ReviewContext` takes as long as the checks before round 0 starts (`yarn install` plus the
  suite on `video-player`). This costs no tokens.
- A review checkout holds its dependencies (`node_modules`, `.venv`) until the run's `cleanup`
  effect at Done, including while in `ReviewWatch`. The worktree sweep covers it.
- Several review runs can run checks at once, with the same limits as issue-run gates. A cap
  waits until the disk or CPU shows a need.
- ADR 0030 decision 1 changes: CI state is still read and shown, and the review track also runs
  the repo's own checks as a gate.
- Rejected: a `Bash` box shell for review roles (the first draft of this ADR). It can only run the
  same whole checks, at the cost of a box state, reaper changes, the worktree guard, a 2700 s job
  timeout floor and changed self-review on issue runs.

## Exit check
- `cargo test -p dat --bin dat` is green, with new tests:
  - a scripted review pass (`flow_e2e.rs`, `Scripted` executor) runs `Green` once before round
    0 and puts `checks` in every reviewer's input;
  - a failed check doesn't escalate; a gate error does;
  - a worker run on a `setup_host` repo, a `stack:` repo, and a repo with no checks each give
    the stated `checks` value;
  - a role without `Bash` gets the no-shell line and no `stack_note`;
  - the threat row's fixture test.
- Real reviews, run locally:
  - `video-player` and `billing-api`: `checks` holds every configured check, and `MyReview`
    shows them;
  - an iframe repo (no checks): no reviewer job calls `Bash`.
