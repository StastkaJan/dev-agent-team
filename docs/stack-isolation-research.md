# Isolating full project stacks (docker compose) for dat gates — alternatives to Sysbox

Date: 2026-10-26. Scope: research only, nothing installed. Sysbox is being spiked separately and is used here only as the baseline.

> **Correction from the Sysbox spike (#7):** the "sizing reality check" below reads the
> `deploy.resources.limits` values as usage. The whole atlas stack measured **3.2 GiB** in one
> box while running a functional suite. Outcome: Sysbox was chosen; see
> [the stack boxes spec](superpowers/specs/2026-10-26-stack-boxes-design.md).

## 0. What the requirements imply

- **"Run the worktree's own compose file unmodified"** means each run needs its **own private Docker Engine**. The compose file in the atlas example has a fixed `name:`, fixed `container_name`s, a fixed subnet (172.21.7.x), host port 80 and a `~/.ssh` bind mount. All of these collide or leak if you use a shared daemon. With a private daemon inside a VM or system container, each one becomes harmless:
  - `~/.ssh` resolves to the sandbox's own empty home directory.
  - Port 80 is the sandbox's port 80.
  - The 172.21.7.0/24 subnet exists only inside the sandbox.
- So the real choice is **where the private dockerd lives**: system container (Sysbox, Incus container), user-space kernel (gVisor), or a VM (Firecracker, Cloud Hypervisor, QEMU, Kata, Incus VM, Lima, Docker Sandboxes).
- **Threat model.** The code is agent-written, it runs on someone's desktop, and it has root inside the sandbox, because compose needs dockerd. Only a guest-kernel boundary (VM) or gVisor keeps a kernel CVE from turning into a host compromise. Sysbox and rootless Docker share the host kernel and rely on user namespaces, which expose more kernel attack surface ([Ken Muse](https://www.kenmuse.com/blog/rootless-docker-and-its-hidden-security-trade-offs/), e.g. CVE-2024-1086, a netfilter flaw).
- **Egress.** A VM has exactly one NIC (tap). Host-side nftables can drop everything from that tap except `proxy_ip:3128`. This holds no matter what the agent does inside the VM: iptables, new docker networks, edits to the compose file. That is the same model as dat's `--internal` network today, just enforced one layer lower. Inner dockerd gets `HTTP(S)_PROXY` in its daemon config so it can pull images. Containers get it through `~/.docker/config.json` `proxies`, which compose honours without editing the compose file.
- **Sizing reality check.** atlas asks for 3 × 8 GB of ClickHouse plus about 10 other services. The dev PC here has 27 GB RAM and 16 cores. Even one full atlas stack will not fit next to a desktop session. Whatever runtime you pick needs hard memory caps, and you probably need a "gate profile" (fewer or smaller ClickHouse nodes) through an override file. Agent edits stay unmodified; dat adds `-f gate.override.yml`. *This is a product decision, not a runtime one.*

## 1. Comparison

| Option | Isolation vs host | Nested docker/compose | Forced egress via proxy | Cold start (sandbox only) | Image cache strategy | Worker install burden | Maturity (late 2026) | macOS |
|---|---|---|---|---|---|---|---|---|
| **Sysbox** (baseline) | Medium: shared kernel, userns, sysbox-fs | Excellent, near-native | Easy: outer container on dat's `--internal` net | ~1 s | Per-container `/var/lib/docker`. Can pre-seed via volume/inner registry mirror | Root once (package + daemon restart). Kernel/distro matrix is fragile (Ubuntu 26.04 issue open) | Slow cadence, ~1 main maintainer, Docker-sponsored but unsupported. 0.7.1 on 2026-07-28 | No (only via Docker Desktop ECI, Business tier) |
| **gVisor (runsc), docker-in-gVisor** | High: user-space kernel; `--cap-add all` grants no host caps | Officially supported, with caveats: needs `--net-raw` and `--allow-packet-socket-write`, inner `--iptables=false`, tmpfs `/var/lib/docker` (v29 overlay issue). **Compose DNS by service name is broken**; MAGI blog works around it with fixed IPs and edited env, so it **violates "unmodified"**. Published ports don't work without host networking | Easy: runsc container on dat's `--internal` net | <1 s | tmpfs only, so it starts empty every run and memory cost is high. Pull through a host mirror | Root once (runsc binary + daemon.json runtime) | Active, Google | No |
| **Kata Containers** (docker runtime `io.containerd.kata.v2`, Docker ≥26) | High: VM per container (QEMU/CH/FC) | Documented "docker in kata", but needs **privileged** inside the VM and an ext4 loop/emptyDir for `/var/lib/docker` because virtiofs breaks overlay2 | Easy: Kata container joins dat's `--internal` docker net; traffic goes through the VM's NIC | ~0.2–0.5 s overhead + dockerd start | Loop disk per run, or a block-device volume. Mirror for pulls | Root once. Heavy: kata shim, guest kernel/image, containerd config. Docker+Kata is tested only with QEMU | Mature (OpenInfra), but Docker integration is second-class (Kubernetes-centric) | No |
| **Firecracker** (raw, or flintlock) | High: minimal VMM + jailer | Yes, run dockerd in the guest (no nested KVM needed for dockerd itself). Requires building your own guest kernel/rootfs | Clean: tap + host nft → proxy | ~125 ms kernel boot; ~30–200 ms snapshot restore. But a restored snapshot can't change CPU/RAM, and running dockerd state across restore is untested here | Snapshot of a warm VM with images loaded, or rootfs CoW clone (dm/reflink) | Root once (tap/bridge, jailer), then `/dev/kvm` access. You build everything: kernel, rootfs, networking, agent | FC itself very active. **Ignite archived Dec 2023**. flintlock alive but ~1 maintainer, open boot bugs. firecracker-containerd has no snapshot API | No |
| **Cloud Hypervisor** | High | Yes, dockerd in guest; author reports Docker-in-CH with a 30 MB kernel booting in <200 ms. Supports virtio-fs, hotplug, snapshot/restore | Clean: tap + nft | <1 s kernel; dockerd adds ~1–2 s | Read-only base via virtio-fs or qcow2/raw CoW + writable ext4 for `/var/lib/docker` | Same DIY as Firecracker (somewhat friendlier: virtio-fs, memory hotplug/balloon) | Very active (v52 May 2026, v53/v54 since) | No |
| **QEMU microvm / plain QEMU+KVM** | High (larger VMM attack surface) | Yes | Clean: tap/user-net + nft | microvm ~0.3–1 s; full UEFI VM 5–15 s | qcow2 backing file: warm golden image, per-run overlay, discard | QEMU often preinstalled (it is on this Fedora box). `/dev/kvm` is world-rw on Fedora | Very mature | Yes (HVF) |
| **Incus VMs** (QEMU-based, managed) | High: VM | Yes, ordinary Docker in an Ubuntu/Fedora VM; nesting on by default | Good: per-instance managed network/ACLs, or bridge + host nft | Measured ~13–14 s from CoW clone to agent-ready (UEFI/secure boot ~4 s of it). Can be cut with secureboot off, slimmer guest, stateful snapshot | **`incus copy golden/snap run-N` on ZFS/LVM is an instant CoW clone with all images pre-pulled/pre-built**. btrfs VM storage is inefficient (docs) | Root once (package + `incus admin init`), then a user in `incus-admin` group, which is effectively root on the host. Non-admin use goes through restricted projects | Mature, active (LXC community fork of LXD) | Client only |
| **Incus system containers** (`security.nesting`) | Medium, ≈ Sysbox (unprivileged idmap, shared kernel) | Yes, with nesting + syscall intercepts and host kernel modules | Good | <1 s, instant btrfs clones | Same CoW cloning | Same as Incus VMs | Mature | No |
| **libkrun / krunvm / muvm / crun-krun** | High-ish: KVM VM, but TSI networking means the VMM proxies sockets on the host, so the host side must be confined | Not a documented target. krunvm looks dormant; libkrun 2.0 API is in flux | **Awkward**: TSI connects from the host process, so allowlisting has to be done on the host process (netns/nft around it) | <200 ms | virtio-fs | Small (library) | libkrun active; krunvm not | Yes (HVF), via krunkit/Podman machine |
| **Lima / colima** | High: VM | Yes (`template:docker`) | Feasible but per-VM network plumbing (vzNAT/socket_vmnet); on Linux it's QEMU underneath | 10–30 s | Disk clone (`limactl clone`) or registry mirror | User-level on macOS, nothing beyond Homebrew | CNCF incubating, very active (v2.2 Jul 2026, AI-hardening focus) | **Best macOS story** |
| **Docker Sandboxes (`sbx`)** | High: microVM per sandbox with private Docker Engine | Yes, the stated design goal ("no privileged DinD") | **Built in**: all TCP goes through a host proxy with per-sandbox allowlist (`sbx policy allow network …`). UDP/ICMP blocked. Upstream-proxy chaining is experimental, HTTP(S) only | Not documented (seconds) | Per-sandbox cache, nothing shared. `sbx template save/load` to bake a warm image | Ubuntu 22.04+ (x86_64, KVM group), macOS ARM, Win11. Fedora not listed. Requires Docker login/account; licensing terms for automated fleet use unclear | GA Jan 2026, very active, but proprietary and agent-session-oriented. Headless `sbx create shell` + `sbx exec` works | Yes |
| **Podman rootless-in-rootless** | Low–medium: shared kernel, userns | Compose via podman socket mostly works; networking/DNS edge cases, fuse-overlayfs is slow | OK | <1 s | containers-storage additional image stores (shared read-only) | None (rootless) | Mature | podman machine = VM |
| **Rootless Docker under a dedicated user** | Low–medium: escape = that user. Shared kernel, big userns surface | Compose works natively | Hard to force per run (slirp/pasta network). Needs netns + nft per user | Instant | Shared per-user store, so cross-run contamination is possible | Root once (create users, subuid) | Mature | No |
| **Docker ECI** | Medium (Sysbox inside the Docker Desktop VM) | Yes | Docker Desktop VM networking | — | — | Docker Desktop **Business** subscription; desktop GUI product | Mature | Yes |
| Devcontainers/Codespaces | A spec, not an isolation layer | Uses whatever runtime is underneath | — | — | — | — | — | — |
| Nix (nix2container, microvm.nix) | Build reproducibility. microvm.nix is a good way to *build* FC/CH/QEMU guest images | — | — | — | Nix store share via virtio-fs | Nix on every worker | Active | partly |

There is no maintained "compose → single VM image" tool. The closest are Incus/Lima golden VMs with images pre-pulled, `sbx template save`, or a Firecracker/CH snapshot of a warm VM.

## 2. Image caching (applies to any VM option)

1. **Pull-through mirror on the host**, reachable only via the proxy network: zot or `registry:2` in proxy mode. The inner dockerd uses `registry-mirrors` for Docker Hub. For other registries, the containerd image store (Docker 29 default) supports a per-registry `hosts.toml` mirror. This covers the pulled images in atlas.
2. **Locally built images** (atlas-app etc.): push BuildKit cache to the same host registry (`--cache-to type=registry`). That needs a compose `build.cache_from`, so it is not an unmodified compose file. Alternatively, `buildx bake` with `--set *.cache-from=...` lets dat inject cache without editing the file. Unverified for compose `--build`; needs a test.
3. **Golden warm VM + CoW clone per run**: the biggest win. Run `compose pull && compose build` once per base commit, snapshot, then clone per run (qcow2 overlay, ZFS/LVM thin clone, or Incus `copy`). The inner dockerd starts with all layers present, and rebuilds only touch changed layers. Invalidate on base-image/Dockerfile hash.
4. Avoid sharing `/var/lib/docker` live between VMs over virtio-fs. overlay2 on virtiofs breaks, which is the Kata docs issue, and it would break isolation between runs. A read-only share of a registry or OCI layout is fine.

## 3. Recommendation

- **Primary (Linux): "one QEMU/KVM VM per run, from a CoW-cloned golden image".** Either use **Incus VMs** (least code, mature, CLI/REST API, clones, limits `limits.memory/cpu`, ACLs) or drive **Cloud Hypervisor** directly (faster boot, more DIY). Run plain Docker + compose inside, on a guest kernel. Add host nft rules that let only the run's tap reach dat-proxy, plus a host registry mirror. This is the only family that meets "isolated from host even against kernel bugs", "unmodified compose", and "forced egress" at the same time.
  - Start with Incus, because dat shells out and `incus copy/start/exec/delete` maps 1:1 onto runner.rs.
  - Pick ZFS or LVM-thin storage. btrfs (this box's FS) is poor for Incus VMs.
  - Move to Cloud Hypervisor only if the ~10 s boot proves to matter. It usually won't next to compose bring-up of ClickHouse.
- **Keep Sysbox as the fast/low-overhead tier** for trusted repos or single-image gates. Medium isolation, single-maintainer risk.
- **gVisor**: good for single-image or Dockerfile gates (strong isolation, trivial integration). **Not for compose**: the service-name DNS breakage violates "unmodified".
- **Kata**: viable but awkward here (privileged inner dockerd, loop disks, heavy install). It offers nothing the Incus/CH VM approach doesn't.
- **Firecracker**: no virtio-fs, Ignite dead, flintlock thin. Only worth it if you need snapshot-restore density.
- **Docker Sandboxes (`sbx`)**: closest off-the-shelf match, with microVM + private engine + allowlist proxy built in. Worth a short spike, but Fedora isn't supported, it's proprietary/account-bound, and it has its own proxy rather than dat-proxy (upstream chaining is experimental). Treat it as the **macOS answer** alongside Lima.
- **macOS workers**: Lima (vz) with `template:docker`, or sbx. Egress forcing needs more work there (no nft; use pf or a vzNAT/socket_vmnet arrangement). *Uncertain; needs a spike.*

### Uncertainties / to verify by spike
- Incus VM boot time with secure boot off and a minimal guest on this hardware (estimate 4–8 s).
- Whether the compose `--build` cache can be injected without editing the file.
- sbx: licensing for unattended fleet use, Fedora support, whether its proxy can be pointed at dat-proxy.
- gVisor compose DNS: is it fixed in newer runsc? MAGI (Apr 2026) says it's broken.

## Sources
- gVisor Docker-in-gVisor: https://gvisor.dev/docs/tutorials/docker-in-gvisor/
- gVisor MAGI blog (compose DNS incompatibility, fixed-IP workaround): https://gvisor.dev/blog/2026/04/15/magi-multi-agent-gvisor-isolation/
- Kata docker-in-kata: https://kata-containers.github.io/kata-containers/how-to/how-to-run-docker-with-kata/
- Kata install (Docker ≥26, QEMU tested): https://github.com/kata-containers/kata-containers/blob/main/docs/installation.md
- Sysbox repo/changelog: https://github.com/nestybox/sysbox , https://github.com/nestybox/sysbox/blob/master/CHANGELOG.md ; acquisition: https://www.docker.com/press-release/docker-accelerates-investment-in-container-security-with-acquisition-of-nestybox/
- Ignite archived: https://github.com/weaveworks/ignite
- flintlock: https://github.com/liquidmetal-dev/flintlock/issues , https://github.com/liquidmetal-dev/flintlock/pull/1189
- firecracker-containerd snapshot gap: https://github.com/firecracker-microvm/firecracker-containerd/issues/537 ; snapshot timings: https://dev.to/adwitiya/how-i-built-sandboxes-that-boot-in-28ms-using-firecracker-snapshots-i0k
- microVM landscape 2026 (Docker-in-CH <200 ms): https://emirb.github.io/blog/microvm-2026/
- Cloud Hypervisor v52: https://www.cloudhypervisor.org/blog/cloud-hypervisor-v52.0-released/ , releases https://github.com/cloud-hypervisor/cloud-hypervisor/releases
- beta9 CH sandboxes with Docker: https://github.com/beam-cloud/beta9/pull/1924
- Incus options / nesting: https://linuxcontainers.org/incus/docs/main/reference/instance_options/ ; btrfs VM caveat: https://linuxcontainers.org/incus/docs/main/reference/storage_btrfs/ ; VM boot breakdown: https://github.com/Sanne/incus-spawn/issues/1238 ; https://github.com/cstamas/incus-spawn ; security: https://www.stephane-robert.info/en/docs/incus/security/
- libkrun: https://github.com/containers/libkrun
- Lima: https://www.cncf.io/projects/lima/ , https://lima-vm.io/docs/ , https://colima.run/docs/configuration/
- Docker Sandboxes: https://docs.docker.com/ai/sandboxes/security/isolation/ , https://docs.docker.com/ai/sandboxes/architecture/ , https://docs.docker.com/ai/sandboxes/customize/templates/ , https://github.com/dockersamples/sbx-quickstart , https://www.rushis.com/docker-sandboxes-sbx-running-ai-coding-agents-in-fully-isolated-microvms/
- ECI: https://docs.docker.com/enterprise/security/hardened-desktop/enhanced-container-isolation/
- Rootless trade-offs: https://www.kenmuse.com/blog/rootless-docker-and-its-hidden-security-trade-offs/
- Podman nested: https://oneuptime.com/blog/post/2026-03-18-run-podman-inside-podman-nested-containers/view
