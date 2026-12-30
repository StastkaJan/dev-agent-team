# 0042. A PR review doesn't run `setup_host` unless the repo allows it

- Status: accepted (2026-12-30, Jan Šťástka in chat)
- Date: 2026-12-30
- Deciders: Jan Šťástka (agent-drafted)
- Supersedes: in [0037](0037-review-runs-the-repo.md), the `setup_host` sentence
  of decision 1, the reasons listed in decision 4, and the `setup_host` half of the threat row.
  The rest of 0037 stays.

## Context
`commands.setup_host` runs on the member's machine, not in a container, with the Git provider's
token in its environment (`gates.rs`, `run_host`). It exists for private dependencies that only the
member's own login can fetch, and nothing runs unless a repo sets it.

ADR 0037 made a review run the repo's checks, `setup_host` included, in a checkout of the PR's head.
An install command such as `npm ci` also runs the install scripts the PR brings along. So for a repo
with `setup_host`, whoever can open a PR can run code on the reviewer's machine as the reviewer,
before the reviewer has read a line. ADR 0037 accepted that "for the profile's internal repos",
where everyone who opens PRs is a colleague. dat is meant for other teams too, and on a public
repository anyone can open a PR.

## Decision drivers
- Q1 security: the code under review is untrusted input.
- A review must not get quietly worse: when checks don't run, it says so (0037, decision 4).
- Teams that rely on today's behaviour can keep it with one line.

## Considered options
1. **Off in reviews, allowed per repo.** `commands.setup_host_in_reviews: true` keeps today's
   behaviour. Without it, a repo with `setup_host` reports "checks not run" and the reason.
2. Run it only when the PR's branch is in the repository itself, not in a fork. Needs no setting, but
   anyone with push rights, or a stolen account that has them, still runs code on the machine, and
   each Git host reports forks differently.
3. Ask before each review. The safest that still runs the checks, but one more question per PR; it
   can be added on top of option 1.
4. Keep today's behaviour and only warn.

## Decision
Option 1.
- `review_checks_skip` returns "not run" for a repo with `setup_host` and without the setting, on this
  machine as it already does on a worker. The reason names the setting.
- Checks aren't run without the host setup: with dependencies missing they would be red for a
  reason that has nothing to do with the PR.
- Issue runs don't change: there the branch is the member's own.

## Consequences
- Good: reviewing a stranger's PR runs none of its code outside a container.
- Bad: a team that sets `setup_host` loses the review's checks after updating, until it adds the line.
  `dat doctor` names those repos until the setting is there; `false` keeps the checks off and
  silences the row.
- With the setting on, the risk of 0037's threat row is accepted for that repo, by name.

## Exit check
- Tests: a review of a repo with `setup_host` runs no host command and stores the reason; with the
  setting it runs once, as today; an issue run is unchanged.
- `dat doctor` lists a repo with `setup_host` and without the setting.
