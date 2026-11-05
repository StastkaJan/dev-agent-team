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
prefix, and payloads are never logged.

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

A worker connector (`dat worker connector`) is a room owner too. It owns its room on `/v1/room` (data sockets on `/v1/room/<id>`), and laptops dial `/v1/dial/<room>`. On the worker, `dat --root <worker root> worker connector relay init <url>` makes the secret and prints the `--allow-room <room>` line to add to the relay's allow-list; `dat --root <worker root> worker connector relay show` prints it again. A worker's room secret is its own: never reuse `dat remote`'s on the same machine, or the two owners replace each other (4409). The relay only forwards bytes; laptops pin the worker's key.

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
