# Progress: plan approval UI, app design, remaining refactor features

Asked 2026-12-05 (Jan): (1) plan approval UI with questions and suggestions, like the code review
UI; (2) finish the app design per docs/VISION.md, docs/parts/ui.md, docs/ui-mockups; (3) build the
remaining refactor features (accepted ADRs not built yet). Continuation job re-checks this file.

## 1. Plan approval
- [x] `plan_reviewer` role (workflows.md › Plan review): schema with fixed categories, blocking/nit,
      2 rounds back to the manager (revise or reject with reason), leftovers + nits on the card.
- [x] Manager returns `questions` for the member (open decisions), shown on the card.
- [x] Structured plan answer: verdict, per-chunk comments, answers, accepted suggestions; approve
      keeps answers for later jobs; anything else goes back to the manager as feedback.
- [x] PlanReview screen (run page tab + inbox "Open plan"): chunks as cards, suggestions inline,
      questions with answer fields, comments per chunk, Approve / Request changes. Screenshots.

Built: `aa89249` (backend), UI commit after it.

## 2. App design (ui.md, mockups)
- [x] Sidebar, hash routes, Runs grouped (`99c9ab3`).
- [x] Runs: machine status strip (connections: no status API yet); machine column.
- [x] Run detail header: state or suspension, route, machine, package@version, cost; actions.
- [ ] Needs you: cards rendered from a kind → actions table.
- [x] Settings sections: Workspace · Connections · Subscriptions · Packages & workflows · Machines · Remote.
- [ ] Start: Tickets / Reviews per mockup.
- [ ] Usage per mockup; mobile shares routes.

## 3. Remaining refactor features (accepted ADRs)
- [x] 0015 manifest version, `x-*` (`268b8a4`).
- [~] 0017 version range: deferred; versions are compared in ~12 places (handshake, updater
      judge/compat) and only protocol 6 exists, so a range changes nothing until a second
      release must share a machine (the ADR's own trigger). Revisit then.
- [ ] 0006 connections: one auth resolution, whoami + scopes test, status chip (feeds the Runs strip).
- [ ] 0036 code side: `cleanup_proposal` card, baseline check wrapper (`checks/baseline/<rule>.txt`).
- [ ] 0018 rest: trace (criterion → test → hunk) from the test author's output; mutation evidence later.
- [ ] 0022 routes quick/standard/full (triage picks, promotion only heavier).
- [ ] 0004 one suspension mechanism; 0013 outbox; 0021 chunk lead; 0007 tmux jobs;
      0008/0014/0016 knowledge server; 0023 registry mirror; 0009 TokenEconomizer ideas.
- Also done on the way: Needs you local-review card counts must-read hunks (`49c2f76`).
