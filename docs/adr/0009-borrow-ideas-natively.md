# 0009. Build TokenEconomizer and EGM ideas natively, not as plugins

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
microsoft/TokenEconomizer (cost: micro-skills, tool pruning, failure-loop judge) and
google/elephant-goldfish-model (design-first: spec, fresh-context review, drift report), both
Apache-2.0. Assessed from their READMEs only.

## Considered options
1. Implement the ideas in dat (knowledge facts, gateway pruning, runner judge, design-first
   package); use EGM's skills as assets.
2. Install both as agent plugins in runtime images.
3. Ignore them.

## Decision
Option 1. TokenEconomizer keeps state in `~/.tokeneconomizer`, which stateless runtimes lose; dat
already owns the places where these ideas fit.

## Consequences
- Good: learned state (facts, tool stats, judge prompt) shared by the team through the knowledge server; costs visible in Usage; no third-party hooks in runtimes.
- Bad: we maintain our own versions and miss upstream improvements; the judge adds a model call
  to every job it watches.
- Licence: keep Apache-2.0 notices with any copied EGM skill files.
- Revisit when: measurement shows the judge doesn't pay for itself (then drop it).

## Confirmation
The eval set (Q0, roadmap M1) run with and without the judge; cost per run and pass rate recorded before keeping it.
