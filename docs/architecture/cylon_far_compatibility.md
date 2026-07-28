# Cylon FAR compatibility contract

**Status:** optional compatibility contract

This contract keeps one authority per decision for workloads that still need
Cylon FAR mechanics. New general-purpose VMs use Aether's native
`aether-kvm` runtime and the Docker-built KVM image contract.

## Authority boundary

| Component | Authority |
|---|---|
| Cylon / Resurrection Hub | Swarm identity, goals, personas, logical budgets, and desired semantic lifecycle |
| Aether Aggregator | Physical admission, placement, capacity, networking, storage, fencing, and recovery |
| `aetherd` | The winning node's physical lifecycle executor |
| Node-local Cylon service | Subordinate FAR mechanics: OCI-to-ext4, Firecracker, TAP/vsock relays, and workspace assembly |

An Aether-managed Cylon host must set:

```text
CYLON_LIFECYCLE_AUTHORITY=aether
```

That setting disables Cylon's legacy direct Hub registration and detached-mode
watchdog. Running both authorities on one host is invalid because the watchdog
can pause a VM without updating Aether's desired or observed state.

## Endpoint and PKI contract

- `aetherd` calls node-local Cylon through `AETHER_CYLON_FAR_ENDPOINT`; the
  current Cylon service binds `:50051`.
- Aether's own node service normally binds `:50052`.
- The Aether control plane and the Cylon adapter link have separate client
  settings. Do not reuse Cylon's server key as the `aetherd` client identity.
- The Cylon adapter link requires the Cylon CA, `cylon-server.crt/key` on the
  server, and a CA-signed client certificate/key for `aetherd` with client
  authentication usage.

Nodes reject bids for an unconfigured runtime class. This capability check is
part of both initial placement and recovery; deployment labels alone are not a
safety boundary.

## Guest artifact contract

| Artifact | Canonical owner | Runtime contract |
|---|---|---|
| Ubuntu FAR rootfs | `microscaler/cylon-images` | `ghcr.io/microscaler/cylon-rootfs-ubuntu:latest` unless Cylon supplies an override |
| Firecracker guest kernel | `microscaler/cylon-images` | `ghcr.io/microscaler/cylon-kernel:6.1.102`, staged at `/home/cylon/cylon-images/vmlinux` |
| Persona and skill registry | `microscaler/cylon-skills` | Baked read-only at `/opt/cylon/skills`; guest service sets `CYLON_SKILLS_ROOT=/opt/cylon/skills` |
| Spawn environment | Cylon host | `/etc/cylon/guest.env`, loaded by the FAR guest service |

An image publication is compatible only when the rootfs contains the FAR guest
binary and enabled service as well as the pinned skills tree. Merely setting an
OCI `ENV` value is insufficient because Cylon extracts filesystem layers rather
than launching the image through a container runtime.

The skills revision used to compile Cylon and the revision baked into the
rootfs must move together. Production publication should pin a skills commit or
tag rather than implicitly consuming a mutable default branch.

## Retirement boundary

Multipass and `cylon-regenesis` are not prerequisites for this adapter or for
native Aether KVM. A Cylon-compatible host, where still required, is installed
through an Aether-owned deployment profile and must set
`CYLON_LIFECYCLE_AUTHORITY=aether`. The planned Raft-backed `regenesis-hub`
duplicates Aether placement and recovery and must not proceed.
