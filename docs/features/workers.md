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
    W1[loginctl enable-linger; connector.listen = LAN address, optional] --> W2[dat --root WORKER_ROOT worker setup --local --systemd, from an unpacked release tarball<br/>reports: linger is on]
    W2 --> W3[dat --root WORKER_ROOT worker connector relay init wss://relay.example<br/>self-hosted: allow the printed room; hosted: --token-file machine token]
    W3 --> W5[dat --root WORKER_ROOT worker pair: code, waits for y]
  end
  subgraph L[On the laptop]
    L1[dat worker add NAME --pair CODE<br/>or Settings, Workers, Pair a worker] --> L2[fingerprint shown]
  end
  W5 --> L1
  L2 -->|owner compares and answers y| OK[entry saved; row shows via relay or via direct]
  OK --> USE[start run with --on NAME, as with any worker]
```

On the worker, as the user that will own it. The examples use the worker root `/home/owner/dat-worker`, the relay `wss://relay.example` and the name `desk-pc`. Commands that act on the worker itself (`setup --local`, `connector`, `pair`, `controllers`) name its root with `--root`:

1. `loginctl enable-linger $USER`, so the units survive a logout and start at boot.
2. Optional, for the direct path: set `connector.listen` in `/home/owner/dat-worker/config/local/worker/profile.yaml` to the worker's LAN address, for example `["192.168.1.20:7790"]`.
3. Download and unpack the release tarball of the laptop's release (`dev-agent-team-v<version>-linux-x86_64.tar.gz`, anywhere, for example `~/Downloads`), then run `<unpacked>/dev-agent-team/target/release/dat --root /home/owner/dat-worker worker setup --local --systemd`. It checks Docker, Sysbox, git and the mount, installs the release into its home (`~/.local/share/dat-worker` by default; `$DAT_WORKER_HOME`, else `$XDG_DATA_HOME/dat-worker`, overrides it), builds the images, writes and starts both units (`dat-worker` and `dat-worker-connector`) and says whether linger is on. Re-running it from a newer tarball is safe and waits for no job: it refuses while jobs run, so run it again when they end. Re-run it with the same environment (the same `DAT_WORKER_HOME` or `XDG_DATA_HOME`, if you set one), or it installs into another home. A tarball install puts no `dat` on `PATH`: the `dat` of the steps below is the installed one, `<home>/current/dev-agent-team/target/release/dat` (or put that directory on `PATH`).
4. `dat --root /home/owner/dat-worker worker connector relay init wss://relay.example`. It prints the room and an `on the relay: --allow-room <room>` line; add that room on a self-hosted relay (see [relay](../relay.md)). On the hosted relay an org admin first mints a machine token (`dat org token create --handle desk-pc --machine --out desk.token`, see [org](../org.md)); copy the file to the worker and run `... relay init wss://relay.example --token-file desk.token` instead, with no `--allow-room`, then delete the file. `relay show` prints the room, the token's id and expiry and the last relay event; when the hosted relay closes the worker's room (4411 token revoked or expired, 4412 org service unreachable, 4402 over a room quota) the laptop only says "worker offline", and `relay show` on the worker says why and what to do. A new token is `relay token --token-file <f>`; the room and pairing stay. A 4411 is retried every 5 min, but every 15 s for 2 minutes after `relay token` or `relay init --token-file` stored a token, and the hosted relay fetches a token it doesn't know yet at once (at most once per 10 s), so a fresh setup or a token swap is online within seconds. A token that expires within 14 days shows as `relay token valid through <day>` (the last UTC day it works) in `dat worker status` and under the worker in Settings, Workers.
5. `dat --root /home/owner/dat-worker worker pair`. It prints a 5-minute code and waits for the owner's `y` once the laptop shows its fingerprint.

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

Not in this release: hosted relays and tokens (R3).

### Self-update

A worker installed with `setup --local` updates itself. The commands below run on the worker, as `dat --root <worker root> worker update …`.

- **What starts an update:** a paired laptop on a newer release asks the worker for that release when it connects, and the worker installs exactly that version (never a newer one). The owner can also start one: `dat worker update` takes the release a laptop last asked for, and `dat worker update --to <version>` names one. Without `--to`, and with no laptop's request yet, it answers "no laptop has asked for a release yet: `dat worker update --to <version>`".
- **What happens:** the worker downloads the signed release and builds its images first; jobs keep running meanwhile. Then it drains: by default it waits for an idle moment (no job running), which can take a while on a busy worker; `--now` refuses new jobs at once and waits for the running ones to end. **An update never kills a running job**, the owner's included. Once idle, the `dat-worker-update` unit swaps the release, restarts both units and waits for the new release to answer.
- **Status:** `dat worker update status` reads `update/state.json` only: the current and previous release, the attempt in progress (for example "updating to 0.2.0: waiting for an idle moment"), failed releases, whether `dat-worker-update` is active, and whether linger is on. `--json` prints the state file. An apply's log: `journalctl --user -u dat-worker-update`.
- **Retries:** a download or build that fails for a passing reason (the network, the release source) is retried, backing off up to 30 minutes, for at most 6 hours from the attempt's start; then the attempt fails. A bad signature, version or hash fails at once, and so does a build that fails the same way twice. A failed release is not retried automatically: `dat worker update --to <version>` tries it again.
- **Cancel:** `dat worker update --to <installed version>` cancels the update in progress ("cancelled the update to X"), as long as it isn't being applied yet. A laptop's request starts it again unless `update.auto` is `false`.
- **Rollback and repair:** when the new release doesn't come up healthy, the worker goes back to the previous one and marks the new one failed. A release whose manifest forbids going back (`rollback_to_previous: false`) can't be rolled back: the worker stops its daemon and needs a manual repair. Laptops then see the update as failed, and `dat worker update` is refused with "run `dat worker setup --local` from a release tarball"; do that, from the tarball of the release you want.
- **Settings,** in the worker's `config/local/worker/profile.yaml`:

  ```yaml
  update:
    auto: true      # false: no laptop starts an update; only `dat worker update` does
    source: https://github.com/StastkaJan/dev-agent-team/releases/download   # where releases are downloaded from
  ```

  `source` must be `https://`, or `http://` to `127.0.0.1` or `[::1]` (a local mirror). Any other source, or an `update:` block that doesn't parse, turns automatic updates off: the connector logs why, `dat worker update status` shows it, and `dat worker update` is refused naming it until it is fixed, except the cancel `--to` the installed version (it never falls back to the default source). Turning `auto` off abandons an update a laptop started, at its next step, even while it waits to drain; an update the owner started goes on.

- **Downgrades:** `--to` an older release than the installed one is refused without `--allow-downgrade`. When the installed release says an older one can't read what it wrote (`rollback_to_previous: false`), `--allow-downgrade` also warns and asks `y/N` (`--yes` answers it; without a terminal it is refused). The connector decides this on the release it has installed, so the question is asked even from a binary outside the worker's home, and asked again if that release changed before you answered.

### What the laptop shows

| Laptop shows | Means | What to do |
|---|---|---|
| "worker offline" or "(relay unreachable)" | Worker off or asleep, its connector stopped, the relay down, or the room not allowed on the relay. The laptop cannot tell these apart. | Wait: the run parks in `WAITING_HOST` and carries on. If it persists, on the worker: `dat --root <worker root> worker connector relay show` and the connector's log. |
| "worker offline (relay busy)" | The relay has too many connections for the room. | Wait. |
| "<name> no longer accepts this laptop (or the relay refused the dial): pair again" | The owner removed this laptop, re-keyed the worker, or it was never paired. A hostile relay can fake this. | Inbox item. `dat --root <worker root> worker pair` on the worker, then `dat worker add <name> --pair <code>` here. |
| "<name>'s key changed or the relay connected another machine; re-pair if the worker was re-keyed" | The pinned key does not match. | If the worker was re-keyed, pair again with `--replace-key`; otherwise do not. |
| "this laptop's clock is off from <name>'s by more than 10 min" | Clock skew. | Turn on time sync on both (`timedatectl set-ntp true`). |
| "<name>'s images don't match its dat release; its owner runs `dat worker setup --local` there" | Live images pruned or retagged. | The owner runs `dat worker setup --local` there from the same release's tarball (step 3 above). |
| "<name> runs dat from a checkout without self-update; its owner must update it there" | The worker can't update itself. | The owner updates dat on the worker to this laptop's version. |
| "<name> is updating dat to <version>", alone or followed by " (downloading)", " (retrying download)", " (building images)", " (retrying image build)" or ", waiting for N jobs"; or "<name> is being updated by its owner (installing dat there)" | The worker is updating itself, or its owner is running `setup --local` there. | Wait: the run parks in `WAITING_HOST` and carries on. |
| "<name>'s owner must run `dat worker update`" | The worker needs a newer release but its `update.auto` is `false`. | On the worker: `dat --root <worker root> worker update`, or set `update.auto: true`. |
| "<name> couldn't update to <version>: <why>; its owner must run `dat worker update --to <version>` there to retry" | The update to the release this laptop asked for failed (or was rolled back) on the worker. | On the worker: `dat --root <worker root> worker update status` and `journalctl --user -u dat-worker-update`, then retry with the command shown. |
| "<name> needs a manual repair after updating to <version>; its owner must run `dat worker setup --local` from <version>'s release tarball there" | The new release forbids going back and did not come up; the worker's daemon is stopped. | On the worker: `dat worker setup --local` from the tarball of that release. |
| "<name>'s owner must install <version> by hand there: `dat worker update --to <version>`, or `dat worker setup --local` from <version>'s tarball when its updater is too old" | The worker's updater can't take this release by itself (for example another worker protocol version). | On the worker, run one of the two commands. |
| "update dat on this laptop to <version>, or <name>'s owner runs `dat worker update --to <this laptop's version> --allow-downgrade`" | The worker is on a newer release than this laptop. | Update dat on this laptop, or downgrade the worker as shown. |
| "this laptop runs a development build; install the same build on <name> by hand (with this laptop's `dat-proxy` when both share an arch)" | A development build has no release to ask for. | Install the same build on the worker by hand. |
| "Stopped here; cancel pending on <name>" | You stopped a run while the worker was unreachable. The cancel goes out on the next connection; the job may run on until then. | Nothing; it clears once delivered. A pending cancel also keeps you from renaming the worker until it goes out. |
| "Stopped here; <name> refused the cancel, so the job may still run there: …" followed by the reason | The worker refused the cancel: the job belongs to another controller there (for example the key this laptop had before it was paired again). Reconnecting does not fix it; the job runs on until it ends. | The worker's owner removes the old controller there: `dat --root <worker root> worker controllers`, then `dat --root <worker root> worker controllers rm <its name>`. |
| a paired row reading "dat <release>" and "updating to <to> (…)" (in `dat worker status` the latter follows a `;`; in the app it is a second line) | The worker answered, runs <release>, and has an update to <to> in progress; the parenthesis is the step: downloading, building images, "retrying" either, waiting for N jobs (or "an idle moment"), applying. This is a status, not a refusal. | Nothing; it goes when the update ends. |
| `via relay` or `via direct` | The path of the worker's last connection. | Direct needs a reachable `connector.listen` address on the same network. |
