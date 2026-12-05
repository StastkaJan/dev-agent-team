---
name: dat-ui-screenshot
description: Screenshot the dat desktop UI headlessly (Vite dev + mocked Tauri bridge + Playwright Chromium) to check a frontend change visually. Use when changing app/src look and feel; the Wayland session has no screenshot tool.
---

1. `npm i playwright-core` in a scratch dir (e.g. /tmp/pw); browsers already in `~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome`.
   If only `chromium_headless_shell-*` is there, use its `chrome-headless-shell-linux64/chrome-headless-shell`. Run the
   script with Node 22 too (playwright-core needs Node 20+).
2. Start `npx vite --port 5199 --strictPort` in `app/` (background). The shell's default Node may be too old for vite
   (Node 17 here): `source ~/.nvm/nvm.sh && nvm use 22` first. A worktree without `app/node_modules` can symlink the main checkout's. Stop it by PID, never `pkill -f` (matches own shell); `$!` is the npx wrapper, so get the PID from `ss -ltnp | grep 5199`.
3. Script: `page.addInitScript(mock)` where mock sets `window.__TAURI_INTERNALS__ = { transformCallback(cb){id→window.__cbs[id]=cb}, unregisterCallback(){}, async invoke(cmd, args){...} }` and `window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener(){} }`.
   - Issue detail needs `hosts` → `{default: {host, reason}, hosts: [{name, drain, reviews}]}` (HostSelect crashes on `[]`); the
     review view is reached via an `inbox` card's "Open review" button, then the "Code review" tab.
   - `app_packages` → feature flags; unknown commands → `[]`; `settings` → `{secrets: []}`; `mcp_status` → `{servers: {}, restart_pending: false}` (Settings crashes on `[]`); `cached` → null.
   - Channel args: send with `window.__cbs[args.onEvent.id]({ index: i++, message })`.
4. Screenshot both `colorScheme: "dark"` and `"light"`, at 1100×760; Read the PNGs.
Keep mocks in the scratch dir, not the repo.
- Local review (issue run in LOCAL_REVIEW): mock `inbox` with a `local_review` item, `issues` with state `LOCAL_REVIEW`, `review_requests` → `{requests: [], errors: []}`; click "Open code review", then the `button` with text exactly "Code review" (`page.locator("button", { hasText: /^Code review$/ })`).
- Settings: mock `settings` with real data (`DAT_PROFILE=e2e target/release/dat settings`), `settings_action` → for `workers` the output of `echo '{}' | dat settings --action workers`, for `doctor` `[]`. Routes: `#/runs`, `#/runs/<key>/plan|review`, `#/settings/<section>`; `page.goto(url + "#/…")` lands there directly.
