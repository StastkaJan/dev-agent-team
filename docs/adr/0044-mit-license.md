# 0044. dat is licensed under MIT

- Status: proposed (chosen 2026-12-30 by Jan Šťástka in chat; accepted once every contributor has
  agreed)
- Date: 2026-12-30
- Deciders: Jan Šťástka (agent-drafted), every contributor

## Context
The code is under the PolyForm Noncommercial License, so nobody can use dat at work. The goal is that
developers outside the team use it, and most of them would use it at work. Comparable tools are under
MIT or Apache-2.0.

## Considered options
1. **MIT.** Anyone can use, change, share and sell it. Short, and companies already accept it.
2. Apache-2.0. As open, with an explicit patent grant, but longer and with more duties.
3. PolyForm Internal Use. Free at work and no selling or sharing of copies, but not open source, and
   it needs extra permissions for personal use, public forks and shared workflow packages.
4. Stay noncommercial, and say so in the first lines of the README.

## Decision
Option 1. The maintainer would rather nobody sold dat, and accepts that they may: easy use matters more.

## Consequences
- Good: a developer can try dat at work without asking a lawyer.
- Bad: anyone may sell it, and it can't be taken back for released versions.
- Later versions can use another licence. Code contributed under MIT can stay in them with its notice.
- Every contributor owns their part of the code written so far, so each has to agree in writing
  before this lands.
- Releases made before keep the licence they were published with.

## Confirmation
`LICENSE` and the `license` field of every crate say MIT. The licences of all Rust dependencies allow
use in an MIT project (checked 2026-12-30 with `cargo metadata`).
