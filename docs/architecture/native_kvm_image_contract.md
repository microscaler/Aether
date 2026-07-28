# Native KVM image contract

**Status:** implementation contract

**Runtime class:** `aether-kvm`

**Authority:** Aether Aggregator and `aetherd`

This contract replaces the implicit CPU-count hypervisor choice with one
primary runtime: QEMU/KVM directly on the Aether host. Multipass is not part of
the development or production path.

## Build boundary

Guest filesystems remain Dockerfile-built in `microscaler/cylon-images`. The
KVM artifact build copies that filesystem into an ext4 image, converts it to a
compressed qcow2 base, and publishes a normal OCI image containing:

| Path | Meaning |
|---|---|
| `/image.json` | Versioned contract metadata |
| `/rootfs.qcow2` | Immutable base filesystem |
| `/vmlinuz` | Kernel matching the guest userspace/modules |
| `/initrd.img` | Matching initramfs with virtio/ext4 support |

This keeps package installation, enabled services, and `cylon-skills`
composition in a reviewable Dockerfile. Docker is not installed or invoked on
an Aether node.

Contract schema 1:

```json
{
  "schemaVersion": 1,
  "architecture": "x86_64",
  "disk": { "path": "rootfs.qcow2", "format": "qcow2" },
  "kernelPath": "vmlinuz",
  "initrdPath": "initrd.img",
  "rootDevice": "/dev/vda",
  "kernelArgs": ["rw", "rootfstype=ext4", "console=ttyS0,115200n8"]
}
```

Paths must remain relative to the bundle, the architecture must be `x86_64`,
and callers cannot override `root=` through `kernelArgs`.

## Runtime flow

1. The northbound workload specifies `runtime_class = "aether-kvm"` and an
   `oci://` image URI.
2. Only nodes that can open `/dev/kvm` read/write and have executable QEMU and
   `qemu-img` binaries participate in the auction. The empty runtime class
   remains a temporary compatibility alias for direct callers.
3. `aetherd` resolves the OCI manifest and streams each layer to local storage;
   registry digest verification is performed by `oci-client`.
4. The four fixed bundle files are extracted into
   `AETHER_IMAGE_CACHE_DIR/sha256-<manifest-digest>`.
5. `qemu-img` creates
   `AETHER_WORKLOADS_DIR/<workload-uuid>/rootfs.qcow2` as a writable overlay
   over the immutable base.
6. `aetherd` attaches the NoCloud `cidata` ISO, boots the bundle kernel/initrd
   directly, and registers the QMP socket for observation and migration.
7. Teardown stops QEMU before removing the workload-owned overlay. The cached
   base remains reusable.

Absolute local raw/qcow2 paths, `file://` paths, and `iscsi://portal/iqn` remain
supported for existing storage workflows. Registry-style references must use
the explicit `oci://` scheme so they cannot be mistaken for host paths. OCI
credentials are node-local environment/file settings; they are never accepted
in workload JSON or image URLs. Registry transport is HTTPS unless the exact
authority is loopback or explicitly allowlisted through
`AETHER_OCI_INSECURE_REGISTRIES`.

## Ownership and compatibility

- `microscaler/Aether` owns placement, OCI materialization, qcow overlays,
  QEMU/KVM lifecycle, QMP, fencing, and recovery.
- `microscaler/cylon-images` owns Dockerfile guest composition and publication.
- `microscaler/cylon-skills` remains a build input to guest images where agent
  tooling is required.
- `microscaler/cylon-regenesis` and Multipass own no part of this contract.
- `cylon-far` remains an optional subordinate adapter for workloads that still
  require Cylon-specific Firecracker/FAR mechanics; it is not the default VM
  path.

## Remaining production gates

- Run a real KVM boot smoke on an Aether host, including Cloud-Init completion
  and QEMU Guest Agent readiness.
- Run the fail-closed capability preflight on each target host: `/dev/kvm` must
  be usable by `aetherd`, and `qemu-system-x86_64`/`qemu-img` must be executable
  before it can bid.
- Wire TAP creation, the requested stable MAC, DHCP observation, and cleanup.
- Pin production workload image URIs by digest rather than mutable tags.
