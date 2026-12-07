# 0023. Private registries through the credentialed mirror

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-15
- Deciders: Jan Šťástka (agent-drafted)

## Context
Repos that install packages from a private registry (npm scope, cargo registry, PyPI index) need a
credential at `setup` and in gates. Runtimes hold no credentials and reach registries only through
the read-only caching mirror (threat model #1, #2), and boxes get only dev/test secret files. So
today a private dependency means either a real registry token in the box, where the agent can read
it, or `network: open` plus that token ([ADR 0020](0020-box-open-network-mode.md)).

## Decision drivers
- Q1 security: no tracker, VC or registry credential inside a runtime.
- Repos with private dependencies must run `setup` and gates.
- One place holds outbound credentials, as the proxy does for the model credential.

## Considered options
1. The mirror holds a read-only token per private upstream and serves those packages to the jobs of
   repos that list the upstream. The runtime sees an unauthenticated mirror URL.
2. A dev-only registry token as a box `files:` secret.
3. Install dependencies outside the runtime (on the host) and mount them in.

## Decision
Option 1. Option 2 puts a credential with read access to the whole private registry where the agent
has a shell. Option 3 breaks when the agent edits a manifest (setup reruns on the dependency stamp)
and runs install scripts on the host.

Rules:
- Upstreams are declared in the profile's repo entry (`registries:` with scope or crate/index name,
  upstream URL, secret name), never in the worktree.
- The token is in the member's secret store (`registry.<name>.token`), read-only scope, loaded by
  the mirror only. It never appears in runtime env, mounts, logs or events.
- The mirror authenticates each request by the job's proxy key and serves a private upstream only
  to jobs of repos that declare it.
- The mirror stays read-only: publish, yank and other write calls are refused for every upstream.
- Git dependencies (`git+ssh://`, cargo `git =`) are not covered: they must be published to the
  private registry. Revisit when a team needs them.

## Consequences
- Good: private dependencies work with `proxy` networking; no registry credential in runtimes.
- Bad: the agent can read any private package that its repo's upstreams serve, through the mirror,
  and send it to the model provider (ADR 0012). Scoping the token to the packages the repo needs
  limits this.
- Bad: the mirror gains per-upstream auth and per-job access checks.

## Confirmation
Tests (threat model #25): runtime env and mounts of a repo with a private upstream contain no
registry token; a job of a repo without the upstream gets 403 for its packages; a publish request
through the mirror is refused; `registries:` in a worktree file is ignored.

## Corrections (2026-12-05)
The context above misdescribes `main` (and so `refactor`, which starts from it):
- There was no caching mirror. Gate containers and `proxy` boxes reach the public registries
  (`registry.npmjs.org`, `registry.yarnpkg.com`, `repo.packagist.org`, `gates::REGISTRIES`) and
  the repo's `egress:` hosts directly, through dat-proxy's CONNECT allowlist, unauthenticated.
- Private dependencies came from `setup_host`: a command run on the member's machine in the
  worktree before `setup`, with the app's login for the repo's provider (Settings → Secrets,
  else the gh/glab login) as `GITHUB_TOKEN`/`GITLAB_TOKEN`. That keeps the token out of
  runtimes but runs on the host, so such a repo can't run on a worker, can't have a `stack`,
  and must not run package scripts. Boxes use `files:` secrets or `network: open`.

Built on `refactor` (2026-12-05): the mirror is part of dat-proxy, not a new service. It
listens on port 3129 for plain-HTTP `GET`/`HEAD` of `/<proxy key>/<registry>/<path>` and
forwards over HTTPS to that registry's upstream with its credential (HTTPS through CONNECT can't
carry an added header without TLS interception). dat writes the job's credentials to
`data/proxy/allow/<key>.registries` (mounted only into dat-proxy) from the secret the
`registries:` entry names (`{name, kind: npm|composer, url, secret, scope?}`), only for repos
that declare it; an unknown key gets 403, an undeclared registry 404, any other method 405.
Metadata URLs are rewritten to the mirror and the credential is redacted from bodies. It does
not cache. Gate containers get the mirror URL by env (`npm_config_registry`,
`npm_config_@scope:registry`, `DAT_REGISTRY_<NAME>`); composer has no env for repositories,
so a composer setup command adds `$DAT_REGISTRY_<NAME>` with `composer config`. Not yet: boxes
(`stack` + `registries:` is refused), lockfile URLs on a private host for scoped npm
registries and composer, and cargo/PyPI kinds.
