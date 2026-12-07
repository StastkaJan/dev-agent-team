# Key people behind the software-architecture skill

Full cited notes: `C:\Users\martin\Desktop\projects\research_notes\Software architecture\` (`foundations.md`, `practitioners.md`, `research_and_critics.md`, `agent_systems.md`, `expert_skills.md`, `_synthesis.md`). KB: `C:\Users\martin\Desktop\projects\software-architecture-kb\people.md`. Report: `C:\Users\martin\Desktop\projects\reports\Software architecture.md`. COI = commercial interest in the advice.

## Foundations
- **David Parnas** — *On the Criteria To Be Used in Decomposing Systems into Modules* (CACM 1972). Split around decisions likely to change, not processing steps. Method: list changeable decisions → one module hides each → acyclic "uses" hierarchy.
- **Melvin Conway** — *How Do Committees Invent?* (Datamation 1968). Systems copy the organisation's communication structure. Method: design team shape and module shape together; keep teams lean.
- **Fred Brooks** — *The Mythical Man-Month* (1975). Conceptual integrity is "the most important consideration"; design from one or few minds.
- **Mary Shaw & David Garlan** — *Software Architecture: Perspectives on an Emerging Discipline* (1996). Named styles with known properties; choosing a style chooses quality attributes.
- **Len Bass, Paul Clements, Rick Kazman (SEI)** — *Software Architecture in Practice* 4e (2021); ATAM (TR-2000-004). Quality attributes as six-part scenarios; utility tree; risks, sensitivity and trade-off points. COI: SEI training.
- **Philippe Kruchten** — *The 4+1 View Model* (IEEE Software 1995). Several views, tied by scenarios.
- **Ralph Johnson / Martin Fowler** — *Software Architecture Guide* (2019). "Architecture is about the important stuff. Whatever that is."
- **Peter Deutsch (+ Joy, Lyon, Gosling)** — fallacies of distributed computing (1994-97). Eight false assumptions about networks.
- **Hyrum Wright / Titus Winters** — Hyrum's Law. Every observable behaviour becomes a contract.
- **Meilir Page-Jones** — connascence. Kinds, strength, degree, locality of coupling; weaker across distance.

## Practitioners
- **Martin Fowler (Thoughtworks)** — *MonolithFirst* (2015), *Microservice Prerequisites* (2014), *Microservice Trade-Offs* (2015), *Technical Debt Quadrant* (2009). Monolith first; prerequisites before services; debt quadrant. COI: consultancy.
- **Stefan Tilkov (INNOQ)** — *Don't start with a monolith* (2015). Split from the start when the system is big and the domain well known.
- **Sam Newman** — *Building Microservices* 2e (2021), *Monolith to Microservices* (2019). Not the default; independent deployability is the point; strangler fig. COI: consultant.
- **Mark Richards & Neal Ford** — *Fundamentals of Software Architecture* 2e (2025), *Software Architecture: The Hard Parts* (2021). Laws (trade-offs; why > how; spectrum); architecture quantum; disintegrators vs integrators. COI: training.
- **Neal Ford, Rebecca Parsons, Patrick Kua** — *Building Evolutionary Architectures* 2e (2022). Guided incremental change; fitness functions in the pipeline. COI: Thoughtworks.
- **Gregor Hohpe** — *The Software Architect Elevator* (2020), *Enterprise Integration Patterns* (2003), *Selling Options* (2016). Architecture sells options; worth more under uncertainty.
- **Simon Brown** — C4 model. Context, container, component, code; diagrams as code. COI: Structurizr.
- **Michael Nygard** — *Documenting Architecture Decisions* (2011), *Release It!* 2e (2018). ADR format; stability patterns.
- **Alistair Cockburn** — *Hexagonal Architecture* (2005). Ports (purposeful conversations) and adapters (one per technology); run without devices.
- **Robert C. Martin** — *The Clean Architecture* (2012). Dependencies point inward.
- **Jimmy Bogard** — *Vertical Slice Architecture* (2018). Minimise coupling between slices, maximise inside.
- **Eric Evans, Vaughn Vernon, DDD Crew** — *Domain-Driven Design* (2003), *Implementing DDD* (2013), context-mapping repo. Bounded contexts, context maps, core domain.
- **Alberto Brandolini** — Event Storming. Domain events on a timeline reveal boundaries. COI: facilitation.
- **Udi Dahan** — *Race Conditions Don't Exist* (2010). Dig into "race" requirements; model delays and compensations. COI: NServiceBus.
- **Chris Richardson** — microservices.io. Transactional outbox; sagas with compensating transactions. COI: Eventuate, bootcamps.
- **Matthew Skelton & Manuel Pais** — *Team Topologies* (2019). Four team types, three interaction modes, cognitive load. COI: training.
- **Malte Ubl** — *Design Docs at Google* (2020). Goals/non-goals, alternatives considered, mini docs, skip when unambiguous.
- **Gergely Orosz** — *Companies Using RFCs or Design Docs* (2022/24). Template catalogue; ADR small, doc big.
- **Charity Majors** — *Observability is a many-splendored thing* (2020). Wide events per request, high cardinality. COI: Honeycomb.
- **Google SRE (Beyer et al.)** — SRE Book + Workbook. SLI/SLO/error budget policy; cascading failures: load shedding, deadlines, retry budgets.
- **Marc Brooker (AWS)** — *Timeouts, retries, and backoff with jitter* (2019). Timeout from latency percentile; retry at one layer; jitter; token bucket; idempotency.
- **Werner Vogels (AWS)** — *Monoliths are not dinosaurs* (2023), Frugal Architect (2023). No religion; revisit per order of magnitude; cost as NFR. COI: AWS.
- **Adam Shostack** — Four Question Framework, STRIDE, Threat Modeling Manifesto. COI: training.
- **Brandur Leach (Stripe)** — *API versioning* (2017). Date versions pinned per account; version change modules.
- **Google AIP-180** — backward compatibility rules (source, wire, semantic).
- **Cloudflare** — *Rules of Durable Objects*. One DO per coordination unit; no global singleton. COI: vendor.
- **matklad** — *ARCHITECTURE.md* (2021). Codemap + invariants, short.

## Agent systems
- **Anthropic (Schluntz & Zhang)** — *Building effective agents* (2024). Workflow patterns before agents; ACI. COI: model vendor.
- **Dex Horthy** — *12-Factor Agents* (2025). Own prompts, context, control flow; stateless reducer; small agents. COI: HumanLayer.
- **MCP maintainers** — architecture overview, spec 2026-07-28. Host/client/server; stateless JSON-RPC data layer; stdio/Streamable HTTP.

## Research and critics
- **DORA** — loosely coupled teams capability. Independent test/deploy predicts delivery; style doesn't. COI: Google Cloud.
- **Taibi & Lenarduzzi** — *On the Definition of Microservice Bad Smells* (IEEE Software 2018); migration study (2017). 11 smells from 72 interviews.
- **Li, Liang, Soliman, Avgeriou** — architecture erosion mapping study (JSEP 2022). Technical + non-technical causes, knowledge vaporisation.
- **Buchgeher et al.** — ADRs on GitHub (IEEE Access 2023). Low, shallow adoption.
- **Zhou, Li, Liang et al.** — LLM design rationale (TOSEM 2025). High recall, low precision, one-sided pros.
- **Segment (Noonan 2018)**, **Prime Video (Kolny 2023)** — reversal case studies.
- **Joel Spolsky** — architecture astronauts (2001). **DHH** — majestic monolith (2016, COI Basecamp). **Kelsey Hightower** — "monoliths are the future" (2020). **Three Dots Labs** — when clean architecture is over-engineering.
