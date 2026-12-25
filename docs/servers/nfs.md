# NFS client

`mount -t nfs4 <address>:/path /mnt` (or `-t nfs`) mounts a directory of an NFS **version 4.2** server over TCP with AUTH_SYS credentials. The option is off by default: build with `CONFIG_NFS_FS=y`, for example `./scripts/build-all.sh --kconfig nfs`.

**Status.** Tested on the host against an in-process server written for that purpose. The two tests in a guest, one of them against Linux's server, exist and have not run yet; do not trust data to it.

## Parts

| Part | What it does |
|---|---|
| [`lib/nfs4`](../../lib/nfs4) | the protocol: XDR, ONC RPC record marking, COMPOUND, sessions, opens, lease, recovery. `no_std`, no `unsafe`; clock, sleeping and connections come from the traits in `env.rs` |
| `lib/nfs4/src/mock.rs` | an in-memory NFS 4.2 server for tests (feature `mock`): faults on demand, restart, revoked state |
| `lib/nfs4/src/lockmap.rs`, `client/locks.rs` | which bytes the server has locked for us, and the requests that change it |
| [`servers/nfs`](../../servers/nfs) | the file system on [fscore](fscore.md): inode numbers, attribute, access and page cache, mount options |
| `servers/net/src/ksock.rs` | TCP connections the kernel opens for itself |

## Behaviour

- **Connection and calls.** One connection per mount, one session. Every request sits in a session slot, so a request repeated after a lost connection is carried out once. A `hard` mount (default) waits for the server for ever, but a killed process stops waiting. While it closes its files it waits for a server that answers, however slowly, and gives up after 10 s without any reply, or after 60 s if the server answers others but not this request. That time counts once for all its files, and other killed processes do not wait again before a reply has come; a connection attempt or a request that is being sent can add up to 30 s. What was not written stays dirty and is not reported as saved: `nfs-flush` writes it, and then gives the locks back, when the server answers again. A process that ends by itself waits until it is killed; `soft` gives `EIO` and `softerr` `ETIMEDOUT` after `timeo` and `retrans`. A new connection is made at once if the last one brought a reply, otherwise after 1 s, then 2 s, up to 30 s: this holds for a server that refuses, that closes what it accepted, and that sends nonsense.
- **Unmounting.** The rest is written back first. After `umount -l` the kernel does this in a thread for all file systems, so there is a limit: with no reply for 60 s, or after 10 minutes in any case, what is not written is lost, and the kernel log says so. (Linux waits without a limit.) An ordinary `umount` writes before that, and a signal that kills it stops it.
- **Server restart.** The thread `nfs-state` renews the lease, makes a new session or client ID when the server asks for it, and reclaims the open files during the grace period. A file that cannot be reclaimed gives `EIO` from then on.
- **Consistency** is close-to-open, as on Linux: `open()` asks the server and drops cached pages if the file changed; `close()`, `fsync()` and `msync()` return when the data is on the server's stable storage. In between, attributes are cached for 3 to 60 s (files) and 30 to 60 s (directories), changed with `acregmin` and its relatives, `actimeo` or `noac`.
- **Writing.** Dirty pages stay in the page cache until close, fsync, or the periodic round. Small write-backs go as one stable write, larger ones as unstable writes plus COMMIT; a changed write verifier (the server restarted and lost them) sends the data again. `sync(2)` and `syncfs(2)` write everything back too and return when the server has it. A reboot does so with a time limit, and a suspend only starts it. An append asks the server for the size first, so that clients that take turns do not overwrite each other; two at the same moment still can, as on Linux.
- **Permissions** are the server's: each open and each directory search asks it (answers are kept as long as the attributes). A process whose user may not read a file does not get it from another user's cache either.
- **Removed while open.** If the server does not keep such files, the file is renamed to `.nfs<number>` and removed after the last close, by the user who removed it.
- **Locks.** Locks of `fcntl(2)` and `flock(2)` also hold against other machines. The server sees one lock owner per file: the kernel's own table decides between the programs here (so `flock` and `fcntl` locks, which share that owner, do not exclude each other on one machine, unlike with Linux's client; each excludes both kinds of other machines), and the server is asked only for what this machine does not have yet. As on Linux, a lock writes the file back and drops its cached pages, and an unlock writes back first; `flock` needs a descriptor open for reading (`LOCK_SH`) or writing (`LOCK_EX`). While another machine has the lock, a waiting program asks the server again after 0.5 s, then 1 s, up to 8 s. After a server restart the locks are claimed again with the open files. Locks that the server took away (its lease ran out) are lost: every read and write of the file on this machine gives `EIO` until the programs here have released their locks on it. (Linux gives the error only to the program that had the lock.) `nolock` and `local_lock=all`, `flock` or `posix` keep locks on this machine.
- **Inode numbers** are the server's below 2^39. Larger numbers, and files on other file systems below the export, get a number of this mount, which is not the same after the next mount.
- Also used where the server has them: SEEK (`SEEK_DATA`, `SEEK_HOLE`), ALLOCATE and DEALLOCATE (`fallocate`), COPY (`copy_file_range`), `user.*` extended attributes (RFC 8276).
- **Memory and killed programs.** A mount remembers at most 65536 files and directories besides those in use. A killed program leaves only between requests; its request is seen through by `nfs-state`.

Replies are untrusted input: every length is checked before memory is taken, and a reply that does not decode is an error of that call, not of the kernel.

## Mounting

With an address nothing else is needed: `mount -t nfs4 192.0.2.1:/srv /mnt`. A server's name is resolved by `mount.nfs` of Alpine's `nfs-utils`, which passes `addr=`; our `mount` does not run such helpers yet, so call it directly: `mount.nfs server:/srv /mnt -o vers=4.2` (not tried yet). Options with an effect: `ro`, `vers=4.2`, `addr`, `port`, `rsize`, `wsize`, `timeo`, `retrans`, `hard`, `soft`, `softerr`, `ac*`, `noac`, `sync`, `lookupcache`, `lock` (default), `nolock`, `local_lock`, `resvport` (default) and `noresvport`. Options of missing features that are harmless to ignore are accepted (`nconnect`, `nofsc`, ...); unknown ones, `sec=` other than `sys`, and other versions are refused.

## Missing

- Delegations (never asked for), callbacks, pNFS, `nconnect`.
- Kerberos and TLS. AUTH_SYS trusts the client and sends everything in the clear.
- Names of owners: only numeric owners and groups are understood (Linux servers send these with AUTH_SYS); a name maps to `nobody`.
- `/etc/fstab` lines with a server's name or options: our `mount -a` passes no options and runs no `mount.nfs`.
- Versions 4.0 and 4.1, a loadable module, READ_PLUS, copies between two servers, `umount -f` that gives up on a dead server at once.
- The connection is made in the initial network namespace, whoever mounts.
- `stat()` of a file being written shows its new size without writing the data back first; Linux writes it back.

## Tests

- `cargo test -p nfs4 --features mock --target x86_64-unknown-linux-gnu`
- `cargo test -p nfs-client --no-default-features --features hosttest --target x86_64-unknown-linux-gnu`
- `/bin/nfstest` in a guest (suite `nfs` of `runtests.py`): mounts a server of its own over loopback TCP. Only images built with `CONFIG_NFS_FS=y` have it; in a run of any other build the suite is reported as skipped.
- `nfsservertest.py`, same suite: against Linux's server (nfsd on ext4) in a small VM, with Linux's client as the other machine: data both ways, directories, attributes, removed files, permissions, locks between the two, an interrupted network, unmounting. Not covered there: a restart of the server.
