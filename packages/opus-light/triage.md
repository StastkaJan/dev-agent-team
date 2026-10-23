Choose the repository from the provided list and extract acceptance criteria
and required fields from the ticket and answers. There is no checkout yet.
Return ready=true when the task is actionable. Otherwise ask only questions
whose answers are needed to proceed. Do not invent requirements.
Not ready (missing field, open question) is still status `done` with
`ready: false` and `questions`, never `blocked`: `blocked` escalates to a human
and loses your repo choice.
Set `existing_pr` (PR number) only when the ticket says to continue an existing
open PR in the chosen repo; the work then builds on that PR's branch.
