# LAN workers

[← Features](README.md)

## What it does

- Pin a run to another PC over ssh; add, set up, check, drain, remove from the app or `dat worker`.
- Worker daemon speaks JSON lines through `ssh <worker> dat worker rpc`; git travels through a tunnel.
- Or pair a PC that has no SSH access and no open ports: its connector holds a room on a `dat-relay`, and the laptop dials it there (or directly on the LAN).

## Flow charts

### LAN worker setup and use

```mermaid
flowchart TD
  A[dat worker add: user@host, dat dir, jobs] --> S[dat worker setup over ssh<br/>copy dat, build images, start daemon<br/>never sudo]
  S --> C[dat worker check: handshake + remote doctor]
  C --> RDY[worker ready]
  RDY --> PIN[start run with --worker or ctx.worker]
  PIN --> RE[RemoteExecutor: JSON lines over ssh dat worker rpc]
  RE --> D[worker daemon runs agent / gate containers]
  D -->|git over tunnel, results| RE
  RDY --> DR[drain: no new runs, current finish]
  DR --> RM[rm: refused while unfinished runs use it]
```

### Paired workers (no SSH)

```mermaid
flowchart TD
  subgraph W[On the worker]
    W1[loginctl enable-linger; connector.listen = LAN address, optional] --> W2[images built once, on the worker itself<br/>temporary loopback entry + dat worker setup, entry removed]
    W2 --> W3[dat --root WORKER_ROOT worker connector relay init wss://relay.example<br/>allow the printed room on the relay]
    W3 --> W4[dat --root WORKER_ROOT worker connector --systemd<br/>reports: linger is on]
    W4 --> W5[dat --root WORKER_ROOT worker pair: code, waits for y]
  end
  subgraph L[On the laptop]
    L1[dat worker add NAME --pair CODE<br/>or Settings, Workers, Pair a worker] --> L2[fingerprint shown]
  end
  W5 --> L1
  L2 -->|owner compares and answers y| OK[entry saved; row shows via relay or via direct]
  OK --> USE[start run with --on NAME, as with any worker]
```

On the worker, as the user that will own it. The examples use the worker root `/home/owner/dat-worker`, the relay `wss://relay.example` and the name `desk-pc`. Commands that act on the worker itself (`connector`, `pair`, `controllers`) name its root with `--root`; the image build in step 3 runs from the bundle checkout instead, so don't set `DAT_ROOT` for the whole shell:

1. `loginctl enable-linger $USER`, so the units survive a logout and start at boot.
2. Optional, for the direct path: set `connector.listen` in `/home/owner/dat-worker/config/local/worker/profile.yaml` to the worker's LAN address, for example `["192.168.1.20:7790"]`.
3. Build the images once, on the worker itself, with no SSH from the laptop. You need a checkout of the same dat bundle as the laptop's on the worker (here `~/dev-agent-team`, with the laptop's profile `<profile>`):
   1. In that checkout, add a temporary loopback entry to `config/local/<profile>/profile.yaml`:
      ```yaml
      workers:
        desk-pc-setup:
          root: /home/owner/dat-worker
          command: [dat, worker, rpc, --root, /home/owner/dat-worker]
      ```
   2. From that checkout: `dat worker setup desk-pc-setup`. It checks Docker, Sysbox, git and the mount, builds the images in `/home/owner/dat-worker` and starts its daemon.
   3. Remove the temporary entry: `dat worker rm desk-pc-setup`.

   `dat worker setup --local` replaces these steps once it arrives with self-update (R2).
4. `dat --root /home/owner/dat-worker worker connector relay init wss://relay.example`. It prints the room and an `on the relay: --allow-room <room>` line; add that room on a self-hosted relay (see [relay](../relay.md)).
5. `dat --root /home/owner/dat-worker worker connector --systemd`. It installs and starts the connector unit (and the worker unit if missing) and says whether linger is on.
6. `dat --root /home/owner/dat-worker worker pair`. It prints a 5-minute code and waits for the owner's `y` once the laptop shows its fingerprint.

On the laptop: `dat worker add desk-pc --pair <code>`, or Settings, Workers, **Pair a worker...**. The fingerprint appears there; read it to the owner, who compares it and answers `y` on the worker. Then use the worker like any other (`--on desk-pc`, `run_on`).

Later: `dat --root /home/owner/dat-worker worker pair --endpoints` on the worker prints a code with no secret in it, and `dat worker add desk-pc --update-endpoints <code>` takes the new room or address. `dat --root /home/owner/dat-worker worker pair --replace` pairs another laptop and revokes the current one. `dat worker rm desk-pc` unpairs best effort.

### Supported envelope

A paired worker works inside these numbers. Anything beyond them fails explicitly.

- The link: 1 Mbit/s each way and 300 ms round trip at the floor.
- A first code sync: up to about 500 MiB of pack at 5 Mbit/s or more, inside the 30 minute fetch limit.
- Blobs: up to 256 MiB, with deadlines that scale with the size.
- 2 GiB per tunnel.
- `stack.history_depth` (default 20) is the knob for a first sync on a slow link: lower it.

Stated limits:

- At the 1 Mbit/s floor, four concurrent 64 MiB uploads share the link and exceed their per-transfer scaled deadline; a fifth, small upload still waits for a slot and finishes. Parallel big uploads on a very slow link may fail and retry.
- A relay is trusted for availability only. A hostile relay can turn an outage into a false "no longer accepts this laptop" escalation, but it never gains authority on the worker: the worker's key is pinned and the traffic is end-to-end encrypted.

Not in this release: `dat worker setup --local` from a release and self-update of a paired worker (R2), hosted relays and tokens (R3). A worker on another protocol version is reported as needing an update by its owner ("runs dat from a checkout without self-update").

### What the laptop shows

| Laptop shows | Means | What to do |
|---|---|---|
| "worker offline" or "(relay unreachable)" | Worker off or asleep, its connector stopped, the relay down, or the room not allowed on the relay. The laptop cannot tell these apart. | Wait: the run parks in `WAITING_HOST` and carries on. If it persists, on the worker: `dat --root <worker root> worker connector relay show` and the connector's log. |
| "worker offline (relay busy)" | The relay has too many connections for the room. | Wait. |
| "<name> no longer accepts this laptop (or the relay refused the dial): pair again" | The owner removed this laptop, re-keyed the worker, or it was never paired. A hostile relay can fake this. | Inbox item. `dat --root <worker root> worker pair` on the worker, then `dat worker add <name> --pair <code>` here. |
| "<name>'s key changed or the relay connected another machine; re-pair if the worker was re-keyed" | The pinned key does not match. | If the worker was re-keyed, pair again with `--replace-key`; otherwise do not. |
| "this laptop's clock is off from <name>'s by more than 10 min" | Clock skew. | Turn on time sync on both (`timedatectl set-ntp true`). |
| "<name>'s images don't match its dat release; its owner runs `dat worker setup --local` there" | Live images pruned or retagged. | The owner rebuilds them on the worker: step 3 above until `--local` arrives with R2. |
| "<name> runs dat from a checkout without self-update; its owner must update it there" | The worker can't update itself. In this release that is also how a worker on another worker protocol version shows up: its connector refuses the laptop this way. | The owner updates dat on the worker to this laptop's version. |
| "Stopped here; cancel pending on <name>" | You stopped a run while the worker was unreachable. The cancel goes out on the next connection; the job may run on until then. | Nothing; it clears once delivered. A pending cancel also keeps you from renaming the worker until it goes out. |
| "Stopped here; <name> refused the cancel, so the job may still run there: …" followed by the reason | The worker refused the cancel: the job belongs to another controller there (for example the key this laptop had before it was paired again). Reconnecting does not fix it; the job runs on until it ends. | The worker's owner removes the old controller there: `dat --root <worker root> worker controllers`, then `dat --root <worker root> worker controllers rm <its name>`. |
| `via relay` or `via direct` | The path of the worker's last connection. | Direct needs a reachable `connector.listen` address on the same network. |
