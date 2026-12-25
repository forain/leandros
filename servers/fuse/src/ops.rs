//! The kernel's side of a mount: messages on its port and the direct calls of `fscore::fast` go to its `Serve`, behind the gates
//! that belong to the connection (is the daemon there, may this user touch the mount).
use super::*;
use vfs_server::{cred_of, FSCORE_HOST, VFS_CLOSE};

fn e(r: i32) -> Message { reply(r as i64) }

pub fn dispatch(msg: &Message, caller: u32, port: u32) -> Message {
    let Some((uid, gid, allow, dead, sv)) = CONNS.lock().iter().flatten().find(|c| c.mounted && c.port == port)
        .and_then(|c| Some((c.uid, c.gid, c.allow_other, c.dead, c.serve.clone()?))) else { return e(-19) };
    if msg.tag == VFS_CLOSE { return sv.handle(&FSCORE_HOST, msg, caller); }
    if dead { return e(ENOTCONN); }
    // Without allow_other only the mounting user may touch the filesystem (root is no exception), except I/O on a descriptor
    // they opened and passed on.
    if !allow && !fscore::proto::open_file_io(msg.tag) && !fscore::serve::owner_ok(&FSCORE_HOST, caller, &cred_of(caller), uid, gid) { return e(-13); }
    sv.handle(&FSCORE_HOST, msg, caller)
}

// ── fscore::fast backend: positional read/write on an open slot (the descriptor's offset untouched) ──

/// The mount's `Serve`, behind the gates for I/O on an open file: dead connection and, for writes, a read-only mount.
fn gate(port: u32, write: bool) -> Result<Arc<fscore::serve::Serve>, isize> {
    let (dead, sv) = CONNS.lock().iter().flatten().find(|c| c.mounted && c.port == port)
        .and_then(|c| Some((c.dead, c.serve.clone()?))).ok_or(-19isize)?;
    if dead { return Err(ENOTCONN as isize); }
    if write && sv.is_ro() { return Err(-30); }
    Ok(sv)
}

pub fn fast_pread(port: u32, fid: u64, buf: *mut u8, count: usize, pos: u64, pid: u32) -> isize {
    let sv = match gate(port, false) { Ok(s) => s, Err(x) => return x };
    let Some((ino, dir, fh, _, flags)) = sv.file_info(fid) else { return -9 };
    if dir { return -21; }
    let r = if flags & 0o40000 != 0 { sv.fs.read_file_odirect(fscore::Ino(ino), fh, pos, buf, count, &remote_cx(pid)) } else { sv.fs.read_file(fscore::Ino(ino), fh, pos, buf, count, &remote_cx(pid)) };
    match r { Ok(n) => n as isize, Err(e) => e.neg() as isize }
}

/// pwrite(2): at `pos` (EOF with `append`); the descriptor's offset is never touched.
pub fn fast_pwrite(port: u32, fid: u64, buf: *const u8, count: usize, pos: u64, append: bool, pid: u32) -> isize {
    let sv = match gate(port, true) { Ok(s) => s, Err(x) => return x };
    let Some((ino, dir, fh, _, flags)) = sv.file_info(fid) else { return -9 };
    if dir { return -21; }
    if flags & 3 == 0 { return -9; }
    let cx = remote_cx(pid);
    // A write drops the set-id bits (before the data goes).
    if count > 0 {
        if let Err(e) = sv.kill_priv_at_w(ino, &cred_of(pid), &cx, sched::monotonic_ns(), append || flags & 0o2000 != 0, pos) { return e.neg() as isize; }
    }
    let r = if append { sv.append_write(ino, fh, buf, count, &cx).map(|x| x.0) }
            else if flags & 0o40000 != 0 { sv.fs.write_file_odirect(fscore::Ino(ino), fh, pos, buf, count, &cx) }
            else { sv.fs.write_file(fscore::Ino(ino), fh, pos, buf, count, &cx) };
    sv.drop_inode(ino);
    match r { Ok(n) => n as isize, Err(e) => e.neg() as isize }
}

pub fn fast_close(port: u32, fid: u64) {
    let sv = CONNS.lock().iter().flatten().find(|c| c.mounted && c.port == port).and_then(|c| c.serve.clone());
    if let Some(sv) = sv { sv.close(fid); }
}
