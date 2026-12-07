---
name: code-design
description: Code-level design standards for TypeScript/JS, Rust, Python and Go - functions, modules, naming, cohesion/coupling, deep vs shallow modules, SOLID and GRASP read critically, which GoF patterns still matter, composition over inheritance, FP core (pure functions, immutability, functional core / imperative shell, algebraic data types, parse don't validate, Result/Option, railway-oriented programming), type-driven domain modelling and DDD tactical patterns (entities, value objects, aggregates), refactoring and code smells, error handling, property-based testing, code review standards, per-language idioms, and what coding agents get wrong. Distills Martin, Fowler, Beck, GoF/Norvig, Metz, Liskov, Meyer, Larman, Feathers, Evans, Vernon, Hickey, Wlaschin, Minsky, King, Bernhardt, Normand, Hughes, Ousterhout, Muratori, Abramov, North, Henney, Spolsky, Atwood, Matklad, Wayne, Pike, Rust API Guidelines, Schlawack, Vanderkam, and the empirical studies (smells, Code Red, TDD meta-analyses, Ray/Berger typing debate, LLM-code smell studies). Use for "clean code", "design pattern", "refactor", "code smell", "SOLID", "functional programming", "OOP", "how should I structure this code", "is this well designed", "code review standards", "make illegal states unrepresentable", "parse don't validate", "Result vs exceptions", "should I use a class here", "inheritance or composition", "too many abstractions", "domain model", "value object", "aggregate".
argument-hint: "[write|review|refactor|model]"
---

# Code design

Core idea: **make change cheap and wrong code hard to write.** Keep what changes together in one place (Martin SRP; Beck/Constantine coupling). Hide a lot behind small interfaces (Ousterhout). Model the data so illegal states don't compile (Minsky), parse input once at the edge (King), and keep logic pure inside a thin imperative shell (Bernhardt). Earn every abstraction: duplication is cheaper than the wrong one (Metz; Fowler YAGNI).

Detail: `references/people.md` (who said what) and `references/idioms.md` (TS, Rust, Python, Go). KB: `C:\Users\martin\Desktop\projects\code-design-kb\` (cheatsheet, checklists, debates, glossary, templates: AGENTS.md code-style block, lint presets). Cited notes: `C:\Users\martin\Desktop\projects\research_notes\Code design FP and OOP\` (`_synthesis.md`, `expert_skills.md`). Report: `C:\Users\martin\Desktop\projects\reports\Code design FP and OOP.md`. If you change a rule here, update the KB too.

Siblings, don't duplicate them:
- `agentic-engineering`: TDD red/green loop, tidy separately, harness. This skill says *what good design is*; that one says *how to work*.
- `ponytail`: smallest complete change. This skill never overrides it: design rules decide the *shape* of the minimum, not more code.
- `simplify`: cleanup pass on a diff. `engineering:code-review` / `code-review`: bug-hunting review. Use them alongside `review` mode.
- `databases`: how the domain model becomes tables (keys, constraints, transactions per aggregate, migrations). Use it after `model` mode whenever the model is persisted.
- `software-architecture`: system structure between modules/processes/services, strategic DDD (bounded contexts, context maps), monolith vs services, hexagonal/clean vs slices at system level, ADRs, C4. Hand off there when the question is "how should the app/system be split", not "how should this code look".

## Inputs (gather first)
- Language and the repo's existing conventions: read 2-3 nearby files, the lint/type config, and AGENTS.md/CLAUDE.md. **House style beats this skill** where they conflict (consistency; Pike "gofmt is everyone's favorite").
- Existing helpers and patterns for the job: grep before writing (agents skip reuse: Huang et al. MSR 2026).
- Is the code a hot path (game loop, data processing over many items)? Then the performance rules apply (Muratori; matklad).

## Modes

### `write`: new code
1. **Reuse first.** Use the existing helper, type, or pattern the way surrounding code does (ponytail; Huang 2026).
2. **Shape the data before the code.** List the states and invariants. One type per state, not one record full of optionals (Minsky; Schlawack). Use `model` mode if the domain is non-trivial.
3. **Parse at the boundary.** Untrusted input (HTTP, files, env, LLM output) goes through one parser into a precise type (zod/valibot, pydantic, serde + `TryFrom`, Go constructor returning `(T, error)`). Inner code trusts the type and never re-checks (King "parse, don't validate"; Rust C-VALIDATE at the edge).
4. **Functional core, imperative shell.** Pure functions take values and return values (decisions, calculations, rendering to data). A thin shell does I/O and calls them (Bernhardt; Normand actions vs calculations). The core is tested without mocks.
5. **Interface first, deep module.** Write the signature and a one-line contract comment before the body. The interface should be much simpler than what it hides; no pass-through wrappers (Ousterhout). Name it in domain words (Evans ubiquitous language; Henney).
6. **Simplest version that passes a test** (Beck rule 1; Metz Shameless Green). Duplicate rather than guess an abstraction.
7. **Errors:** expected domain failures → typed result (`Result`, `error`, discriminated union); bugs and impossible states → throw/panic/assert loudly. Never swallow (Wlaschin "Against ROP"; Pike; Go CRC). Reduce error cases by choosing better semantics, e.g. idempotent delete (Ousterhout "define errors out of existence").
8. **Composition over inheritance.** Pass functions or small objects in. Subclass only for true specialization that honours the parent contract (GoF; Schlawack; Liskov & Wing).
9. **Patterns:** reach for a function, a closure, a union + exhaustive switch, or a module before a GoF class structure (Norvig: 16/23 patterns simpler with first-class functions/types). Keep the names as vocabulary.
10. **Run the lint/type preset** (templates in the KB) and tests before claiming done (`agentic-engineering`).

### `review`: "is this well designed", PR/diff review
Read the connected code, not just the diff. Report findings ranked by cost of change, each with `file:line`, the rule, its source, and the smallest fix. Questions, in order:
1. **Reuse:** does it duplicate an existing helper or re-solve a solved problem? (Huang 2026; GitClear 2025)
2. **Earned abstraction:** apply the **deletion test**: delete the new module/interface/wrapper in your head. If complexity vanishes, it was a pass-through, so remove it. If complexity spreads to callers, it earns its place. A seam with one implementation is hypothetical: inline it (Pocock, after Ousterhout/Feathers). Watch for flag/boolean parameters and conditionals added to shared code, the sign of a wrong abstraction (Metz; Fowler "Remove Flag Argument").
3. **Illegal states:** can the types hold a combination the domain forbids? (Minsky) Is input validated without keeping the result (shotgun parsing)? (King)
4. **Effects:** is I/O mixed into logic that could be pure? (Bernhardt) Hidden mutation of arguments or globals? (Hickey; Meyer CQS)
5. **Errors:** swallowed, stringly-typed, or `catch → return null`? Bugs turned into silent defaults? (Go CRC; Google TS style)
6. **Coupling/cohesion:** would one likely change touch many files? Is a design decision leaked into several modules? (Beck/Constantine; Ousterhout) Is the split by *when* steps run instead of by what they know (temporal decomposition)? (Ousterhout)
7. **Variants:** closed set → sum type + exhaustive match without a catch-all default. Open set extended by others → interface/trait (Minsky "code for exhaustiveness"; Muratori; Fowler).
8. **Names and comments:** full words, domain terms, no `Manager/Helper/Util/Data` filler. Comments state why and the contract, never the what (Hofmeister 2017; Henney; Ousterhout ∩ Martin).
9. **Size:** split a function when a part has its own name and can be read alone. Keep it whole when the parts share state or must be read together. No line-count dogma (Ousterhout vs Martin debate).
10. Hand mechanics (formatting, unused vars, `any`) to linters. Don't hand-review them.
Style: "Clean code is not a goal" (Abramov). Talk about outcomes (cost of the next change), not taste. Ask the author before rewriting their working code.

### `refactor`: improve existing code
1. **Safety net:** tests green first. Untested code → write characterization tests that pin current behaviour, at a seam (Feathers).
2. **Refactor only for a reason:** a change is arriving or a smell blocks it. Otherwise leave it (Metz: if nothing changes, Shameless Green is fine; Fowler: YAGNI doesn't excuse rot, so do tidy what you touch).
3. **Name the move** from Fowler's catalog (Extract/Inline Function, Replace Primitive with Object, Replace Nested Conditional with Guard Clauses, Replace Conditional with Polymorphism *or* with a union + switch, Split Phase, Remove Flag Argument, Replace Subclass with Delegate). One move at a time, tests after each (Fowler; Beck CLAUDE.md).
4. **Wrong abstraction?** Inline it into every caller, delete the parts each caller doesn't use, then re-extract what is truly shared (Metz).
5. **Duplicates:** dedupe *knowledge* (one business rule, one place) now. Merge look-alike *code* only once its shape is clear (Metz flocking rules: most alike first, smallest difference, simplest change).
6. **Structural commits separate from behavioural ones**, structural first, message says which (Beck). Bug fix: a failing API-level test plus the smallest repro test, then fix (Beck CLAUDE.md).
7. **No big-bang rewrite** (Spolsky). Replace a module only behind a stable interface with parity tests.
8. Push `if`s up to callers (or into types) and `for`s down into batch functions when control flow is scattered or a loop is hot (matklad).

### `model`: domain modelling with types (DDD tactical, FP style)
1. **Collect the language:** nouns, states, rules, in the user's words. Code names = those words (Evans).
2. **Values vs entities:** a value is defined by its attributes, immutable, compared by value, with side-effect-free operations (Money, EmailAddress, DateRange). An entity is defined by an identity through time (Order #123). Default to values (Evans DDD Reference).
3. **Constrained primitives:** wrap IDs, units and validated strings in newtypes/brands with a smart constructor (`parseEmail(s): Result<Email, …>`), so you can't pass a `UserId` where an `OrderId` goes (Wlaschin; Rust C-NEWTYPE; TS brands).
4. **States as a sum type:** each state carries only its own fields (`Draft | Submitted{at} | Paid{at, receipt}`). Transitions are functions `Submitted → Result<Paid, PayError>` (Minsky; Wlaschin; Vanderkam Item 29). In Rust consider typestate.
5. **Workflows as pipelines:** `Unvalidated → Validated → Priced → Event[]`, each step a pure function, composed with Result (`map`/`andThen`) for expected failures (Wlaschin ROP). Don't make *every* failure a Result (Wlaschin "Against ROP").
6. **Aggregates (only if there's persistence/concurrency):** a small cluster around one root that enforces the true invariants in one transaction. Reference other aggregates by ID; cross-aggregate rules are eventually consistent (Vernon; Evans). Beware "false invariants" that make aggregates big (Vernon).
7. **Know when to stop:** complex, fast-changing rules → simpler types + runtime predicate checks. Constructive types resist requirement changes (Wayne).
8. **Test with properties:** round-trips (parse ∘ print), invariants after every transition, model vs implementation (Hughes QuickCheck; Wayne; Goldstein et al. ICSE 2024). Use fast-check (TS), proptest (Rust), Hypothesis (Python), `testing/quick` or rapid (Go).

## Rules (all modes)
- **Reuse before you write; delete before you add** (ponytail; Atwood "the best code is no code at all").
- **No speculative generality:** no interface, factory, plugin point, option or layer without a second real use (Fowler YAGNI; Pocock two-adapter rule; Metz).
- **Make illegal states unrepresentable where it's cheap**: core states, IDs, units (Minsky; Wayne for limits).
- **Parse at the edge, trust inside** (King).
- **Pure core, effects at the edge** (Bernhardt; Hickey).
- **Expected failure = value; bug = crash** (Wlaschin; Pike; Rust).
- **Composition over inheritance; LSP when subtyping** (GoF; Liskov; Schlawack).
- **Small interface, deep module; no pass-throughs** (Ousterhout; Pike "bigger interface, weaker abstraction").
- **Refactor in named, tested steps, separate from behaviour** (Fowler; Beck).
- **Hot paths: data-oriented beats polymorphic** (Muratori: vtable vs table up to ~10-15x in his benchmark; measure).
- **Never** claim a rule is "proven": evidence is mostly observational (smells → faults: Palomba 2018; low code health → 15x defects: Tornhill & Borg 2022, vendor metric) or small (TDD: small quality gain, Rafique & Mišić 2013; types catch ~15% of public JS bugs: Gao 2017; language effects "exceedingly small": Berger 2019).

## What agents get wrong (check your own output)
- Duplicate helpers instead of reusing; more smells and less refactoring than humans (Huang 2026; Paul et al. 2025: +63% smells; TU Delft 2026; GitClear 2025, vendor).
- Add layers "for testability" or "for flexibility" with one implementation; wrap native APIs in thin wrappers.
- Defensive `if (!x) return` deep inside instead of a type at the boundary; `try/catch` that swallows errors and returns defaults.
- Bags of optional fields and boolean flags instead of unions; stringly-typed states.
- Rewrite whole files instead of a minimal diff; mix refactors into feature commits.
- Comments that narrate the code; "Manager/Service/Helper" names.
Fix: the review questions above, the lint presets, and a line in AGENTS.md for each repeated mistake (`agentic-engineering` retro).

## Review checklist (pass/fail)
- [ ] Reused existing code; no duplicate helper or wrapper.
- [ ] Every new abstraction passes the deletion test; no single-implementation seams.
- [ ] Types encode states; no bag of optionals; IDs and units distinct where mix-ups are plausible.
- [ ] Untrusted input parsed once at the boundary.
- [ ] Logic pure and testable without mocks; I/O in the shell.
- [ ] Domain failures typed; nothing swallowed; bugs fail loudly.
- [ ] No inheritance for code sharing; subtypes keep the parent contract.
- [ ] Closed variant sets matched exhaustively.
- [ ] Names in domain words; comments explain why/contract only.
- [ ] Structural and behavioural changes in separate commits; tests green before and after.
- [ ] Lint/type preset enabled and passing (KB `templates\lint-presets.md`).
