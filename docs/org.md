# dat-org: the org service

`dat-org` is the org service of the worker-relay design (spec §7.5): orgs, handles, member and
machine tokens, scopes, expiry, revocation, an audit log, and the hosted relay's admission and
usage. It has no web UI; `dat org` is its client. Tokens for people (`store`, optionally
`admin`) and tokens for workers (`relay` only) are separate: no token holds both, so a token a
relay operator sees in a connector's header can't do anything in the org.

The hosted relay ([relay](relay.md#hosted-mode-token-admission)) fetches its admission snapshot
from this service every 60 s and posts its usage here. A self-hosted relay needs none of this.

## Running it

`scripts/deploy-org-relay.sh` deploys `dat-org` and `dat-relay` to one SSH host with systemd.
It builds both in release mode, copies them with the relay service key, two units, a journald
drop-in and a Caddy example to a private staging dir under the SSH user's home
(`~/.dat-deploy.*`; hardened hosts mount `/tmp` `noexec`, which would stop the staged
installer), runs the installer there with `sudo`, and always removes the staging dir. It never
touches the TLS proxy. Run it with `--dry-run` first: that prints every command and stages
locally with a placeholder key.

```
scripts/deploy-org-relay.sh --config deploy.env --dry-run
scripts/deploy-org-relay.sh --config deploy.env
```

| Flag | Meaning |
|---|---|
| `--config <file>` | `KEY=value` lines (`HOST`, `RELAY_DOMAIN`, `ORG_DOMAIN`, `KEY_FILE`, `PREFIX`, `ETC`, `ORG_PORT`, `RELAY_PORT`; `#` comments), read as data and never sourced; flags override it. See `deploy/org-relay/deploy.env.example` |
| `--host <ssh target>` | e.g. `deploy@relay-host.example.test`; a user who may `sudo`. Required |
| `--relay-domain <name>`, `--org-domain <name>` | the two public names. Required |
| `--key-file <path>` | the relay service key on this machine, created with `dat-org admin relay-key` when missing. Required. Keep it: both services need the same key |
| `--prefix <dir>` | where `bin/` goes on the host (default `/opt/dat`) |
| `--etc <dir>` | where the key and `Caddyfile.example` go (default `/etc/dat`) |
| `--org-port`, `--relay-port` | loopback ports (defaults 8788 and 8787) |
| `--no-build` | use the binaries already in `${CARGO_TARGET_DIR:-target}/release` |
| `--dry-run` | print every command instead of running it |

What lands on the host:

| Path | Owner | What |
|---|---|---|
| `<prefix>/bin/dat-org`, `dat-relay` | root | the binaries |
| `<etc>/relay.key` | root, 0600 | the relay service key; each unit gets it as a systemd credential (`LoadCredential`), so the service users never need to read `<etc>` |
| `/var/lib/dat-org/org.db` | user `dat-org` | the org database (state directory, 0700) |
| `/var/lib/dat-relay/admission.json` | user `dat-relay` | the relay's last admission snapshot (hashes only). The unit makes `/var/lib/dat-org` inaccessible to this user |
| `/etc/systemd/system/dat-org.service`, `dat-relay.service` | root | the units: each under its own unprivileged system user, loopback only, hardened (`NoNewPrivileges`, `ProtectSystem=strict`, empty capability set, ...). `dat-org` runs with `--trusted-proxy 127.0.0.1` |
| `/etc/systemd/journald@dat.conf` | root | the journald namespace `dat`: `MaxRetentionSec=14day` and `MaxFileSec=1day`, so retention (which prunes whole files) keeps 14 days |
| `<etc>/Caddyfile.example` | root | for you to merge into the host's Caddy config |
| `/etc/systemd/system/dat-caddy-logs.service`, `dat-caddy-logs.timer` | root | enabled and started by the deploy: daily, it deletes rolled dat access logs in `/var/log/caddy` older than 14 days and empties an active one not written for 14 days. Caddy rolls and cleans only when it writes, so without it an idle site's log would outlive 14 days |

Logs: `journalctl --namespace=dat -u dat-relay` and `-u dat-org`.

### The reverse proxy

`<etc>/Caddyfile.example` is a starting point; check it with `caddy adapt` before reloading.

- The relay site is a plain `reverse_proxy` to the relay's loopback port; Caddy sets
  `X-Forwarded-For`, which the unit's `--trust-forwarded` reads.
- The org site caps request bodies at 64 KB, buffers each body in full before dat-org sees it
  (`request_buffers 64KB`), and sets `X-Forwarded-For` to exactly the client's address, which
  `dat-org serve --trusted-proxy 127.0.0.1` reads for its per-IP request cap. Without
  `--trusted-proxy` the header is ignored.
- The global `read_body 10s` timeout makes a body that trickles in never reach dat-org. Check on
  the first real deploy that it doesn't close relay WebSockets that are idle for more than 10 s
  (the file says the same).
- Both access logs roll daily and keep 14 days (`roll_interval 24h`, `roll_keep 30`,
  `roll_keep_for 336h`). Their log filter deletes `X-Dat-Relay-Secret` and `Authorization` from
  each logged request, because a room secret and a token are credentials that must never reach
  a log file. If your Caddy rejects `roll_interval`, the file shows a `logrotate` alternative.
  Caddy rolls and cleans a log only when it writes to it, so the deploy's `dat-caddy-logs.timer`
  ages the logs out daily whatever the traffic; keep the file's log paths (`/var/log/caddy/dat-*.log`).
  Precisely: a rolled file is deleted 14 days after it was rolled (its name's timestamp for
  Caddy, its modification time for the timer; compressing it sets that time again), so an entry
  lives up to 14 days plus the time until its file rolled (about a day on a site with traffic),
  plus up to a day until the next daily run. An active file nobody wrote to for 14 days is
  emptied. The journald namespace prunes whole files, at most a day each, so a service log
  entry lives up to about 15 days (`MaxRetentionSec=14day`, `MaxFileSec=1day`).

### Operator commands

These work on the database file directly, so run them on the host as the service user:

```
sudo -u dat-org /opt/dat/bin/dat-org admin --db /var/lib/dat-org/org.db create-org acme --handle admin
```

| Command | What it does |
|---|---|
| `create-org <name> [--handle h]` | creates an org and prints its first admin token once (handle `admin` by default). Hand it over out of band |
| `list-orgs` | id, name, created and live tokens of every org |
| `reset-admins <org>` | break glass: revokes every admin token of the org (id or name) and prints one new admin token under a fresh handle `admin-reset-<yyyymmdd>-<n>`. Confirm the org's identity out of band first |
| `delete-org <org> --yes` | deletes the org and every row it owns, at once |
| `quotas <org> [--set name=value]` | prints the org's relay quotas as JSON, after setting any `--set` |
| `relay-key <path>` | writes a new relay service key to a new file (0600). Not needed on a host: the deploy script makes the key |

`admin` also takes `--create` (with `--db`) to make the database when it is missing, for a first
`create-org` before `serve` ever ran, and `--db` is required by every action but `relay-key`.
`dat-org serve --listen <addr> --db <file> [--relay-key-file <file>] [--trusted-proxy <ip>]` is
what the unit runs; without a relay key file the relay endpoints answer 404.

## Tokens for people

An org admin mints the first token of a new handle; everyone else manages their own.

```
dat org token create --handle alice --out alice.token   # admin; add --admin for another admin
dat org login --url https://org.example --token-file alice.token   # on alice's laptop
dat org whoami
```

`login` checks the token with the service and links the install to that org (`-` as the file
reads the token from stdin). A token file is read, never put on a command line. Without `--out`,
`token create`, `token self` and `token recover` print the token once; it is not shown again.
`--expires YYYY-MM-DD` sets the last UTC day a token works; there is no default expiry.

**Rotation.** There is no in-place rotation: mint the successor, then revoke the old token.

```
dat org token self --out new.token             # another token for your own handle
dat org login --url https://org.example --token-file new.token
dat org token list                             # your handle's live tokens (an admin sees the org's; --all adds revoked and expired)
dat org token revoke <old id>
```

**Recovery.** A member handle with no live token (lost, expired or revoked) can't mint its own.
An admin runs `dat org token recover --handle alice [--admin] --out alice.token`. It is refused
while the handle holds a live token, and is written to the audit log.

**Compromise.** `dat org token revoke <id> --compromised` (admin) revokes every live token of
that token's handle, because a stolen token can mint successors; it lists them and asks `y/N`
(`--yes` skips the question). It reads only that handle's live tokens, so it works however many
tokens the org has. A handle holds at most 20 live tokens: `token self` past that is refused
(`too_many`) until `dat org token revoke` retires one. On a machine token it revokes that token only. If it leaves the org
with no admin, the operator runs `dat-org admin reset-admins <org>` (break glass above), the new
admin revokes the leaked token with `--compromised`, and the real admins get their handles back
through recovery with `--admin`. A plain revoke of the org's last live admin token is refused.

Other commands: `dat org logout [--forget]` deletes the token (`--forget` also unlinks the org),
`dat org usage [--from d] [--to d]` (admin) shows relay bytes and splices per token per day, and
`dat org audit [--since d]` (admin) shows token and recovery events. Most take `--json`.

## Tokens for workers

A worker's relay token is a machine token (scope `relay` only, handle `machine-<name>`). The
worker needs no `dat org login`.

```
dat org token create --handle desk-pc --machine --out desk.token   # an admin, on their laptop
# copy desk.token to the worker, then on the worker:
dat --root /home/owner/dat-worker worker connector relay init wss://relay.example --token-file desk.token
```

The hosted relay needs no `--allow-room`: the token admits the room. `relay init` stores the token
in `data/worker/relay.json` (0600) and prints a line `delete <file>: the token now lives in
relay.json`; delete the file. To replace the token (expiry, revocation, 4411), an admin mints
a new one for the same machine handle and the owner runs `dat --root <worker root> worker
connector relay token --token-file new.token`: the room and its secret stay, so the pairing is
untouched. `relay show` prints the token's id and expiry and the last relay event. See
[workers](features/workers.md#paired-workers-no-ssh) for the pairing steps.

## Data kept and privacy

- **The org service** keeps org names, handles and token metadata (ids, scopes, creation,
  expiry, last use, revocation; only a token's SHA-256, never the token). It holds no emails,
  passwords or names, unless you pick a name as a handle.
- **Relay usage** (bytes in, bytes out and splices per token, room prefix and UTC day) is kept
  for 13 months.
- **The audit log** is kept for 1 year.
- **Relay and proxy logs** are kept for 14 days and contain IP addresses. This is personal
  data by IP only. The 14 days count from when a log file rolls (daily) or, for journald, from
  its daily file's end, so an entry can live up to about 15-16 days (see the reverse proxy above).
- **Deleting an org** (`delete-org`) removes its rows at once. **Rotate backups of `org.db` within
  30 days**, so deleted data is gone from them too.

What a relay operator sees: both ends' IP addresses, room ids and connection ids, the room secret
(`X-Dat-Relay-Secret`) and the machine token in the request headers, when connections open and
close, byte counts and rates per splice, and the size and timing of every message. Payloads are
never visible: traffic is Noise end to end with keys pinned at pairing. The relay can refuse or
drop connections (availability), and spend the quota of a token it has seen; that token has the
`relay` scope only, so it gains nothing in the org. The Caddy log filter above keeps the secret
and the token out of the proxy's own logs.
