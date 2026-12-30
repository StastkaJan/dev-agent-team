# 0044. dat is licensed under Apache-2.0

- Status: proposed (direction chosen 2026-12-30 by Jan Šťástka in chat; accepted once every
  contributor has agreed)
- Date: 2026-12-30
- Deciders: Jan Šťástka (agent-drafted), every contributor

## Context
The code is under the PolyForm Noncommercial License, so nobody can use dat at work. The goal is that
developers outside the team use it, and most of them would use it at work. Comparable tools are under
MIT or Apache-2.0.

## Considered options
1. **Apache-2.0.** Anyone can use, change and sell it. It includes a patent grant.
2. MIT. As open and shorter, without the patent grant.
3. AGPL-3.0 with a paid commercial licence. Keeps a way to sell it, but some companies forbid AGPL
   tools, and every outside contributor would have to sign over rights.
4. Stay noncommercial, and say so in the first lines of the README.

## Decision
Option 1.

## Consequences
- Good: a developer can try dat at work without asking a lawyer.
- Bad: it can't be taken back for released versions, and anyone may sell it.
- Every contributor owns their part of the code, so each has to agree in writing before this lands.
- Releases made before keep the licence they were published with.

## Confirmation
`LICENSE`, `NOTICE` and the `license` field of every crate say Apache-2.0. The licences of all Rust
dependencies are compatible (checked 2026-12-30 with `cargo metadata`).
