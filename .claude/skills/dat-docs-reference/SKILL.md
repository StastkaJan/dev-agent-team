---
name: dat-docs-reference
description: Update or extend the code reference in docs/reference/ (per-subsystem pages with L0-L3 mermaid diagrams and file:line links), and validate its mermaid diagrams and links. Use after changing code a reference page describes, or when asked to document part of the app.
---

# Code reference docs

`docs/reference/README.md` is the index (L0 context, L1 processes, crates, end to end, layout, doc drift summary). Pages `01`-`08` each cover one subsystem; the table in the index maps pages to code.

Every page uses the same sections: High level (L1 flowchart), Concepts, Components (L2), Module reference, Flows (L3, `stateDiagram-v2` for state machines drawn from the real enum/match), Data, Limits and failure modes, Tests, Doc drift.

Code refs are links: `[file.rs:123](../../crates/dat/src/file.rs#L123)` (some pages wrap the text in backticks; keep each page's style). Link text number must equal the anchor.

After code changes: `python3 .claude/skills/dat-docs-reference/remap-lines.py <commit the pages match> docs/reference/*.md` shifts anchors and link text by the git diff; refs inside rewritten code get a best guess and are printed, re-check those by hand.

## Validate

1. Once: `mkdir -p /tmp/mmv && cd /tmp/mmv && npm init -y && npm i playwright-core mermaid@11` (Chromium: `CHROME=` if set, else the newest `~/.cache/ms-playwright/chromium-*`, else `/usr/bin/chromium-browser`/`chromium`/`google-chrome`; `MMV=` for another scratch dir).
2. `node .claude/skills/dat-docs-reference/check-mermaid.mjs docs/reference/*.md` (prints `file:line: parse error` per broken block, exit 1 on errors).
3. Link check: every `](../../path#LN)` target must exist and have at least N lines; every `](NN-*.md)` must exist.

## Mermaid gotchas (GitHub renderer)

- Quote labels with `( ) / : [ ] { }`: `A["dat serve (loop)"]`.
- `Box`, `end`, `box` are keywords: never use them as sequenceDiagram participant ids or node ids. `STATE` fails as a `stateDiagram-v2` state id.
- No `<br>` in sequenceDiagram messages, no semicolons in labels, keep a diagram under ~40 nodes.

## Writing in parallel

Seven parallel writer agents hit the 5-hour limit before writing anything. Tell each writer to write its file early and refine it afterwards, so a stop keeps its partial work.
