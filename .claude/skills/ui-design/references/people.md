# Key people behind the ui-design skill

As of 2026-11-06. Full cited notes: `C:\Users\martin\Desktop\projects\research_notes\UI visual design\` (`practitioners.md`, `systems_institutions.md`, `research_and_critics.md`, `expert_skills.md`, `_synthesis.md`). KB: `C:\Users\martin\Desktop\projects\ui-design-kb\people.md`. Report: `C:\Users\martin\Desktop\projects\reports\UI visual design.md`.

## Practitioners
- **Adam Wathan & Steve Schoger** — *Refactoring UI* (2018; [refactoringui.com](https://www.refactoringui.com/)). Tactics, not talent. Method: greyscale first, start with too much space, predefined spacing/type scales, palette = 8-10 greys + primary + accents with 100-900 shades fixed up front ([palette chapter](https://www.refactoringui.com/previews/building-your-color-palette)), fewer borders, hierarchy via weight/colour. COI: sells book, Tailwind Plus.
- **Erik D. Kennedy** — [7 Rules for Gorgeous UI](https://www.learnui.design/blog/7-rules-for-creating-gorgeous-ui-part-1.html) (upd. 2024). Light from the sky, black-and-white first, double your whitespace, good fonts only. COI: courses.
- **Matthew Butterick** — [Practical Typography key rules](https://practicaltypography.com/summary-of-key-rules.html). Body 15-25px, line spacing 120-145%, 45-90 chars, professional font, real punctuation, caps < 1 line +5-12% tracking.
- **Ellen Lupton** — *Thinking with Type* (3rd ed. 2024). Letter → text → grid; hierarchy by controlled contrast. (Not re-read this pass.)
- **Heydon Pickering & Andy Bell** — [Every Layout axioms](https://every-layout.dev/rudiments/axioms/). Layout as axioms; measure ≤ 60ch as `--measure`.
- **James Gilyead & Trys Mudford** — [Utopia fluid type](https://utopia.fyi/blog/designing-with-fluid-type-scales/) (2020). Scale at min (320px, 1.2) and max (1500px, 1.333) viewport, interpolate with `clamp()`.
- **Josh W. Comeau** — [Designing shadows](https://www.joshwcomeau.com/css/designing-shadows/) (2021/2026): one light source, consistent ratio, layered, hue-tinted. [Pixels and accessibility](https://www.joshwcomeau.com/css/surprising-truth-about-pixels-and-accessibility/): rem for type/media queries, px for borders/horizontal padding.
- **Rauno Freiberg** — [interfaces.rauno.me](https://interfaces.rauno.me/), [Invisible details](https://rauno.me/craft/interaction-design) (2023). No weight change on hover; weights ≥ 400; < 200ms interaction motion; scale from trigger; no theme-switch transition; skip motion on frequent actions.
- **Paco Coursey** — [paco.me](https://paco.me/). Built Vercel's design system; cmdk, next-themes; now Linear. Thin written method.
- **Emil Kowalski** — [You don't need animations](https://emilkowal.ski/ui/you-dont-need-animations), [Great animations](https://emilkowal.ski/ui/great-animations), [skills repo](https://github.com/emilkowalski/skills) (MIT). Purpose first, frequency decides, < 300ms, ease-out, transform/opacity, interruptible, per-component durations, Before/After/Why review table. COI: animations course, Sonner.

## Systems and institutions
- **Brad Frost** — [Atomic Design](https://atomicdesign.bradfrost.com/chapter-2/) (2016). Atoms → molecules → organisms → templates → pages; design systems, not pages.
- **Nathan Curtis** — [Naming Tokens](https://nathanacurtis.substack.com/p/naming-tokens-in-design-systems-9e86c7444676) (2020). Namespace/object/base/modifier taxonomy; avoid homonyms; promote to global at ~3 uses.
- **Jina Anne** — coined "design tokens" with Jon Levine at Salesforce ([W3C DTCG](https://www.w3.org/community/design-tokens/2026/06/17/thank-you-jina-and-val/)). Tokens as the single source of design decisions.
- **DTCG** — [Format Module](https://www.designtokens.org/tr/drafts/format/) (stable 2025.10): `$value`, `$type`, `{alias}`.
- **Material Design** — [colour roles](https://github.com/material-components/material-web/blob/main/docs/theming/color.md): `on-*` pairs, containers, surface levels; M2 dark: #121212, lighter = higher, desaturated.
- **Apple HIG** — [Color](https://developer.apple.com/design/human-interface-guidelines/color): one meaning per colour, light/dark/increased-contrast variants, never colour alone.
- **GOV.UK Design System** — [layout](https://design-system.service.gov.uk/styles/layout/), [type scale](https://design-system.service.gov.uk/styles/type-scale/): mobile-first, two-thirds column, ~75 chars, 19px body, rem output.
- **Vercel** — [Web Interface Guidelines](https://vercel.com/design/guidelines) (MIT): layered tinted shadows, concentric radii, optical alignment, all states, APCA preference, `color-scheme`; Geist.
- **Radix Colors** — [12-step scale](https://www.radix-ui.com/colors/docs/palette-composition/understanding-the-scale): every step has a job; 11/12 hit APCA Lc 60/90.
- **shadcn** — [docs](https://ui.shadcn.com/docs), [theming](https://ui.shadcn.com/docs/theming): "how you build your component library"; `-foreground` pairs, OKLCH, `--radius`.
- **Google Labs** — [DESIGN.md](https://github.com/google-labs-code/design.md) (alpha, Apache-2.0): tokens in front matter + rationale sections; lint/diff CLI.

## Research
- **Tractinsky, Katz & Ikar (2000)**, [doi:10.1016/S0953-5438(00)00031-X](https://academic.oup.com/iwc/article/13/2/127/898608) (after Kurosu & Kashimura 1995): aesthetics drives perceived usability.
- **Lindgaard et al. (2006)**, [doi:10.1080/01449290500330448](https://api.crossref.org/works/10.1080%2F01449290500330448): appeal judged in 50ms.
- **Tuch et al. (2012)**, [doi:10.1016/j.ijhcs.2012.06.003](https://research.google/pubs/pub38315/): low complexity + high prototypicality = most appealing.
- **Dyson (1998, 2001)**: 55 cpl easiest; long lines faster but not preferred (*secondary*).
- **Andrew Somers (APCA)** — [APCA in a Nutshell](https://git.apcacontrast.com/documentation/APCA_in_a_Nutshell.html): Lc 75 body, 60 other text, 45 headlines; better in dark mode. Not in WCAG 3 ([W3C 2026](https://www.w3.org/WAI/news/2026-03-03/wcag3)). COI: own method.
- **Goree et al. (CHI 2021)**, [paper](https://vision.soic.indiana.edu/papers/websimilarity2021chi.pdf): layouts > 30% more similar since 2007.
- **Imteyaz et al. (2026)**, [arXiv:2607.22928](https://arxiv.org/abs/2607.22928): > 25% of generative-UI design rationales not implemented; outputs converge.

## Critics
- **Anthropic Applied AI** — [frontend design skills](https://claude.com/blog/improving-frontend-design-through-skills) (2025): distributional convergence, "AI slop"; plan, then check for defaults. COI: vendor of this model.
- **Paul Bakaus** — [Impeccable](https://github.com/pbakaus/impeccable), [Latent Space](https://latent.space/p/skill-engineering-design): no one-shot design; steering vocabulary; deterministic anti-pattern detector.
- **Boris Müller** — "Why do all websites look the same?" (2018): framework sameness (*secondary*).
- **Matt Ström-Awn** — [Sameification](https://mattstromawn.com/writing/sameification/): counter-critic; convergence is rational, familiarity helps.
- **Matthew Blode** — [You don't have to make AI slop](https://blode.co/writing/you-dont-have-to-make-ai-slop) (2026): cut decoration, distinctive type, restrained motion, polish the last 10%.
- **ibelick** — [baseline-ui](https://github.com/ibelick/ui-skills): one accent per view, no gradients unless asked, accessible primitives.
