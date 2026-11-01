# dat-relay

`dat-relay` lets a paired phone reach a host with no tailnet or LAN path. It forwards Noise
ciphertext between the host and the phone and nothing else: it can't read traffic, can't
impersonate either side, and knows only a random room id. Pairing, device auth and revocation
are unchanged and happen end to end.

Run it on any small server (a VPS) behind a TLS reverse proxy. It speaks plain WS.

```
dat-relay serve --listen 127.0.0.1:8787
```

| flag | default | meaning |
|---|---|---|
| `--listen <addr>` | required, repeatable | where to listen |
| `--max-rooms` | 1000 | hosts with a control socket at once |
| `--max-pending` | 8 | phones waiting for the host, per room |
| `--max-per-ip` | 32 | open sockets per client IP |
| `--splice-timeout` | 10 | seconds a phone waits for the host to dial in |
| `--idle` | 180 | seconds without traffic before a pair is closed |
| `--trust-forwarded` | off | take the client IP from the last `X-Forwarded-For` entry |

Over a limit the relay closes with 4429 `busy`. Behind a proxy every connection comes from the
proxy's address, so pass `--trust-forwarded` (and make sure the proxy sets `X-Forwarded-For`,
as Caddy and the nginx snippet below do) or the per-IP limit applies to everyone together.
Never pass it when the relay is reachable directly: a client could then pick its own IP.

The relay logs one line per room event to stderr (host connected, phone waiting, spliced,
closed). Rooms appear as a 6-character prefix, and payloads are never logged.

## systemd

`/etc/systemd/system/dat-relay.service`:

```ini
[Unit]
Description=dat-relay
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/dat-relay serve --listen 127.0.0.1:8787 --trust-forwarded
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

```
sudo systemctl daemon-reload && sudo systemctl enable --now dat-relay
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
`--trust-forwarded` needs. Keep `proxy_read_timeout` above the relay's `--idle` ping interval
(the host and phone ping every 30 s).
