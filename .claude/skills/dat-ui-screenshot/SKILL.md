---
name: dat-ui-screenshot
description: Screenshot the dat desktop UI headlessly (Vite dev + mocked Tauri bridge + Playwright Chromium) to check a frontend change visually. Use when changing app/src look and feel; the Wayland session has no screenshot tool.
---

1. `npm i playwright-core` in a scratch dir (e.g. /tmp/pw); browsers already in `~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome`.
2. Start `npx vite --port 5199 --strictPort` in `app/` (background). Stop it by PID, never `pkill -f` (matches own shell); `$!` is the npx wrapper, so get the PID from `ss -ltnp | grep 5199`.
3. Script: `page.addInitScript(mock)` where mock sets `window.__TAURI_INTERNALS__ = { transformCallback(cb){id→window.__cbs[id]=cb}, unregisterCallback(){}, async invoke(cmd, args){...} }` and `window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener(){} }`.
   - `app_packages` → feature flags; unknown commands → `[]`; `settings` → `{secrets: []}`; `mcp_status` → `{servers: {}, restart_pending: false}` (Settings crashes on `[]`); `cached` → null.
   - Channel args: send with `window.__cbs[args.onEvent.id]({ index: i++, message })`.
4. Screenshot both `colorScheme: "dark"` and `"light"`, at 1100×760; Read the PNGs.
Keep mocks in the scratch dir, not the repo.
