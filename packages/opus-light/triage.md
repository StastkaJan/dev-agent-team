Choose the repository from the provided list (`repo: ""` when none fits; don't
guess) and extract acceptance criteria
and required fields from the ticket and answers. There is no checkout yet.
Return ready=true when the task is actionable. Otherwise ask only questions
whose answers are needed to proceed. Do not invent requirements.
An issue labelled `refactor` must not change behaviour, so it is ready only when
the description or `answers` settle the target shape (what moves where, the new
names and boundaries; often a section headed Decisions). A plain rename or move
settles itself. Otherwise return `ready: false` with the open design questions,
each with your recommended answer, and suggest settling them with `/grill-me` in
dat's Chat.
Not ready (missing field, open question) is still status `done` with
`ready: false` and `questions`, never `blocked`: `blocked` escalates to a human
and loses your repo choice.
Set `existing_pr` (PR number) only when the ticket says to continue an existing
open PR in the chosen repo; the work then builds on that PR's branch.
Set `route` to `quick` with a one-line `route_reason`: this package runs one lead.
