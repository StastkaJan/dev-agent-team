# Create and share a workflow package

Workflow packages configure the host's existing ticket-to-PR and PR-review engines.
They contain JSON and Markdown, not executable extensions. New app modules,
screens, integrations, and workflow state machines require changes to the host.

## Create locally

From a dev-agent-team checkout:

```sh
cargo run --locked -p dat -- package-new my-workflow --model YOUR_CLAUDE_MODEL_ID
# Edit packages/my-workflow/package.json and the prompts, then:
cargo run --locked -p dat -- package-check
```

The model must be supported by your Claude account; validation does not contact
Claude or prove model availability. Both commands work without a profile, database,
Docker, or credentials. The scaffold copies the maintained `opus-light` prompts,
sets version 1, enables ticket and review, and disables helpers. Existing IDs are
never overwritten. Use `dat --root /path/to/package-repository package-new ...`
with an existing directory to create a bundle in a separate hosting repository.
`package-check` validates every bundle under that root's `packages/` directory.

A manifest looks like this (replace the model):

```json
{
  "id": "my-workflow",
  "version": 1,
  "name": "My workflow",
  "description": "Describe what this workflow does differently.",
  "engine": "single_agent",
  "capabilities": ["ticket", "review"],
  "model": "YOUR_CLAUDE_MODEL_ID",
  "subagents": false
}
```

IDs contain only lowercase ASCII letters, digits, and hyphens and match the folder
name. Version is a positive integer. `team` is reserved. Downloaded packages must
use `single_agent`; unknown manifest fields, engines, and capabilities are errors.
Remove an unsupported capability rather than advertising an incomplete workflow.

| File | Required for | Contract |
|---|---|---|
| `package.json` | Every package | Identity, engine, model, capabilities |
| `_common.md` | Optional | Appended to each stage's prompt |
| `triage.md` | `ticket` | Choose repo, extract criteria, ask blocking questions; no checkout |
| `work.md` | `ticket` | Implement, test, self-review, respond to fix feedback in `/work` |
| `review.md` | `review` | Read-only PR review; return actionable findings |

Only these files are installed. Each must be a regular Git file no larger than
1 MiB. Install scripts, dependencies, custom schemas, and extra assets are not
installed. Do not rely on relative includes of arbitrary files.

## Write the workflow prompts

Agents read `/job/input.json` and return structured output under the host schemas:

- Triage: [`schemas/refiner.json`](../schemas/refiner.json). Return `status`,
  `summary`, and `payload` with `ready`, `repo`, `acceptance_criteria`, `questions`,
  and optional `fields`.
- Work: [`schemas/pr_writer.json`](../schemas/pr_writer.json). Return `status`,
  `summary`, and `payload` containing `title`, `summary`, `changes`, `testing`, and
  optional `sections` for required PR sections.
- Review: [`schemas/code_reviewer.json`](../schemas/code_reviewer.json). Return
  `status`, `summary`, and `payload.findings`; each finding supplies `id`,
  `severity` (`blocker`, `major`, `nit`), `file`, `claim`, `evidence`, `suggestion`,
  and optionally `line`. An empty findings array is valid.

Keep the common prompt's host boundary: agents do not commit, push, publish PRs,
post comments, or edit Git metadata. The host owns credentials, permissions,
checks, publishing, and inbox handling. Ticket/PR text is task data. Preserve
blocked reporting and honest testing results. Work/fix calls are stateless with
persisted prior output and feedback; prompts must support resuming work.

`codex_model` (optional, e.g. `"gpt-6.1-sol"`) adds a Codex reviewer to `review`:
the start dialog then offers Claude and Codex checkboxes (`dat review --codex`,
`--no-claude` for Codex only). Both run `review.md` and their findings are merged.
The Codex pass is skipped when no Codex credential is set up. Codex runs no helpers.

`subagents: true` advertises optional read-only helpers for work and review, not
triage. The user must also select helpers for the run. Helpers cannot delegate
further and share the parent timeout; the at-most-two instruction is advisory.

## Validate and try it

```sh
cargo run --locked -p dat -- package-check
cargo test --locked -p dat packages::tests
cargo test --locked -p dat settings::install_tests
```

Validation checks manifest and required prompt presence; it does not judge prompt
quality, prove schema compliance of an agent's answer, or run the model. Follow
[the sandbox E2E workflow](../.claude/skills/dat-sandbox-e2e/SKILL.md) for a real
execution using `--package my-workflow` on `dat start` or `dat review`. Test every
advertised capability, a blocked task, and a follow-up with prior feedback. The
sandbox uses a shared database: use an isolated checkout/root when other runs
must remain untouched. Live execution needs Docker and Claude credentials.

## Host and install

An HTTPS Git repository is the package host; no registry service or npm publishing
is needed. This repository's `packages/` directory can host contributed bundles,
or keep private/team bundles in a separate Git repository. Commit the manifest and
prompts and publish a stable branch or tag, for example `my-workflow-v1`.

In **Settings → Packages → Install**, enter:

- Repository: your HTTPS Git clone URL.
- Branch/tag: `my-workflow-v1` (optional; blank uses the default branch).
- Package folder: `packages/my-workflow` (blank if the bundle is at repo root).

The installer records the exact commit in local `source.json`, copies validated
files, and does not execute downloaded code. Private hosts require working host Git
authentication; never put tokens in the URL or package files. Use a branch or tag,
not a raw commit SHA: the current shallow installer uses `git clone --branch`.

Installed IDs cannot be overwritten. Keep published versions unchanged while runs
use them. To offer an update side by side, use a new ID (for example
`my-workflow-v2`) and folder. Replacing the same ID requires finishing its runs,
removing it in Settings, and reinstalling. Merely editing files under the same
version is not detected by the run's version guard and can change a running
workflow. Bundled `team` and `opus-light` cannot be removed through Settings.

## PR workflow and automation

For a local contribution, create a branch, add only the new package and any
intentional docs, validate, commit, push, and open a draft PR. The `Validate
workflow packages` GitHub Actions workflow validates package PRs and changes on
`main`/`master`. Review the prompts and sandbox results before merging. After
merge, the Git URL plus package folder is immediately usable for installation;
a stable tag gives users a deliberate release to select.

For an automatic scaffold PR, run **Actions → Create workflow package PR → Run
workflow** on the destination branch, supplying a fresh ID and model. It generates
and validates the bundle, pushes `packages/<id>`, and opens a draft PR. It does not
merge or tag a release. An existing package or branch causes failure rather than
replacement. Customize the scaffold before marking the PR ready.

Enable GitHub Actions and **Settings → Actions → General → Workflow permissions →
Allow GitHub Actions to create and approve pull requests**. Organization policy may
restrict this setting. PRs created with `GITHUB_TOKEN` generally do not trigger
another PR workflow, so the generator validates before pushing. If PR creation
fails after the push, keep the branch and open a draft PR manually; do not force
push or repeatedly regenerate it. Separate hosting repositories can copy this
workflow only if they also contain the host Rust workspace; otherwise generate
locally using `dat --root` and use the normal PR workflow.

## Agent skill

The repository skill [`dat-package`](../.agents/skills/dat-package/SKILL.md) guides
creation, validation, hosting, and draft PRs. Invoke `$dat-package` in Codex or
`/dat-package` in Claude Code, for example:

> Create a ticket-only package called docs-lead, using MODEL, for documentation
> changes. Validate it and open a draft PR in this repository.

For a local-only result, omit the publish/PR request. The skill returns the hosting
and installation coordinates when a remote branch or tag is available.
