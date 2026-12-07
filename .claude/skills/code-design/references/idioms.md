# Per-language idioms for code design (as of 2026-11-07)

Load when writing or reviewing code in one of these languages. House style in the repo wins. Lint/type presets: `C:\Users\martin\Desktop\projects\code-design-kb\templates\lint-presets.md`. Sources: `C:\Users\martin\Desktop\projects\research_notes\Code design FP and OOP\modern_and_critics.md` and `expert_skills.md`.

## TypeScript / JavaScript
- **Strict types:** `strict: true` plus `noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`, `noImplicitOverride`, `noFallthroughCasesInSwitch`. None of these extras is in `strict` (TSConfig reference). Lint with typescript-eslint `strict-type-checked` + `stylistic-type-checked`, and pin the version, because `strict` "is not considered stable under semver" (typescript-eslint docs).
- **States as discriminated unions** (`{ status: "loading" } | { status: "ok"; data: T } | { status: "error"; error: E }`), checked with an exhaustive `switch` and a `never` check in the default branch. Don't use several booleans plus optional fields (Vanderkam Item 29, *secondary*; Minsky).
- **Brands for IDs and units:** `type UserId = string & { readonly __brand: "UserId" }` with one constructor function (Wlaschin's constrained types, applied to TS).
- **Parse at the edge** with zod or valibot (or the schema library the repo already has). Infer types from the schema and don't hand-write the type twice (King).
- **`unknown`, not `any`.** Avoid `as` and `!` unless there is an obvious reason; use a runtime check instead. Type `catch (e)` as `unknown` and narrow it. Throw only `Error` objects (Google TS style guide).
- **Modules, not classes, for namespacing:** export functions; no static-only classes, no `namespace`, no default exports (Google TS style guide). Use a class when it owns state or a resource with a lifecycle.
- **Immutability:** `const` by default; `readonly` props and `ReadonlyArray` on public types; return new objects instead of mutating arguments (Google TS; Hickey).
- **Errors:** TS has no checked exceptions. For expected failures in domain code, return a union (`{ ok: true, value } | { ok: false, error }`) or use the Result library the repo already has. Otherwise throw. Don't bring in a whole FP framework for this (Wlaschin "Against ROP": interop and idiom).

## Rust
- **Ownership shapes the design:** take `&T`/`&mut T` by default; take ownership when you store or consume the value. Let the caller decide where to copy or allocate (C-CALLER-CONTROL). Don't clone just to satisfy the borrow checker; rethink who owns the data (Rust Design Patterns anti-pattern).
- **Newtypes and enums carry meaning:** `struct Meters(f64)`, and `enum` instead of `bool` or `Option` arguments (C-NEWTYPE, C-CUSTOM-TYPE). Typestate (one type per state) for protocols whose call order matters.
- **Errors:** return `Result<T, E>` with meaningful error types (C-GOOD-ERR). Libraries usually hand-roll error enums or use `thiserror`; apps commonly use `anyhow` (community convention, not verified this run). `panic!` only for bugs or broken invariants. Allow no `unwrap()` in library code: enable `clippy::unwrap_used` (a restriction lint, picked on its own).
- **Traits:** implement the common ones eagerly (`Debug`, `Clone`, `PartialEq`, `Default`… C-COMMON-TRAITS). Convert with `From`/`TryFrom`/`AsRef` (C-CONV-TRAITS). Name conversions `as_` (free), `to_` (expensive) and `into_` (consuming) (C-CONV). Use a builder for complex construction, since Rust has no default arguments (C-BUILDER). Keep struct fields private (C-STRUCT-PRIVATE).
- **Clippy:** fix everything in the default groups. Cherry-pick from `pedantic` (or enable it and `#[allow]` generously). Never enable the whole of `restriction` (Clippy docs).
- **Batch and data-oriented code where it's hot:** put `if`s outside and `for`s inside; prefer struct-of-arrays for big collections (matklad).

## Python
- **Types on:** annotate public functions and run mypy or pyright in strict mode on new code. Ruff sets B, SIM, RET, ARG, ERA, FBT (boolean trap), TRY, PIE, UP, ANN, PTH, C90 (Ruff docs).
- **Data first:** use `@dataclass(frozen=True)` or attrs for values, and one class per case instead of one class full of optional fields. Use plain functions when nothing needs polymorphism (Schlawack).
- **Subclassing:** subclass only for specialization (and honour Liskov). Never subclass to share code; use composition or a wrapper (Adapter, Facade, Proxy, Decorator). Use `typing.Protocol` for interfaces instead of ABCs (Schlawack, "Subclassing in Python Redux").
- **Parse at the edge:** pydantic, attrs plus cattrs, or msgspec (whichever the repo uses), so inner code receives typed objects (King).
- **Errors:** raise specific exception classes. Never use a bare `except:` or `except Exception: pass`. Use `match` on a union of dataclasses for closed variant sets.
- **Mutable default arguments are a bug** (Ruff B006).

## Go
- **Simplicity:** "Clear is better than clever." "A little copying is better than a little dependency." "The bigger the interface, the weaker the abstraction." "Make the zero value useful." (Go proverbs)
- **Interfaces:** define them in the package that *consumes* them, and only once they are used. Return concrete types (Go Code Review Comments).
- **Errors are values:** never discard them with `_`. Wrap with `fmt.Errorf("…: %w", err)` and check with `errors.Is`/`errors.As`. Handle the error first and return early, so the normal path stays unindented. `panic` only in truly exceptional cases ("Don't panic") (Go CRC; Pike, "Errors are values" 2015).
- **Naming:** short names in small scopes, longer as scope grows. Don't repeat the package name (`http.Server`, not `http.HTTPServer`). No `util`, `common` or `misc` packages (Go CRC).
- **API shape:** `ctx context.Context` as the first parameter, never stored in a struct. Prefer synchronous functions and let callers add concurrency. Pass values unless the struct is large (Go CRC).
- **No inheritance:** compose with struct embedding sparingly and with small interfaces.
- **Tools:** `gofmt`, `go vet`, staticcheck (or golangci-lint with a short list of linters).
