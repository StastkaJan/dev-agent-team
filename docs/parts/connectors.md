# Connectors: tickets, VC, accounts

Covers VISION parts 1 (ticket connectors), 7 (VC connectors) and 9 (accounts and connections).

## Responsibility
Adapters between dat and outside systems. They translate, they don't decide: no workflow logic,
no state transitions. Only the orchestrator calls them; their credentials never leave it.

## Connections
A connection is a named account in the profile plus a secret reference:

```yaml
connections:
  jira:      { kind: jira, url: https://acme.atlassian.net, auth: cli }   # cli | token
  bitbucket: { kind: bitbucket, workspace: acme, auth: token }
  github:    { kind: github, auth: cli }
  knowledge: { kind: knowledge, url: https://team.example/ks, auth: token }
```

Auth resolution, one function for all kinds, in this order:
1. Secret store entry for the connection (`<name>.token`, plus `email` where the API needs it).
2. Vendor CLI login: `acli` (Jira), `gh`, `glab`, `bkt`. Token read through the CLI, never stored.
3. Otherwise: error naming both ways to connect, shown on the connection and in `dat doctor`.

A repo may have its own token (Settings › Repos): `token_secret` (and `user_secret` for
Bitbucket) on its entry in the member's `config/local/<profile>/repos.yaml`, never the team
profile, naming `.env` keys `REPO_<NAME>_TOKEN`/`_EMAIL`. Everything that authenticates for that
repo (API calls, gate tokens, the Git credential helper) checks it before step 1
(`connections::resolve_for_repo`).

Connection test: `whoami` + scope check, run on save, on demand, in `dat doctor` and before a run
starts (cached for 10 min).

| Kind | whoami | Scopes needed (verify against vendor docs) |
|---|---|---|
| Jira | `GET /rest/api/3/myself` | read issues, add comments, transition |
| GitHub | `GET /user` | repo contents write, pull requests write, checks/statuses read |
| GitLab | `GET /user` | `api` (or `read_api` + `write_repository` for read-mostly) |
| Bitbucket | `GET /user` | repository write, pull request write, pipelines read |
| Knowledge | `GET /me` | member scope for the team |

Status per connection: `ok` · `expired` · `missing scope <x>` · `unreachable`. Shown in Settings →
Connections and as a chip on Runs.

## Ticket connector
```rust
trait Tracker {
    async fn search(&self, query: &Query) -> Result<Vec<Issue>>;   // assigned / tagged
    async fn get(&self, key: &str) -> Result<Issue>;               // with comments
    async fn comment(&self, key: &str, body: &Text, marker: &str) -> Result<()>;  // idempotent by marker
    async fn transition(&self, key: &str, to: &str) -> Result<()>;
}
```
- Normalized `Issue`: key, summary, description (plain text), acceptance criteria, fields,
  comments (with `by_me`), status, priority, labels, updated, url.
- Kinds: `jira` (API or `acli`), `local` (YAML files, for sandbox and tests), later `github-issues`.
- Trigger: query match (`jql`) or the trigger keyword in a comment.
- Port from `main`: `tracker.rs` (Jira, ADF ↔ text, local).

## VC connector
```rust
trait Vc {
    async fn find_pr(&self, repo: &Repo, branch: &str) -> Result<Option<Pr>>;
    async fn open_pr(&self, repo: &Repo, pr: &PrDraft) -> Result<Pr>;          // after find_pr
    async fn update_pr(&self, repo: &Repo, id: u64, pr: &PrDraft) -> Result<()>;
    async fn ci(&self, repo: &Repo, id: u64) -> Result<Ci>;
    async fn review_requests(&self) -> Result<Vec<ReviewRequest>>;
    async fn post_review(&self, repo: &Repo, id: u64, review: &Review) -> Result<()>;
    async fn feedback_since(&self, repo: &Repo, id: u64, since: i64) -> Result<Vec<Feedback>>;
    fn git_auth(&self, host: &str) -> Result<Option<GitAuth>>;   // for push, via credential helper on stdin
}
```
- Kinds: `hosted` with providers GitHub, GitLab, Bitbucket (one module, provider differences in a
  table, not three implementations); `local` (bare repos + JSON PR records, for sandbox and tests).
- Repos find their connection from `git remote` (host + workspace/owner); `connection:` on a repo
  only when two accounts share a host.
- Port from `main`: `hosted_vcs.rs`, Bitbucket parts of `vcs.rs`, `config::git_auth`,
  `git_credential`.

## Repos
```yaml
repos:
  orders-api: { remote: git@bitbucket.org:acme/orders-api.git, base: master }
```
Everything else (commands, layout, stack, UAT, variables) is optional per repo. Variables
([ADR 0028](../adr/0028-per-repo-env-variables.md)):
```yaml
repos:
  orders-api:
    env: { NODE_ENV: test, DATABASE_URL: "postgres://app@db:5432/app_test" }   # plain, shown in UI
    secret_env:                                                                 # gates + box only
      STRIPE_KEY: { secret: orders-api/stripe-test, dev_only: true }
```
`env` reaches gates, the box and agent jobs; `secret_env` reaches gates and the box only, never
an agent job's env. Reserved names (dat, model, proxy and registry variables) are refused. The GUI repo picker lists
repos the connection can see and writes this list.

## Failure modes
| Failure | Behaviour |
|---|---|
| Token expired | Connection `expired`; runs needing it fail fast at start with the fix in the message |
| Rate limited | Respect `Retry-After`; poll interval backs off; no escalation |
| API 5xx | Orchestrator step retries on its next tick; bound → escalation |
| Write-back fails at DONE | Stays a pending row in `effects` and is retried by the executor; run stays DONE |

## Decisions (decided 2026-11-10)
- Secret store: the OS keyring (Secret Service, macOS Keychain) when available; otherwise a 0600
  `.env` file (headless machines, WSL2 without a keyring), which `dat doctor` reports.
- Second tracker: GitHub Issues, reusing the GitHub connection.
