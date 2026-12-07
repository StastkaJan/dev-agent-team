---
name: web-accessibility
description: Web accessibility (a11y) for websites and web apps built with coding agents - WCAG 2.2 AA in practice, semantic HTML vs ARIA, keyboard and focus management, screen readers, accessible forms, colour contrast, reduced motion, accessible components (dialog/modal, menus and navigation, tabs, combobox/select, icon buttons, toasts), testing (axe, Lighthouse, manual, screen reader, assistive-tech users), what AI agents get wrong, and EU/CZ law (European Accessibility Act, EN 301 549, zákon 424/2023 Sb., microenterprise exemption, accessibility statement / informace o přístupnosti). Distills Watson, Roselli, Pickering, Faulkner, O'Hara, Soueidan, Matuzović, Sutton, Bailey, Higley, Groves, Feingold, W3C WAI/APG, WebAIM, GOV.UK, Deque, A11y Project, GitHub, Microsoft A11y LLM Eval, and the overlay critics. Use for "accessibility", "a11y", "WCAG", "is this accessible", "accessibility audit", "screen reader", "keyboard navigation", "focus trap", "aria", "accessible modal/menu/tabs/combobox", "contrast", "reduced motion", "EAA", "European Accessibility Act", "EN 301 549", "zákon 424/2023", "přístupnost", "accessibility statement", "prohlášení o přístupnosti", "overlay".
argument-hint: "[build|component|audit|legal]"
---

# Web accessibility

Core idea: **native HTML first, ARIA last; everything works by keyboard and announces itself correctly; WCAG 2.2 AA is the floor** (Faulkner; APG; W3C). AI-built UI is inaccessible by default (12% pass with no instruction) and short rules + component checklists + a checker loop fix most of the automatable part (86%) (Microsoft A11y LLM Eval 2026). Tools fully cover ~6 of 55 criteria (Faulkner), so keyboard, screen reader and real users cover the rest (GOV.UK).

Detail: `references/people.md`. KB: `C:\Users\martin\Desktop\projects\web-accessibility-kb\` (cheatsheet, checklists, practices, templates incl. AGENTS.md block and CZ informace o přístupnosti). Cited notes: `C:\Users\martin\Desktop\projects\research_notes\Web accessibility\` (`_synthesis.md`, `law_eu_cz.md`, `expert_skills.md`). Report: `C:\Users\martin\Desktop\projects\reports\Web accessibility.md`. If you change a rule here, update the KB.
Siblings: `ui-design` (contrast taste/APCA, focus ring style, motion), `ux-design` (form UX, validation timing, review method), `agentic-web-dev` (browser loop; its `ship` A11y gate points here), `agent-ready-web` (accessible markup also serves AI agents). Complementary: `design:accessibility-review` (quick WCAG 2.1 audit of a design/page; its "2.5.5 44×44 AA" is really AAA — AA is 2.5.8, 24×24).

## Inputs (gather first)
- Market and client: EU/CZ consumer sales or bookings? company size? public body? → `legal`.
- Stack, component library (Radix/React Aria/Base UI/shadcn/house), test runner, whether Playwright/axe exist.
- Key user flows (3-5): e.g. browse → product → cart → checkout; booking; contact form.

## Modes

### `build` — make a page/app accessible while building
0. **Harness**: if missing, add the a11y rule block to CLAUDE.md/AGENTS.md (template `C:\Users\martin\Desktop\projects\web-accessibility-kb\templates\agents-md-a11y-block.md`): short, team-specific, MUST/SHOULD, names house components, no pasted WCAG, no links (GitHub guide; Microsoft eval: 1 line 12% → 37%, basic file → 60%). Add axe to the check command (`agentic-web-dev` `setup`).
1. **Element ladder**: house component → library primitive → native HTML → native + minimal ARIA → custom ARIA widget (Microsoft skill; Faulkner rule 1).
2. **Page skeleton**: `lang`, unique `<title>`, one `h1` + ordered headings, `header/nav/main/footer`, skip link (A11y Project; WebAIM #11: 68% navigate by headings).
3. Each widget → `component` mode. Each form → rules below + `ux-design` `forms`.
4. **After each UI change**: axe on the page and each state; keyboard walk in the browser; fix; re-run after the final edit (Microsoft skill; Osmani).
5. **Report**: what was addressed, what wasn't checked (SR? AT users?). Never write "fully accessible" or "WCAG compliant" (Microsoft skill).

### `component` — dialog, nav/menu, disclosure, tabs, combobox/select, icon button, toast, carousel
1. Pick native first: `<dialog>`+`showModal()` (O'Hara), `<details>`, `<select>`/radios (Higley), `<button>`, `<a href>`.
2. If custom: read the APG pattern's **keyboard table and roles only**; don't copy APG code ("test before production" — APG; Bailey).
3. Implement name, role, states (`aria-expanded/selected/checked/current`) kept in sync; hide with `hidden`/`inert`, not `aria-hidden`, when content must be gone for everyone (Roselli).
4. Self-review against the component checklist: `C:\Users\martin\Desktop\projects\web-accessibility-kb\practices\components.md` (Microsoft skill: generate + review turn 82% → 86%).
5. Add a test: press keys, assert `document.activeElement` and states; run axe with the widget open (Sutton).
Key contracts:
- **Dialog**: named by its heading; visible close button; focus in on open (first control / title for long content / least destructive for irreversible); Esc closes; focus returns to trigger; long content → page instead (APG; O'Hara).
- **Site nav**: `<nav>` + list of `<a href>` + disclosure `<button aria-expanded>` for sub-lists; `aria-current="page"`; **no `menu/menubar/menuitem` roles** (Roselli; Pickering). App command menus only → APG menu button.
- **Tabs**: Tab into active tab, arrows between tabs, Tab to panel; auto-activate only if panels show instantly (APG).
- **Select/combobox**: native single select; typing needed → APG combobox, autoselect first match, avoid filtering, "no results" option; multi → checkboxes or combobox + chip buttons above; never `<select multiple>` (Higley n = 12: 25% success).
- **Icon button**: visible text > visually hidden text > `aria-label` matching visible text; decorative SVG `aria-hidden="true" focusable="false"` (Soueidan).
- **Toast/status**: persistent `role="status"` region, insert text, don't move focus; `role="alert"` only for urgent errors (WCAG 4.1.3).
- **Carousel/slider/drag**: pause control; buttons with names; single-pointer + keyboard alternative to dragging (WCAG 2.2.2, 2.5.7).

### `audit` — "is this accessible?", "a11y audit", before launch
1. **Scope**: pages × states (menu open, dialog open, form errors, empty/loading, logged in) for the key flows.
2. **axe** (`@axe-core/playwright` or CLI) with tags `wcag2a,wcag2aa,wcag21a,wcag21aa,wcag22aa` on every page and state; `incomplete` = manual to-do, not pass (Deque). Lighthouse = smoke test only (Matuzović; Lighthouse docs).
3. **Keyboard pass** in the real browser: Tab/Shift+Tab/Enter/Space/Esc/arrows through each flow; log `step | key | what happened`. Check visible + unobscured focus, order, traps, focus after open/close/route change/error (WCAG 2.4.3/2.4.7/2.4.11; InterA11y, Mishra et al.: interactive checks find what axe misses).
4. **Accessibility tree** snapshot: names (contain visible text), roles, states, headings, landmarks (Osmani; Playwright).
5. **Settings**: 200%/400% zoom, 320 px reflow, forced colours, reduced motion, both themes' contrast in all states (WCAG 1.4.x; ETSI 9.7).
6. **Screen reader**: NVDA (or JAWS) + Chrome, VoiceOver + iOS Safari — or state that it wasn't done (WebAIM #11 shares). Agents can't judge announcements reliably: flag for a human.
7. **Map each failure to its source component**, fix there, re-run (Osmani).
8. **Output**: verdict for the inspected scope; table `Severity (critical/serious/moderate) | Page/state | What happened (evidence) | WCAG SC | Fix | Component`; then "Checked / Not checked". Every finding has evidence a human can reproduce; agent-only findings marked "to confirm" (Mishra et al.: 56% precision). Close: "Confirm key flows with 1-3 assistive-tech users" (GOV.UK; Higley).

### `legal` — EAA / CZ scope, accessibility statement (not legal advice; cite the law)
1. **Scope test** (Dir. 2019/882; zákon 424/2023 Sb.):
   - Consumers conclude a contract online (shop, booking, order, subscription)? Or bank/telco/AV/e-books/transport? → in scope since 28 Jun 2025 (Art. 2(2), 3(30), Recital 43; § 2, § 3(1)(i)). B2B-only or no online contract → likely out.
   - **Microenterprise** (< 10 staff AND turnover or balance sheet ≤ €2 M, counting partner/linked firms) providing services → exempt (Art. 3(23), 4(5); § 2(3)(a); Reg. 651/2014). Products are not exempt.
   - Public body (state, municipality, school, university) → zákon 99/2019 Sb.: mandatory prohlášení o přístupnosti (§ 8), supervisor DIA.
2. **If in scope**: build/fix to WCAG 2.2 AA (EN 301 549; V4.1.1 aligns with 2.2, OJ citation under EAA unverified — 2.2 AA satisfies both); publish accessibility information in the VOP or similar (§ 14; Annex V) using `C:\Users\martin\Desktop\projects\web-accessibility-kb\templates\informace-o-pristupnosti.md`; set a fix-and-notify-ČOI process (§ 13(2)); disproportionate burden only with a written Příloha 4 assessment, kept 5 years (§ 15).
3. **Risks to state**: ČOI supervises e-commerce (§ 19); fines up to 10 M Kč (non-compliance) / 1 M Kč (no information) (§ 25(8)); transition to 28 Jun 2030 only for pre-2025 contracts; un-updated old sites exempt until content changes (§ 28).
4. **Exempt client**: still build to WCAG 2.2 AA (cheap at build time, client may grow); skip only the paperwork, and say so.
5. Never propose an overlay as compliance (FTC v. accessiBe 2025; Overlay Fact Sheet). Recommend a lawyer for borderline scope.

## Rules (all modes)
**Semantics**: `<button>` acts, `<a href>` navigates; no click handlers on `div/span` (APG). Don't change native semantics; every ARIA widget fully keyboard-operable; never `aria-hidden`/`role=presentation` on focusables (Faulkner rules 2-4). Real `<table>` with `<th scope>` for data.
**Names**: every control named, name contains visible label (WCAG 2.5.3); meaningful images get useful alt, decorative `alt=""`; no file names or the same alt on every product (Watson). AI-drafted alt text needs human review (CodeA11y).
**Keyboard/focus**: visible `:focus-visible` ≥ 3:1, never removed; not hidden by sticky UI (`scroll-padding-top`); no positive `tabindex`, no `autofocus` on load; focus to `h1` on SPA route change (WCAG 2.4.7/2.4.11; A11y Project).
**Forms**: visible label per input; `fieldset/legend` for groups; `autocomplete`; required in text; errors in text via `aria-describedby` + `aria-invalid` + linked summary focused on submit; no re-entry (3.3.7); login without puzzles, paste allowed (3.3.8) (GOV.UK; WCAG 2.2). Timing/UX: `ux-design`.
**Perception**: contrast 4.5:1 text, 3:1 large text/UI/icons/focus in every state and theme; not colour alone (WCAG 1.4.1/1.4.3/1.4.11; WebAIM: #1 failure). Targets ≥ 24×24 px or spaced (2.5.8). 200% text, 320 px reflow, no `user-scalable=no`. Don't override forced colours/user settings unless essential (EN 301 549 V4.1.1 cl. 9.7).
**Motion/media**: `prefers-reduced-motion` variant; pause for anything auto-moving > 5 s; no flashing; captions; no autoplay with sound (WCAG 2.2.2/2.3.1/1.2.2).
**Dynamic**: async results via polite live region; no focus steal; don't auto-dismiss important messages (4.1.3).
**Never**: overlays (FTC; Fact Sheet); ARIA menus for nav (Roselli); copying APG code (Bailey); `<select multiple>` (Higley); claiming compliance from axe/Lighthouse (Matuzović; Roselli).

## Review checklist (pass/fail)
- [ ] Legal scope stated (in/out, which law) for EU/CZ clients.
- [ ] Page skeleton: lang, title, h1 + headings, landmarks, skip link.
- [ ] Native elements or full APG keyboard behaviour; no ARIA nav menus.
- [ ] All controls named; images have correct alt.
- [ ] Keyboard: whole flow; focus visible, unobscured, managed; no traps.
- [ ] Forms: labels, autocomplete, text errors + summary, no puzzle login.
- [ ] Contrast in all states/themes; targets ≥ 24 px; 200%/320 px; forced colours; reduced motion.
- [ ] axe WCAG 2.2 tags: 0 violations on every page and state; `incomplete` checked.
- [ ] Screen reader pass done — or report says not done. AT-user test done — or "untested".
- [ ] No overlay. Accessibility information/statement published if in scope.
- [ ] Report lists checked / not checked; no "fully accessible".

## Always
- An agent's a11y check is a hypothesis list; keyboard + screen reader + AT users decide (Roselli; GOV.UK; Watson).
- Smallest fix at the source component first; delete custom widgets in favour of native ones before adding ARIA (ponytail; Faulkner).
