---
name: agent-trust-harness
description: Turn agent corrections into deterministic guardrails so agent code can be trusted at high volume (Lauren "Potato" Tan, SpaceXSI, "All Code Is Slop (Except Mine)", AI Engineer 2026-11). Trust pyramid - code/API design > lint/types/tests > runtime + formal verification > prose rules last. Use after correcting an agent ("don't do that again"), when agents copy bad patterns, add justification comments, misuse nuanced APIs (useEffect, timers), cross forbidden boundaries, or when the user says "slop", "trust my agents", "software factory", "auto-merge agent PRs", "lint rule instead of rule", "feature map", "verification artifacts".
argument-hint: "[correction|audit|verify]"
---

# Agent trust harness

Thesis: the engineer's job = keep or raise code quality while volume explodes. Not blind trust — invest in the agent's environment until you *can* trust it. Codebase is the agent's biggest input, so it copies whatever is there: weeds (workarounds, deprecated code, debt) spread. Keep it pristine; constraints are the concrete the new code grows around.

Overlaps `agentic-engineering` (`retro` mode = same "cheapest durable fix" ladder). This skill is the stricter, code-first version. Source transcript: `C:\Users\martin\Desktop\projects\research_notes\AI enhanced development engineers\lauren_tan_all_code_is_slop_transcript.txt`.

## Trust pyramid (spend effort top-down)
1. **Code itself** — API design, architecture, refactoring. Make the wrong thing impossible.
2. **Deterministic checks** — lint rules, types, compiler, dependency-graph rules, tests.
3. **Verification** — runtime (agent runs app, CDP/devtools), formal (TLA+, Lean), property-based.
4. **Prose last** — rules, skills, AGENTS.md. Only for things needing judgment.

## `correction` — every time you correct an agent
1. Ask: can code make this categorically impossible? (ban/wrap the API, restructure dirs, better API). Do that.
2. Else: lint rule / dep-graph rule with an **error message that tells the agent the root-cause fix**, not just "don't".
3. Clean up existing occurrences — otherwise they remain "the established pattern" and get copied.
4. Only if 1-2 impossible: one line of prose. Never let a single correction become an over-broad hard rule.
Goal: review checklist shrinks each time → eventually nothing left to review → agents merge own PRs.

## `audit` — patterns to look for
- **Nuanced APIs → ban in product code**, allow only inside a framework wrapper. E.g. React `useEffect`; imperative timers (`setTimeout`, `requestAnimationFrame`, `requestIdleCallback`) used as quick fixes for an architecture clash (imperative vs declarative) → GC churn, jank.
- **Context through directory structure** — e.g. `electron/main` vs `electron/renderer` top-level dirs, cross-imports banned by lint + dependency analyzer. Boundaries visible in paths are cheap to enforce.
- **Comments as escape hatch** — agents write comments/docs justifying not doing the right thing. Comments go stale, are unenforceable, humans skip them. Ban ~99% of comments (lint); push intent into code and checks. (In this repo set, ponytail's "comment only the why" still applies — flag *justification* comments as smell.)
- Workarounds, deprecated paths, TODO debt → remove or lint-block new uses.

## `verify` — review artifacts, not diffs
- Code review shrinks to checking **verification artifacts**: videos, screenshots, diagrams, state charts, proofs.
- **Runtime verification**: agent runs the app itself with real dev tools (Chrome DevTools Protocol, Playwright).
- **Feature map**: sitemap of user-visible features → shared vocabulary ("the thing in left sidebar" resolves). Keep in the runtime-verification skill.
- **Custom CLI drivers** inside skills: reusable, testable, cut tokens vs ad-hoc scripting.
- **Formal**: TLA+ model-check major multi-device flows (notifications); Lean for algorithms (e.g. virtualization list: no flicker/jitter). Another layer, not a silver bullet.
- **Property-based UI tests** (e.g. Bombadil).
- **State chart** of user-facing state machine — easy to review intent alongside screenshots.
- Expect most tokens (~70%) to go to verification. Old techniques, now cheap because agents write/maintain them.

## Before automating ("software factory")
If the inner loop yields slop, automating it yields more slop + more tokens. Order: codebase constraints → static analysis → runtime/formal verification → *then* outer loop (release-triggered fuzz agents that open + auto-merge fix PRs).

## Claimed results (speaker's team, Oct 2026; vendor talk, treat as anecdote)
3k PRs/month solo, 11k/month team, 227 contributors, daily stable release, revert rate ~0.5% steady, app perf improved on startup/typing/chat switching. Took ~6 months to build the harness.
