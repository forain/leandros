//! Landlock's system calls, and the calls on paths of a thread that is confined. It takes its own way through each of them:
//! 1. the path is resolved to its end, to a path of the caller's mount namespace without links;
//! 2. from there up to `/` the domain is asked about every directory ([`granted`]), and the inodes on the way are noted;
//! 3. the operation runs on that path. The file system follows no link in it, and its own walk must come to the noted inodes, else
//!    it does nothing and the call begins again (`sched::landlock::hold`). It then works on the inodes of that walk.
//!
//! Descriptors opened again through /proc and programs are judged by the name of the open file. What has no path (pipes, sockets,
//! memfds) is free. Rulesets and domains: `sched/src/landlock.rs`. Reference: Linux `security/landlock/fs.c`, `syscalls.c`.

use super::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use sched::landlock::{self as ll, Domain, Held, Ruleset, Way};

const ENOENT: isize = -2;
const E2BIG: isize = -7;
const EBADF: isize = -9;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const EEXIST: isize = -17;
const EXDEV: isize = -18;
const ENOTDIR: isize = -20;
const EISDIR: isize = -21;
const EINVAL: isize = -22;
const ELOOP: isize = -40;
const ENOMSG: isize = -42;
const EBADFD: isize = -77;
const EOPNOTSUPP: isize = -95;
const EADDRINUSE: isize = -98;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

/// So often a call begins again when something on its path was moved meanwhile. Then it is EACCES: nobody could judge it.
const TRIES: usize = 1000;

/// Why a try of a call ends.
enum Stop {
    /// Something moved while it looked: begin again.
    Again,
    /// -errno
    Error(isize),
}
impl From<isize> for Stop { fn from(e: isize) -> Stop { Stop::Error(e) } }
type Try<T> = Result<T, Stop>;

/// The call `f` of the calling thread, whose domain it gets, again and again as long as it says so.
fn run(mut f: impl FnMut(&Domain) -> Try<isize>) -> isize {
    // (For the domain: its last reference must not stay behind.)
    let _end = sched::ksync::MustFinish::new();
    let Some(d) = ll::current() else { return EACCES };
    for _ in 0..TRIES {
        match f(&*d) { Ok(r) => return r, Err(Stop::Error(e)) => return e, Err(Stop::Again) => {} }
        if interrupted() { return ERESTARTSYS; }
        irq_window();
    }
    EACCES
}

// ── The three calls ──────────────────────────────────────────────────────────

/// landlock_create_ruleset(attr, size, flags)
pub(super) fn sys_create_ruleset(attr: usize, size: usize, flags: usize) -> isize {
    const VERSION: u32 = 1;
    const ABI: isize = 1;
    if !ll::enabled() { return EOPNOTSUPP; }
    if flags as u32 != 0 { return if flags as u32 == VERSION && attr == 0 && size == 0 { ABI } else { EINVAL }; }
    if size < 8 { return EINVAL; }
    if size > 4096 { return E2BIG; }
    let Some(handled) = ua::read_user::<u64>(attr) else { return EFAULT };
    // A later version's fields must be zero.
    let mut at = 8;
    while at < size {
        let mut b = [0u8; 64];
        let n = (size - at).min(b.len());
        if unsafe { ua::copy_from_user(b.as_mut_ptr(), attr + at, n) } != 0 { return EFAULT; }
        if b.iter().any(|&b| b != 0) { return E2BIG; }
        at += n;
    }
    if handled & !(ll::ALL as u64) != 0 { return EINVAL; }
    if handled == 0 { return ENOMSG; }
    let _end = sched::ksync::MustFinish::new();
    let Some(r) = ll::create(handled as u32) else { return -12 };
    let fd = vfs::install_landlock(current_pid(), r.id());
    if fd < 0 { ll::put(r.id()); }
    fd
}

/// The ruleset behind `fd`, with a descriptor reference of the caller's ([`ll::put`]).
fn ruleset(fd: usize) -> Result<Arc<Ruleset>, isize> {
    let (pid, fd) = (current_pid(), fd as u32 as usize);
    vfs::landlock_of_fd(pid, fd).ok_or_else(|| if vfs::fd_flags(pid, fd).is_none() { EBADF } else { EBADFD })
}

/// landlock_add_rule(ruleset, type, attr, flags)
pub(super) fn sys_add_rule(fd: usize, kind: usize, attr: usize, flags: usize) -> isize {
    const PATH_BENEATH: u32 = 1;
    if !ll::enabled() { return EOPNOTSUPP; }
    if flags as u32 != 0 { return EINVAL; }
    let _end = sched::ksync::MustFinish::new();
    let r = match ruleset(fd) { Ok(r) => r, Err(e) => return e };
    let res = if kind as u32 == PATH_BENEATH { add_path(&r, attr) } else { EINVAL };
    ll::put(r.id());
    res
}

fn add_path(r: &Ruleset, attr: usize) -> isize {
    // struct landlock_path_beneath_attr, packed: allowed_access, parent_fd
    let mut b = [0u8; 12];
    if unsafe { ua::copy_from_user(b.as_mut_ptr(), attr, b.len()) } != 0 { return EFAULT; }
    let rights = u64::from_ne_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let fd = i32::from_ne_bytes([b[8], b[9], b[10], b[11]]);
    if rights == 0 { return ENOMSG; }
    if rights & !(r.handled as u64) != 0 { return EINVAL; }
    if fd < 0 { return EBADF; }
    let fd = fd as usize;
    let (file, at) = FdPlace::held(fd);
    if at.kind.is_none() && at.host.is_none() { return EBADF; }
    if at.host.is_none() || no_path(&file, &at) { return EBADFD; }
    let Some((mode, dev, ino)) = object(&file, &at) else { return EBADFD };
    if (dev, ino) == (0, 0) { return EBADFD; }
    if mode & S_IFMT != S_IFDIR && rights as u32 & !ll::OF_FILES != 0 { return EINVAL; }
    let Some(keep) = net_server::PassedFile::take(current_pid(), fd) else { return EBADFD };
    r.allow((dev, ino), rights as u32, Box::new(keep))
}

/// landlock_restrict_self(ruleset, flags)
pub(super) fn sys_restrict_self(fd: usize, flags: usize) -> isize {
    if !ll::enabled() { return EOPNOTSUPP; }
    let e = ll::may_restrict();
    if e != 0 { return e; }
    if flags as u32 != 0 { return EINVAL; }
    let _end = sched::ksync::MustFinish::new();
    let r = match ruleset(fd) { Ok(r) => r, Err(e) => return e };
    let res = ll::restrict(&r);
    ll::put(r.id());
    res
}

// ── What the domain says ─────────────────────────────────────────────────────

fn parent(ns: &[u8]) -> &[u8] {
    match ns.iter().rposition(|&b| b == b'/') { Some(i) if i > 0 => &ns[..i], _ => b"/" }
}

/// What a path leads to.
struct Look { mode: u32, id: (u64, u64), way: Option<Way> }

/// Look at `ns`, a path without links; its last component is not followed.
fn look(ns: &[u8]) -> Try<Look> {
    let (r, way) = ll::learn(|| ns_lstat_id(ns));
    let way = way.map_err(|()| Stop::Again)?;
    let (mode, dev, ino) = r?;
    Ok(Look { mode, id: (dev, ino), way })
}

/// Does `d` give `rights` on what `ns` names, where the caller has seen `there`, or on a directory above it? As the path is the
/// caller's view, a file system counts with everything above the place where it is mounted.
///
/// The directories are looked at one after the other. That they were above each other at one moment, the moment `there` was
/// looked at, is checked by its way: a directory of the same mount must lie on it.
fn granted(d: &Domain, ns: &[u8], there: &Look, rights: u32) -> Try<bool> {
    let mut back = KPath::from_ns(ns.to_vec())?.bytes().to_vec(); // bounded: PATH_MAX
    let mut ask = d.ask(rights);
    ask.passes(there.id);
    let (mut at, mut way) = (ns, there.way.clone());
    while !ask.granted() && at.len() > 1 {
        at = parent(at);
        let up = KPath::from_ns(at.to_vec())?.bytes().to_vec(); // bounded: PATH_MAX
        // The way to this directory, unless another mount begins below it.
        way = way.and_then(|mut w| { w.inos.pop(); (parent(&back) == &up[..] && !w.inos.is_empty()).then_some(w) });
        back = up;
        let l = match look(at) {
            Ok(l) => l,
            Err(Stop::Again) => return Err(Stop::Again),
            // An object that cannot be looked at grants nothing.
            Err(Stop::Error(_)) => continue,
        };
        match l.way {
            Some(l) if way.is_none() => way = Some(l),
            Some(l) => if way.as_ref() != Some(&l) { return Err(Stop::Again); },
            // No file system was asked. The names that the VFS serves itself lead nowhere else; any other grants nothing.
            None => if !vfs::own_dir(&back) { continue; },
        }
        ask.passes(l.id);
    }
    Ok(ask.granted())
}

fn allowed(d: &Domain, ns: &[u8], there: &Look, rights: u32) -> Try<()> { if granted(d, ns, there, rights)? { Ok(()) } else { Err(EACCES.into()) } }

/// Run `f`, whose walks may find what is in `held` and nothing else.
fn act(held: &Held, f: impl FnOnce() -> isize) -> Try<isize> {
    let (r, refused) = ll::hold(held, f);
    if refused && r < 0 { Err(Stop::Again) } else { Ok(r) }
}

/// Mode, device and inode of an open file.
fn held_id(file: &vfs::FileRef, at: &FdPlace) -> Option<(u32, u64, u64)> {
    let mut st = [0u8; STAT_SIZE];
    let msg = make_vfs_msg(vfs::VFS_FSTAT, &[at.fd as u64, st.as_mut_ptr() as u64]);
    if at.kind.is_none() || vfs_reply_val(&vfs::handle_held(&msg, at.pid, file)) < 0 { return None; }
    let (dev, ino, mode, _, _) = stat_ident(&st);
    Some((mode, dev, ino))
}

/// The same as a walk to it by name sees it: what the VFS serves itself (a terminal, /dev/null) may have another number as an
/// open file.
fn object(file: &vfs::FileRef, at: &FdPlace) -> Option<(u32, u64, u64)> {
    if file.is_file() { held_id(file, at) } else { ns_lstat_id(&place(at)?).ok() }
}

/// It never had a path (Linux: a file of an internal mount): a memfd, a pipe, an eventfd.
fn no_path(file: &vfs::FileRef, at: &FdPlace) -> bool {
    match at.kind {
        Some(k) => vfs::is_memfd(&k) || at.host.is_none() && !file.is_file(),
        None => false,
    }
}

/// The caller's path to an open file. Whether it still names it is another question ([`judge_file`]).
fn place(at: &FdPlace) -> Option<Vec<u8>> {
    if fd_hidden_host(sched::current_mntns(), at).is_some() { return None; }
    let abs = at.abs()?;
    if abs.first() != Some(&b'/') { return None; }
    resolve_ns(&abs).ok()
}

/// Does `d` give `rights` on the open file `at`, whose name must lead to `id` still?
fn judge_file(d: &Domain, at: &FdPlace, id: (u64, u64), rights: u32) -> Try<()> {
    let ns = place(at).ok_or(EACCES)?;
    let there = match look(&ns) { Err(Stop::Error(_)) => return Err(EACCES.into()), l => l? };
    if there.id != id { return Err(Stop::Again); }
    allowed(d, &ns, &there, rights)
}

/// A user path of the call, copied once.
fn path_of(dirfd: usize, ptr: usize) -> Result<Vec<u8>, isize> {
    let raw = copy_user_path(ptr)?;
    if raw.is_empty() { return Err(ENOENT); }
    if raw[0] != b'/' && dirfd_is_link(dirfd) { return Err(ENOTDIR); }
    Ok(raw)
}

/// Does the path end in `.` or `..`? That is no name to remove or to rename.
fn ends_in_dots(raw: &[u8]) -> bool {
    matches!(raw.split(|&b| b == b'/').filter(|c| !c.is_empty()).last(), Some(b"." | b".."))
}

/// The path itself, its last component not followed.
fn name_of(dirfd: usize, raw: &[u8]) -> Result<Vec<u8>, isize> { resolve_scoped(dirfd, None, raw, 0, false) }

// ── open ─────────────────────────────────────────────────────────────────────

const O_EXCL: usize = 0o200;
const O_TRUNC: usize = 0o1000;
const O_DIRECTORY: usize = 0o200000;
const O_TMPFILE: usize = 0o20000000;

/// What an open with `flags` needs on a file of `mode`.
fn open_rights(mode: u32, flags: usize) -> u32 {
    let (r, w) = match flags & 3 { 0 => (true, false), 1 => (false, true), 2 => (true, true), _ => (false, false) };
    let read = if mode & S_IFMT == S_IFDIR && flags & O_TMPFILE == 0 { ll::READ_DIR } else { ll::READ_FILE };
    (if r { read } else { 0 }) | if w { ll::WRITE_FILE } else { 0 }
}

/// open, openat and openat2 of a confined thread. `flags` are checked and do not have O_PATH, which Landlock does not see.
pub(super) fn open(dirfd: usize, path_ptr: usize, flags: usize, mode: usize, resolve: u64) -> isize {
    let raw = match path_of(dirfd, path_ptr) { Ok(p) => p, Err(e) => return e };
    run(|d| open_once(d, dirfd, &raw, flags, mode, resolve))
}

fn open_once(d: &Domain, dirfd: usize, raw: &[u8], flags: usize, mode: usize, resolve: u64) -> Try<isize> {
    let creat = flags & OPEN_O_CREAT != 0;
    let excl = creat && flags & O_EXCL != 0;
    let slash = path_needs_walk(raw).1;
    let follow = (flags & OPEN_O_NOFOLLOW == 0 || slash) && !excl;
    let ns = resolve_scoped(dirfd, None, raw, resolve | RESOLVE_KEEP_FD, follow)?;
    let kp = KPath::from_ns(ns)?;
    if follow {
        // The names of the own standard descriptors open those too.
        let own = match kp.bytes() {
            b"/dev/stdin" => Some(0), b"/dev/stdout" => Some(1), b"/dev/stderr" => Some(2),
            b => proc_own_fd(b).filter(|(_, below)| below.is_empty()).map(|(fd, _)| fd),
        };
        if let Some(fd) = own { return open_fd(d, kp, fd, flags, mode); }
        // A namespace has no path either. The VFS asks who may look into the process.
        if proc_ns_link(kp.bytes()).is_some() {
            let reply = vfs_open_start(kp.ptr(), flags, mode);
            return Ok(vfs_open_finish(&reply, kp.ptr(), flags));
        }
        if is_magic_link(kp.ns_bytes()) { return Err(EACCES.into()); }
    }
    let ns = kp.ns_bytes();
    let tmpfile = flags & O_TMPFILE != 0 && flags & O_DIRECTORY != 0;
    let mut flags = flags;
    let mut dir = false;
    let mut held = Held::default();
    match look(ns) {
        Ok(there) => {
            if excl { return Err(EEXIST.into()); }
            if there.mode & S_IFMT == S_IFLNK { return Err(if follow { Stop::Again } else { ELOOP.into() }); }
            dir = there.mode & S_IFMT == S_IFDIR;
            if !dir && slash { return Err(ENOTDIR.into()); }
            if dir && (creat || flags & 3 != 0 && !tmpfile) { return Err(EISDIR.into()); }
            allowed(d, ns, &there, open_rights(there.mode, flags))?;
            // (Should it be gone by now, the directory is not in `held`: nothing is made there, the call begins again.)
            held.object = there.way;
            if held.object.is_none() {
                // The VFS answered itself: a terminal, for one. Its file system may still be asked to open it, not to make it.
                (held.parent, held.any_child) = (look(parent(ns))?.way, true);
                flags &= !OPEN_O_CREAT;
            }
        }
        Err(Stop::Error(ENOENT)) if creat => {
            let up = look(parent(ns))?;
            allowed(d, parent(ns), &up, ll::MAKE_REG | open_rights(0, flags))?;
            held.parent = up.way;
        }
        Err(e) => return Err(e),
    }
    let (reply, refused) = ll::hold(&held, || vfs_open_start(kp.ptr(), flags | OPEN_O_NOFOLLOW, mode));
    // The other end of a FIFO may take long.
    let r = vfs_open_finish(&reply, kp.ptr(), flags);
    if r >= 0 && !dir && flags & 3 == 0 {
        // A directory has got the number of a file that is gone: that needs another right.
        let (file, at) = FdPlace::held(r as usize);
        let is_dir = held_id(&file, &at).map_or(false, |(m, ..)| m & S_IFMT == S_IFDIR);
        drop(file);
        if is_dir { close_opened(r as usize); return Err(Stop::Again); }
    }
    if refused {
        if r >= 0 { close_opened(r as usize); }
        return Err(Stop::Again);
    }
    Ok(r)
}

/// Open again what the own descriptor `fd` has open; `kp` is the name that the VFS opens by the number.
fn open_fd(d: &Domain, kp: KPath, fd: usize, flags: usize, mode: usize) -> Try<isize> {
    let (file, at) = FdPlace::held(fd);
    let id = held_id(&file, &at);
    let free = no_path(&file, &at);
    if !free {
        // Without a path it is a closed number, which no open gives.
        if at.host.is_some() {
            let (m, dev, ino) = object(&file, &at).ok_or(EACCES)?;
            judge_file(d, &at, (dev, ino), open_rights(m, flags))?;
        } else if at.kind.is_some() { return Err(EACCES.into()); }
    }
    // By now the number may name another file: that one is not emptied, and not kept.
    let trunc = flags & O_TRUNC != 0 && !free;
    if trunc && flags & 3 == 0 { return Err(EACCES.into()); }
    let kp = follow_magic_final_open(kp)?;
    let how = if trunc { flags & !O_TRUNC } else { flags };
    let reply = vfs_open_start(kp.ptr(), how, mode);
    let r = vfs_open_finish(&reply, kp.ptr(), how);
    if r < 0 || flags & O_TMPFILE != 0 && flags & O_DIRECTORY != 0 { return Ok(r); }
    let (now, new) = FdPlace::held(r as usize);
    let same = match id {
        Some(_) => held_id(&now, &new) == id && no_path(&now, &new) == free,
        // The console, which has no entry in the table.
        None => matches!(new.kind, Some(vfs::VnodeKind::DevStdio { .. })),
    };
    if !same {
        drop(now);
        close_opened(r as usize);
        return Err(Stop::Again);
    }
    drop(now);
    if trunc {
        // (A terminal or a FIFO has nothing to empty.)
        let e = if id.map_or(false, |(m, ..)| m & S_IFMT == 0o100000) { sys_ftruncate(r as usize, 0) } else { 0 };
        if e < 0 { close_opened(r as usize); return Err(e.into()); }
    }
    Ok(r)
}

// ── execve ───────────────────────────────────────────────────────────────────

/// May the calling thread run the program or ELF interpreter it holds open? 0 or -errno.
pub(super) fn exec(p: &ExecProbe) -> isize {
    if !ll::confined() { return 0; }
    let at = FdPlace {
        pid: p.key, fd: p.fd, kind: vfs::vfs_get_node_kind(p.key, p.fd), host: open_host_path(p.key, p.fd), mnt: vfs::fd_mnt_rec(p.key, p.fd), id: None,
    };
    if at.kind.map_or(false, |k| vfs::is_memfd(&k)) { return 0; }
    let (dev, ino, ..) = stat_ident(&p.st);
    run(|d| judge_file(d, &at, (dev, ino), ll::READ_FILE | ll::EXECUTE).map(|()| 0))
}

// ── Names ────────────────────────────────────────────────────────────────────

/// The right to make a file of this type.
fn make_right(mode: u32) -> u32 {
    match mode & S_IFMT {
        S_IFDIR => ll::MAKE_DIR,
        S_IFLNK => ll::MAKE_SYM,
        0o020000 => ll::MAKE_CHAR,
        0o060000 => ll::MAKE_BLOCK,
        0o010000 => ll::MAKE_FIFO,
        0o140000 => ll::MAKE_SOCK,
        _ => ll::MAKE_REG,
    }
}
fn remove_right(mode: u32) -> u32 { if mode & S_IFMT == S_IFDIR { ll::REMOVE_DIR } else { ll::REMOVE_FILE } }

/// `make` a new name for a file of type `mode` (mkdir, mknod, symlink).
pub(super) fn create(dirfd: usize, path_ptr: usize, mode: u32, make: impl Fn(&KPath) -> isize) -> isize {
    let raw = match path_of(dirfd, path_ptr) { Ok(p) => p, Err(e) => return e };
    run(|d| {
        let ns = name_of(dirfd, &raw)?;
        free_name(&ns, EEXIST)?;
        if mode & S_IFMT != S_IFDIR && path_needs_walk(&raw).1 { return Err(ENOENT.into()); }
        let held = Held { parent: may_make(d, &ns, mode)?, ..Held::default() };
        let kp = KPath::from_ns(ns)?;
        act(&held, || make(&kp))
    })
}

/// `taken` if there is something at `ns`.
fn free_name(ns: &[u8], taken: isize) -> Try<()> {
    match look(ns) { Ok(_) => Err(taken.into()), Err(Stop::Again) => Err(Stop::Again), Err(_) => Ok(()) }
}
/// The way to the directory of `ns`, in which a file of type `mode` may be made.
fn may_make(d: &Domain, ns: &[u8], mode: u32) -> Try<Option<Way>> {
    let up = look(parent(ns))?;
    allowed(d, parent(ns), &up, make_right(mode))?;
    Ok(up.way)
}

/// bind of the pathname socket `name`: `go` makes the node at the path it gets.
pub(super) fn bind(name: &[u8], go: impl Fn(KPath) -> isize) -> isize {
    run(|d| {
        let ns = name_of(AT_FDCWD, name)?;
        free_name(&ns, EADDRINUSE)?;
        let held = Held { parent: may_make(d, &ns, 0o140000)?, ..Held::default() };
        let kp = KPath::from_ns(ns)?;
        act(&held, || go(kp))
    })
}

/// unlink and rmdir.
pub(super) fn remove(dirfd: usize, path_ptr: usize, rmdir: bool, go: impl Fn(&KPath) -> isize) -> isize {
    let raw = match path_of(dirfd, path_ptr) { Ok(p) => p, Err(e) => return e };
    if ends_in_dots(&raw) { return if rmdir { EINVAL } else { EISDIR }; }
    run(|d| {
        let ns = name_of(dirfd, &raw)?;
        let there = look(&ns)?;
        if there.mode & S_IFMT != S_IFDIR && path_needs_walk(&raw).1 { return Err(ENOTDIR.into()); }
        let up = look(parent(&ns))?;
        // (The file system refuses a file for rmdir, and a directory for unlink.)
        allowed(d, parent(&ns), &up, if rmdir { ll::REMOVE_DIR } else { ll::REMOVE_FILE })?;
        let held = Held { parent: up.way, ..Held::default() };
        let kp = KPath::from_ns(ns)?;
        act(&held, || go(&kp))
    })
}

/// rename. ABI 1 has no right to move a file into another directory: EXDEV, and programs copy it.
pub(super) fn rename(olddir: usize, old_ptr: usize, newdir: usize, new_ptr: usize, exchange: bool,
                     go: impl Fn(&KPath, &KPath) -> isize) -> isize {
    let (old, new) = match (path_of(olddir, old_ptr), path_of(newdir, new_ptr)) { (Ok(o), Ok(n)) => (o, n), (Err(e), _) | (_, Err(e)) => return e };
    if ends_in_dots(&old) || ends_in_dots(&new) { return EBUSY; }
    run(|d| {
        let (o, n) = (name_of(olddir, &old)?, name_of(newdir, &new)?);
        let from = look(&o)?;
        let to = match look(&n) { Ok(l) => Some(l), Err(Stop::Error(ENOENT)) => None, Err(e) => return Err(e) };
        if exchange && to.is_none() { return Err(ENOENT.into()); }
        let dir = |m: u32| m & S_IFMT == S_IFDIR;
        // A name with a slash behind it is that of a directory.
        if path_needs_walk(&old).1 && !dir(from.mode) || path_needs_walk(&new).1 && !dir(if exchange { to.as_ref().map_or(0, |t| t.mode) } else { from.mode }) {
            return Err(ENOTDIR.into());
        }
        let (mut leave, mut come) = (remove_right(from.mode), make_right(from.mode));
        if let Some(t) = &to {
            come |= remove_right(t.mode);
            if exchange { leave |= make_right(t.mode); }
        }
        let (od, nd) = (parent(&o), parent(&n));
        let up = look(od)?;
        if od != nd {
            allowed(d, od, &up, leave)?;
            allowed(d, nd, &look(nd)?, come)?;
            return Err(EXDEV.into());
        }
        allowed(d, od, &up, leave | come)?;
        // The rights depend on what is renamed: the file system must find the same files.
        let name = |l: &Look| l.way.as_ref().and_then(|w| w.inos.last()).map(|&i| (i, l.mode & S_IFMT));
        let names = name(&from).zip(match &to { None => Some(None), Some(t) => name(t).map(Some) });
        if up.way.is_some() && names.is_none() { return Err(EACCES.into()); }
        let held = Held { parent: up.way, names, ..Held::default() };
        let (o, n) = (KPath::from_ns(o)?, KPath::from_ns(n)?);
        act(&held, || go(&o, &n))
    })
}

/// Is `dir` the directory that the way to `file` leads through at its end?
fn lies_in(file: &Option<Way>, dir: &Option<Way>) -> bool {
    match (file, dir) {
        (Some(f), Some(d)) => f.port == d.port && f.inos.split_last().map_or(false, |(_, up)| up == &d.inos[..]),
        (None, None) => true,
        _ => false,
    }
}

/// link. `fd`: it is the open file of this descriptor of the caller that gets the name, not `old_ptr`; `foreign`: that of
/// another process. Only within one directory, as for [`rename`].
pub(super) fn link(olddir: usize, old_ptr: usize, fd: Option<usize>, foreign: bool, newdir: usize, new_ptr: usize,
                   seen: &Moves) -> isize {
    let new = match path_of(newdir, new_ptr) { Ok(p) => p, Err(e) => return e };
    if foreign { return EXDEV; }
    let old = if fd.is_some() { Vec::new() } else { match path_of(olddir, old_ptr) { Ok(p) => p, Err(e) => return e } };
    run(|d| {
        let (o, there) = match fd {
            None => { let o = name_of(olddir, &old)?; let l = look(&o)?; (o, l) }
            Some(fd) => {
                let (file, at) = FdPlace::held(fd);
                let Some((_, dev, ino)) = held_id(&file, &at) else { return Err(Stop::Error(if at.kind.is_none() { ENOENT } else { EXDEV })) };
                let o = place(&at).ok_or(EXDEV)?;
                match look(&o) {
                    Ok(l) if l.id == (dev, ino) => (o, l),
                    Ok(_) | Err(Stop::Again) => return Err(Stop::Again),
                    Err(_) => return Err(EXDEV.into()),
                }
            }
        };
        let n = name_of(newdir, &new)?;
        free_name(&n, EEXIST)?;
        if path_needs_walk(&new).1 { return Err(ENOENT.into()); }
        let held = Held { parent: may_make(d, &n, there.mode)?, object: there.way, ..Held::default() };
        // Nothing was asked about the directory of the file, so it must be the one that was judged, by its inode too.
        if parent(&o) != parent(&n) || !lies_in(&held.object, &held.parent) { return Err(EXDEV.into()); }
        let (o, n) = (KPath::from_ns(o)?, KPath::from_ns(n)?);
        if seen.moved(&o, &n) { return Ok(vfs::mnt::moves::VFS_EMOVED as isize); }
        act(&held, || vfs_reply_val(&vfs::handle(&make_vfs_msg(vfs::VFS_LINK, &[o.ptr() as u64, n.ptr() as u64, 0, 0]), current_pid())))
    })
}
