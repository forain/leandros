# Containers: podman, crun and pasta

The image ships Alpine's container stack as unmodified packages: `podman`, `crun`,
`conmon`, `netavark`, `aardvark-dns`, `passt`/`pasta`, `fuse-overlayfs`, `slirp4netns`,
`container-libs`, and `shadow-subids` for `newuidmap`/`newgidmap` (podman 6.2; the lock
files in [`ports/alpine`](../../ports/alpine/) pin the versions). Everything that makes
them work is in the kernel and the servers. `podman run --rm alpine:3.21 echo hi` runs as
root (bridge network) and rootless as the login user (`pasta` network, or
`--network=none`), on both architectures.

## What a `podman run` asks of the kernel

| Step | Kernel feature | Where it is described |
|---|---|---|
| Rootless start | `newuidmap`/`newgidmap` write a real id map (`0 <uid> 1; 1 100000 65536` from `/etc/subuid`, `/etc/subgid`) | [namespaces.md](../kernel/namespaces.md#id-maps) |
| Layers, container root | `unshare(CLONE_NEWNS)` in a user namespace, rbind and tmpfs mounts, mounts onto `/proc/self/fd/N` | [namespaces.md](../kernel/namespaces.md#mount-namespaces) |
| Root switch | `pivot_root(".", ".")`, `umount2(".", MNT_DETACH)`, `open_tree`/`move_mount`/`mount_setattr`; read-only paths as per-mount `ro` | same |
| `/proc`, `/sys`, `/dev` | procfs, sysfs, devpts, mqueue and cgroup2 mounts per namespace; a private devpts; `memfd` + `fexecve` for `crun`'s own copy; bind mounts onto generated `/proc` files (masked paths) | same, [vfs.md](../servers/vfs.md) |
| Isolation | PID, UTS, IPC and cgroup namespaces; `setns` into a running container (`exec`); subreaper, ambient capabilities | [namespaces.md](../kernel/namespaces.md) |
| Resource control | cgroup v2 in `user-<uid>.slice`: `pids.max`, `cpu.max` (`--cpus`), `cpu.weight`, `cpu.stat`, `cgroup.kill`, the device controller (eBPF) | [namespaces.md](../kernel/namespaces.md#cgroup-v2) |
| Network | `/dev/net/tun`, veth, bridge, netlink writes, NAT, `pasta` | [networking.md](../servers/networking.md#network-namespaces) |
| Monitoring | `conmon`: pidfd, `ppoll`, `inotify`, `SCM_CREDENTIALS`, `SOCK_SEQPACKET` sockets | [vfs.md](../servers/vfs.md#inotify) |

## Configuration shipped

- [`ports/podman/storage.conf`](../../ports/podman/storage.conf): `driver = "vfs"` (each
  layer is copied). No `graphroot` or `runroot`, so root and rootless users get podman's
  defaults.
- [`ports/podman/containers.conf`](../../ports/podman/containers.conf) replaces the
  packaged file:
  - `firewall_driver = "nftables"`: netavark programs the net server's rule store with
    the vanilla `nft`;
  - `pasta_options = ["--no-map-gw"]`: a container reaches the LAN gateway instead of the
    host's loopback;
  - `default_sysctls = ["net.ipv4.ping_group_range=0 0"]` (the packaged default,
    repeated): without `NET_RAW` a container's `ping` needs a ping socket.
- `newuidmap` and `newgidmap` are set-user-ID (Alpine ships them with file capabilities,
  which `execve` does not honour here).
- `/etc/subuid` and `/etc/subgid`: `leandro:100000:65536`, `root:200000:65536`.

## Networking modes

- **Root, bridge (default).** netavark creates a bridge (`podman0`) and a veth pair per
  container. The net server switches and NATs. A published port (`-p`; TCP and UDP,
  ranges, bound to `127.0.0.1:` too) is reachable from the host, other containers and
  outside. A container on another bridge network reaches it at the host's NIC address;
  the first SYN of such a connection is dropped while ARP learns the target, so it
  connects after about 1 s.
- **Rootless, `pasta`.** pasta runs in the new network namespace with a tap device, for
  IPv4 and IPv6: the container gets the host's global IPv6 address and default route, and
  `ping -6` works. DNS goes through pasta; `-p host:container` works. As root, podman
  itself rejects pasta; publish ports on the bridge instead.
- **`--internal`.** netavark writes `forwarding=0` for the bridge and installs no rules;
  the net server honours the switch, so such a container cannot reach outward.
- **IPv6 on a bridge.** A v6 subnet with NAT66 outbound (TCP, UDP, ICMPv6 echo);
  published ports are translated too. Bridges route v6 between each other, and
  `traceroute6` from a container works ([networking.md](../servers/networking.md#ipv6)).
- **Names on a custom network.** `aardvark-dns` listens on the bridge address
  (`10.89.0.1:53`, UDP and TCP).
- **`--network=none`**: a namespace with a loopback only.
- **nftables.** Rules are stored, listed and evaluated by the net server
  ([networking.md](../servers/networking.md#nftables)). Every forwarded packet passes the
  prerouting, forward and postrouting chains. Once a nat postrouting chain exists, a
  bridge subnet without a masquerade rule is not forwarded out. A forwarded flow that no
  rule rewrites gets a conntrack entry, so replies and ICMP errors relate to it.
  `podman rm -f` removes its rules.

## Good to know

- **Identity.** Container root is the login user; files made in the container belong to
  the mapped host ids. `idmap=off` on the kernel command line allows identity maps only;
  it is for debugging, not for containers.
- **Namespace limits.** Each kind has a limit in `/proc/sys/user/max_*_namespaces`
  ([namespaces.md](../kernel/namespaces.md)); a leak shows as `unshare: No space left on
  device`.
- **Local images.** `LEANDROS_IMAGE_ARCHIVE=<tar>` at build time puts an OCI archive into
  the image, so the guest needs no registry.
- **Debugging.** `sched.errtrace=<name>` logs the failing system calls of processes with
  that name; `net.nltrace` traces netlink requests.

## Tests

| Suite | What it covers |
|---|---|
| `nstest`, `idmaptest`, `mnttest`, `forktest`, `seccomptest`, `cgtest`, `bpftest`, `inotifytest`, `fusetest` | the kernel features one by one; in the default `regress` |
| `memfd` | `memfdtest`, which replays crun's `/dev/null` setup on tmpfs |
| `netlinktest`, `tuntest`, `brtest` | netlink writes, tun/tap, veth, bridge, NAT |
| `leakdns` | leaked user namespaces must not break DNS or later runs |
| `podsmoke` | `podman run` (in `regress`) |
| `podbridge` | root on the bridge: echo, `wget` to host and bridge, DNS, published ports, 20 runs in a row, no leaks |
| `podpasta` | rootless on pasta: echo, `wget`, `-p`, IPv6 and `ping -6`, DNS, no leaked namespaces |
| `podovl` | `podman --storage-driver overlay`, root and rootless, with storage of its own |
| `podovlsuite` | `podsmoke`, `podpause`, `podbridge` and `podpasta` with `driver = "overlay"` |

The `pod*` suites except `podsmoke` are opt-in and need an image built with
`LEANDROS_IMAGE_ARCHIVE`.

## Limitations and open work

- **Storage stays on the `vfs` driver.** The kernel has a native overlayfs
  ([../servers/filesystems.md](../servers/filesystems.md#overlayfs)) and
  `podman --storage-driver overlay` works for root and rootless users (suite `podovl`).
  `storage.conf` keeps `vfs` until every podman suite has passed on overlay
  (`podovlsuite`).
- VLAN filtering and STP on the bridge are stored only. ICMP errors for NATed flows are
  not translated.
- `keyctl` is `ENOSYS`.

## See also

- [../kernel/namespaces.md](../kernel/namespaces.md): the kernel model
- [../servers/networking.md](../servers/networking.md#network-namespaces): container networking
- [ports.md](ports.md): how the Alpine packages enter the image
