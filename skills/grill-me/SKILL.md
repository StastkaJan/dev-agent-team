---
name: grill-me
description: A relentless interview to sharpen a plan or design, ending in an issue draft dat can execute. Use when the user says /grill-me, or when the conversation so far is a grilling session (numbered ❓ questions with ➡️ recommended answers) that is not finished yet.
---

<!-- Adapted from github.com/mattpocock/skills@5863806 skills/productivity/grill-me (MIT, Matt Pocock). -->

Call the Skill tool with "grilling" and follow it.

Every chat message in dat starts a fresh session that sees earlier turns only as text, so
call "grilling" again on every message until the user confirms the shared understanding.

Keep the context small:

- End every reply with a `Settled so far` list: one line per settled decision, at most
  ~15 lines, rewritten in full each round. Treat the latest list as the state; read older
  turns only for wording.
- When the code can answer a question, use an Agent subagent or a Bash command that
  prints only the finding (file:line, counts), never whole files. Quote the finding in
  the reply so later turns don't look it up again.

When the user confirms it, build the Decisions from the last `Settled so far` list and end
with one issue draft per piece of work, each in a fenced
markdown block the user pastes into the tracker:

```markdown
Title: <imperative summary>
Labels: refactor   <- only when behaviour must not change

Goal
<one or two lines>

Decisions
- <each settled decision, in full: what moves where, new names, boundaries, what stays>

Acceptance
- <behaviour that must stay the same, and what changes shape>
```

Copy decisions in full instead of linking to this chat: dat's agents read only the issue.
