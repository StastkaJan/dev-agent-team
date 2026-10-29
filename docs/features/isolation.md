# Isolation and agent calls

[← Features](README.md)

## What it does

- One Docker container per agent call, non-root, resource limits, no Docker socket.
- Only the Claude token enters a container; tracker and Git credentials stay on the host.
- Per-role mounts (e.g. implementer cannot edit `tests/`) and per-job egress allowlist via `dat/proxy`.
- Secrets live in the app/`.env`, not shell env.

## Flow charts

### One agent call

```mermaid
sequenceDiagram
  participant F as flow / review state machine
  participant P as pool.rs
  participant R as runner.rs
  participant X as proxy
  participant A as agent container
  F->>P: pick credential (sticky, most free slots)
  P-->>F: token or none (quota wait)
  F->>R: role, context, worktree
  R->>R: record checkpoint_sha (rw jobs)
  R->>X: register allowlist key
  R->>A: docker run claude -p, role mounts, one token
  A->>X: API traffic only to allowlist
  A-->>R: JSON matching schemas/role.json
  R->>R: validate, commit wip(role), drop proxy key
  alt quota or auth failure
    R->>R: git reset --hard checkpoint, re-queue
    R->>P: mark exhausted, switch credential
  end
  R-->>F: structured output
```
