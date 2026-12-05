# 0012. Accepted risk: the model API channel in repo runtimes

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted, from the docs review with session dev-agent-team-e0)

## Context
A repo runtime holds private code, reads untrusted input (tickets, PR text) and must reach the
model API: all three legs of the lethal trifecta. The mitigations in the threat model (#1, #2)
remove the credential from the runtime (the proxy injects it), refuse model API calls with any
other key, and send registry traffic through a read-only caching mirror. Two things remain.

## Decision drivers
- Q1 security: nothing in a runtime can be reused or sent to an attacker-controlled destination.
- Agents need a hosted model to work at all.

## Considered options
1. Accept the residual risk below, with the mitigations above.
2. Self-hosted models only (no external model API).
3. Split every job so no role sees both untrusted input and private code.

## Decision
Option 1. Option 2 gives up the models dat is built on; option 3 makes most roles impossible (an
implementer must read the ticket and the code).

Accepted:
- **The model provider sees what agents send** (code, ticket text). Inherent to hosted models;
  covered by the provider's terms, not by dat.
- **(confirm) The subscription token may stay in the runtime** if the Claude/Codex CLIs can't run
  with a dummy token behind `ANTHROPIC_BASE_URL` while the proxy injects the OAuth token. Then an
  injected agent could read its own token; the proxy still refuses foreign destinations, so the
  token can only be used against the model API itself.

## Consequences
- Good: the remaining risks are named and bounded; the trifecta checkbox in the threat model is
  honest.
- Bad: private code leaves the machine to the model provider for every job; if token injection
  doesn't work with the CLIs, a token is exposed to agent code for the job's lifetime.
- Revisit when: the CLI injection test result is known (update this ADR), or a self-hosted model
  becomes good enough for some roles.

## Confirmation
Proxy tests: foreign model key refused; non-mirror registry host refused. CLI injection spike
result recorded here before M1 exit.
