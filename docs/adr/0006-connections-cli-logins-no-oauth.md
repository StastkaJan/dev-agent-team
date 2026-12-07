# 0006. Connections via secret store or vendor CLI login; no own OAuth

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
Setup must be easy (Q6). Each vendor offers OAuth, but dat registering OAuth apps means shipping
client secrets for Atlassian, GitHub, GitLab and Bitbucket. Vendor CLIs (`acli`, `gh`, `glab`,
`bkt`) already do browser login.

## Considered options
1. Named connections; auth = secret store token, else vendor CLI login; whoami + scope test.
2. dat's own OAuth apps per vendor.
3. Tokens in `.env` only.

## Decision
Option 1.

## Consequences
- Good: browser login without dat owning OAuth apps; one auth path for all kinds.
- Bad: depends on vendor CLIs being installed and logged in; tokens from CLI logins may have
  broader scopes than needed; CLI output formats can change.
- Revisit when: a needed provider has no usable CLI, or the team wants centrally managed app
  installs (e.g. a GitHub App).

## Confirmation
Connection tests in CI against the local tracker and VC; `dat doctor` shows every connection's status.
