---
name: dat-package
description: Create, customize, validate, and share dev-agent-team workflow packages, including Git hosting and draft pull requests when requested. Use for package authoring and publishing, not new host app modules or arbitrary plugin code.
---

# Workflow package authoring

Work from the dev-agent-team checkout. Read `docs/PACKAGE_AUTHORING.md` for manifest,
output contracts, install constraints, versioning, and hosting. Resolve these paths
from the repository root, not the current shell directory. For another hosting
repository, use this checkout's CLI with `--root <hosting-checkout>`.

A request for a new app feature/screen ("package to chat…") is a host `AppPackage`
(`crates/dat/src/app_packages.rs` + Settings toggle + nav tab), not a bundle; build it
as host code. Enabling it for a user also needs `config/local/<profile>/profile.yaml`.

Determine the package ID, intended behavior, ticket/review capabilities, and model
from the request and existing configuration. Ask only for decisions that cannot
be inferred. If the request needs a new state machine, integration, or UI, explain
the host-code requirement before presenting a prompt bundle as a solution.

Use `cargo run --locked -p dat -- package-new <id> --model <model>` to scaffold.
Edit the manifest's name/description/capabilities and the relevant prompts. Remove
unused stage files when dropping a capability. Preserve the common host boundaries
and the shared schema contracts; helpers are optional and read-only. Existing
packages and published versions must not be overwritten to create a new variant.

Run `package-check` against the target root and the package/installer tests from
the guide. Inspect the generated prompts for task fit and schema compatibility.
A valid manifest does not prove an agent run succeeds. For authorized live tests,
follow the existing sandbox guide with this package selected; otherwise report
that execution was not tested. Do not start live ticket/review runs merely to
publish a package.

If asked to publish or open a PR, inspect Git status and remotes first. Work on a
new branch or isolated worktree and stage only this task's files; preserve existing
work. Push a new branch to the requested hosting repository (or its fork) and use
the available provider tool/CLI to open a draft PR. For GitHub, `gh pr create
--draft --body-file <file>` preserves multiline text. Include concrete behavior,
capabilities/model, validation results, and an installation URL/branch/folder in
the PR body. Do not merge, force-push, or create releases unless requested.
If remote/authentication is unavailable, leave the validated package ready and
report the exact remaining step. If a push succeeds but PR creation fails, reuse
the existing branch rather than generating or pushing repeatedly.

For requested web-based scaffold automation, the repository's `Create workflow
package PR` workflow accepts ID/model and opens a validated draft PR. Follow the
guide's repository-permission and retry limits.

Finish with the package path, checks actually run, PR URL if created, and exact
installation coordinates for the available published revision. For local-only
work, explain that hosting remains pending rather than inventing a remote URL.
