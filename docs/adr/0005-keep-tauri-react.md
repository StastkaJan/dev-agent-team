# 0005. Keep Tauri + React for the UI

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
The UI needs a terminal emulator, syntax-highlighted diffs with selection, markdown, charts and
an Android build. `main` has about 5k lines of React on Tauri 2. A native Rust UI was considered.

## Decision drivers
- Feature fit (terminal, diff, markdown, mobile).
- Rewrite cost, and how reliably agents write the UI stack.
- Memory use on Linux (WebKitGTK).

## Considered options
1. Keep Tauri + React; restructure navigation and routing.
2. Native Rust UI (egui, iced, Slint, Dioxus native).
3. Plain web UI served by `dat serve`.

## Decision
Option 1.

## Consequences
- Good: reuse screens, xterm.js and highlight.js; same UI on the phone.
- Bad: WebKitGTK memory (typically 150–300 MB, not measured here) and rendering quirks; two
  toolchains (Rust + pnpm).
- Revisit when: measured memory is a real problem, WebKitGTK bugs keep costing time, or mobile
  is dropped.

## Confirmation
Measure the app's RSS on Inbox and Terminals at M3 and record it here.
