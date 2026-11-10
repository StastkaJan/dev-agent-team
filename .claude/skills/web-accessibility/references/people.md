# Key people behind the web-accessibility skill (as of 2026-11-06)

Skill: `C:\Users\martin\.claude\skills\web-accessibility\SKILL.md`. KB copy (keep in sync): `C:\Users\martin\Desktop\projects\web-accessibility-kb\people.md`.

What each person or organisation believes, their method, and a primary link. Flags: *secondary* = summary/aggregator; COI = conflict of interest; *preprint* = not peer-reviewed. Full cited notes: `C:\Users\martin\Desktop\projects\research_notes\Web accessibility\` (`practitioners.md`, `institutions.md`, `research_and_critics.md`, `law_eu_cz.md`, `expert_skills.md`, `_synthesis.md`). Report: `C:\Users\martin\Desktop\projects\reports\Web accessibility.md`. Skill copy: `C:\Users\martin\.claude\skills\web-accessibility\references\people.md` (keep both in sync).

## Practitioners
- **Léonie Watson** (TetraLogical; W3C Board chair; blind SR user) — [Accessibility is resistance! (2026)](https://tink.uk/accessibility-is-resistance/); [Nielsen needs to think again (2024)](https://tink.uk/nielsen-needs-to-think-again/). AI is augmentation, troubling as compensation; vibe coding makes the web worse faster. Method: build accessibly, test with real screen readers; AI descriptions never replace alt text. COI: consultancy.
- **Adrian Roselli** — [Manual vs free automated reviews (2023, upd. 2026)](https://adrianroselli.com/2023/01/comparing-manual-and-free-automated-wcag-reviews.html); [Don't use ARIA menu roles for site nav](https://adrianroselli.com/2017/10/dont-use-aria-menu-roles-for-site-nav.html). WCAG is a floor; tools find a fraction. Method: per-SC manual review with 3 SR/browser pairs across viewports and states; nav = lists of links + disclosure. COI: consultant.
- **Heydon Pickering** — [Inclusive Components: Menus & Menu Buttons (2017)](https://inclusive-components.design/menus-menu-buttons/). Nav is a table of contents; `role=menu` only for app menus. Method: disclosure for nav; menu button contract (arrows, Esc returns focus).
- **Steve Faulkner** (TetraLogical; editor *Using ARIA*, *ARIA in HTML*) — [Using ARIA](https://www.w3.org/TR/using-aria/); [A tool's errand (2025)](https://html5accessibility.com/stuff/2025/03/24/a-tools-errand/). Native first, 4 rules of ARIA; 6 of 55 WCAG 2.2 SCs fully automatable.
- **Scott O'Hara** (Microsoft; ARIA in HTML editor) — [Use the dialog element (2023)](https://www.scottohara.me/blog/2023/01/26/use-the-dialog-element.html). `<dialog>` for most dialogs, minimal JS; don't overuse dialogs.
- **Sara Soueidan** — [Accessible Icon Buttons (2019)](https://sarasoueidan.com/blog/accessible-icon-buttons/). Prefer real (hidden) text; `aria-label` next; SVG labelling last; hide decorative SVG. COI: course.
- **Manuel Matuzović** — [Most inaccessible site with a perfect Lighthouse score (2019)](https://www.matuzo.at/blog/building-the-most-inaccessible-site-possible-with-a-perfect-lighthouse-score). A 100 score proves nothing; manual testing required.
- **Marcy Sutton** (ex-Deque) — [Writing Automated Tests for Accessibility (2017)](https://www.24a11y.com/2017/writing-automated-tests-accessibility/). Method: core flows → unit-test a11y APIs → integration tests for focus/keyboard → axe on every state → manual + user testing. COI: workshops.
- **Eric Bailey** — [LLM-generated code antifuture (2026)](https://ericwbailey.website/published/evolved-antennas-llm-generated-code-and-a-potential-antifuture/); [Instruct an LLM to reference APG (2026)](https://ericwbailey.website/published/heres-how-to-instruct-a-llm-to-reference-the-aria-authoring-practices-guide/). LLMs biased to inaccessible code; give models APG keyboard sections, not code.
- **Sarah Higley** (Microsoft) — [<select> your poison part 2 (2019)](https://www.24a11y.com/2019/select-your-poison-part-2/). n = 12 AT users: native select 100% success; `<select multiple>` 25%; filtering confuses. Method: native single select; combobox with autoselect; checkboxes/chips for multi.
- **Hidde de Vries** (NL Design System; W3C AB) — [hidde.blog](https://hidde.blog); [WCAG-EM 2.0 for apps](https://hidde.blog/wcag-em-apps/). Sceptical of AI-generated component nuance (post not read; *UNVERIFIED*).
- **Karl Groves** (AFixt) — [On overlays (2016, upd. 2025)](https://karlgroves.com/on-overlays-as-a-means-of-resolving-website-accessibility-issues/). "The code is where accessibility happens"; overlay only as a temporary business decision with a fix plan. COI: remediation vendor.
- **Lainey Feingold** (lawyer) — [Beware of AI accessibility promises (2025)](https://www.lflegal.com/?p=61630); *Structured Negotiation* (ABA 2016/2021). Collaboration over litigation; no excuses for overlays after the FTC order. US focus.
- **Sheri Byrne-Haber** — WCAG is the floor; LLM help with caution (*secondary*: [A11yTalks listing](https://www.thedroptimes.com/node/40063)). Low weight.

## Institutions and tools
- **W3C WAI** — [WCAG 2.2 (2023)](https://www.w3.org/TR/WCAG22/), [what's new](https://www.w3.org/WAI/standards-guidelines/wcag/new-in-22/); [APG](https://www.w3.org/WAI/ARIA/apg/patterns/) ("no ARIA is better than bad ARIA"; test before production); [WCAG 3 draft](https://www.w3.org/WAI/WCAG3) (years away).
- **WebAIM** — [Million 2026](https://webaim.org/projects/million/) (95.9% fail; ARIA pages more errors); [Screen Reader Survey #11 (2026)](https://webaim.org/projects/screenreadersurvey11/) (JAWS 55%, NVDA 33%; headings 68%; AI for images 60%). COI: training/audits.
- **Deque** — [axe-core](https://github.com/dequelabs/axe-core/blob/develop/doc/API.md) (WCAG 2.2 + EN 301 549 v4 tags); [coverage claim 57%](https://www.deque.com/automated-accessibility-testing-coverage/); [axe MCP](https://github.com/dequelabs/axe-mcp-server-public). COI: vendor.
- **Google Lighthouse** — [scoring](https://developer.chrome.com/docs/lighthouse/accessibility/scoring): weighted axe subset, manual audits don't count.
- **GOV.UK** — [tool study 2017](https://accessibility.blog.gov.uk/2017/02/24/what-we-found-when-we-tested-tools-on-the-worlds-least-accessible-webpage/) (all tools 71%); [testing for accessibility](https://www.gov.uk/service-manual/helping-people-to-use-your-service/testing-for-accessibility) (WCAG 2.2 AA, automated + manual + AT + disabled users + audit).
- **The A11y Project** — [checklist](https://www.a11yproject.com/checklist/).
- **TPGi / Vispero** — ARC Toolkit; Vispero also makes JAWS ([vispero.com](https://vispero.com/accessibility-audit-vpat-testing/arc/)). COI: vendor.
- **GitHub accessibility team** — [Copilot instructions guide](https://accessibility.github.com/documentation/guide/copilot-instructions/). COI: sells Copilot.
- **Microsoft A11y LLM Eval** (Michael Fairchild) — [report](https://microsoft.github.io/a11y-llm-eval-report/), [repo, MIT](https://github.com/microsoft/a11y-llm-eval). Control 12% → skill 86%. COI: Microsoft/GitHub.

## Research
- **Vigo, Brown & Conway 2013** — [DOI 10.1145/2461121.2461124](https://doi.org/10.1145/2461121.2461124): tools cover ≤ 50% of SCs.
- **Suh et al. 2025** — [arXiv 2503.15885](https://arxiv.org/abs/2503.15885) (*preprint*): LLMs OK on basics, weak on ARIA; FeedA11y checker loop best.
- **Yoon et al. A11yn** — [arXiv 2510.13914](https://arxiv.org/abs/2510.13914) (*preprint*): audit-tool reward cut inaccessibility 87.5% / 58.1%.
- **Mowar et al. CodeA11y 2025** — [arXiv 2502.10884](https://arxiv.org/abs/2502.10884) (*preprint*): devs don't prompt for a11y or verify.
- **Zhong et al. InterA11y 2026** — [arXiv 2610.39488](https://arxiv.org/abs/2610.39488) (*preprint*): rubrics + interactive tools, recall 79% vs 44%.
- **Mishra et al. 2026** — [arXiv 2609.09379](https://arxiv.org/abs/2609.09379) (*preprint*): criterion agents 86% recall vs axe 36%, precision 56%.

## Critics
- **Overlay Fact Sheet** — [overlayfactsheet.com](https://overlayfactsheet.com/en/) (~1,048 signatories).
- **FTC v. accessiBe** — [final order Apr 2025](https://ftc.gov/news-events/news/press-releases/2025/04/ftc-approves-final-order-requiring-accessibe-pay-1-million): $1M, no automated-compliance claims.
- **Jakob Nielsen** (contrarian) — "accessibility has failed" ([Substack 2024](https://jakobnielsenphd.substack.com/p/accessibility-generative-ui), *via Watson*).

## Law
- [Directive (EU) 2019/882](https://eur-lex.europa.eu/eli/dir/2019/882/oj/eng); [zákon 424/2023 Sb.](https://www.zakonyprolidi.cz/cs/2023-424); [EN 301 549 V4.1.1](https://www.etsi.org/deliver/etsi_en/301500_301599/301549/04.01.01_60/en_301549v040101p.pdf); [Decision 2021/1339](https://eur-lex.europa.eu/eli/dec_impl/2021/1339/oj/eng); [zákon 99/2019 Sb.](https://www.zakonyprolidi.cz/cs/2019-99).
