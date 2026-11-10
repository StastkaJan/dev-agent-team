---
name: ux-design
description: UX interaction design for websites and web apps built with coding agents - user flows, information architecture, navigation, forms and validation, empty/loading/error states, feedback, onboarding, usability review, lightweight user research and usability testing, UX for AI features and agentic UIs, and avoiding dark patterns (EU/CZ law). Distills Nielsen & NN/g (Moran, Budiu, Gibbons), Krug, Norman, Cooper, Spool, Wroblewski, Silver, Jarrett, Yifrah, Yablonski, Torres, Hall, Gothelf, GOV.UK, Baymard, Vercel, Microsoft HAX, Google PAIR, Brignull, Mathur et al. Use for "UX review", "is this usable", "user flow", "form UX", "onboarding", "error messages", "usability test", "confusing", "users get lost", "checkout drops off", "empty state", "loading state", "sign-up flow", "navigation/IA", "AI feature UX", "agent UI", "dark patterns".
argument-hint: "[flow|forms|review|research|ai]"
---

# UX design

Core idea: **make the next step obvious, the current state visible, and every mistake recoverable** (Norman's gulfs; Nielsen's heuristics). Ask only what you need (GOV.UK question protocol), design every state, never manipulate (Brignull; EU UCPD), and **trust real users over your own review**: LLM UX reviews are 20-70% accurate (Baymard; Moran/NN/g 2026).

Detail: `references/people.md`. KB: `C:\Users\martin\Desktop\projects\ux-design-kb\`. Cited notes: `C:\Users\martin\Desktop\projects\research_notes\UX interaction design\` (`_synthesis.md`; experts' skills in `expert_skills.md`). Report: `C:\Users\martin\Desktop\projects\reports\UX interaction design.md`. If you change a rule here, update the KB.
Visual design (spacing, type, colour, motion): `ui-design`. Complementary, don't duplicate: `design:ux-copy` (write the words), `design:user-research` (research plans, interview guides), `design:research-synthesis` (synthesise notes), `design:design-critique` (critique a mockup/screenshot), `web-accessibility` (deep a11y source: WCAG 2.2, keyboard/focus, screen readers, accessible components, EAA/CZ law), `design:accessibility-review` (quick WCAG audit), `sales-page` (conversion copy), `agentic-web-dev` (build loop, browser tools, ship gates).

## Inputs (gather first)
- Who uses it, their goal, how often (first-time vs daily), device, market (EU/CZ → law section applies).
- The key tasks (3-5) and the business outcome (Torres; Gothelf).
- Existing routes, components, form library, copy. Real data if any: analytics funnels, support emails, recordings.
- If unknown and it matters: ask once; else state assumptions as "We believe…" (Gothelf).

## Modes

### `flow` — design or fix a user flow / IA / navigation
1. **Frame**: user, goal, outcome metric, constraints (Torres; Cooper goal-directed).
2. **Flow table** before code: `step | user goal | screen/URL | states | what can go wrong | recovery`. Cover entry points, happy path, every branch, errors, exit/confirmation. No dead ends (Cooper; GOV.UK).
3. **Order**: eligibility/blocking questions first; branch so people see only what applies (GOV.UK form structure).
4. **Defer commitment**: value before sign-up; guest path; account creation on the confirmation page (Spool $300M button; Baymard: 18% abandon over forced accounts).
5. **IA**: users' words for labels; primary destinations visible, not only behind a hamburger (Wroblewski; Pernice & Budiu); each state has a URL so back/refresh/share work (Vercel). Many items or "users can't find X" → tree test (NN/g).
6. **States per screen**: empty, loading, partial, error, success, offline/permission (Kaplan/NN/g; Vercel).
7. Build, then walk it in the browser (`agentic-web-dev`).

### `forms` — any form, sign-up, checkout, settings
1. **Question protocol**: for each field: why needed, what you do with it, who must answer. Delete the rest (GOV.UK; Jarrett). Checkout target ~8 fields, average is 11.3 (Baymard).
2. **Structure**: long/branching/rare → one question or topic per page + check-answers page; short/frequent → one page, grouped (GOV.UK; Silver).
3. **Fields**: visible label above each input; no placeholder-as-label, no floating labels; single column; mark optional, not required; hint says why/format; width hints length; correct `type`, `inputmode`, `autocomplete`, `name`; no spellcheck/autocap on email/codes; allow paste (Silver; Vercel).
4. **Controls**: radios for few exclusive options, checkboxes for multiple, select last resort; date picker only for relative dates; trim input; accept spaces/hyphens in numbers (Silver; GOV.UK).
5. **Validation** (split; see KB debates): default **on submit**: error summary at top, focus moved to it, message beside each field, `Error:` prefix in `<title>`, input kept (GOV.UK; Silver). Add **on-blur** checks only for format-checkable fields in checkout/sign-up (email, postcode, card, password rules); clear the error on the keystroke that fixes it (Baymard; Wroblewski). Never validate before the field is finished. Always validate server-side.
6. **Submit**: never disabled before submitting; on submit disable + spinner + idempotency key; label = the action ("Send claim", not "Submit") (Silver; Vercel; GOV.UK).
7. **After**: check answers (Change link per row) → confirmation page + email; warn before leaving unsaved changes (GOV.UK; Silver; Vercel).

### `review` — "is this usable?", "UX review", "users are confused"
1. **Walk the key tasks in the real browser** as a first-time user: keyboard only, 375px, throttled network, wrong/empty/long input, back + refresh mid-flow. Screenshot each step. Never review from source alone.
2. Check against Nielsen's 10 heuristics + the rules below; AI features also against HAX (mode `ai`); EU sites against the law section.
3. **Evidence per finding**: observed step + screenshot + rule and source. Mark `observed` vs `suspected`. Severity 0-4 (Nielsen) (Baymard UX-Ray principle; glebis humane-agentic-design).
4. **Output**: verdict (Block / Needs changes / Approve) for the inspected scope only; table `Severity | Where | Problem (observed) | Fix | Source`; then "Checked / Not checked". Fix worst first, smallest change (Krug).
5. Close with: "These are hypotheses; confirm the top 3 with 3-5 real users" (Moran/NN/g; Krug).

### `research` — understand users or test a flow, as a solo dev / small business
1. **Question first**: what decision will this research change? (Hall). Write the riskiest assumption (Torres; Gothelf).
2. **Usability test** (Krug, Nielsen): 3-5 people per round from each distinct user group; 3-5 realistic tasks without UI words; think-aloud; you stay quiet; record. Watch, don't ask "would you use it?". Debrief same day: top problems → smallest fixes → next round in 2-4 weeks. Task coverage matters as much as headcount (Lindgaard & Chattratichart).
3. **Cheap sources**: support emails, sales calls, funnel drop-offs, session recordings, on-site search terms.
4. **Interviews**: past behaviour ("tell me about the last time…"), not opinions about the future; weekly if possible (Torres). Plans and guides: `design:user-research`; synthesis: `design:research-synthesis`.
5. **Surveys** only with a clear purpose and sample (Jarrett's Survey Octopus); Hall: casual surveys are mostly a bad idea.
6. **Synthetic users / LLM personas**: hypotheses and pilot guides only, never findings (Rosala & Moran; glebis).
7. Numbers (conversion, task time) need 20+ users or analytics, not 5 (Nielsen).

### `ai` — AI features and agentic UIs
1. **Expectations** (HAX G1-2; PAIR): say what it can do, what it can't, and how often it's wrong; show example prompts or suggested actions, not just a blank box (Nielsen's articulation barrier; Moran on GenUI controls).
2. **Invoke / dismiss / correct** (HAX G7-9): one-step invoke, easy ignore, edit-in-place and regenerate; keep the user's original.
3. **Uncertainty** (HAX G10; PAIR): when unsure, ask a clarifying question or offer N alternatives; avoid raw % confidence for lay users; label AI-generated content.
4. **Explain** (HAX G11; PAIR): show why/sources for consequential output; scale explanation to stakes.
5. **Fallback** (PAIR): a manual path when the AI fails, with context kept.
6. **Agentic actions** (Anthropic; HAX G16): show the plan before acting; gate irreversible/costly steps (send, pay, delete, publish) with a preview; don't ask approval for trivial reversible steps (approval fatigue); streaming progress with stop/interrupt; final log of what was done + undo where possible; stop conditions.
7. **Over time** (HAX G12-18): remember recent context, update cautiously, global controls (what it monitors, memory on/off), notify about capability changes.
8. **Agents as users** (Gibbons & Moran): descriptive labels, no icon-only controls, semantic HTML, predictable flows. For WebMCP/MCP apps use `agent-ready-web`.

## Rules (all modes)

**Feedback and states**
- React within 0.1 s; show busy state > 1 s; spinner 2-10 s; percent-done + cancel ≥ 10 s; say what's being processed (Nielsen; Sherwin/NN/g).
- No static "Loading…"; delay spinners/skeletons slightly and keep them a minimum time to avoid flicker; buttons keep their label while loading (Sherwin; Vercel).
- Empty state = what this is + why empty + one action to fill it (Kaplan/NN/g; `design:ux-copy`).
- Optimistic UI only with rollback/Undo on failure; announce async results politely (`aria-live`) (Vercel).

**Errors and control**
- Prevent first: constraints, good defaults, forgiving input formats (Nielsen h5; GOV.UK).
- Message = what went wrong + how to fix, in the label's words; next to the problem; not by colour alone; no blame, "oops", humour, "invalid"; "sorry" only for service failures (NN/g; GOV.UK).
- Keep everything the user typed (GOV.UK; NN/g).
- Reversible → do it + Undo. Irreversible/costly → confirm naming the object and consequence ("Delete 3 invoices? This can't be undone.") (Nielsen h3; Vercel; `design:ux-copy`).
- Problems the user can't fix → a "problem with the service" page with what to do next, not a field error (GOV.UK).

**Navigation and mental models**
- Follow conventions (Jakob's law, Yablonski); if the interface needs explaining, fix the interface (GOV.UK).
- Recognition over recall: show options, redisplay entered data, don't make users carry info between screens (Nielsen h6; Cowan ~4 chunks).
- Primary actions big and near; small icon targets get ≥ 24px (44 touch) hit areas (Fitts; Vercel).
- Group and order choices by frequency; don't cite "choice overload" as law (Scheibehenne et al. 2010 meta-analysis ≈ 0 average effect).
- Real links for navigation; state in the URL; restore scroll on back (Vercel).

**Onboarding**
- Let people do the real task first; teach in context ("pull"), dismissible and re-findable; no tutorial carousels (Laubheimer/NN/g; PAIR staged onboarding).
- Ask for permissions/data at the moment of need, with the reason (PAIR; GOV.UK question protocol).

## Dark patterns and EU/CZ law (not legal advice)
Never: hidden costs revealed late, pre-ticked paid extras (CRD Art. 22), fake urgency/scarcity (UCPD Annex I no. 7), nagging (no. 26), confirmshaming, trick wording, hard-to-cancel or harder-to-cancel-than-sign-up (UCPD Art. 9(d); DSA Art. 25(3)(c) for platforms), disguised ads, sneaking items into the cart (Brignull; Mathur et al. 2019; Commission UCPD Guidance 2021 §4.2.7: **no intent required**).
- Mild dark patterns doubled acceptance (11% → 26%) with no visible backlash (Luguri & Strahilevitz 2021): don't rely on users punishing them.
- EU online contracts with a withdrawal right: electronic **withdrawal button** available for the whole withdrawal period (Dir. 2023/2673, CRD Art. 11a, from 19 June 2026). CZ: § 1830a OZ transposition pending/2027 — verify current status.
- Watch the Digital Fairness Act (proposal due Q4 2026).

## Review checklist (pass/fail)
- [ ] Flow table: happy path, branches, errors, exit; no dead ends.
- [ ] Every screen: empty, loading, error, success designed and seen in the browser.
- [ ] Feedback ≤ 1 s for every action; long tasks show progress + cancel.
- [ ] Back, refresh, shared URL keep the user's place.
- [ ] Forms: every field justified, labelled, right type/autocomplete; submit never pre-disabled; errors specific + kept input + summary; server-side validation.
- [ ] Destructive actions: Undo or specific confirm.
- [ ] Value before sign-up; guest path where it fits.
- [ ] Primary nav visible; labels in users' words.
- [ ] No dark patterns; cancel/withdraw as easy as sign-up.
- [ ] AI: limits stated, AI output labelled, correct/dismiss/undo, manual fallback; agents preview and gate irreversible steps.
- [ ] Walked as a new user: keyboard, 375px, slow network, bad input.
- [ ] Tested with ≥ 3 real users on key tasks — or the report says "untested".

## Always
- Your review is a hypothesis list; real users decide (Baymard; NN/g). Say what you didn't check.
- Smallest fix for the worst problem first (Krug). Stay ponytail: delete steps and fields before adding help text.
