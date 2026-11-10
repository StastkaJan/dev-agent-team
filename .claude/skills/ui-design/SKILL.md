---
name: ui-design
description: Visual design for websites and web apps built with coding agents - layout, spacing, typography, colour, depth, motion, dark mode, design tokens, and making AI-built UI not look generic. Distills Wathan & Schoger (Refactoring UI), Kennedy, Butterick, Comeau, Freiberg, Kowalski, Frost, Curtis, Anne/DTCG, Material, Apple HIG, GOV.UK, Vercel guidelines, Radix, shadcn, Somers (APCA), Tuch/Tractinsky research, and the AI-sameness critics (Anthropic, Bakaus, Müller). Use for "make it look good", "make it look better/professional", "UI review", "design review of this page", "it looks generic / like every AI app", "design system", "design tokens", "theme", "dark mode", "spacing/typography/colour", "pick fonts/palette", "polish the UI", "animations feel off".
argument-hint: "[build|review|system]"
---

# UI design

Core idea: **conventional structure, deliberate system, distinctive surface.** Pick every value from a predefined scale (Wathan & Schoger), keep layouts familiar for the genre (simple + prototypical sites are judged most beautiful within 50ms, Tuch et al. 2012), and spend distinctiveness on type, palette, imagery and detail. Agents converge on defaults ("distributional convergence", Anthropic 2025) and their design rationales are often not implemented (> 25%, Imteyaz et al. 2026), so **brief first, verify the render always**.

Detail: `references/people.md`. KB: `C:\Users\martin\Desktop\projects\ui-design-kb\` (human-readable). Cited notes: `C:\Users\martin\Desktop\projects\research_notes\UI visual design\` (`_synthesis.md`; experts' own skills in `expert_skills.md`). Report: `C:\Users\martin\Desktop\projects\reports\UI visual design.md`. If you change a rule here, update the KB.
Complementary, don't duplicate: `ux-design` (flows, forms, states, feedback, usability review, user testing, AI/agent UX), `design:design-critique` (general critique of mockups), `design:design-system` (audit/document an existing system), `web-accessibility` (deep a11y source: semantics, keyboard/focus, components, testing, EU/CZ law), `design:accessibility-review` (quick WCAG audit), `design:ux-copy` (microcopy), `dataviz` (charts), `sales-page` (conversion copy/structure), `agentic-web-dev` (browser loop, ship gates).

## Inputs (read before designing)
- Existing tokens/theme (`globals.css`, `tailwind` theme, `components.json`, DESIGN.md), component library, brand assets. Reuse beats invent.
- Who uses it, the one job of the screen, genre (dashboard, docs, marketing, shop), 1-3 reference sites the user likes.
- If none given and it matters: ask once; otherwise infer and state the assumptions.

## Modes

### `build` — design a new page/component or "make it look good"
1. **Brief** in 5 lines: audience, job, genre convention to keep, 3 brand words, references (Anthropic frontend-design; Bakaus PRODUCT.md).
2. **Plan the look before code**: font roles, 4-6 colours, spacing base, radius, shadow style, one motion idea. Check the plan against the generic-look list below and revise (Anthropic frontend-design).
3. **No system yet?** Run `system` first (minimal version).
4. **Layout in greyscale**: content priority → conventional layout for the genre → hierarchy by size, weight, colour and space; colour last (Wathan & Schoger; Kennedy).
5. **Build from components + tokens**: house components > shadcn (via its skill/MCP; customise theme tokens, don't ship defaults) > raw HTML. No arbitrary values (shadcn skill; Wathan & Schoger).
6. **Details pass**: rules below.
7. **Verify the render**: screenshot 375 / 768 / 1440 px, light + dark, with the browser tool (`agentic-web-dev`). Compare to the brief, fix, repeat. Never claim "looks good" from source.
8. **Steer** with defined moves: *bolder* = more size/weight contrast and fewer competing elements; *quieter* = less colour, smaller scale steps, more space; *denser* = smaller spacing steps, same hierarchy (Bakaus Impeccable).

### `review` — critique and fix existing UI
1. Screenshot the real page (all breakpoints, light/dark). Desaturate once: is #1/#2/#3 still obvious? (Kennedy; Wathan & Schoger)
2. Run the checklist below. Measure contrast with a tool (WCAG 2 ratio, then APCA Lc).
3. Fill with worst-case data: long names, empty lists, 0 and 10,000 items, errors (Kowalski `break-ui`; Vercel).
4. Output one table, ranked by visual impact: `Issue | Before | After | Why (source)` (Kowalski review format). Then apply fixes if asked, smallest diff first.

### `system` — create or tune tokens / theme / dark mode
1. Inventory current values (grep hex, px, arbitrary Tailwind values); collapse near-duplicates (Curtis "start local, promote at ~3 uses").
2. Three tiers: **primitive** (`gray-1..12`, `blue-500`) → **semantic** (`bg`, `fg`, `muted`, `primary`/`primary-foreground`, `border`, `ring`, `danger`) → **component** only when needed (Material; shadcn; Curtis; DTCG).
3. Name: namespace-object-category-concept-property-variant-state-scale-mode, only the levels you need; no homonyms (Curtis).
4. Write tokens as CSS custom properties in OKLCH; dark mode = `.dark` values for the same semantic names (shadcn; Evil Martians). Export `.tokens.json` (DTCG 2025.10) only if Figma/other platforms need it.
5. Document in `DESIGN.md`, sections in order: Overview, Colors, Typography, Layout, Elevation & Depth, Shapes, Components, Do's and Don'ts (Google Labs DESIGN.md). Point AGENTS.md/CLAUDE.md at it.

## Rules

**Spacing and layout**
- Use one spacing scale built from a base with multiples, e.g. 4, 8, 16, 24, 32, 48, 64 (Wathan & Schoger, via secondary summaries); Tailwind's default 4px step scale qualifies.
- Start with too much space, then remove; space between groups > space inside groups (Wathan & Schoger; Kennedy).
- Keep the genre's familiar layout; differentiate the surface (Tuch et al.; Ström-Awn).
- Align everything to a grid/edge/baseline; correct optically by ~1px where geometry looks wrong (Vercel).
- Use flex/grid and intrinsic sizing; mobile-first single column (GOV.UK; Vercel; Pickering & Bell).

**Typography**
- Body ≥ 16px in `rem`; line height ~1.5 body, 1.1-1.3 headings; measure 45-75ch (`max-width: 65ch`) (Butterick; GOV.UK; Pickering & Bell; Comeau).
- Use a type scale (ratio ~1.2 small screens → ~1.33 large, fluid via `clamp()`) (Utopia).
- Use one family, or two clearly distinct ones; choose deliberately for brand pages (Anthropic; Butterick). Neutral sans is fine for dense app UI.
- Rank with weight and colour, not only size; weights ≥ 400, headings 500-700 (Wathan & Schoger; Freiberg).
- Don't change weight on hover (layout shift) (Freiberg). `text-wrap: balance` on headings, `pretty` on body (ibelick).
- Use `tabular-nums` for numbers in tables/timers; curly quotes, `…`, real dashes (Vercel; Butterick).
- All caps only for < 1 line, with +5-12% letter spacing (Butterick).

**Colour**
- Build greys (8-12 steps, darkest is dark grey not black) + 1 primary + semantic states (success/warning/danger), each a fixed scale; never `lighten()/darken()` ad hoc (Wathan & Schoger; Radix).
- Give each step a job: Radix 1-2 backgrounds, 3-5 component states, 6-8 borders, 9-10 solid, 11-12 text (Radix).
- Pair every surface with its foreground token (shadcn `-foreground`; Material `on-*`).
- One accent per view; saturated colour only for meaning or the primary action (ibelick; Apple).
- Never colour alone for status; add icon/text (Apple; Vercel).
- Contrast: pass **WCAG 2 AA** (4.5:1 text, 3:1 large text/UI parts) because law uses it; then check **APCA** Lc ≥ 75 body, ≥ 60 other text, especially in dark mode (W3C; Somers; Vercel).
- No grey text on coloured backgrounds; tint it toward the background hue instead (Impeccable; Vercel).

**Dark mode**
- Same semantic tokens, second value set; set `color-scheme: dark` and `theme-color` (shadcn; Vercel).
- Base surface dark grey (~#121212), not pure black; raise elevation by lightening the surface; desaturate accents (Material M2).
- Supply light, dark and increased-contrast values; test both (Apple). No transitions during theme switch; no flash on load (Freiberg; Coursey next-themes).

**Depth and detail**
- Separate with space first, background step second, border/shadow third; fewer borders (Wathan & Schoger).
- Shadows: one light source above, same x:y ratio everywhere, 2+ low-opacity layers, tinted with the background hue; higher = bigger blur, lower opacity (Comeau; Vercel; Kennedy).
- Nested radii: inner = outer − padding, never larger than parent (Vercel).
- Focus: visible `:focus-visible` outline (survives forced-colors); box-shadow rings only over a transparent outline (Vercel vs Freiberg).
- Icons: one set, one stroke width, sized to the text; don't scale small icons up (Wathan & Schoger; Blode).

**Motion**
- Animate only to explain, confirm, keep spatial context, or rare delight; frequency decides; none on keyboard-triggered or 100s-per-day actions (Kowalski; Freiberg).
- Durations: press 100-160ms, tooltip 125-200, dropdown 150-250, modal/drawer 200-500; exit faster than enter (Kowalski).
- Ease-out for entering, ease-in-out for moving, never ease-in for UI; springs for gesture-driven motion (Kowalski).
- Animate `transform`/`opacity` only; never `transition: all`; interruptible; CSS > WAAPI > JS (Vercel; Kowalski). Perf side (no fade-in on the hero/LCP, sized images, font loading, CLS, jank): `web-performance` skill.
- Enter from `scale(0.95)` + `opacity: 0`, not `scale(0)`; popovers grow from their trigger (Kowalski).
- Always a `prefers-reduced-motion` variant (swap movement for fade) (Kowalski; Vercel).
- Hover effects inside `@media (hover: hover) and (pointer: fine)` (Kowalski).

**States and content**
- Design empty, loading (stable skeleton), error, sparse, dense and very long content (Vercel; Kowalski).
- Loading buttons keep their label; spinners delayed ~150-300ms to avoid flicker (Vercel).

## Generic-look check (AI tells — fix unless there's a reason)
Inter/Roboto/system font on a brand page · default shadcn/Tailwind neutral theme untouched · purple-blue or multicolour gradient, glow borders, gradient washes · identical rounded card grid for everything, cards in cards · icon tile above every heading · accent-coloured single word in the headline · tracked all-caps eyebrow over every section · big-number hero with three stats · "→" on every link · fade-slide-up on every section · cream + terracotta or near-black + acid green palette · emoji as icons.
(Anthropic frontend-design; Impeccable; ibelick; Blode)

## Review checklist (pass/fail)
- [ ] All values from tokens/scales; no arbitrary px/hex.
- [ ] Greyscale view keeps a clear hierarchy.
- [ ] Body ≥ 16px, line height ~1.5, ≤ 75ch.
- [ ] WCAG 2 AA passes in light and dark; APCA checked in dark.
- [ ] No colour-only status; one accent per view.
- [ ] Dark mode not pure black; elevation reads.
- [ ] Motion ≤ 300ms, transform/opacity, reduced-motion variant, none on frequent actions.
- [ ] All states + worst-case content rendered.
- [ ] 375 / 768 / 1440 px screenshots checked.
- [ ] Generic-look check clean.

## Always
- Verify in the browser, never from source alone; distrust your own design rationale until you see it (Imteyaz et al. 2026).
- Polish raises *perceived* usability, not usability (Tractinsky 2000): it never replaces a11y and UX checks.
- Stay ponytail: tune tokens before adding components; delete decoration before adding effects.
