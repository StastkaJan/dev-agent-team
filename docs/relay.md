# dat-relay

`dat-relay` lets a dialer reach a room owner with no tailnet or LAN path. A room owner is a
`dat remote serve` host (old paths) or a worker connector (new paths); a dialer is a paired
phone or a laptop. The relay forwards Noise ciphertext between the owner and the dialer and
nothing else. It receives the owner's relay secret on the owner's sockets (that's what owns a
room), but it can't read traffic or impersonate either side: pairing, device auth and
revocation are unchanged and happen end to end. The relay doesn't know or care whether a room
is a phone host or a worker.

| New path | Old path (kept forever) | Who |
|---|---|---|
| `GET /v1/room` | `GET /v1/host` | the room owner's control socket |
| `GET /v1/room/<id>` | `GET /v1/host/<id>` | the room owner's data socket for one dialer |
| `GET /v1/dial/<room>` | `GET /v1/phone/<room>` | a dialer (laptop or phone) |

Both families reach the same code. The phone host and phones keep the old paths, so they also
work against an older relay.

Run it on any small server (a VPS) behind a TLS reverse proxy. It speaks plain WS.

```
dat-relay serve --listen 127.0.0.1:8787 --allow-room <room>
```

On a relay for yourself (a personal VPS), always pass the allow-list: `--allow-room <room>`
for each of your room owners (`dat remote relay show` on the host prints the room and the
flag). Without one the relay is open: any owner may register a room on it and use your
bandwidth, and it logs `open relay: any host may register a room (use --allow-room)` at
start.

| flag | default | meaning |
|---|---|---|
| `--listen <addr>` | required, repeatable | where to listen |
| `--max-rooms` | 1000 | room owners with a control socket at once |
| `--max-pending` | 8 | dialers waiting for the owner, per room |
| `--max-per-ip` | 32 | open sockets per client IP |
| `--splice-timeout` | 10 | seconds a dialer waits for the owner's data socket |
| `--idle` | 180 | seconds a leg of a pair may be silent (pongs count) before the pair is closed |
| `--trust-forwarded` | off | take the client IP from the last `X-Forwarded-For` entry |
| `--allow-room <room>` | none (open) | only this room may register; repeatable |
| `--allow-rooms-file <path>` | none | rooms that may register, one per line, `#` comments; re-read on `SIGHUP` |
| `--admission-url <url>` | none | hosted mode: owners need an org token from this snapshot (`https://<org>/v1/relay/admission`, or `http` on loopback). Needs `--admission-key-file` and `--state-dir`; excludes `--allow-room`, `--allow-rooms-file`, `--room-rate` and `--room-bytes-per-day` |
| `--admission-key-file <path>` | none | the relay service key (`dat-org admin relay-key`); the file's content, trimmed, is the key, and it is never printed |
| `--state-dir <dir>` | none | where `admission.json` lives (created 0700) |
| `--room-rate <size>` | none (no limit) | per-room rate in bytes/s with a burst of 8x: bytes, or `K`, `M` or `G` (binary, uppercase), e.g. `8M`; more than 0; self-hosted only |
| `--room-bytes-per-day <size>` | none (no cap) | per-room bytes per UTC day, same size syntax, e.g. `10G`; more than 0; self-hosted only |

With an allow-list, an owner whose room isn't on it is closed with 4403 `room not allowed` (a
`dat remote serve` host logs `the relay doesn't allow this room: add --allow-room <room> on
the relay` once and retries every 30 s), and a dialer for such a room gets 4404 `host
offline`. Removing a room and reloading (`systemctl reload dat-relay` or `kill -HUP`) drops
its sockets at once, with no restart: the owner's control and data sockets close with 4403
`room not allowed`, and its dialers, waiting or connected, with 4404 `host offline`. A file
that doesn't parse on `SIGHUP` keeps the previous list (the relay logs why).

A rooms file that parses but is truncated or empty when `SIGHUP` arrives drops every room it no
longer lists, which can be all of them. Write the file atomically before the signal: write a
temp file next to it, then rename it over the old one.

Over a limit the relay closes with 4429 `busy`. A client counts as its IPv4 address, or its /64
for IPv6. Two limits apply before the WebSocket upgrade, where there is nothing to send a close
code on: the open-socket cap per TCP peer and at most 4 upgrades in progress per TCP peer (256
across all peers). A connection refused there is just dropped (the TCP connection closes, no
close code).

Run it behind a reverse proxy. Behind one, the per-IP caps can only count the client after the
upgrade (from `X-Forwarded-For`), so the upgrade-in-progress cap is off; the proxy is the place
to limit slow or half-open connections.

Behind a reverse proxy every connection comes from the proxy's address. Pass `--trust-forwarded`
so the client IP is the last `X-Forwarded-For` entry, and make sure the proxy sets that header
(Caddy and the nginx snippet below do). If the proxy doesn't set it, everyone falls into one
bucket: the proxy's address. Without a proxy, `--trust-forwarded` must be off: a client could
otherwise pick its own IP.

The relay logs one line per room event to stderr (host connected, host replaced, phone waiting,
spliced, pair closed, splice timeout, room dropped by reload). Rooms appear as a 6-character
prefix, and payloads are never logged. A pair that ends logs `pair closed: <why>, <n> B to
owner, <n> B from owner`: the bytes forwarded each way, which is the self-hosted relay's only
byte counter.

## Rooms and secrets

Use one secret per room owner. Two owners with the same secret share one room and take turns:
each new control socket replaces the other's (4409), and dialers reach whichever is
registered.

If the room leaks (a pairing code shared too widely) or a revoked phone keeps knocking, give the
host a new secret and room: `dat remote relay init --force <url>`, update the relay's
allow-list, `systemctl --user restart dat-remote`, and re-pair every phone (`dat remote pair`).

`dat remote relay init <url>` makes a 32-byte host secret (base64url, 43 chars) and keeps it in
the profile. The owner dials its control and data sockets (`/v1/host` and `/v1/host/<id>` for
`dat remote serve`, `/v1/room` and `/v1/room/<id>` for a worker connector) with the secret in
the request header `X-Dat-Relay-Secret`. The relay derives the room as
`base64url(SHA-256(secret)[..16])` (22 chars). Dialers get only the room and use
`/v1/phone/<room>` (phones) or `/v1/dial/<room>`. Every dialer you ever paired knows the room,
so a room id alone can't take over the owner's control socket; it only lets someone queue as a
dialer, which the per-room limits cap and the Noise handshake rejects. The secret travels in a
header, not the path, because reverse proxies log request lines by default. Caddy and nginx
pass custom request headers through unchanged by default; just don't add that header to an
access log format.

### Worker connectors

A worker connector (`dat worker connector`) is a room owner too. It owns its room on `/v1/room` (data sockets on `/v1/room/<id>`), and laptops dial `/v1/dial/<room>`. On the worker, `dat --root <worker root> worker connector relay init <url>` makes the secret and prints the `--allow-room <room>` line to add to a self-hosted relay's allow-list (on the hosted relay: `relay init <url> --token-file <f>`, see below, and no allow-list); `dat --root <worker root> worker connector relay show` prints it again. A worker's room secret is its own: never reuse `dat remote`'s on the same machine, or the two owners replace each other (4409). The relay only forwards bytes; laptops pin the worker's key.

### Hosted mode (token admission)

The hosted relay is one instance (spec §7.4): its quota counters have a single enforcer, and
several instances are a follow-up. Do not run two against one org.

```
dat-relay serve --listen 127.0.0.1:8787 --trust-forwarded \
  --admission-url https://org.example/v1/relay/admission \
  --admission-key-file /etc/dat-relay/key --state-dir /var/lib/dat-relay
```

The key file holds the relay service key as text, 43 base64url characters (from `dat-org admin relay-key`); leading and
trailing whitespace is trimmed and an empty key is refused. The URL must be `https` (plain
`http` only to `127.0.0.1`, `[::1]` or `localhost`), carry no credentials, query or fragment,
and end with `/v1/relay/admission`. The relay never follows a redirect with the key.

- **Who needs a token.** A room owner needs a `relay` machine token, sent as
  `Authorization: Bearer <token>` next to the room secret. `dat worker connector` sends it from
  its `relay.json`. Dialers need none.
- **Snapshot.** Every 60 s the relay fetches the live `relay` tokens from the org service and
  compares tokens by SHA-256; it never stores one. Each good snapshot is written to
  `<state-dir>/admission.json` (0600, hashes only, with its fetch time), so a restart during a
  short outage still admits. A file that doesn't parse is moved aside to
  `admission.json.broken-<unix time>` and the relay starts without a snapshot. Entries with a
  malformed token id or org, or with a zero quota, are dropped, each logged once.
- **A new token.** A registration with a well-formed token the snapshot doesn't hold (one minted
  after the last fetch) makes the relay fetch at once instead of waiting for the next 60 s
  tick, and the registration waits up to 5 s for that fetch before it is answered (4411 if the
  token is still unknown). At most one such fetch starts per 10 s, shared by every caller, so a
  flood of unknown tokens can't hammer the org service; within those 10 s an unknown token is
  refused at once unless the fetch it asked is still under way. A token the snapshot knows as
  expired, a malformed one, data sockets and the 4412 rules below are unchanged.
- **Outage.** The relay keeps admitting from the last good snapshot for 10 minutes after its
  fetch time. After that a new room registration gets 4412 `admission unavailable`; rooms
  already open stay open and keep taking new pairs. A token past its expiry is refused, and its
  rooms closed, even with a stale snapshot.
- **Revocation.** A revoked token is absent from the next snapshot, so within 60 s while the
  relay can reach the org service; its rooms close with 4411 and their dialers with 4404. While
  it can't, a revoked token can still register rooms for at most 10 minutes after the last good
  snapshot, and a room it already holds stays open until the relay fetches a snapshot again.
  Relay admission is availability only: the worst case is relay bytes, never authority on a
  worker.
- **Takeover.** A newer control socket for a room replaces the older (4409 `replaced`) only
  when its token belongs to the same org, as in a token rotation; a token of another org gets
  4409 `room held by another org` and the current owner keeps the room. A pair belongs to the
  token its owner data socket presented: revoking the old token after a rotation leaves pairs
  answered with the new token open.
- **Quotas** (set per org in the org service; defaults):

  | Limit | Default | Over it |
  |---|---|---|
  | Rooms per token | 2 | new control socket closed 4402 `quota: rooms per token` |
  | Rooms per org | 20 | 4402 `quota: rooms per org` |
  | Spliced pairs per room | 16 (pending stays 8) | dialer closed 4429 `busy` |
  | Rate per room | 8 MiB/s sustained, 64 MiB burst | no refusal: the relay reads the faster leg more slowly; a registration applies its token's current rate to the room at once, pairs already open and messages already waiting included |
  | Dials per room per source IP | 30 a minute, at most 4 pending | dialer closed 4429 `busy` |

  A room counts against both room quotas while it is registered or any of its pairs is still
  open, so closing a control socket doesn't free its room while the pairs go on. Byte volume
  is recorded, not capped. An admitted owner's sockets count against its token, not
  its IP, so several workers behind one NAT don't exhaust the per-IP cap; unauthenticated
  sockets keep the per-IP cap.
- **Usage.** Every 60 s the relay posts cumulative counters per token, 6-character room prefix
  and UTC day (bytes in, bytes out, splices) to `POST <org>/v1/relay/usage`; the service keeps
  the maximum per relay, so a retry never double counts. Counters are saved with the snapshot
  and survive a restart. Only the room prefix leaves the relay. Today is posted first, and only
  when it changed; a day whose post fails waits 1, 2, 4 ... rounds (at most 16) without holding
  back the others; a 413 halves the batch; a 400 drops that batch. A day holds at most 10 000
  room counters, not counting overflow counters: past that, each token's other rooms count
  under one more counter with the prefix `------`. Room and overflow counters together are at
  most 20 000 a day; past that, a token with no counter that day isn't counted (logged once).
  At most 32 unsent days are kept, the oldest dropped with a log line. `admission.json` is
  read only when it is a regular file of at most 256 MiB (else it is set aside unread); a
  saved unsent day over 20 000 counters is dropped whole. Because the service keeps the
  maximum per (relay, token, prefix, day), a relay must never post a lower cumulative value
  for a day: a saved today is kept whatever its size (its counters go on from their values;
  only new keys are refused past the caps), and if the clock steps back into one of the two
  latest days the service already stored, that day's counters continue from what was stored
  (these two days are saved in `admission.json` too).

Close codes the relay sends in this mode: 4402 `quota: rooms per token` or `quota: rooms per
org`, 4409 `room held by another org` (or `replaced`), 4411 `token invalid, expired or
revoked`, 4412 `admission unavailable` (not the owner's fault; the connector retries every
60 s), and 4429 `busy` (a token's sockets at their cap; dialers over a quota). 4401 is the
end-to-end code for an unknown device and is never the relay's.

### Running the hosted pair

The hosted relay and the org service it asks run as a pair on one host, each under its own system
user. [org](org.md) has the details; the short version:

- `scripts/deploy-org-relay.sh --config deploy.env --dry-run`, then without `--dry-run`, installs
  `dat-org.service` (user `dat-org`, database `/var/lib/dat-org/org.db`) and `dat-relay.service`
  (user `dat-relay`, state `/var/lib/dat-relay`, which can't read `/var/lib/dat-org`), both on
  loopback. They get the relay service key as a systemd credential (`LoadCredential`) from
  `<etc>/relay.key`, so no unit reads `<etc>` itself.
- The relay unit runs `dat-relay serve --listen 127.0.0.1:8787 --trust-forwarded --admission-url
  http://127.0.0.1:8788/v1/relay/admission --admission-key-file ... --state-dir /var/lib/dat-relay`
  (`http` is allowed because it is loopback). The org unit runs `dat-org serve --listen
  127.0.0.1:8788 --db ... --relay-key-file ... --trusted-proxy 127.0.0.1`.
- Behind Caddy (`<etc>/Caddyfile.example`): the org site caps bodies at 64 KB, buffers each body
  whole (`request_buffers`), and sets `X-Forwarded-For` to the client's address for
  `--trusted-proxy`. The global `read_body 10s` makes slow bodies never reach dat-org; check on
  the first deploy that it doesn't cut relay WebSockets that are idle for more than 10 s. The
  log filter deletes `X-Dat-Relay-Secret` and `Authorization`, so no credential is logged. Logs
  roll daily and are kept 14 days (`roll_interval 24h`, `roll_keep 30`, `roll_keep_for 336h`, and
  the deploy's daily `dat-caddy-logs.timer` for a site that stops writing); the journald
  namespace `dat` keeps 14 days too (`MaxRetentionSec=14day`, `MaxFileSec=1day`). Both count
  the 14 days from a file's roll or end, not from each entry, so an entry can live up to about
  15-16 days (an idle site's file: until 14 days after its last write; see [org](org.md)).
- A worker owner needs only a machine token from an org admin (`dat org token create --handle
  desk-pc --machine --out desk.token`) and `dat worker connector relay init wss://relay.example
  --token-file desk.token`. There is no `--allow-room` on the hosted relay: the token admits the
  room.

#### What the worker's owner sees

`dat --root <worker root> worker connector relay show` prints the relay URL, the room, the token's
id and expiry (never the token or the room secret) and the last relay event. After a close it
adds a `fix:` line for the codes below. The laptop sees none of these: for every one of them the
worker is just "worker offline" there (spec §8), so the owner looks on the worker.

| Event | Meaning | What to do |
|---|---|---|
| `closed 4411` | the token is invalid, expired or revoked | an org admin mints a new machine token; then `relay token --token-file <f>` on the worker (the connector retries every 5 min, every 15 s in the 2 min after a token is stored) |
| `closed 4412` | the relay can't reach its org service | nothing: the connector retries every 60 s |
| `closed 4402` | too many rooms for this token or org | stop another connector using the token, or ask an org admin |

`dat --root <worker root> worker connector relay token --token-file <f>` replaces the token and
keeps the room and its secret, so the laptop's pairing is untouched. It records when the token was
stored (`token_set_at` in `relay.json`, as `relay init --token-file` does): for 2 minutes after,
a 4411 is retried every 15 s instead of every 5 min, in case the relay hasn't fetched the new
token yet (it fetches one it doesn't know at once, at most once per 10 s). It restarts the user unit
`dat-worker-connector` only when the unit serves this root; otherwise restart the connector yourself. A token with an
expiry warns 14 days ahead: `dat worker status` on the laptop appends `relay token valid through <day>`
(`relay token expired after <day>` once it stops working; the day is the last UTC day the token works, the one `--expires` named) to the worker's line, and Settings, Workers shows the same
with the command to run.

Manual check (acceptance 7): an admin runs `dat org token revoke <id>` for the worker's token.
Within about 60 s the laptop shows the worker offline, and `relay show` on the worker prints
`closed 4411` with its `fix:` line. Mint a new machine token, run `relay token --token-file` on
the worker, and the same room and the same pairing work again, with no re-pairing.

### Self-hosted limits

`--room-rate` sets a per-room token bucket (sustained bytes/s, burst 8x) shared by every pair
of the room: the relay reads the faster leg more slowly. `--room-bytes-per-day` caps a room's
forwarded bytes per UTC day: over it the room's pairs close (4429 `busy` to the dialer, 4402
`quota: room bytes per day` to the owner) and no dialer is taken (4429) until UTC midnight. The
relay keeps only the current day's byte records, for at most 100 000 rooms, and never drops
one before the day ends; once full, a room without a record counts as at its cap (4429 to
dialers) until UTC midnight. Both are off by default
and refused together with `--admission-url`. Sizes are plain bytes or a number with an
uppercase `K`, `M` or `G` suffix (binary: `8M` is 8388608); lowercase suffixes are refused.

## systemd

`/etc/systemd/system/dat-relay.service`:

```ini
[Unit]
Description=dat-relay
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/dat-relay serve --listen 127.0.0.1:8787 --trust-forwarded --allow-rooms-file /etc/dat-relay/rooms
ExecReload=/bin/kill -HUP $MAINPID
Restart=always
RestartSec=2
DynamicUser=yes
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

`/etc/dat-relay/rooms` (one room per line, from `dat remote relay show`):

```
# my desktop
AAAAAAAAAAAAAAAAAAAAAA
```

```
sudo systemctl daemon-reload && sudo systemctl enable --now dat-relay
# after editing /etc/dat-relay/rooms:
sudo systemctl reload dat-relay
```

## Caddy

Caddy proxies WebSocket upgrades and sets `X-Forwarded-For` by default:

```
relay.example {
    reverse_proxy 127.0.0.1:8787
}
```

## nginx

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 443 ssl;
    server_name relay.example;
    # ssl_certificate / ssl_certificate_key as usual.

    location / {
        proxy_pass http://127.0.0.1:8787;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_read_timeout 300s;
        proxy_send_timeout 300s;
    }
}
```

`X-Forwarded-For $remote_addr` replaces any client-supplied value, which is what
`--trust-forwarded` needs. Keep `proxy_read_timeout` above the longest quiet stretch you expect.
The relay pings the owner's control socket and both legs of every pair every `--idle`/3
seconds (60 s by default), and a phone host and its phone ping each other end to end
(encrypted, every 30 s), so a live connection is never quiet for long.
Setting it to `--idle` or more is safe.
