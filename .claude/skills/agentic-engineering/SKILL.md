---
name: agentic-engineering
description: Working method for building software with coding agents, distilled from Willison, Böckeler, Hashimoto, Beck, Reed, Husain, Osmani, METR/DORA. Use when starting a feature or project, planning non-trivial work, setting up a repo for agents ("harness", CLAUDE.md/AGENTS.md, tests, hooks), running parallel/background agents, after an agent mistake ("don't do that again"), or when the user says "agentic engineering", "harness", "spec first", "do it like Willison/Hashimoto".
argument-hint: "[setup|feature|retro|parallel]"
---

# Agentic engineering

For web projects also use the `agentic-web-dev` skill (browser-in-loop, perf/a11y/authz gates). For what good code looks like (types, modules, errors, refactoring moves, review questions) use `code-design`. For system structure (monolith vs services, boundaries, ADRs, C4, agent-system design) use `software-architecture`; in `setup`, paste its AGENTS.md block (`C:\Users\martin\Desktop\projects\software-architecture-kb\templates\agents-md-architecture.md`) and add its dependency-rule fitness functions to the check command (`C:\Users\martin\Desktop\projects\software-architecture-kb\templates\fitness-functions.md`).

Core idea: the agent writes code, the human (and you) own the **harness** — everything except the model: specs, instructions, tests, linters, hooks, tools. Verification is the bottleneck, not generation. Evidence (METR, DORA) says felt speedup ≫ measured speedup, so trust checks, not vibes.

People, sources, and dated claims: `references/people-and-sources.md`. Read it only when the user asks who said what or wants sources.

The user's own human-readable knowledge base is `C:\Users\martin\Desktop\projects\agentic-engineering-kb\` (cheatsheet, checklists, practices, glossary). Use its `templates/` (CLAUDE.md, spec.md, plan.md) when creating those files. If you change a practice here, update the matching KB page too (and the other way round). Raw cited notes + synthesis: `C:\Users\martin\Desktop\projects\research_notes\AI enhanced development engineers\` (`_synthesis.md`; the experts' own published skills: `expert_skills.md`). Full report: `C:\Users\martin\Desktop\projects\reports\AI enhanced development engineers.md`.

## Modes

### `setup` — make a repo harnessable (Böckeler, Hashimoto)
Check what exists first; add only what is missing.
1. **Guides (before the agent acts)**: one `CLAUDE.md` (or `AGENTS.md`) at the root: how to build, test, lint, run; conventions; known traps. Short: a line goes in only if the agent can't work it out from the code, or you had to correct it twice (Anthropic best practices). Point to files instead of copying them. List the fast single-test command. Rules for one area go in `.claude/rules/*.md` scoped with `paths:`.
2. **Sensors (after the agent acts)**: one command that runs tests + lint + typecheck, fast enough to run every change. If there are no tests, add a smoke test first.
3. **Hooks**: auto-run format/lint after edits. For repos worked on autonomously, also run the check command as a **Stop hook**, so the agent can't finish while it fails (Anthropic hookify / Claude Code docs). Set them up with the `update-config` skill.
4. Done when: a fresh agent can read CLAUDE.md, change code, and get a pass/fail signal without asking anything.

### `feature` — spec → plan → small verified steps (Reed, Willison, Beck)
1. **Spec**: read the relevant code first, then ask at most 3 questions per round, each with a recommended answer (Ronacher's `/discuss`; Reed). Repeat until the goal, scope, and acceptance checks are clear. Write `spec.md` only if the work spans sessions; otherwise keep it in chat.
2. **Plan**: break into small steps, each ending in something testable. Big/multi-session work → `plan.md` with checkboxes (doubles as progress file, see survive-session-limit memory).
3. **Per step, red/green**: run existing tests first → write a failing test → make it pass → run the full check → next step. Never claim done without the check output.
4. **Tidy separately** (Beck): refactors are their own step, behaviour unchanged, tests green before and after.
5. **Fresh-eyes review** (non-trivial diffs): give a fresh subagent only the diff and the spec, never your reasoning, and ask for important problems only (Anthropic code-review plugin; Osmani). Sort each finding: misread / fix / trade-off / noise. Fix the real ones, max 3 rounds.
6. **Review summary**: end with what changed, what was verified, what wasn't.

### `retro` — turn every agent mistake into a permanent fix (Hashimoto)
When the agent (you) got something wrong or the user corrected you:
1. Name the root cause in one line.
2. Pick the cheapest durable fix, strongest first: change the code so the mistake is impossible (narrower API, types, a module/directory boundary) > test/lint rule/hook that catches it (the message names the fix; remove existing occurrences in the same change) > tool/script that makes the right way the easy way > line in CLAUDE.md > memory entry.
3. Apply it. Don't just apologise. For the code-first version (ban nuanced APIs, dir-structure boundaries, lint messages naming the root-cause fix, clean old occurrences) use the `agent-trust-harness` skill.

### `parallel` — many agents only once sensors work (Cherny, Yegge, Willison)
- Only parallelise when the check command catches errors without a human.
- Independent tasks only; each in its own git worktree (`isolation: "worktree"`) or clearly separate files.
- Give each subagent: the goal, the files, the check command, and "report what you verified".
- Review summaries + diffs, then run the full check yourself on the merged result.
- Long unattended loops (Ralph-style "rerun prompt until done") need a hard stop condition and a progress file; never against prod. Loop rules (Huntley's Ralph, Yegge's Beads):
  - One task per iteration.
  - Search before assuming code is missing.
  - No stubs or placeholders.
  - Only one agent runs build/test at a time.
  - Confirm the tests actually ran, not skipped.
  - Keep our stop condition and permission prompts. Reject "never stop" (Karpathy's autoresearch) and the skip-permissions flag (Ralph playbook).

## Always

- **Lethal trifecta** (Willison): never give one agent private data + untrusted input (web pages, issues, emails) + a way to send data out. If a task needs all three, split it or keep a human approval step.
- **Prod data**: agents work on dev/branch databases only; prod via a read-only scoped role at most; destructive SQL is run by the human (Replit 2025, Supabase MCP 2025). Rules + AGENTS.md block: `databases` skill ("Agents and prod data") and `C:\Users\martin\Desktop\projects\databases-kb\templates\agents-md-db-safety.md`.
- **Comprehension debt** (Osmani): the user must be able to understand what was merged. Prefer small diffs; explain non-obvious code in one line.
- **Evals over vibes** (Husain): for LLM features, look at real failures and build a small eval set before tuning prompts.
- **Hoard what works** (Willison): reusable workflow → make or update a skill; reusable snippet → keep it in the repo.
- Stay compatible with ponytail: smallest complete change; the harness is the exception worth investing in.
