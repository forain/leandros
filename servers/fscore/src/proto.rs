//! Wire protocol shared by the VFS and every mount server: `VFS_*` opcodes and
//! the few flag/errno constants that travel with them. Moved verbatim from
//! servers/vfs; `vfs-server` re-exports everything here.


pub const VFS_OPEN:        u64 = 0x10;
pub const VFS_READ:        u64 = 0x11;
pub const VFS_WRITE:       u64 = 0x12;
pub const VFS_CLOSE:       u64 = 0x13;
pub const VFS_STAT:        u64 = 0x14;
pub const VFS_LSEEK:       u64 = 0x15;
pub const VFS_PIPE:        u64 = 0x17;
pub const VFS_DUP2:        u64 = 0x18;
pub const VFS_FCNTL:       u64 = 0x19;
pub const VFS_FORK_DUP:    u64 = 0x1A;
pub const VFS_EXEC_CLOEXEC: u64 = 0x1B;
pub const VFS_CLOSE_ALL:   u64 = 0x1C;
pub const VFS_GETDENTS64:  u64 = 0x1D;
pub const VFS_ALLOC_FD:    u64 = 0x1E; // dup() — alloc new fd pointing at same vnode
pub const VFS_UNLINK:      u64 = 0x1F; // unlink(path_ptr) — remove a /tmp file
pub const VFS_MKDIR:       u64 = 0x20; // mkdir(path_ptr, mode) — create a /tmp subdir
pub const VFS_FTRUNCATE:   u64 = 0x21; // ftruncate(fd, length) — set file size
pub const VFS_RENAME:      u64 = 0x22; // rename(old_ptr, new_ptr) — rename /tmp file
pub const VFS_FD_PATH:     u64 = 0x23; // fd_path(fd, buf_ptr, buf_len) → len or -errno
pub const VFS_EVENTFD:     u64 = 0x24; // eventfd2(initval, flags) → fd or -errno
pub const VFS_TIMERFD_CREATE:  u64 = 0x25; // timerfd_create(flags, clockid, on its _ALARM variant) → fd
pub const VFS_TIMERFD_SETTIME: u64 = 0x26; // timerfd_settime(fd, value_ns (0 = disarm), interval_ns, TFD_TIMER_* flags)
pub const VFS_TIMERFD_GETTIME: u64 = 0x27; // timerfd_gettime(fd, out_ptr)
pub const VFS_IOCTL:           u64 = 0x28; // ioctl(fd, cmd, arg) → result or -errno
pub const VFS_RMDIR:           u64 = 0x29; // rmdir(path_ptr) → 0 or -errno
pub const VFS_FLOCK:           u64 = 0x2A; // flock(fd, op) → 0 or -errno
pub const VFS_CHMOD:           u64 = 0x2B; // chmod(path_ptr, mode) → 0 or -errno
pub const VFS_FCHMOD:          u64 = 0x2C; // fchmod(fd, mode) → 0 or -errno
pub const VFS_CHOWN:           u64 = 0x2D; // chown(path_ptr, uid, gid) → 0 or -errno
pub const VFS_FCHOWN:          u64 = 0x2E; // fchown(fd, uid, gid) → 0 or -errno
pub const VFS_POLL:            u64 = 0x2F; // poll(fd) → revents bitmask (POLLIN/OUT/ERR/HUP)
pub const VFS_PIVOT_ROOT:      u64 = 0x30;
/// fstat(fd, stat_ptr) → 0 or -errno. Reports the *kind* of the open file
/// behind an fd (S_IFIFO for a pipe end, S_IFCHR for a console/dev proxy,
/// S_IFDIR/S_IFREG for tmpfs and mounted files) instead of the blanket
/// S_IFREG the kernel used to fabricate. Load-bearing: tokio's
/// `net::unix::pipe::Receiver::from_file` gates on `S_ISFIFO(st_mode)` and
/// rejects anything else with "not a pipe", which is what broke every
/// `$(...)` command substitution in brush.
pub const VFS_FSTAT:           u64 = 0x31;
/// mknod(path_ptr, mode) → 0 or -errno. Creates a /tmp entry as a plain file
/// or a FIFO depending on the S_IFMT bits of `mode` — see `handle_mknod`.
pub const VFS_MKNOD:           u64 = 0x32;
/// statfs(path_ptr, buf_ptr) → 0 or -errno. Fills a `struct statfs` for the
/// filesystem that owns `path`. Forwarded to the mount server when `path`
/// falls under a registered mount (the mount is the only thing that knows its
/// real geometry); answered from the tmpfs pool otherwise. Mount servers
/// receive this same tag and may ignore `path_ptr` — one port is one volume.
pub const VFS_STATFS:          u64 = 0x33;
/// fstatfs(fd, buf_ptr) → 0 or -errno. Same answer as VFS_STATFS, selected by
/// an open descriptor rather than a path.
pub const VFS_FSTATFS:         u64 = 0x34;
/// symlink(target_ptr, linkpath_ptr) → 0 or -errno. `target_ptr` is the raw
/// link body, stored verbatim and never resolved; `linkpath_ptr` is the name
/// to create. The final component of `linkpath` is NOT followed.
pub const VFS_SYMLINK:         u64 = 0x35;
/// readlink(path_ptr, buf_ptr, buf_len) → len or -errno. -EINVAL when `path`
/// exists but is not a symlink, which is exactly how callers distinguish
/// "not a link" from "not there". Does NOT follow the final component.
pub const VFS_READLINK:        u64 = 0x36;
/// link(oldpath_ptr, newpath_ptr) → 0 or -errno. Neither path's final
/// component is followed (Linux `link(2)` semantics). -EXDEV when the two
/// paths live on different filesystems, -EPERM for a directory source.
pub const VFS_LINK:            u64 = 0x37;
/// lstat(path_ptr, stat_ptr) → 0 or -errno. Identical to VFS_STAT except that
/// the final component is not followed, so a symlink reports S_IFLNK and the
/// length of its target as st_size.
pub const VFS_LSTAT:           u64 = 0x38;
/// fsync(fd) → 0 or -errno. Flush the filesystem backing `fd` to stable
/// storage. Filesystems with no write-back state (tmpfs, procfs, devices)
/// answer 0 without doing anything, which is honest rather than a stub: there
/// is genuinely nothing of theirs that can outlive a reset.
pub const VFS_FSYNC:           u64 = 0x39;
/// VFS_FSYNC data[1] (lane fsyncbatch): what to commit. 0 = everything on
/// the mount (sync(2), and any caller that sends no kind).
pub const FSYNC_KIND_SYNC:     u64 = 0;
pub const FSYNC_KIND_FILE:     u64 = 1;
pub const FSYNC_KIND_DATA:     u64 = 2;
pub const FSYNC_KIND_SYNCFS:   u64 = 3;
/// sync() → 0. Flush *every* mounted filesystem. Takes no argument and cannot
/// fail, matching `sync(2)`.
pub const VFS_SYNC:            u64 = 0x3A;
/// chmod/chown that act on a symlink itself rather than its target — the
/// `AT_SYMLINK_NOFOLLOW` forms of fchmodat/fchownat, and `lchown(2)`.
/// Separate tags rather than a flag argument, matching how VFS_LSTAT already
/// distinguishes itself from VFS_STAT: the follow decision has to be made in
/// `path_args`, above the handlers, so it must be visible in the opcode.
pub const VFS_LCHMOD:          u64 = 0x3B;
pub const VFS_LCHOWN:          u64 = 0x3C;

/// Extended attributes. All pointers are caller-space and forwarded verbatim
/// to mount servers, like every other op. l-forms don't follow a final
/// symlink; f-forms take an fd (rewritten to the mount-local file_id when
/// proxied). Shared wire format, size caps, permission gates, and the POSIX
/// ACL evaluator live in the `xattr` crate (servers/xattr) — the kernel,
/// this server, and f2fs all use that one implementation.
///
/// setxattr(path_ptr, name_ptr, value_ptr, size, flags) → 0 or -errno
pub const VFS_SETXATTR:        u64 = 0x3D;
pub const VFS_LSETXATTR:       u64 = 0x3E;
/// fsetxattr(fd, name_ptr, value_ptr, size, flags) → 0 or -errno
pub const VFS_FSETXATTR:       u64 = 0x3F;
/// getxattr(path_ptr, name_ptr, value_ptr, size) → value length or -errno.
/// size==0 is a length query; size too small for the value → -ERANGE.
pub const VFS_GETXATTR:        u64 = 0x40;
pub const VFS_LGETXATTR:       u64 = 0x41;
pub const VFS_FGETXATTR:       u64 = 0x42;
/// listxattr(path_ptr, list_ptr, size) → total bytes of NUL-joined names or
/// -errno. size==0 is a length query.
pub const VFS_LISTXATTR:       u64 = 0x43;
pub const VFS_LLISTXATTR:      u64 = 0x44;
pub const VFS_FLISTXATTR:      u64 = 0x45;
/// removexattr(path_ptr, name_ptr) → 0 or -errno
pub const VFS_REMOVEXATTR:     u64 = 0x46;
pub const VFS_LREMOVEXATTR:    u64 = 0x47;
pub const VFS_FREMOVEXATTR:    u64 = 0x48;
/// access(path_ptr, mode) → 0 or -errno. mode = R_OK|W_OK|X_OK bits (F_OK=0
/// is just existence). The owning filesystem answers via xattr::access_check
/// so stored POSIX ACLs are honored; the kernel's faccessat routes here.
pub const VFS_ACCESS:          u64 = 0x49;
/// signalfd4(fd, mask, flags) → fd or -errno. fd == u64::MAX creates a new
/// SignalFd vnode with `mask`; an existing signalfd fd updates its mask.
pub const VFS_SIGNALFD_CREATE: u64 = 0x4A;
/// inotify_init1(flags) → fd or -errno. Allocates an Inotify vnode (a valid fd
/// that accepts watches but never delivers events — see the K2 design).
pub const VFS_INOTIFY_CREATE:  u64 = 0x4B;
/// inotify_add_watch(fd, path_ptr, mask) → watch descriptor (≥1) or -errno.
pub const VFS_INOTIFY_ADD:     u64 = 0x4C;
/// inotify_rm_watch(fd, wd) → 0 or -errno (only sent unless `vfs.inotify=0`).
pub const VFS_INOTIFY_RM:      u64 = 0x53;
/// fanotify_init(flags, event_f_flags) → fd or -errno.
pub const VFS_FANOTIFY_INIT:   u64 = 0x54;
/// fanotify_mark(fd, path_ptr (0 = the fd named by dirfd), flags, mask, dirfd) → 0 or -errno.
pub const VFS_FANOTIFY_MARK:   u64 = 0x55;
/// utimensat: `VFS_UTIMENS(path_ptr, atime_sec, atime_nsec, mtime_sec,
/// mtime_nsec, flags)` / `VFS_LUTIMENS` (final symlink not followed) /
/// `VFS_FUTIMENS(fd, ...)` → 0 or -errno. The kernel has already turned
/// `UTIME_NOW` into the current time; an `nsec` of [`UTIME_OMIT`] leaves that
/// timestamp alone. `flags & UTIMENS_EXPLICIT` says the caller supplied at
/// least one explicit time, which needs ownership (or root) rather than
/// write permission — the utimensat(2) rule.
pub const VFS_UTIMENS:         u64 = 0x4D;
pub const VFS_LUTIMENS:        u64 = 0x4E;
pub const VFS_FUTIMENS:        u64 = 0x4F;
/// fallocate(fd, mode, offset, len). Forwarded to a mount's server for a
/// `MountedFile` with the same argument layout (`file_id` in place of fd).
pub const VFS_FALLOCATE:       u64 = 0x50;
/// pread/pwrite(fd, buf, count, offset) on a block-device node: a positional
/// op that never touches the description's offset. Any other fd kind answers
/// `ERR_NOT_POSITIONAL` and the kernel falls back to seek emulation.
pub const VFS_PREAD:           u64 = 0x51;
pub const VFS_PWRITE:          u64 = 0x52;
pub const ERR_NOT_POSITIONAL:  i64 = -524;
pub const UTIME_NOW:  i64 = (1 << 30) - 1;
pub const UTIME_OMIT: i64 = (1 << 30) - 2;
pub const UTIMENS_EXPLICIT: u64 = 1;


/// Readiness bitmask, numerically identical to Linux's POLLIN/POLLOUT/POLLERR/
/// POLLHUP (and thus also EPOLLIN/EPOLLOUT/EPOLLERR/EPOLLHUP) so one value
/// answers a `VFS_POLL` query regardless of which multiplexing syscall the
/// kernel is servicing it for.
pub const POLLIN:  u32 = 0x0001;
pub const POLLOUT: u32 = 0x0004;
pub const POLLERR: u32 = 0x0008;
pub const POLLHUP: u32 = 0x0010;

/// Requests that only do I/O on an open file (or close it). A mount that only its owner may use answers them for whoever
/// holds the descriptor, as Linux FUSE without `allow_other` does: the check is made at the open.
pub fn open_file_io(tag: u64) -> bool {
    matches!(tag, VFS_READ | VFS_WRITE | VFS_PREAD | VFS_PWRITE | VFS_LSEEK | VFS_GETDENTS64 | VFS_FSYNC | VFS_FALLOCATE | VFS_POLL | VFS_SETDIRECT | VFS_CLOSE)
}

/// fcntl(F_SETFL) changed O_DIRECT on an open file: `VFS_SETDIRECT(file_id, on)` -> 0 or -errno.
/// Filesystems that honour O_DIRECT (f2fs, xfs) update the per-open-file state; others never get it.
pub const VFS_SETDIRECT:       u64 = 0x7C;
/// `VFS_COPY_RANGE(file_in, off_in, file_out, off_out, len)` -> bytes copied or -errno (EOPNOTSUPP: use the read/write loop).
/// Sent only to filesystems that copy on their own (FUSE) or share blocks (`Fs::remap`). Data word 5 is the pid; word 6 is 1 for
/// FICLONE and FICLONERANGE: all of the range as shared blocks or an error, and `len` 0 means up to the end of the source. It is 2
/// for FIDEDUPERANGE, 3 for one of a caller with CAP_SYS_ADMIN: blocks are shared only where both ranges hold the same, EBADE else.
pub const VFS_COPY_RANGE:      u64 = 0x7D;

/// `VFS_TRUNCATE(path_ptr, len, limit)`: truncate(2) without opening the file, for a mount whose files come from a server (the
/// server sees the change of the size alone). `limit`: RLIMIT_FSIZE of the caller, u64::MAX for none; past it EFBIG, and the
/// caller sends the signal. The answer has the inode in word 1 and the port in word 2. Any other file: `NOT_BY_PATH`, open it.
pub const VFS_TRUNCATE:        u64 = 0x7E;
/// (Not a number that a call with a path answers with for another reason: the VFS would act on it.)
pub const NOT_BY_PATH: i32 = -4104;

/// A strict-links filesystem answers this for a symlink raced during resolution.
pub const VFS_ELINKRACE: i32 = -4100;

/// A mount server answers the open of a character/block device node with
/// `-(DEVNODE_BASE + (is_blk << 32 | rdev))`: the driver lives in the VFS.
pub const DEVNODE_BASE: i64 = 1 << 40;
/// A mount server answers the open of a FIFO inode with
/// `-(FIFO_BASE + (gen24 << 32 | ino))` (lane/svcfix encoding); the VFS serves
/// it from a shared pipe ring. Not emitted by any server before that lane
/// merges; the decoder in `open.rs` understands it already.
pub const FIFO_BASE: i64 = 1 << 56;

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    /// Every VFS_* opcode value is unique (a duplicate makes a later `match` arm unreachable).
    #[test]
    fn opcodes_unique() {
        let src = include_str!("proto.rs");
        let mut seen: Vec<(u64, &str)> = Vec::new();
        for l in src.lines() {
            let l = l.trim_start();
            let Some(r) = l.strip_prefix("pub const VFS_") else { continue };
            let Some((name, rest)) = r.split_once(':') else { continue };
            let Some((_, val)) = rest.split_once('=') else { continue };
            let val = val.split(';').next().unwrap().trim();
            let Some(hex) = val.strip_prefix("0x") else { continue };
            let v = u64::from_str_radix(hex, 16).unwrap();
            if let Some((_, other)) = seen.iter().find(|(x, _)| *x == v) {
                panic!("VFS_{} and VFS_{} share opcode {:#x}", name, other, v);
            }
            seen.push((v, name));
        }
        assert!(seen.len() >= 60);
    }
}
