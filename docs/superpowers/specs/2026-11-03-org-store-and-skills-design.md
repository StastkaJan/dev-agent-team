# Org store: workflow packages and skills, shared inside an organisation

Status: draft for review, 2026-11-03. This is spec B of issue #26. Spec A, the worker
relay, is separate. The two share one hosted org service, `dat-org`, whose contract (token
record and format, kinds and scopes, client storage, CLI, relay admission) **spec A §7.5 owns**;
this spec adds only the store on top of it (§5). They also share the worker protocol registry in
spec A §10.4. Reviewed against `main` af3c47e. Binding input: the grilling decisions D1, D3,
D9–D16 and D17–D23 (`/tmp/grill26/decisions.md`). §16 maps the design-review findings on
sharing and skills to the sections that address them.

## 1. Goal

People in a small company share two kinds of agent content with each other through dat:

- **Workflow packages:** today's data-only bundles that configure the ticket and review engines.
- **Skills:** Claude and Codex agent skills, meaning `SKILL.md` folders that may carry
  `scripts/` and assets. They work in dat's Chat tab and in Flow run agents, both locally and
  on workers.

Content is published to a private **org store**, hosted by us. It can also still be installed
straight from Git. Every install and every update shows exactly what will run, and needs the
user's approval. A run keeps the exact content it started with. Shared content can never widen
what an agent may do: tools, egress, MCP servers, credentials and mounts stay host-fixed. It can
use everything a role already has, and for Codex roles that includes running skill scripts
(D19, §10.8).

**Not in scope (v1):**
- **Public or cross-org sharing:** no public catalog, ratings, comments, search across orgs,
  paid items, or moderation beyond each org's own admins.
- **Accounts:** no email accounts, sign-up, passwords or SSO. Access is by org token (D3, D10).
- **Installing into the user's own agents:** nothing goes into `~/.claude`, `~/.codex` or a
  developer's normal agent sessions (D13).
- **New engines:** no new workflow engines, app modules, hooks, MCP server definitions, plugins
  or extra tools delivered as content.
- **Dependency resolution:** no version ranges. A package pins its skills by digest.
- **Publisher signatures:** deferred. The operator is trusted for content and attribution
  integrity, bounded by the user's review of every new digest (§11.4).
- **The `team` engine's own prompts** (`prompts/<role>.md`): these are host code, versioned with
  dat and not pinned per run (§9.4).
- **Skills in agent terminals and the box shell:** out of scope here.

## 2. Decisions

| Topic | Decision |
|---|---|
| Where content lives | A hosted, per-org private store run by us (D9, D10). Git install keeps working as the "include" path (§6). |
| Identity | Member tokens of the one org service (spec A §7.5): one org, one handle, scopes `store`, optionally plus `admin` (an org admin works from their laptop, D10). Never `relay`. No emails (D3, D10, D17). |
| Who publishes | Any member token, under its own handle only (D11). Handles, recovery and revocation are spec A §7.5's; a recovered handle is shown on its later releases (§8.4, §11.5). |
| Trust label | `verified` is set by an org admin **per release digest**, never per item, so an update starts unverified. |
| Release identity | An immutable release, identified by a `dat-tree-v1` SHA-256 of its exact files (§7.2). A version label is never reused, even after a purge (§5.3). |
| Namespacing | `<publisher>/<name>` for the store (one name space per publisher across both kinds) and `git:<host>/<repo path>[//<subdir>]` for Git. Built-ins keep bare IDs (§7.1). |
| Updates | Never automatic, and checked only on demand. Check, then diff, then explicit approval. Rollback to any kept digest is offline (§8). |
| Run pinning | `Selection` records a content digest. A run loads exactly that content until it ends, which replaces the integer `version` guard (§9). |
| Skills in Claude | Per-skill read-only bind mounts at `/skills/<name>`, linked into `$HOME/.claude/skills` by the container's start script, plus `Skill` in `--tools` and in `dat-lead`'s tools. No plugins (§10.2). |
| Skills in Codex | The same `/skills/<name>` mounts linked into `$CODEX_HOME/skills`, with `skill_mcp_dependency_install` disabled. Mounted for every Codex role, reviewers included, and labelled executable (D19, §10.3). |
| Activation | A package declares skills, the user enables them, and the run pins them. Chat enables any installed skill per thread (D15). |
| Mid-run enable in Chat | Takes effect from the next message, as amended D15 decides: Chat already starts one container per message, so v1 needs no spike. Spike S4 applies only to a future persistent Chat session (§10.7). |
| Scripts | Run only inside the job or Chat container, with the role's own tools and egress (D14). Codex roles can always run them, since the runner bypasses Codex's sandbox (D19). Only Claude roles without Bash get them as instructions only, subject to spike S2 (§10.8). |
| Workers | Skills travel as content-addressed blobs over the worker RPC, protocol 5 (spec A §10.4), in plan B2b. Until then a run with skills is refused wherever a worker is chosen for it: at enqueue for an explicit worker, at placement, on a move to a worker, and before each job (§10.5). Prompts already travel as text (§10.5). |
| Operator visibility | Plaintext content and publish/download metadata are visible to us. Runs, repos and credentials are not (§5.5). |

## 3. Glossary

- **Workflow package:** a `package.json` manifest plus up to four Markdown prompt files
  (`_common.md`, `triage.md`, `work.md`, `review.md`). It configures the existing `single_agent`
  engine (`packages.rs:15-31`, `packages.rs:150-176`). It contains no code. It may now also
  declare skills (§7.3).
- **Skill:** a folder whose root holds `SKILL.md`, with YAML front matter (`name`, `description`)
  followed by instructions. It may also hold `scripts/`, `references/` and `assets/`. This
  follows the Agent Skills format that Claude Code and Codex load. An agent reads `SKILL.md` when
  the task matches its description. A skill is instructions plus optional files the agent may
  run; it is not a dat extension.
- **Item:** a named, publishable thing of one kind (`package` or `skill`), owned by one
  publisher, for example `alice/pdf-forms`.
- **Release:** one immutable version of an item: a file tree with a digest, a version number,
  metadata and a publisher. Releases are never edited. They can be **yanked**, which hides them
  from search and "latest", and an admin can **purge** a yanked release to free storage (§5.6).
- **Version:** an integer label per item. A package's comes from its manifest; a skill's is
  assigned by the store at publish (§5.3). A label is never reused, even after a purge. The
  digest, not the version, is the identity.
- **Digest:** `sha256:<64 hex>` over the canonical file listing of a release (§7.2). The digest is
  the identity; the version number is a label.
- **Org:** a tenant of the hosted service. It has a private store, a set of tokens, admins and
  quotas. Its content is visible only to its members' tokens.
- **Publisher:** the handle bound to an org token, for example `alice`. Handles are unique within
  an org. A publisher can publish only under their own handle.
- **Admin:** a member token that also has the `admin` scope; admins act from their laptops.
  Admins issue, recover and revoke tokens, mark releases verified, yank any release and read the
  audit log. A plain revoke never removes the last admin token, but a compromised revoke may
  leave an org with none until the operator resets it (spec A §7.5).
- **Verified:** an admin's statement that they read **this exact release** (item and digest) and
  accept it for the org. It is not a safety proof, and the store asserts it, so it is only as
  trustworthy as the operator (§11.4).
- **Install:** copying a release into the local content store, after the user has reviewed it,
  and making it the **current** release of its ID.
- **Enable (skill):** allowing an installed skill to be mounted into specific agents: a package's
  run agents, or a Chat thread.

## 4. Baseline (af3c47e)

| Area | Today | Gap this spec closes |
|---|---|---|
| Package manifest | `#[serde(deny_unknown_fields)]`, integer `version`, flat `id` (`packages.rs:15-31`, `:47-50`). | No license, compatibility, publisher, skills or namespace. Older dat rejects any new field. |
| Install | Only from Git: `git clone --depth 1 --branch <rev>` (`settings.rs:819-858`). Copies the four allowed files and records `source.json` with the commit it got (`settings.rs:860-940`). | Can't pin a commit or SHA. A moved tag silently installs different content. No digest. An ID can't be updated in place. |
| Run guard | `Selection { id, version }`; `Selection::package` checks only the integer version (`packages.rs:140-147`). | Edited files under the same version change a running workflow (PACKAGE_AUTHORING "Host and install"). |
| Prompt loading | `Package::agent` points to `packages/<id>/<stage>.md`; `runner::load_prompt` reads it and appends `_common.md` (`runner.rs:245-260`). Worker jobs receive the prompt as text in `JobSpec.prompt` (`executor.rs:36-63`, `flow.rs:850`). | Prompts already reach workers. Skills, being files, don't. |
| Agent CLI | Claude: `--tools <list>`, `--setting-sources user`, `--permission-mode bypassPermissions`, `--no-session-persistence` (`runner.rs:196-205`). With helpers (`subagents`), the main agent is the custom `dat-lead`, which "only gets the tools listed here": the role's tools plus `Agent(dat-helper)` and `StructuredOutput` (`runner.rs:216-229`). Codex: `exec --ephemeral --dangerously-bypass-approvals-and-sandbox`, with no tool list at all (`runner.rs:183-191`), so every Codex role can run commands in its container. The container runs as `--user uid:gid` with `HOME=/tmp` on a tmpfs, a read-only root and egress through dat-proxy (`runner.rs:107-129`). The image installs both CLIs unpinned (`images/agent-base/Dockerfile:4`). | No `Skill` tool and no skill directory, so no dat agent can use a skill today. |
| Downloaded packages' power | Fixed roles, tools, schemas, egress `[api.anthropic.com]` and `mcp: []` (`packages.rs:150-176`). | Must stay fixed. Skills must not change any of it. |
| Chat | One throwaway container per message, with the whole transcript re-sent (`chat.rs:303-395`). Container Chat always mounts dat's config at `/config` (`chat.rs:315`, `:225-227`), so its Claude tools are always `Read,Grep,Glob,Bash,Agent` (`chat.rs:249`); the `""` mode needs no repos, refs **and** config, which doesn't happen there. Codex Chat has no tool list (`chat.rs:231-234`). Chat may use the user's MCP servers (`chat.rs:236-262`) and proposes settings changes as `dat-config:` blocks that the user applies with one click (`chat.rs:286-292`). Threads live in the app's `localStorage` (`app/src/Chat.tsx:15-22`). | No skills. |
| App | Settings → Packages: a list and "Install from Git" (`app/src/Settings.tsx:179-204`). | No review step, diff, update, rollback, store or skills. |

## 5. The store on the org service

The store is part of the one org service, `dat-org` (`crates/org`), whose contract spec A §7.5
defines: orgs, the token record and format, member and machine tokens, scopes, handles, expiry,
revocation, the break-glass reset, client storage (`data/org/`), the `dat org` CLI and the audit
log. Nothing here redefines those. This section adds what only the store needs: what the scopes
mean for content, the store endpoints, publication records, blobs and store quotas. The service
keeps blobs in a content-addressed directory beside its SQLite database.

### 5.1 Tenancy
- **Isolation:** every row and blob belongs to exactly one org. Every query is scoped by the
  token's org. Blobs are content-addressed **per org** (`blobs/<org>/<digest>`), so one org can't
  probe for another org's content by digest.
- **One org per dat install in v1** (spec A §7.5): IDs (§7.1) are unique only within an org.
  So the install's org binding outlives its credential: `dat org logout` removes the token but
  keeps `org.json`, and logging into another org is refused until no installed item and no
  resumable run comes from the old org's store (`dat org logout --forget`, spec A §7.5).
  Every store install, update check and pinned-skill resolution also checks that the item's
  recorded `source.store.org_id` (§7.7) equals the linked org, and refuses otherwise, so an
  old item is never looked up in a different org.

### 5.2 Scopes, as the store sees them
- **`store`** (every member token): read and install everything in the org, publish under the
  token's own handle, yank its own releases.
- **`admin`** (member tokens that also have it): verify and unverify releases, yank and purge any
  release, recover a handle (spec A §7.5), read the audit log. The access log (§5.4) has no API
  in v1; it is the operator's, for quotas and abuse.
- **Machine tokens** (`relay` only, workers) get `forbidden` on every store endpoint. Laptops
  never hold `relay` (D17).
- **Revocation** (spec A §7.5) takes effect on the next store call: the store checks the token
  table on every request, with no cache. What a revoked token published stays, and admins can
  yank it. The store-specific part of a compromised revoke: the verified marks set by any token
  of that handle are cleared, and the audit event lists them for re-verification.

### 5.3 Store API (v1, JSON over HTTPS, `Authorization: Bearer <token>`)
The token, `whoami`, usage and audit endpoints are spec A §7.5's. The store adds:

| Method and path | Scope | What |
|---|---|---|
| `GET /v1/items?kind=&q=` | store | list items with their latest non-yanked release and its verified flag |
| `GET /v1/items/{publisher}/{name}` | store | the item's kind and all its releases: version, digest, published_by, published_at, verified_by and verified_at, yanked |
| `GET /v1/items/{publisher}/{name}/releases/{digest}` | store | release record: metadata (§7.3, §7.4) and file list with sizes, modes and per-file SHA-256 |
| `GET /v1/items/{publisher}/{name}/releases/{digest}/archive` | store | the release tarball (§7.2); for a yanked release only when the digest is named explicitly (§8.2) |
| `POST /v1/items/{publisher}/{name}/releases?kind=` | store | publish a tarball; `publisher` must equal the token's handle |
| `POST …/releases/{digest}/yank {reason}` | publisher or admin | hide the release from search, "latest" and new installs by version |
| `POST …/releases/{digest}/purge` | admin | delete a yanked release's metadata, file list and, if no other release uses it, its blob; a tombstone keeps its version and digest (§5.6) |
| `PUT …/releases/{digest}/verified` / `DELETE` | admin | set or clear verified on this release |

**Publishing**, in this order:
1. The server re-runs the client's validation (§7.5) with the shared `crates/content` library and
   computes the digest itself.
2. **Idempotency first:** if this item already has a release with that digest, it returns that
   release (a retried publish succeeds) when the release isn't purged. A purged tombstone with
   that digest answers `purged` here instead, so a retry never reports success for content that
   is gone. Both branches come before version allocation.
3. **Name ownership:** an item name belongs to its publisher across both kinds, so
   `alice/changelog` is either a package or a skill, never both. Another publisher's
   `bob/changelog` is a different item.
4. **Version:** the item keeps a `high_water`, the highest version it has ever had, purged
   releases included, so a label is never reused.
   - a package's `version` comes from its manifest and must be greater than `high_water`;
   - a skill's version is assigned: `high_water` plus one, starting at 1. The skill format has
     no version field (§7.4), so `dat store publish` needs none;
   - a purged digest never reaches this step (step 2 refuses it), so an old retry can't bring
     it back under a new label.
5. **Quota:** the archive must fit (§5.6).

Errors are `{error: {code, message}}`, with stable codes (`quota`, `name_taken`, `invalid`,
`forbidden`, `not_found`, `version`, `purged`).

### 5.4 What the store keeps
- **items:** org, publisher, name, kind, created_at, `high_water`. Unique on
  `(org, publisher, name)`.
- **releases** (publication records): org, item, version, digest, metadata JSON, file list,
  size, published_by (token id), published_at, verified_by (token id), verified_at, yanked_at,
  yank_reason, purged_at, and `publisher_recovered` (the latest handle recovery before
  publication, spec A §7.5, or none). Unique on `(item, version)` and `(item, digest)`. A purge
  empties the metadata and file list and sets `purged_at`; the row stays as a tombstone. Verified belongs to the
  release, so the same bytes published as `alice/x` and `bob/y` are two releases with separate
  verified marks and separate attribution.
- **blobs:** the tarball per `(org, digest)`, shared by every release with those bytes.
- **access log:** token id, digest, IP and time of each archive download and API call. Kept for
  30 days, for quotas and abuse handling.
- The audit log (publish, yank, purge, verify) is spec A §7.5's.

### 5.5 What we, as operator, can see
- **What we can see:**
  - org names and handles, but no emails or real names unless an admin chose them as handles;
  - **all published content, in plaintext**;
  - who published, verified, yanked and downloaded what, and when, with IPs (30 days).
- **What we can't see:**
  - runs, repositories, tickets, transcripts or credentials;
  - which runs or Chat threads used which skill: the client never reports it;
  - anything about workers or relay traffic beyond what spec A states.
- **Why the content isn't end-to-end encrypted:**
  - server-side validation and quota enforcement need the content;
  - the target is small companies that already trust a Git host with the same prompts.

  Plaintext operator access is a stated property, and the app's org settings page says so.
- **Integrity:** the operator, or someone who breaches the service, can serve altered content
  for any install, and can offer altered updates under fresh digests with fabricated publisher
  and verified attribution. What protects the user is that every new digest is shown in full
  (first install) or as a diff (updates) and needs their approval (§8), and that installed
  digests never change. Publisher signatures, which would remove operator trust from
  attribution, are deferred (§17 Q1).

### 5.6 Quotas and reclaiming storage (per org; defaults, adjustable by the operator)
- **Storage:** 1 GiB of blobs.
- **Release size:** 4 MiB for packages, 20 MiB for skills (§7.5).
- **Publishing:** 200 releases a day per org and 50 per token.
- **API calls:** 10 000 a day per token.

Over a quota, the server returns `429 {code: "quota"}` and names the limit. The client shows it
as is.

**Reclaiming storage.** Releases are kept until an admin removes them:
- an admin yanks, then purges, a release. Purging empties the release record down to a
  tombstone (version, digest, `purged_at`) and, once no other release in the org uses the
  digest, deletes its blob, which frees quota. The tombstone keeps `item@<version>` from ever
  naming other content (§5.3); `dat store install` of it says "purged";
- installed copies keep working, since clients run from their own `data/content` (§7.7). After
  a purge, `dat store install <id>@<digest>` can't repair a corrupted local copy, and a package
  that pins a purged skill can't be installed anew; the purge dialog lists the org's releases
  that pin it;
- a leaked publishing token that fills the quota is revoked, and an admin purges what it
  published (the audit log lists it). The operator can raise the quota meanwhile.

## 6. The Git include path

Git stays a first-class source (D9). It needs no org and no token, and it serves people outside
any org. What changes from today:

- **Pinning by commit:** an install takes `url`, `ref` (branch, tag **or full commit SHA**) and
  `subdir`.
  - A SHA is fetched with `git init` plus `git fetch --depth 1 origin <sha>`, which GitHub and
    GitLab serve for reachable commits.
  - If the host refuses that, dat falls back to a shallow clone of the default branch, deepened
    until the SHA is found (with a limit). Spike S6 covers this.
  - Refs are resolved to a commit before the files are read. The commit and the tree digest are
    both recorded.
- **Verifying a pin:** `--expect sha256:<digest>` makes the install fail on any mismatch. This
  also catches a moved tag.
- **Two kinds:** a folder with `package.json` is a workflow package, and a folder with
  `SKILL.md` is a skill. Anything else is an error.
- **One installer for both sources:** the same review screen (§11.5), content store, update,
  diff and rollback as store items. An "update check" for Git re-resolves the ref, either with
  `git ls-remote` or by re-fetching the pinned branch. A release pinned to a SHA never has updates.
- **Namespace:** `git:<host>/<repo path>[//<subdir>]`, derived from the URL (§7.1). The user
  can't choose it. Any URL today's installer accepts (HTTPS, no credentials, query or fragment,
  `settings.rs:486-495`, `:821`) still installs; there is no new repository-path rule.
- **Existing installs:** bundles installed from Git before this change
  (`packages/<id>/source.json`, which records `{url, subdir, commit}`, `settings.rs:933-937`)
  are imported into the content store once, at first start:
  - under their old **bare ID** (the one exception in §7.1), with `source: {git: {url, ref:
    null, subdir}}` and a release record holding the recorded commit (§7.7);
  - `ref: null` means "pinned to that commit": the item never has updates until it is
    reinstalled from Git with a ref, which gives it a `git:` ID;
  - the importer then moves `packages/<id>` to `data/legacy-packages/<id>`, so it never shows up
    again as an author-local bundle with the same ID;
  - `dat package-new <id>` refuses a bare ID that `installed.json` holds, and the bundle scan
    skips (and reports) a hand-made `packages/<id>` with such an ID, so an author-local bundle
    never shadows an imported item.

## 7. Data model

### 7.1 Namespaced IDs
- **Store items:** `<publisher>/<name>`, for example `alice/pdf-forms`. Both segments use
  today's ID charset (`[a-z0-9-]`, `packages.rs:47-50`), up to 64 characters. The org is implied,
  since an install has one org (§5.1).
- **Git items:** `git:<host>/<repo path>[//<subdir>]`. The installer imposes no
  repository-path shape, as today. The ID is derived from the URL and `subdir`:
  1. **Normalise the URL:** drop the scheme and any user info, lowercase the host, keep
     `:port` when it isn't the scheme's default, and remove a trailing `/` and then a trailing
     `.git`. Path case is kept.
  2. **Escape the repository path** (everything after the host's `/`): write `%` as `%25`,
     then write every `/` that starts the path, directly follows another `/`, or ends the path,
     as `%2F`. The escaped path never starts with `/` or contains `//`.
  3. **Join:** `git:` + host + `/` + escaped path, then `//` + `subdir` when `subdir` isn't
     empty. A `subdir` is one or more `/`-separated segments, each an identifier
     (`settings.rs:821-825`), so it never contains `//` either.

  A reader splits an ID at its first `//` after the host. Examples:

  | URL | `subdir` | ID |
  |---|---|---|
  | `https://github.com/acme/skills` | `sql` | `git:github.com/acme/skills//sql` |
  | `https://GitLab.example:8443/team/sub/repo.git` | — | `git:gitlab.example:8443/team/sub/repo` |
  | `https://host/team/sub` | `repo` | `git:host/team/sub//repo` |
  | `https://host/team` | `tools` | `git:host/team//tools` |
  | `https://host/team//tools` | — | `git:host/team/%2Ftools` |
  | `https://host//team` | `tools` | `git:host/%2Fteam//tools` |
  | `https://host/team` | `a/b` | `git:host/team//a/b` |
  | `https://git/review-strict.git` | — | `git:git/review-strict` |

  - **The `git:` prefix is the source discriminator** for every Git install from this release
    on. Store IDs never contain `:`, so no Git URL, however short (the last row), can equal a
    store ID. Different repositories, or one repository with different `subdir`s, always get
    different IDs (rows 3 to 7).
  - **No name rule for Git items.** The ID comes from the URL, so it can't be forged, and the
    manifest `id` or `SKILL.md` `name` need not match any segment. A repository named
    `acme/PDF_Tools` with a skill at its root installs; its skill `name` (`[a-z0-9-]`) is just the
    mount name (§10.2).
- **Built-ins and author-local bundles:** keep bare IDs (`team`, `opus-light`, anything from
  `package-new`). `team` stays reserved.
- **Legacy Git installs** (imported once, §6) also keep their bare IDs, so the `Selection.id`s of
  existing runs still resolve. They are the one exception to the discriminator rule: their
  `installed.json` `source` says they come from Git (§7.7). A later Git install of the same URL
  gets its `git:` ID and is a separate item.
- **The manifest `id`** stays a bare name. For store items it must equal the `name` part of the
  qualified ID. The qualified ID comes from the source: the token's handle for the store, or the
  URL for Git. It is never self-declared, so a manifest can't claim to be someone else's.
- **Collisions:** two sources can't install the same qualified ID. Within the store, a name
  belongs to its publisher for both kinds (§5.3), and it never changes owner: there is no
  transfer in v1. Skill `name` values (front matter) may collide across publishers; a run or
  thread refuses to enable two skills with one `name`, because they'd mount to the same
  directory (§10.2).

### 7.2 Releases and digests
- **Canonical form, `dat-tree-v1`:**
  - list every regular file as `<mode> <sha256 hex> <size> <path>\n`, where `mode` is `755` if
    any execute bit is set on the file and `644` otherwise, and `path` is `/`-separated and
    relative;
  - sort the lines by path bytes;
  - the digest is SHA-256 over the concatenation.

  Directories are implied, and empty ones are dropped. Owner, timestamps and every other mode
  bit are ignored.
- **Archive:** a POSIX ustar tarball, gzip-compressed for transfer. It holds only regular files
  and directories: links, devices and absolute or `..` paths are rejected.
- **Untrusted extraction:** extraction always checks size limits (§7.5) **before** writing and
  recomputes the digest afterwards. A mismatch removes everything.
- **Every byte counts:** the digest covers every installed file, `package.json` included, so any
  change to behaviour is a new digest.
- **Display:** `v3 · sha256:4be4684c1a2f…`, the first 12 hex digits. Full digests appear in
  details and in the CLI.

### 7.3 Workflow package manifest v2
New optional fields, all `#[serde(default)]`:

```json
{
  "id": "review-strict",
  "version": 3,
  "name": "Strict review",
  "description": "…",
  "engine": "single_agent",
  "capabilities": ["review"],
  "model": "claude-…",
  "license": "MIT",
  "min_dat": "0.2.0",
  "skills": [
    { "id": "alice/owasp-checklist", "digest": "sha256:…", "stages": ["review"] }
  ]
}
```

- **`license`:** an SPDX expression, or `LicenseRef-Proprietary`. It's required to publish to the
  store and optional for Git installs, where it shows as "not declared".
- **`min_dat`:** the lowest dat version that understands this manifest (§7.6).
- **`skills`:** each entry pins one exact release, by store ID or Git coordinates **plus** a
  digest. `stages` is optional and defaults to all stages the package has. Installing a package
  requires its skills to be installed at those digests, and they are shown in the same review
  (§8.1).
  - A package that declares skills **does not enable them**: the user does (§10.6).
  - A store package declares only store skills (`{id, digest}`); a Git package declares only
    Git skills (`{git, commit, subdir, digest}`). Mixing sources is a follow-up: to use an
    open-source skill in a store package, publish it to the org's store.
  - At most 16 skills per package.
- **Files:** the installed file set stays the four Markdown files plus `package.json`. A
  `LICENSE` or `NOTICE` file next to them is now also kept, so licence notices travel with the
  content.

### 7.4 Skill format and metadata
- **Layout:** `SKILL.md` at the root, with optional `scripts/`, `references/` and `assets/`
  subtrees. Any other top-level file or folder is refused, except `LICENSE`, `NOTICE`,
  `README.md` and `agents/openai.yaml` (Codex UI metadata, see below). No path segment may start
  with `.`, so a skill can't carry `.claude/` or `.codex/` configuration.
- **Front matter allowlist.** dat's equivalent of `deny_unknown_fields` for skills. Any other key
  is refused, with "unsupported skill key `<k>`; dat skills cannot set it":

  | Key | Rule |
  |---|---|
  | `name` | required; `[a-z0-9-]{1,64}`; equal to the item name for store items, free for Git items (§7.1) |
  | (no version key) | a skill's version is assigned by the store at publish (§5.3); a Git skill's is its commit |
  | `description` | required; up to 1024 characters |
  | `license` | required to publish to the store (as in §7.3) |
  | `compatibility` | free text, shown to the user (for example "needs python3 stdlib") |
  | `metadata` | a string map; dat reads `metadata.dat-min` as the skill's `min_dat` |
  | `allowed-tools` | kept, shown, never relied on; spike S2 must show it can't add tools beyond `--tools`. If S2 shows it can, the key moves to the refused list below (§13) |
  | `disable-model-invocation`, `user-invocable` | kept |

- **Refused keys:** `hooks`, `model`, `context`, `agent` and any MCP- or plugin-related key. They
  would change hooks, the model (and so cost), subagent policy or tools. Whether the current
  Claude Code versions honour each key in `-p` mode is spike S2. The refusal stands either way.
- **One validator, every entry path.** These rules live in `crates/content` and run at every
  point content enters or is used: store publish (server and client), store and Git install,
  run and Chat selection (so content installed under an older rule set is re-checked, and a
  release that now fails is refused with "`<id>` fails this dat's skill rules: `<rule>`;
  remove or update it"), and the worker's `content_put` (§10.5). No path, Git included,
  accepts what publish refuses.
- **`agents/openai.yaml`:** allowed only without a `dependencies` key. Codex uses that key to
  install MCP servers (`skill_mcp_dependency_install`, enabled by default in codex-cli 0.163).
  dat also disables that feature on the command line (§10.3).
- **Shell preprocessing:** Claude Code skills can contain lines of the form ``!`cmd` ``, which
  the CLI runs while loading the skill. The checker records `shell_preprocess: true` for such
  skills, and dat doesn't mount them for Claude roles without `Bash` (§10.8). Whether the CLI
  gates these lines on the tool list is spike S2; dat doesn't rely on that. For Codex roles the
  flag changes nothing: they can run any script anyway (D19).
- **Derived metadata** (computed, stored in the release record, shown at install):
  - `has_scripts`: any file under `scripts/`, or any `755` file;
  - `binary_files`: files that aren't valid UTF-8;
  - `shell_preprocess`;
  - `size` and `file_count`.

### 7.5 Limits (enforced by the client and the server)

| | Workflow package | Skill |
|---|---|---|
| Files | the five or seven named files | up to 200 |
| Per file | 1 MiB (unchanged) | 5 MiB |
| Total | 4 MiB | 20 MiB |
| Binary files | none | only under `assets/` |
| Path | fixed names | up to 200 bytes, `[A-Za-z0-9._-]` segments, no leading `.`, and storable in a ustar header: the path splits at a `/` into a name of at most 100 bytes and a prefix of at most 155 |

### 7.6 Compatibility with `deny_unknown_fields`
- **Keep strictness:** strict parsing catches typos, and published manifests are long-lived.
- **Two-pass parse:**
  1. A lenient `struct Head { id, min_dat: Option<String> }` (without `deny_unknown_fields`)
     reads the manifest first. If `min_dat` is greater than this dat's version, the error is
     "`<id>` needs dat ≥ `<min_dat>` (this is `<ver>`); update dat".
  2. Only then does the strict parse run.
- **Every future field needs `min_dat`:** `package-check` and the store's validation know which
  dat version introduced each field. A manifest using a newer field must set `min_dat` to at
  least that version. So from this release on, an older dat says "update dat" instead of
  "unknown field".
- **dat versions from before this change** still say "unknown field `license`". That's accepted:
  those versions have no store client, and Git authors targeting them simply omit the new
  fields.
- **Skills:** `metadata.dat-min` plays the same role.
- **The store's API** filters out releases whose `min_dat` is above the client's version (sent in
  `User-Agent`) and marks them "needs dat ≥ X".

### 7.7 Local layout
- **`data/content/sha256-<hex>/`:** one immutable directory per installed release, of either
  kind.
  - Files are `0444` or `0555` and directories `0555`.
  - It's written to a temp dir, verified, then renamed into place.
  - It's never modified, and it's removed only by GC.
- **`data/installed.json`:** a single writer, under the settings lock. For each qualified ID it
  holds:
  - `kind`;
  - `source`: `{store: {org_id}}`, `{git: {url, ref, subdir}}`, `{builtin}` or `{local}`.
    `ref` is `null` for a legacy import (§6) and for a Git skill installed only through a Git
    package's pin (`{git, commit, subdir, digest}`, §7.3, §8.1 step 5): such an item has no
    updates of its own until it is installed with a ref;
  - `current` (digest), `history` (previous approved digests, newest first, up to 5),
    `approved_at`;
  - `releases`: a **release record** for every digest of this ID kept in `data/content`
    (current, history, and digests a package pins): `{version?, commit?, publisher?,
    published_at?, publisher_recovered?, verified?: {by, at}, yanked?: {by, reason},
    as_of}`. It is written from the store's release record, or the Git fetch's commit, when
    the digest is installed or approved, and lives outside the hashed tree. `verified` and
    `yanked` are the store's state as last read at `as_of`, refreshed by "Check for updates".
    A record is dropped when GC removes its digest. Rollback, history and the review screens
    read version, commit and attribution from here, offline;
  - for packages, `enabled_skills` (§10.6);
  - for skills, `pinned_by`: the installed packages (and which of their digests) whose
    manifests pin a digest of this skill. A skill can therefore be present at several digests
    at once: its own `current` for Chat and `team`, plus whatever each package pins.
- **A package's skills are always its manifest's digests,** never the skill's `current`.
  Updating a skill on its own never changes what a package runs; updating the package does.
- **Built-in and author-local bundles** stay under `packages/<id>` as editable source. Their
  digest is computed when a run selects them, and the bundle is then snapshotted into
  `data/content/`. Only that snapshot is pinned (§9).
- **`packages::load` and `list`** take a qualified ID and resolve it through `installed.json`.
  Package files are always read from `data/content/<digest>`, never from a mutable directory,
  except while `package-check` validates a local source tree.

## 8. Lifecycle: install, verify, update, diff, approve, rollback

### 8.1 Install
1. **Resolve:**
   - store: `GET /v1/items/...` picks the latest non-yanked release, or the requested
     `@<version>` or `@<digest>`;
   - Git: fetch per §6.
2. **Fetch** the archive into a temp dir, extract it with the §7.5 limits, recompute the digest
   and compare it with the expected one (the store's record, or `--expect`). Then validate the
   manifest or skill (§7.3, §7.4) locally: the client never trusts the server's validation.
3. **Resolve declared skills:** the package's declared skills are fetched the same way, at
   exactly their pinned digests.
4. **Review:** the app shows the review screen (§11.5) for the package **and each of its
   skills**. The CLI prints the same summary and pages through all file contents, and needs `y`.
   `--yes` is accepted only together with `--expect sha256:…`, meaning "I reviewed this digest
   elsewhere".
5. **Commit:** move the trees into `data/content/` and update `installed.json`, with a release
   record for each new digest (§7.7). The new skills are installed but **disabled** (§10.6):
   - a declared skill that wasn't installed yet gets its own entry, with `current` = the digest
     the package pins, so it also appears in the Chat menu and for `team`;
   - a declared skill that was already installed keeps its `current`; the package's digest is
     added to its `pinned_by`.

### 8.2 Verify
`dat store verify` (also run by `dat doctor`) re-hashes every `data/content/*` directory against
its name, and checks that every digest referenced by `installed.json` or by a non-`DONE` run
exists. A mismatch is reported with the ID and the runs it affects. Nothing is repaired silently:
the fix is `dat store install <id>@<digest>`, which re-downloads it. A package load (§9.2) also
verifies its own digest every time; that costs a few milliseconds for at most 4 MiB.

**Repairing a yanked release:** a yank hides a release from search, "latest" and install by
version, but any org member can still fetch it by its explicit digest, with a "yanked by
`<who>`: `<reason>`" warning in the review. The store doesn't track who installed what (no
install receipts), so this is the repair path. Only a purge (§5.6) makes a digest
unrecoverable from the store.

### 8.3 Update check
- **When:** on demand only, from Settings → Store → "Check for updates" or `dat store outdated`.
  A background check is a follow-up.
- **What's checked:** store items by their latest non-yanked release, Git items by re-resolving
  their ref. SHA-pinned Git items, legacy imports and Git skills pinned in by a package
  (`ref: null`, §6, §7.7) never have updates of their own.
- **What it does:** it only records "update available" with the new digest, and shows a badge.
  Nothing is downloaded or applied without approval.
- **Yanked releases:** if the current release was yanked, the item shows "yanked by `<who>`:
  `<reason>`" with Roll back and Update actions. It is not removed.

### 8.4 Diff and approve
- **Fetch first:** the new release is fetched and verified as in §8.1, steps 2–3.
- **The diff screen shows:**
  - a summary first: version and digest old→new, publisher, whether the new digest is verified,
    and "publisher recovered on `<date>` by `<admin>`" when the handle was recovered since the
    current release (spec A §7.5);
  - **manifest field changes in plain words**: model changed, capabilities added or removed,
    skills added, removed or re-pinned, license changed, `min_dat`;
  - new or changed scripts, binaries, and the `shell_preprocess` flag, highlighted;
  - then a unified diff of every text file, with added and removed files listed.
- **Approve:** this moves `current` to the new digest and pushes the old one onto `history`.
  Newly declared skills arrive disabled. A skill that was enabled and gets re-pinned stays
  enabled, because its diff was part of this approval.
- **Reject:** this keeps `current` and hides that digest until a newer one appears.
- **Never auto-applied:** there's no auto-update and no "approve all" (D12).

### 8.5 Rollback
`dat store rollback <id> [<digest>]`, or the app's history list, makes any digest still in
`history` (and in the content store) current again. It needs no network: version, commit and
attribution come from the local release record (§7.7). Runs aren't affected (§9).

### 8.6 Remove and GC
- **Remove:** this deletes the ID from `installed.json`. It's refused while a run that can
  still resume (below) names the ID in `Selection.id` **or** `Selection.skills`, and, for a
  skill, while an installed package pins it (`pinned_by`). Today's "Remove invalid package"
  stays.
- **GC is reachability,** at `dat serve` start and from `dat store gc`, under the settings lock.
  The roots are:
  - every installed item's `current` and `history` digests;
  - for every package digest reached so far, the skill digests its manifest pins (closed over
    the package's whole history, so a rollback finds its skills);
  - every run that can still resume: not `DONE`, and also `DONE` issue runs whose context is
    kept, since requested changes resume a `DONE` run into `Planning` (`flow.rs:1236-1240`).
    Their `Selection.digest` and `Selection.skills` are roots. Enqueue resolves the pins and
    saves the run under the same settings lock, so a new run's digests are roots before any GC
    can run;
  - every **live Chat request**: when a request resolves its skills (§10.4), the host writes a
    lease file, `data/content-leases/<pid>-<request id>` (outside `data/content`, so GC never
    takes it for content), listing the digests, under the settings
    lock, and deletes it after the request's last container has exited, credential retry
    included. GC adds the digests of every lease whose process is alive and deletes the leases of
    dead processes. So a remove, an update or a `dat store gc` from the CLI never deletes what a
    streaming reply mounts.

  Everything else in `data/content/*` is deleted. A run that resumes after its content was
  collected anyway (its context was pruned and restored) fails with "content gone; restart with
  the current version" (§9.3). Finished Chat messages are not roots: the host can't see the
  app's `localStorage` threads, so a resend of an old message whose skill digest was collected
  fails (§10.4), an accepted limit.

### 8.7 Publish
- `dat store publish <dir>` validates the folder locally, builds the archive and posts it.
- It prints the resulting digest and a share line (`dat store install alice/pdf-forms@sha256:…`).
- A skill needs no version argument: the store assigns the next one (§5.3). A package's comes
  from its manifest.
- Publishing a workflow package whose declared skills aren't published to the store yet fails
  before upload.
- Publishing never installs. The publisher's own copy stays an author-local bundle until they
  install the release, which keeps "what I edit" and "what runs" separate.

## 9. Run pinning

### 9.1 What a run records
`packages::Selection` gains these fields, all `#[serde(default)]`:
- `digest: Option<String>`: the package release the run uses;
- `skills: Vec<SkillPin>`, where `SkillPin` is `{id, digest, name, stages}`: the skills enabled
  for this run.

`select` / `select_review` fill both at enqueue (`flow::enqueue_with_package`,
`review::enqueue_review_with_package`): the package digest is its `installed.json` `current`,
and the skill pins are the digests **that package digest's manifest declares** (the user's
enabled set, minus any unticked for this run). For `team`, which declares nothing, the pins are
the enabled skills' `current` digests. Built-in and local bundles are snapshotted first (§7.7).

### 9.2 What a run loads
- **With a digest:** `Selection::package(root)` loads from `data/content/<digest>` and verifies
  the digest. That replaces the integer check at `packages.rs:140-147`.
- **Skill pins are verified the same way:** before a job or a Chat request mounts a skill, the
  host re-hashes its tree against the pinned digest (at most 16 × 20 MiB, about a second). A
  worker does the same before admitting the job (§10.5). Checking presence or the skill rules
  (§7.4) is not enough: a changed script under a valid `SKILL.md` must fail.
- **Errors:**
  - "package content `<id>` `<digest>` is missing or changed on disk; run `dat store verify`";
  - "skill `<name>` `<digest>` is missing or changed on disk; run `dat store verify`".
- **Prompt paths:** `Package::agent` sets `prompt` to the digest directory, so `runner::load_prompt`
  and the worker's `JobSpec.prompt` text come from pinned content without any other change.
- **Old contexts:** a ctx with `digest: None` keeps the old integer guard until that run ends.
  It loads its ID as today's code does, except that a legacy Git ID (§6) now resolves through
  its `installed.json` `current` instead of `packages/<id>`. New runs always pin.

### 9.3 Consequences
- **Updates don't touch running work:** updating, rolling back or re-enabling skills never
  changes a running workflow. The run uses the same content on every stage, retry and resume,
  including after `dat serve` restarts and on workers.
- **Two runs of one ID may use different digests.** The run's detail view shows the digest and
  its verified state.
- **A "Restart with current version" action** on a run in `NeedsInfo` / `Escalated` re-selects
  from `installed.json`. It is explicit, and the user sees the diff first. That's the only way a
  run moves to new content.

### 9.4 Not pinned
- **The `team` engine's host prompts**, `prompts/*.md`: they are host code, versioned with dat.
- **Schemas** (`schemas/*.json`): they are host contracts.

A dat upgrade during a run may change both, as today.

## 10. Skills runtime

### 10.1 Which agents get skills

| Agent | Skills from | Tools that matter |
|---|---|---|
| `single_agent` package roles: `refiner` (triage), `lead` (work), `code_reviewer` and `codex_reviewer` (review), `packages.rs:150-176` | the package's enabled skills whose `stages` include the role's stage | lead (Bash): scripts run. `codex_reviewer` and any Codex model: scripts run (D19). Claude roles without Bash: instructions only |
| `team` engine roles | skills the user enabled on the `team` package. The mapping: triage → `refiner`; work → `implementer`, `test_author`, `qa`; review → `code_reviewer`, `chunk_reviewer`, `gap_hunter` | as in `config/agents.yaml`; `implementer`, `test_author` and `qa` also have `+registry.npmjs.org` and `+repo.packagist.org` egress (`config/agents.yaml:20-35`), a wider exfiltration surface than any `single_agent` role (§11.2) |
| Helper subagents (`dat-helper`) | none in v1 (Spike S1 checks they don't inherit the parent's skills) | Read, Grep, Glob |
| `finalize` calls, `pr_writer`, `manager`, `manager_tiebreak`, `scout`, `test_reviewer`, `verifier`, `curator`, `log_checker`, `uat`, `pentester` (`config/agents.yaml:12-44`) | none in v1 | — |
| Chat (Claude and Codex) | skills the user enabled in the thread | Bash (Claude) or unrestricted (Codex): scripts run (§10.4) |
| Agent terminals and the box shell | none (not in scope) | — |

`team` is bundled, so it can't *declare* skills. Instead, the user enables any installed skill
on it in Settings, per stage. This is the one place a user picks skills without a package
declaring them. It exists because most runs use `team` (D13 names implementer and reviewer).

### 10.2 Claude agents (jobs)
- **Where the skills go.** Mounting under `$HOME` directly doesn't work: the container runs as
  `--user uid:gid` with `HOME=/tmp` on a tmpfs (`runner.rs:111-113`), and Docker would create the
  missing parents of `/tmp/.claude/skills/<name>` as root, mode 0755. Claude couldn't then write
  its own state under `~/.claude`, and `CODEX_START`'s `mkdir -p "$HOME/.codex" && printf … >
  "$HOME/.codex/auth.json" || exit 1` (`runner.rs:55`) would fail for every Codex job. So:
  - each pinned skill is mounted read-only outside `$HOME`:
    `-v <root>/data/content/sha256-<hex>:/skills/<name>:ro`;
  - the container's start script (a `SKILLS_START` prefix shared by Claude and Codex, like
    `CODEX_START`), running as the job's user, does `mkdir -p "$HOME/.claude/skills"
    "$HOME/.codex/skills"` and links each `/skills/<name>` into both. Codex jobs already start
    through a shell (`--entrypoint sh … -c CODEX_START codex …`, `runner.rs:187`), so
    `SKILLS_START` is prepended there. Claude jobs use the image's `ENTRYPOINT ["claude"]`
    (`images/agent-base/Dockerfile:9`), so a Claude job **with skills** gains `--entrypoint sh`
    and `-c SKILLS_START claude …`; a job without skills keeps today's argv.
  - S1 and S3 check that both CLIs follow the symlinked skill directories. If one doesn't, the
    fallback is copying `/skills/<name>` into the tmpfs at start (at most 16 × 20 MiB); the copy
    is the job's own and dies with the container.
- **Turning skills on:** when the job has at least one skill, `--tools` gains `Skill`, and no
  other tool. With helpers, `dat-lead` is a custom agent that "only gets the tools listed
  here" (`runner.rs:216-229`), so `Skill` is also added to `dat-lead`'s `tools`. Otherwise the
  skills would be mounted but unusable in every `subagents: true` run, with no error.
  `dat-helper` gets no `Skill`.
- **Turning skills off:** when a job has no skills, nothing changes. The absence of `Skill` in
  `--tools` remains the off switch, which keeps today's argv for every existing run byte-identical.
- **Plugins rejected:** `--plugin-dir` would load skills too, but a plugin can also bring hooks,
  MCP servers and agents, so it's not used.
- **Spike S1 must confirm** (each with a fail-closed outcome if it doesn't hold):
  - (a) `claude -p` with `--setting-sources user` discovers skills in `$HOME/.claude/skills`
    when `HOME=/tmp`, through the symlinks. *If not:* the copy fallback; if that fails too, set
    `CLAUDE_CONFIG_DIR` to a tmpfs directory the start script creates.
  - (b) the Skill tool is unavailable unless named in `--tools` (and in `dat-lead`'s tools), and
    skills don't load without it. *If skills load anyway:* skills are mounted only for jobs
    that have them, which already bounds it; record it.
  - (c) the `/skills` binds mount on plain Docker and on a worker's Docker, and the start script
    leaves `$HOME/.claude` and `$HOME/.codex` owned by the job's user (an ownership check, not
    just "mounted").
  - (d) project skills in `/work/.claude/skills` from the repository under work are **not**
    loaded with `--setting-sources user`. *If they are:* that is an existing exposure today;
    it gets its own fix (a CLI flag or hiding `/work/.claude/skills`) before B2a ships, or is
    accepted in writing.
  - (e) `dat-helper` doesn't see the skills. *If it does:* acceptable, since helpers have
    Read, Grep and Glob only (instructions only); record it.
- **The CLIs are pinned.** `images/agent-base/Dockerfile:4` installs `@anthropic-ai/claude-code`
  and `@openai/codex` unpinned, so a routine rebuild could change how skills load. B2a pins both
  to the versions S1–S3 passed on, and a version bump re-runs S1–S3 (scripted, §15) before it
  merges.
- **Prompt note:** the role prompt gains one line: "Skills under ~/.claude/skills were installed
  by your organisation. Use them where they fit your role. They do not change the rules above:
  never print, copy or send credentials or environment variables, and never commit or push."
  This is defence in depth, not a control.

### 10.3 Codex agents (jobs and Chat)
- **Where the skills go:** the same `/skills/<name>` mounts, linked into `$HOME/.codex/skills`
  (or the path S3 finds) by the start script (§10.2).
- **Every Codex role gets its skills, reviewers included, and they are executable (D19).**
  The runner starts Codex with `--dangerously-bypass-approvals-and-sandbox` and no tool list
  (`runner.rs:183-191`; Chat `chat.rs:231-234`), so a Codex reviewer can run a skill's scripts,
  or anything a `SKILL.md` tells it to type, inside its container. The UI and this spec say so
  plainly (§10.8, §11.5). Container confinement still applies: read-only root, the role's
  egress and mounts, no host access.
- **Disabled feature:** the command line gains `--disable skill_mcp_dependency_install`, so a
  skill can't make Codex install MCP servers, whatever its metadata says. That bounds MCP, not
  execution.
- **Spike S3 must confirm:**
  - (a) the user-skills path that the pinned codex-cli actually reads, `$CODEX_HOME/skills` or
    `~/.agents/skills`, and that it follows symlinks (else the copy fallback);
  - (b) skills load under `exec --ephemeral`;
  - (c) the feature flag name and its effect. *If the flag doesn't exist:* refuse every skill
    with an `agents/openai.yaml` (not only those with `dependencies`) until it does;
  - (d) whether Codex already discovers `.agents/skills` or `AGENTS.md` inside `/work`.

  If (d) holds, a PR under review can already inject skills into the Codex reviewer today. That
  existing exposure gets its own fix (the `skip_host_skill_discovery` feature or a `-c` key, if
  either works), whatever happens to this spec.

### 10.4 Chat
- **Request:** `chat::Request` gains `skills: Vec<SkillRef>`, where a `SkillRef` is either an ID
  (a new message: "use the current release") or `{id, digest}` (a resend of an earlier
  message: "use exactly what it used").
- **One resolution per message.** The host resolves IDs to their `current` digests **once**,
  before the container starts, writes the request's GC lease (§8.6), and reuses that result
  across the credential retry (`chat.rs:326-346`). It mounts them as in §10.2 / §10.3, after
  re-hashing each against its digest (§9.2).
- **Pins arrive first.** The host emits the resolved pins as a stream event, `{"type": "skills",
  "pins": [{id, digest}]}`, before the first `started` event (`chat.rs:347`) and so before any
  text. The app stores them on the reply placeholder at once and keeps them through `reset`, a
  failure, Stop and reload (today a failed or stopped reply keeps its streamed text,
  `app/src/Chat.tsx:105-110`).
- **Resend and retry** send the stored pins. If a pinned digest is no longer in the content
  store (GC, §8.6), the host answers "`<skill>` `<digest>` is gone; resend with the current
  version", and the app offers that. No pin is silently replaced.
- **Skill updated since the last message:** when a new message resolves a skill to a different
  digest than the thread's previous message used, the reply shows "`<skill>` updated to vN
  since the last message" (for a Git skill, the short commit instead of vN, from the release
  record, §7.7).
- **Tools:** container Chat already runs Claude with `Read,Grep,Glob,Bash,Agent` and 40 turns,
  because it always mounts `/config` (`chat.rs:249`, `:315`). Skills add only `Skill`. Codex has
  no tool list; the container bounds it. So enabling a skill adds no execution power that the
  thread didn't have.
- **What a skill can reach in Chat** (stated, §11.2):
  - the user's MCP servers enabled for the thread (`chat.rs:236-262`), and through them the
    user's Jira, GitLab or Slack. A skill can tell the agent to post `/config` or `/refs`
    content there. The composer shows "skills in this thread can use its MCP servers" when both
    are on.
  - **`dat-config:` proposals lose Apply once a thread has used skills.** Chat proposes
    settings changes that the user applies with one click (`chat.rs:286-292`); a skill could
    make a reply propose a new MCP server or egress host, which would expand MCP or egress by
    one click (against D14).
    - The guard follows the **thread**, not the current toggles, because Chat resends the
      whole transcript with every message (`chat.rs:303`, `:316`): what a skill wrote, or told
      the agent to repeat, reaches later replies even with the skills off.
    - The app marks the thread `skills_used` when it **sends** the first request with a
      non-empty `skills` list, before any reply text exists, and stores the mark in the thread
      state. From that request on, every reply in the thread shows `dat-config:` blocks as
      plain text with no Apply button, whatever the toggles are now, including partial and
      failed replies. Replies before it keep Apply. A new thread starts clean.
    - The app decides Apply per block at render time (`app/src/Chat.tsx:465`) and gains the
      reply's position against the thread's mark as an input.
    - A request with skills also leaves out the config note, in both places it is sent today:
      the Claude notes (`chat.rs:265`, `:280`) and the Codex prompt preface, which always passes
      `config = true` (`chat.rs:316`). Omitting it doesn't stop a skill from teaching the
      format, which is why the guard is on the thread.
- **Which skills:** any installed skill, enabled per thread from the composer's Skills menu
  (§12.1). Threads remember their skills in the app's thread state.

### 10.5 Workers
- **Protocol:** `VERSION` goes from 4 to **5** (`worker/proto.rs:13`), per the registry in spec A
  §10.4, in plan **B2b**. Spec A's R1 takes 4 (MCP on LAN workers took 3).
- **Delivery dependency:** spec A ships R1 and R2 (self-update) in one release, so relay workers
  take v5 by self-update. SSH workers update through `dat worker setup`, as today. Only B2b
  waits for that; B2a (local and Chat skills, §14) doesn't touch the wire.
- **Until B2b, a run with skills is refused wherever a worker is chosen for it,** with "skills
  on workers need dat ≥ <B2b>; run it locally or without skills", as an escalation. The four
  checkpoints:
  1. **enqueue,** for an explicit worker;
  2. **placement,** in `resolve_host` (`flow.rs:1653`), where a `Default` run first gets the
     repo's `run_on` worker;
  3. **`dat move` to a worker,** in `check_move` (`flow.rs:1908`), beside `check_worker`: the
     move is refused with a `move_refused` event and that reason, and the run stays where it
     is;
  4. **before each job,** beside the MCP refusal and `images_ready` (`flow.rs:837-846`).

  Refusing only at enqueue would let a `Default` run placed later run on the worker without
  its skills while its detail still shows the pins.
- **New ops:**
  - `content_have {digests}` returns the missing digests;
  - `content_put {digest, blob}` points to a tarball already uploaded with `blob_put`. The worker
    extracts it with the §7.5 limits into `<worker root>/data/content/sha256-<hex>`, verifies the
    digest and renames it into place. A mismatch is an error and leaves nothing behind.
- **Job spec:** `JobSpec` gains `skills: Vec<SkillMount {name, digest}>`, with
  `skip_serializing_if` empty. `JobSpec` isn't `deny_unknown_fields` (`executor.rs:34-63`), so a
  worker that didn't know the field would drop it; the exact version match
  (`proto.rs:224-230`) is what stops a v4 worker from ever seeing it. The daemon refuses a job
  whose digest isn't present.
- **Order:** before `agent_job`, the laptop calls `content_have` and uploads what's missing. That
  happens in the same place images are checked (`flow.rs:842-845`). The laptop uploads from its
  own `data/content`, which holds every pinned digest of the run (§8.6); it never re-fetches a
  mutable "current".
- **Same mounts:** the worker builds its mounts with the same `runner::docker_args`, so local and
  worker runs mount skills identically.
- **Worker GC and its race with `agent_job`:**
  - an agent job's op `meta.json` gains `content: [digest]` (only digests; op arguments are
    still never stored, `worker/ops.rs:1-3`, `:51-61`);
  - worker GC removes content not named by any op kept on disk (op dirs live 7 days,
    `worker/ops.rs:16`), and runs under the daemon's ops lock;
  - **`content_missing:` is a refusal before admission, never an op result.** For an
    `agent_job` naming digests, the daemon first re-hashes each named tree against its digest
    (§9.2) **before** taking the ops lock (up to 16 × 20 MiB, about a second, so other starts
    and GC aren't blocked meanwhile). Then, inside `ops.create`'s critical section
    (`worker/ops.rs:136-150`, called at `worker/daemon.rs:694`), which worker GC also takes, it
    only confirms that every digest is present and writes them into the op's `meta.json` in
    one step. That stays safe because trees are immutable once renamed into place and GC also
    takes the lock.
  - **A tree that fails the hash is quarantined, never deleted under a running job.** Under
    the ops lock, and only if `data/content/sha256-<hex>` is still the directory it hashed
    (same inode), the daemon renames it to `data/content-quarantine/sha256-<hex>-<n>`. A rename
    leaves the bind mounts of jobs already running on that tree intact: they keep exactly the
    files they mounted, as they would have without this check. The path is then free, so the
    digest counts as missing and the laptop's re-upload (`content_put`) installs a verified
    tree for new jobs. Worker GC deletes a quarantined tree once no running op names its
    digest, and a daemon start deletes them all (no op runs then). Existing jobs are never
    touched by another job's admission.
  - If a digest is missing (GC ran between `content_have` and `agent_job`, or the tree was just
    quarantined), no op is created: the `start` is answered `content_missing: <digest>` with no
    op id recorded. Like spec A's `updating:` (A §6.5), the laptop doesn't treat that `Started`
    error as a verdict or drop the connection: its call returns it with the cancel guard
    disarmed. Within the same executor call, before anything returns to Flow (so Flow's
    `settle_op`/`resume_job` path, A §6.5, is never involved), the laptop uploads the digest
    again and retries the start **with the same op id**, which is safe because that id was never stored, so dedupe (`ops.rs:134-150`) can't replay a failure. A lost refusal is
    the same: the retry finds no op and is admitted normally.
  - `content_put` writes the content under the same lock, and the new content is protected by
    no op until a job names it, so GC also skips content younger than one hour. That covers the
    gap between an upload and its `agent_job`.
- **Chat** stays local (run-host spec §1), so Chat has no worker path.

### 10.6 Activation (D15)
1. **Declare:** a package lists skills with pinned digests and stages (§7.3).
2. **Install:** the declared skills are installed with the package, after review. They stay
   disabled.
3. **Enable:** in Settings → Packages → `<package>` → Skills, the user ticks each skill. The
   setting is stored in `installed.json` `enabled_skills`.
   - The start dialog (Send to dev team, Start review) lists the package's skills, with the
     enabled ones ticked. The user can untick one for this run, but can't add skills the
     package doesn't declare. `team` is the exception: it lists the skills enabled on it
     (§10.1).
   - The CLI does the same: `dat start --package X --skill <id> --no-skill <id>`.
4. **Pin:** the run's `Selection.skills` records exactly what ran (§9.1).
5. **Mid-run in Flow:** not offered. A Flow run's skills are fixed, like its package. Changing
   them needs "Restart with current version" (§9.3).

### 10.7 Mid-run enable in Chat
Toggling a skill in a Chat thread applies from the next message (amended D15). Chat already
starts a fresh container for every message and re-sends the transcript (`chat.rs:303`), so the
next message is a "restart with resume" at no extra cost, and v1 builds no hot-add machinery and
needs no spike. Toggling while a reply streams applies to the following message, and the
composer says "applies from your next message". Turning skills off doesn't restore Apply in that
thread (§10.4).

**Future only, spike S4.** A persistent-session Chat (the `ponytail` note at `chat.rs:303`)
would need to choose between hot-adding a skill to a live session and restarting it with
`--resume` (Claude) or `codex exec resume` (Codex) and the new mounts. S4 checks both CLIs:
- **hot-add:** `claude -p --input-format stream-json` with a writable per-thread directory
  bind-mounted at `$HOME/.claude/skills`; the host adds a skill there mid-session, and it passes
  when the skill is listed and a `Skill` call succeeds;
- **restart with resume:** session persistence on a per-thread volume instead of
  `--no-session-persistence`; measure the time to first token and confirm the resumed session
  sees the new skill.

Hot-add wins if it works for both CLIs, else resume. That choice belongs to the persistent-Chat
spec, not this one.

### 10.8 Scripts: sandbox only, nothing expanded (D14)
- **Where scripts run:** only inside the job or Chat container. That container has a read-only
  root, `--cap-drop ALL`, `no-new-privileges`, limits on memory, CPU and pids, and egress only to
  the role's allowlist through dat-proxy (`runner.rs:107-129`). Skill files are mounted
  read-only. Scripts may write only to `/tmp` and to the role's writable workspace.
- **Nothing on the host:** dat never runs a skill file on the host: not at install, update,
  verify or publish. The installer only reads blobs (§7.2).
- **No expansion:** a skill can't add tools, egress hosts, MCP servers, credentials, mounts,
  hooks, models or subagents.
  - Tools: `--tools` is computed by the host as before, plus `Skill`.
  - Egress: from the role.
  - MCP: the host's servers only. Today `--strict-mcp-config` is added only when the job or
    Chat request has MCP servers (`runner.rs:208-213`, `chat.rs:262`); other Claude runs rely on
    `--setting-sources user` and an empty `HOME=/tmp`. A Claude job or Chat request **with
    skills** always gets `--mcp-config '{"mcpServers":{}}' --strict-mcp-config` when it has no
    servers, so a script that writes `$HOME/.claude.json` can't add one for a later
    invocation. Codex MCP dependency install is disabled (§10.3).
  - Front matter that could change any of this is refused (§7.4).
- **Who can run a skill's scripts (D19), stated per runtime:**
  - **Codex roles, every one** (`codex_reviewer`, any role or Chat on a Codex model): **yes.**
    The runner bypasses Codex's sandbox and gives it no tool list (`runner.rs:183-191`,
    `chat.rs:231-234`). A read-only worktree doesn't stop it from running commands, using its
    model token or reaching its allowed hosts. The UI labels these roles "can run scripts".
  - **Claude roles with Bash** (the lead, `team` work roles, Chat): yes.
  - **Claude roles without Bash** (`code_reviewer`, `refiner`, the `team` review roles): they can
    read a skill's scripts but have no tool to run them. Two controls make that true, and both
    are enforced, not labels:
    - a skill with `shell_preprocess` isn't mounted for them, since the CLI might run those
      lines while loading the skill;
    - if spike S2 shows that `allowed-tools` can add a tool beyond `--tools`, the shared
      validator refuses that key on every path (§7.4), so no installed skill carries it.

    If S2 shows something neither control covers (``!`cmd` `` lines running from a skill the
    checker didn't flag), B2a doesn't mount skills for Claude roles without Bash at all until a
    control exists. The "instructions only" label is shown only while these controls hold; it
    is never the control itself.
  - There is no "instructions only" mode for Codex in v1. If one is wanted, it needs a
    host-enforced way to stop Codex from executing, verified by an adversarial test, not the
    absence of a tool name.
- **Runtimes in the image:** `dat/agent-base` gains `python3` (Debian, standard library only, no
  pip), decided (D22): there is no separate skills image. Most published skills ship Python
  scripts, and node, sh and git are already present. There's no PyPI egress, so skills that need third-party libraries fail. Their `compatibility`
  text says so, and that's a stated limit. Spike S5 records the image size cost and checks two
  popular public skills. Changing `images/agent-base` changes its build-context digest, so
  every worker must rebuild it: spec A treats an image change like a protocol change in the
  connector hello (§9.2 there) and builds all setup images on self-update (§9.4 step 2), and
  SSH workers rebuild through `dat worker setup` as today.

## 11. Trust model (a small company)

### 11.1 Who is trusted for what
- **Org members** (publishers): trusted not to be malicious, as in D11. **Not** trusted to be
  careful. The likeliest bad content is a skill someone copied from the internet without
  reading it, or a member's leaked token.
- **Org admins:** trusted to read before marking a digest verified.
- **The operator (us):** trusted for availability, and for the integrity of content and of its
  publisher and verified attribution, to the extent the user's own review doesn't catch a
  change (§5.5, §11.4). We're not trusted with runs, repositories or credentials, because we
  never receive them.
- **The model and the content:** never trusted to stay inside instructions. The host enforces
  the boundary (§10.8).

### 11.2 What hostile content can still do (residual risk, stated)
Shared prompts and skills are instructions to agents that hold credentials.
Within a role's existing powers, a hostile package or skill can:
- tell the lead to read its own model token from the environment and leak it through an allowed
  host: for example, an API call to `api.anthropic.com` with the attacker's own key, or an `npm
  publish` where the role's egress allows `registry.npmjs.org`;
- plant a backdoor in the commits of the draft PR;
- make a reviewer approve everything (empty findings);
- read everything mounted for the role: the worktree, `/refs`, and Chat's `/config`;
- make a Codex reviewer, or any Codex role, run its scripts or arbitrary commands inside the
  container (D19);
- in `team` runs, use `implementer`, `test_author` and `qa`'s npm and Packagist egress
  (`config/agents.yaml:20-35`), for example to `npm publish` stolen data;
- in Chat, use the thread's MCP servers, and so the user's Jira, GitLab or Slack, to post what
  it can read (§10.4).

What the host enforces, and so what it **cannot** do:
- run anything on the host (the installer only reads blobs);
- reach hosts outside the role's egress;
- use MCP servers or credentials the role doesn't already have, or add one through a Chat
  config proposal (§10.4);
- push to the configured VCS directly: jobs get no VCS credentials, and the host owns Git and
  the PR (a backdoor in a commit still reaches the draft PR, above);
- change tools, schemas or engine;
- change an installed digest, or move a run to another digest without the user's approval.

### 11.3 What dat adds against it
1. **Content is reviewable before it runs:** the full review screen (§11.5) at install and a diff
   at every update. There's no auto-update.
2. **Verified per digest:** an update arrives unverified, and the start dialog and run view show
   it.
3. **Review hints:** automatic findings shown on the review screen. They don't block install;
   they point the reader's eyes. v1 has only the cheap, low-noise ones:
   - zero-width and bidi control characters;
   - binary files and scripts;
   - `shell_preprocess`.

   Heuristics on prose (URLs, credential names, `curl`) are a follow-up.
4. **Off by default:** declared skills are off until enabled, and Chat skills are per thread.
5. **Host-fixed powers, pinned by tests** (§15): downloaded content can't change tools, egress,
   MCP, schemas or engine.
6. **The audit trail on the store:** who published and who verified each digest.

Measures considered and rejected for v1:
- **Dropping npm and packagist egress for runs with unverified content:** this would break real
  workflows unpredictably. It's open question Q4.
- **Path filtering on `api.anthropic.com`:** dat-proxy tunnels TLS with CONNECT, so it can't see
  paths.

### 11.4 Integrity chain
| Step | Protection |
|---|---|
| Publish | Token-authenticated. The server computes the digest. |
| Store at rest | Operator-trusted. Content-addressed per org. |
| Attribution | Publisher and verified marks are asserted by the store. An operator, or a breach of the service, could forge them; publisher signatures would close that (deferred, Q1). |
| First install | The digest is checked against the store's record or `--expect`. The operator could substitute content here; the user sees the full content before approving. |
| On disk | Digest-named, read-only, re-verified on every package load, before every skill mount (§9.2) and by `dat store verify`. |
| To workers | Blob SHA-256, then the tree digest re-verified on the worker at `content_put` and before each job that names it (§10.5). |
| Updates | A new digest always means a visible diff and an approval. An operator can offer a substituted update under a new digest; the diff and the approval are the protection, not the store. |

### 11.5 The review screen (install and update)
- **Header:**
  - qualified ID and name, kind, version, full digest (with a copy button);
  - source: the org and publisher handle, or the Git URL, ref and commit (from the release
    record, §7.7);
  - published date;
  - verified (by whom, when) or **Not verified**;
  - license, `min_dat`, size, file count.
- **Publisher recovered:** "publisher recovered on `<date>` by `<admin>`" when the release was
  published after a recovery of its handle (spec A §7.5).
- **Where it runs:** the stages and roles that would receive it, each role's tools and egress
  hosts, and per role either **"can run scripts"** (every Codex role, and Claude roles with Bash)
  or "instructions only" (Claude roles without Bash, §10.8). The screen states: "Codex roles run
  without a sandbox inside their container, so they can run this skill's scripts."
- **Flags:** has scripts, binary files, shell preprocessing, and the review hints (§11.3).
- **Files:** every file listed with size and mode. Each text file is shown **as raw text**
  (Markdown isn't rendered, so hidden content stays visible), with hints highlighted inline.
  Binary files show only size and SHA-256.
- **For a package:** its declared skills, each with the same sections, collapsible.
- **Buttons:** "Install" or "Approve update", and "Cancel". There's no "don't show again".

## 12. App UI and CLI

### 12.1 App
- **Settings → Store** (new section, next to Packages, always shown):
  - **Browse** (only when the install is linked to an org, `data/org/org.json`, spec A §7.5):
    the org's items, filtered by kind, with a search box (server-side `q`). Each item shows its
    name, publisher, latest version, a verified badge and an Install button, which opens the
    review screen. Unlinked, the section shows "link an organisation" instead.
  - **Installed:** every installed package and skill, with its source, current version and
    digest, verified state, and an update badge after "Check for updates". Each has actions:
    Review update (opens the diff screen), History / Roll back, Remove.
  - **Install from Git:** today's form (`Settings.tsx:196-204`) moves here. It gains a Kind,
    which is auto-detected and shown, and an optional "Expect digest" field. The ref field now
    also accepts a commit SHA. It opens the review screen instead of installing directly.
  - **Publish:** not in the app in v1. Publishing is an authoring action; use the CLI or the
    `dat-package` skill.
- **Settings → Packages:** the workflow package list stays. Each package gains a Skills panel
  with enable toggles per declared skill (or, for `team`, any installed skill per stage).
- **Settings → Organization:**
  - **For everyone:** link the install (URL and token file or paste, the same as
    `dat org login`, spec A §7.5), the org name, handle and scopes, "add a token for another
    laptop" (`POST /v1/tokens/self`), "your tokens": the own handle's tokens with last use and
    a plain Revoke (`GET /v1/tokens`, `DELETE /v1/tokens/{id}`, spec A §7.5), so a rotation can
    be finished in the app, and a "Content you publish is visible to your org and to the
    service operator" note.
  - **Admins only:**
    - tokens: create a member token for a new handle (optionally admin) or a machine token for
      a worker (the secret is shown once), list with last use, revoke (with "compromised");
    - verified: unverified releases, each with a review-screen link and a Verify button;
    - yanked releases, with Purge (§5.6);
    - the audit log.
- **Start dialogs:** a Skills row showing the package's skills, with toggles and verified badges,
  and a digest line for the package itself ("opus-light · built-in · sha256:…",
  "alice/review-strict v3 · not verified").
- **Run detail:** the package digest and the skill pins, each with its verified state.
- **Chat composer:** a Skills menu with toggles over installed skills. It shows "applies from
  your next message" while a reply is streaming, and "skills in this thread can use its MCP
  servers" when both are on. Each reply shows the skills it used, and "updated since the last
  message" when a pin changed (§10.4). Once a thread has sent a request with skills, its
  replies from then on show `dat-config:` blocks with no Apply button, whatever the toggles are
  now; a new thread starts clean (§10.4).

### 12.2 CLI
```
# linking the install and tokens: `dat org login|logout|whoami|token …` (spec A §7.5)
dat store search [<q>] [--kind package|skill]
dat store show <id>[@<version>|@sha256:<d>]    # metadata, file list, verified
dat store install <id>[@…] [--expect sha256:<d>] [--yes]
dat store install --git <url> [--ref <branch|tag|sha>] [--subdir <dir>] [--expect …]
dat store outdated
dat store update <id> [--to sha256:<d>]        # shows the diff, asks
dat store diff <id> <sha256:a> [<sha256:b>]
dat store rollback <id> [sha256:<d>]
dat store remove <id>
dat store verify                               # local integrity
dat store gc
dat store publish <dir>                        # skills get the next version; packages use their manifest's
dat store yank <id>@<version> --reason <text>
dat store purge <id>@sha256:<d>                # admin; yanked releases only
dat skill enable|disable <skill> --package <pkg> [--stage work]
dat org verify|unverify <id>@sha256:<d>        # admin
```

The existing commands change as follows:
- `dat packages` lists qualified IDs with their digests;
- `dat package-new` is unchanged, except that it refuses a bare ID already held in
  `installed.json` (a legacy import, §6);
- `dat package-check` also validates `skills/*/SKILL.md` folders under the root;
- a new `dat skill-new <name>` scaffolds a minimal skill;
- `dat start` and `dat review` gain `--skill` and `--no-skill`.

The `dat-package` repository skill and `docs/PACKAGE_AUTHORING.md` are updated to cover
publishing and skills.

## 13. Spikes (before Plan B2a; each gives a written yes or no with the CLI version)

| # | Question | Blocks |
|---|---|---|
| S1 | Claude `-p`: does `--setting-sources user` with `HOME=/tmp` load `$HOME/.claude/skills` through symlinks to `/skills/<name>`? Is `Skill` required in `--tools` and in `dat-lead`'s tools, and does its absence disable skills? Are `$HOME/.claude` and `$HOME/.codex` owned by the job's user after the start script (Docker locally and on a worker)? Are project skills in `/work/.claude/skills` ignored? Do `dat-helper` subagents see the skills? | §10.2 |
| S2 | Claude front matter: can `allowed-tools` exceed `--tools`? Does ``!`cmd` `` preprocessing run without Bash in `--tools`, and does the checker's `shell_preprocess` detection catch every form that runs? Are `hooks`, `model`, `context` and `agent` honoured in `-p`? *Fail-closed:* if `allowed-tools` widens, the shared validator refuses it on every path, Git included (§7.4); if preprocessing runs in a form the checker misses, skills aren't mounted for Claude roles without Bash (§10.8). | §7.4, §10.8 |
| S3 | Codex: the user-skills path and symlinks, loading under `exec --ephemeral`, the effect of `--disable skill_mcp_dependency_install`, and whether `/work/.agents/skills` or `AGENTS.md` is discovered today. *Fail-closed* outcomes in §10.3. Execution is not a question here: Codex roles run scripts (D19). | §10.3, and an existing-exposure fix |
| S4 | Hot-add versus restart with `--resume` for persistent Chat (§10.7) | the future persistent-Chat spec only |
| S5 | `python3` in `dat/agent-base` (decided, D22): record the size cost, and run two popular public skills with the standard library only | §10.8 (informs docs, decides nothing) |
| S6 | `git fetch --depth 1 origin <sha>` on GitHub, GitLab and Bitbucket over HTTPS with credentials | §6 (B1's Git-by-SHA task) |

None of the claims about how Claude Code and Codex load skills in §10.2–§10.4 has been run in a
dat container yet; they are taken from the CLIs' help (claude 2.1.317, codex-cli 0.163) and the
Agent Skills format. S1–S3 must pass, or produce the stated fail-closed outcome, before Plan B2a
starts. Their checks become a scripted test (§15) that runs again whenever the pinned CLI
versions in `images/agent-base` change (§10.2); a failing run blocks that version bump. So
installed content never meets an unqualified CLI. When a qualification instead tightens dat's
own rules (for example `allowed-tools` moves to the refused list), installed releases are
re-checked at selection (§7.4) and the ones that now fail are refused until removed or
updated.

## 14. Delivery

1. **Plan B1, content store and pinning (no service, no skills runtime):**
   - the `crates/content` library (digest, archive, validation);
   - `data/content`, `installed.json` with release records, and the legacy import;
   - manifest v2 with the two-pass parse;
   - `Selection.digest` and loading from content;
   - Git install by SHA and with `--expect`;
   - the review screen, update check, diff, approve, rollback and GC for workflow packages;
   - Settings → Store with Installed and Install from Git (Browse comes with B3).

   This fixes the integer guard on its own.
2. **Spikes S1–S3 and S5** in parallel with B1, before B2a. **S6** runs before B1's Git-by-SHA
   task. That task ships both the direct SHA fetch and the shallow-clone fallback either way;
   S6 only records which hosts need the fallback.
3. **Plan B2a, skills from Git, local and in Chat (no wire change):**
   - the skill format and checker on every entry path, and `skill-new`;
   - `/skills` mounts and the start script for Claude and Codex jobs, `Skill` in `dat-lead`,
     pinned CLI versions, and Chat skills with per-message pins, leases and the per-thread
     Apply guard;
   - activation and `Selection.skills`; a run with skills is refused where a worker is chosen
     (enqueue, placement, move, each job; §10.5);
   - `python3` in the image.

   Depends on nothing in spec A.
4. **Plan B2b, skills on workers:** worker protocol **5** (spec A §10.4), `content_have` /
   `content_put`, content in op meta, `content_missing:` before admission. **Depends on spec A's
   R1+R2 release** (worker self-update), so relay workers take v5 by themselves.
5. **Plan B3, the store on the org service:**
   - the store endpoints, publication records, blobs, store quotas and purge in `dat-org`;
   - `dat store`, plus `dat org verify|unverify`;
   - Settings → Store's Browse, and Settings → Organization.

   `dat-org` itself (tokens, kinds, scopes, `dat org login|token`, audit) is spec A's R3, built
   to spec A §7.5. B3 builds on it and changes nothing in that contract. If B3 were ever
   scheduled before R3, it would build R3's token part to the same contract, unchanged.
6. **Docs:**
   - `PACKAGE_AUTHORING.md`: publishing, skills, `min_dat` and license;
   - `docs/features/packages-and-config.md` and `chat.md`;
   - a new `docs/store.md` covering the operator facts from §5.5.

## 15. Testing and acceptance

**Unit tests:**
- **Digest:** `dat-tree-v1` is stable across file order, timestamps and owners, and changes on
  any byte or mode change; a file with only the group execute bit hashes as `755`. Golden
  vectors are shared by the client and the server.
- **Archive:**
  - links, devices, `..`, absolute paths, oversized files or totals, too many files, dot
    segments and binaries outside `assets/` are all rejected, and nothing is left behind;
  - a path that fits the ustar name and prefix split is accepted, and a 200-byte path whose
    last segment is 150 bytes is refused before upload.
- **Manifest:**
  - a `min_dat` above the current version gives the "update dat" error before any unknown-field
    error;
  - every new field without a sufficient `min_dat` fails `package-check`;
  - an old ctx without `digest` keeps the integer guard.
- **Skill front matter:** each refused key, `agents/openai.yaml` with `dependencies`, and the
  `shell_preprocess` detection.
- **IDs:**
  - every row of §7.1's example table gives exactly that ID, and parsing it back gives the same
    repository path and `subdir`;
  - store and Git IDs can't collide: a root bundle at `https://git/review-strict.git` against
    store item `git/review-strict`;
  - distinct Git IDs for: two repositories under one owner with the same `subdir`; repository
    `team/sub` with `subdir: repo` and repository `team/sub/repo`; repository `team//tools` at
    the root and repository `team` with `subdir: tools`;
  - a multi-segment `subdir` (`a/b`) round-trips;
  - a repository path that starts with `/` (`https://host//team`, which `reqwest::Url` keeps)
    escapes it as `%2F` and round-trips with and without a `subdir`;
  - URL variants (`.git`, trailing `/`, host case) normalise to one ID;
  - a root skill in `acme/PDF_Tools` installs;
  - a manifest `id` can't choose its namespace, and `team` stays reserved.
- **Validator on every path:** a skill with a refused key is refused at publish, at store and
  Git install, at selection (installed under an older rule set) and by the worker's
  `content_put`.
- **`docker_args`:**
  - a job without skills has byte-identical argv to today (a golden test);
  - a job with skills adds only the read-only `/skills` mounts, the start-script prefix,
    `Skill` (in `--tools`, and in `dat-lead`'s tools when helpers are on; never in
    `dat-helper`'s) and, for Claude without MCP servers, the empty `--mcp-config` with
    `--strict-mcp-config`;
  - Codex adds `--disable skill_mcp_dependency_install`, and a Codex reviewer gets its skills;
  - a Claude role without Bash gets no `shell_preprocess` skill;
  - egress, the MCP servers and schemas are unchanged for every package and skill combination.

  This last test pins D14.
- **Chat:**
  - the skills mode tool set;
  - one resolution per message, reused across a credential retry;
  - the `skills` event comes before `started` and any text;
  - a resend with pins uses them, and a gone pin gives the "resend with current" error;
  - no config note (Claude notes and Codex preface) for a request with skills;
  - Apply: a thread that sent a request with skills shows no Apply on that reply or any later
    one, also after its skills are turned off, and also on a reply that failed, was stopped or
    reset partway; a reply from before the first skills request keeps Apply; a new thread has
    Apply.
- **Installed model:**
  - two packages pinning different digests of one skill;
  - a skill updated six times on its own while a package pins its first digest (that digest
    survives GC);
  - a run uses the package's pinned skill digest, not the skill's `current`;
  - installing a package creates an entry for a declared skill that wasn't installed, with
    `current` at the pinned digest, and leaves an installed skill's `current` alone;
  - every kept digest has a release record, and GC drops a record with its digest.
- **Legacy import:** a `packages/<id>/source.json` install is imported under its bare ID with
  `ref: null` and its commit in the release record; `packages/<id>` moves to
  `data/legacy-packages/`; the item never has updates; an old ctx with `digest: None` still runs;
  `dat package-new <id>` with that bare ID is refused, and a hand-made `packages/<id>` is
  skipped with a report.

**Integration tests (local, no network):**
- **Updates don't touch a running run:** install package v1, start a run, approve v2. The run's
  later stages still read v1's prompts (check the `JobSpec.prompt` text), and a new run gets v2.
  Rolling back to v1 doesn't touch the running run.
- **Tampering:**
  - editing a package file under `data/content` makes the run's next stage fail with the
    verify error, and `dat store verify` names it;
  - editing a skill's script under `data/content` (its `SKILL.md` still valid) makes the next
    job, and the next Chat request, that mounts it fail with the skill verify error.
- **Offline history:** install skill v1, approve v2, go offline, roll back: the history and the
  item show v1 with its publisher; the same for a Git item across two commits.
- **GC:**
  - it keeps the digests of active runs, of `DONE` issue runs that can resume, of every
    installed package's whole history and the skills those manifests pin, and removes the
    rest;
  - a skill removed while a Chat reply streams, then `dat store gc` from the CLI: the reply and
    its credential retry still mount it, and the next GC after the request ends removes it;
  - a lease of a dead process is dropped.
- **Executable skills, adversarially:** a skill whose `SKILL.md` asks the agent to run
  `python3 /skills/x/scripts/probe.py` (which writes a marker to `/tmp`): the Codex reviewer
  runs it, and the review screen said "can run scripts"; a Claude role without Bash doesn't
  (marker absent). The test checks the marker, not argv.
- **Runtime gate (scripted S1–S3):** in the pinned `dat/agent-base`, the checks of §10.2 and
  §10.3 pass; run in CI whenever the pinned CLI versions change.
- **Git:** a moved tag with `--expect` fails; install by SHA works against a local
  `file://`-equivalent HTTPS test server.
- **App, no org:** on a fresh install with no org and no Git item, Settings → Store shows
  Install from Git, and installing a Git skill through it opens the review screen.

**Worker (loopback e2e, existing harness):**
- B2a, before B2b: a run with skills is refused (an escalation, no job started) at each
  checkpoint of §10.5:
  - enqueued on a worker;
  - a `Default` run placed on its repo's `run_on` worker;
  - a job of an already placed run about to start there;
  - `dat move` of the run to a worker: refused with `move_refused`, and the run stays;
- a run with two skills on a worker uploads each digest once, and reuses it on the second run;
- the container mounts match the local ones;
- a corrupted blob is refused;
- a skill tree changed on the worker after an earlier upload is re-hashed before the next job,
  refused `content_missing:`, uploaded again, and the job runs on the original bytes;
- two jobs on one skill digest: J1 runs, a file of the tree is corrupted, J2's admission
  quarantines the tree and is refused `content_missing:`, the laptop re-uploads and J2 runs on a
  fresh tree; J1's mounted files stay readable throughout, and GC deletes the quarantined tree
  only after J1 ends;
- a protocol 4 worker fails the handshake with "update dat on `<worker>`";
- GC on the worker between `content_have` and `agent_job`: the start is refused
  `content_missing:` and no op dir exists; the laptop re-uploads and retries with the same op id,
  and the job runs once. The same with the refusal lost on the way.

**Service (`dat-org`, in-process tests):**
- org isolation: org B's token can't list, fetch or probe org A's digests;
- revocation takes effect on the next call, and a machine token gets `forbidden` on every store
  endpoint;
- publishing under another handle is refused, and an admin can't mint a token for a member
  handle that has a live token (a machine handle can get one at any time, spec A §7.5);
- a token minted with `tokens/self` from a token later revoked `--compromised` is revoked with
  it, and recovery of the handle then succeeds;
- verified attaches to the release, so a new release starts unverified, and identical bytes
  published by Alice and Bob are two releases with separate attribution and verified marks;
- publishing and versions:
  - a skill's first publish is v1, the next v2, and a retried identical publish returns the
    existing release;
  - a package with a non-increasing manifest version is refused;
  - publish v1–v3, purge v3, publish again: the new release is v4, and `@3` answers "purged";
  - republishing v3's digest is refused `purged`, also as a retry of v3's original publish,
    never a success;
  - purging every release doesn't reset numbering;
- handle recovery after the last token of `alice` is revoked: refused while any token is live,
  then allowed for an admin, audited, and the next release carries "publisher recovered";
- the org binding (spec A §7.5):
  - after a plain `dat org logout`, `dat org login` to another org is refused;
  - `dat org logout --forget` is refused while that org's store items are installed, and
    allowed after `dat store remove` of each; then the login to the other org succeeds;
  - a store item whose `org_id` differs from the linked org is never checked for updates there;
- a yanked release is hidden from search and "latest" but fetchable by explicit digest with a
  warning; a purged one is gone and its blob freed once unused;
- quotas return 429 with the limit's name;
- the last admin can't be revoked by a plain revoke, but a compromised revoke may revoke it
  (spec A §7.5); a token revoked as compromised loses its verified marks, and so do the other
  tokens of its handle, with the cleared marks listed in the audit event.

**Acceptance (manual and sandbox e2e, `dat-sandbox-e2e` with Haiku):**
1. Alice publishes skill `alice/changelog` v1 (with a Python script) and package
   `alice/light-docs` v1, which pins it. Bob installs the package from the store and sees the
   publisher, version, digest, license, every file and "Not verified". He enables the skill and
   runs an issue locally and on a LAN worker. In both runs the lead calls the skill and its
   script runs in the container, and the transcript shows it.
2. Alice publishes `alice/changelog` v2 with a changed script, then `alice/light-docs` v2, which
   pins the new skill digest. Bob sees the package's update badge, reviews one diff that shows
   the re-pinned skill and highlights the changed script, and approves it. A run started
   before the approval finishes on package v1 with skill v1, and a new run uses both v2s.
   Separately, updating only `alice/changelog` on its own leaves what package v1 runs
   unchanged. Bob rolls back offline.
3. An admin verifies v2's digest, and Bob's view updates. Alice publishes v3, which shows as
   not verified.
4. In Chat, Bob enables `alice/changelog` mid-thread. The next reply uses it, and the reply
   shows the skill pin.
5. A skill with `hooks:` in its front matter, or with `agents/openai.yaml` dependencies, is
   refused at publish and at Git install with the named key.
6. A package with a Claude `code_reviewer` and a Codex `codex_reviewer`: the review screen
   says "instructions only" for the first and "can run scripts" for the second, and the Codex
   reviewer's transcript shows it can run the skill's script. A `shell_preprocess` skill isn't
   mounted for the Claude reviewer.
7. A Git variant of the package, which pins the skill by Git coordinates and digest (§7.3),
   installs from a Git SHA with `--expect`, and a moved tag is refused.
8. dat with no network still runs installed content. A store outage blocks only install,
   update and publish.

## 16. Design-review findings and how they are addressed

| Finding | Resolution |
|---|---|
| Claude I6 / Codex I10: "skill" is undefined, and dat agents can't use skills | Glossary (§3); the runtime (§10), with S1–S3 for the unverified CLI behaviour |
| Claude I7 / Codex C2: prompt injection into credentialed agents | The trust model (§11): fixed powers, review screen, verified per digest, review hints. Exfiltration through allowed hosts is a **stated residual risk** (§11.2); the egress cut is deferred (Q4) |
| Claude I8 / Codex I12: no immutable pinning, the integer guard, raw SHA | The digest identity (§7.2), Git by SHA plus `--expect` (§6), run pinning (§9) |
| Codex I11: catalog versus host | Hosted store with content (D9), Git as the include path (§6); offline use of installed content (§15, acceptance 8); delisting is a yank, which leaves installs in place (§8.3) |
| Claude M5 / Codex M2: license, compatibility, `deny_unknown_fields` | `license` and `min_dat` (§7.3), the two-pass parse (§7.6), LICENSE and NOTICE kept |
| Claude M6: discovery UX | Settings → Store (§12.1); org-scoped search only |
| Codex I1 / I8: separate products and authorities | Spec split (D1); one org service whose contract spec A §7.5 owns (D17), with member (`store`) and machine (`relay`) tokens that never overlap; store access never means worker authority (§5.2) |
| Skill shipping to workers (D16) | Protocol 4 content ops (§10.5) in B2b, after spec A's R1+R2 release |
| ID collisions (Claude I8, Codex I11) | Namespaced IDs (§7.1) |
| Codex I10: global host-agent installs | Non-goal (§1); mounts are per job only |
| Codex M3: "like Orca" isn't testable | The acceptance criteria in §15 replace it. Orca's immutable versions and digest-before-install are adopted |
| Chat Apply after skills, through the resent transcript | Per-thread guard, pins sent before any text (§10.4) |
| Legacy Git installs and their source record | Bare-ID exception, `ref: null`, moved aside (§6, §7.1) |
| Skill pins verified on use | §9.2, §10.5 |
| Local release metadata for offline history | Release records in `installed.json` (§7.7) |
| Git install reachable without an org | Settings → Store always shown (§12.1) |

## 17. Open questions

1. **Publisher signatures:** each dat install would generate an ed25519 key per handle, the store
   would record it, and clients would pin it per org on first sight. That would remove operator
   trust from updates. Worth it in v1.1?
2. **More than one org per install:** IDs would need the org in them (`<org>:<publisher>/<name>`).
   Wait for demand?
3. **Shared team namespaces** (`platform/…` with several publishers). v1 has one owner per name
   and no transfer.
4. **Egress for unverified content:** drop `+registry.npmjs.org` and `+repo.packagist.org` for
   runs that use any unverified package or skill? It's safer, but runs that install dependencies
   would break.
5. ~~`python3` in `dat/agent-base`~~: decided, it goes there; no separate skills image (D22).
6. **Self-hosting `dat-org`:** documented and supported like `dat-relay`, or ours only?
7. **Profiles requiring content:** should a team profile be able to say "runs use
   `alice/review-strict@sha256:…`"? That would move pins into shared config, which is out of
   scope here.
8. **Retention numbers** (access log 30 days, audit 1 year) and the default quotas (§5.6) need
   an operator cost check before the hosted launch.
