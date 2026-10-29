# Gates and stack boxes

[← Features](README.md)

## What it does

- Host runs the repo's test, lint, build as gates; failures go back to the implementer (bounded).
- Repos with `stack:` run gates in a per-run Sysbox box with its own Docker daemon and compose stack.
- Box network modes (`proxy`, `open`), admission by memory budget, reaper, teardown with worktree safety checks.
- `dat stack gate | ls | down | images`.

## Flow charts

### Stack box gate

```mermaid
flowchart TD
  G[gate needs repo with stack:] --> AD{admission:<br/>memory_budget, boxes.max}
  AD -- no fit --> WT[box_waiting, retry 15 s up to 2 h] --> AD
  AD -- never fits --> FAIL
  AD -- fits --> UP[start Sysbox box + isolated network + uplink proxy/open]
  UP --> PRE[preload images, compose up, sweep setuid]
  PRE -- branch-caused failure --> BF[failed gate 'box': agent fixes]
  PRE -- worker-side failure --> FAIL[ESCALATED]
  PRE --> RUN[compose exec gate command]
  RUN --> SW[sweep worktree]
  SW --> TD[teardown when run leaves gate states<br/>reaper every 60 s]
  TD --> CHK{worktree clean?}
  CHK -- no --> FIX[fixer box sweeps] --> CHK2{clean?}
  CHK2 -- no --> FAIL
  CHK -- yes --> OK[box and allowlist removed]
  CHK2 -- yes --> OK
```
