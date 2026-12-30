# 0043. An API key is the default model access

- Status: accepted (2026-12-30, Jan Šťástka in chat)
- Date: 2026-12-30
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0010](0010-model-subscriptions-per-member.md), which stays for everything else: credentials
  are per member, with their own screen, rotation and quota waits.

## Context
dat is meant for developers outside the team that built it. Its docs lead with Claude plan logins:
`claude setup-token`, stored in `.env`, several of them rotated. Anthropic's
[terms for Claude Code](https://code.claude.com/docs/en/legal-and-compliance) ask developers of
products to use API keys, and say they may not collect, store or pass on Claude.ai logins. Whether a
tool that a person runs for themselves, on their own machine, falls under that isn't clear.

## Considered options
1. **API keys first, plan logins possible.** Docs, README and the app lead with an API key. A plan
   login still works, described as the member's own choice under their plan's terms.
2. Remove plan logins. The clearest, but it takes away what current users run on, before we know that
   it isn't allowed.
3. Keep leading with plans. The cheapest start for a user, at the risk of their account.

## Decision
Option 1.
- The docs don't promote several plans taking turns. The pool still moves a run to another credential.
- Ask Anthropic in writing before promoting plan logins again, and read OpenAI's terms for the
  ChatGPT login.

## Consequences
- Good: a new user starts on a path the terms describe.
- Bad: an API key costs money per run and dat has no cost limit yet, so the docs send people to the
  provider's spend limit. A limit per run comes before a wider announcement.
- An API key has no 5-hour window. When it hits its per-minute rate limit, dat tries again after five
  minutes.
- Revisit when: the providers answer, or their terms change.

## Confirmation
The dialog that adds a credential, README, MANUAL and `.env.example` name the API key first. Tests:
an API key is recognised as one, and its rate limit ends after minutes.
