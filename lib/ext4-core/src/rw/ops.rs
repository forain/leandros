//! The operations of a mount: names, attributes, file blocks, truncation, deletion.
use super::ext::{Ent, LBLK_END};
use super::inodew::Raw;
use super::*;
use crate::inode::*;

const LINK_MAX: u16 = 65000;
/// Flags a new inode takes from its directory: synchronous updates, no dump, no access times.
const INHERIT: u32 = 0x8 | FL_NODUMP | 0x80;

/// What to create.
#[derive(Clone, Copy)]
pub struct New<'a> {
    /// Type and permissions.
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    /// Device number (major, minor).
    pub rdev: (u32, u32),
    /// Target of a symbolic link.
    pub target: &'a [u8],
    /// Attributes it starts with: (name space index, name, value).
    pub xattrs: &'a [(u8, &'a [u8], &'a [u8])],
}

/// Attributes to change.
#[derive(Clone, Copy, Debug, Default)]
pub struct Set<'a> {
    /// Permission bits.
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<Time>,
    pub mtime: Option<Time>,
    /// The access ACL that goes with the new mode, in its stored form; empty: none any more.
    pub acl: Option<&'a [u8]>,
    /// Drop those of these set-id bits that a change of owner or a write drops (Linux `setattr_should_drop_suidgid`): set-user-id, and
    /// set-group-id where the group may execute. Taken from the mode the file has now; not for directories.
    pub kill: u16,
    /// Drop the file capabilities too.
    pub kill_caps: bool,
}

/// A piece of a file: its bytes on the device; None: they read as zeros.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seg {
    pub dev: Option<u64>,
    pub len: u64,
}

fn ftype_of(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFREG => 1,
        S_IFDIR => 2,
        0o020000 => 3,
        0o060000 => 4,
        0o010000 => 5,
        0o140000 => 6,
        S_IFLNK => 7,
        _ => 0,
    }
}

impl<D: BlockDevMut> RwFs<D> {
    // ---- users ----

    /// The caller keeps `ino` (an open file): it stays when its last name goes.
    pub fn get(&mut self, ino: u32) -> Result<()> {
        if let Some(l) = self.live.get_mut(&ino) {
            l.users += 1;
            return Ok(());
        }
        let size = self.fs.inode(ino)?.size;
        self.live.insert(ino, Live { users: 1, size });
        Ok(())
    }
    /// `get`, if `ino` still is the inode with generation `gen`; `Stale` when it is gone or its number has a new owner.
    pub fn get_same(&mut self, ino: u32, gen: u32) -> Result<()> {
        if self.stat(ino)?.generation != gen {
            return Err(Error::Stale);
        }
        self.get(ino)
    }
    /// Give a `get` back. The last one of an inode without a name deletes it.
    pub fn put_user(&mut self, ino: u32) -> Result<()> {
        let Some(l) = self.live.get_mut(&ino) else { return Ok(()) };
        l.users -= 1;
        if l.users > 0 {
            return Ok(());
        }
        let gone = self.is_unlinked(ino);
        self.live.remove(&ino);
        // A volume that stopped writing leaves the rest to the orphan list, and so does an inode that cannot be read.
        if !self.dead && gone? { self.delete(ino) } else { Ok(()) }
    }

    // ---- deletion and truncation ----

    /// Free everything of an inode without a name, which is on the orphan list.
    pub(super) fn delete(&mut self, ino: u32) -> Result<()> {
        loop {
            let done = self.op(|v| {
                let mut r = v.raw(ino)?;
                if r.nlink()? != 0 {
                    return Err(Error::Corrupt("deletion of a file that has a name"));
                }
                if !v.cut_blocks(&mut r, 0)? {
                    v.put_raw(&mut r)?;
                    return Ok(false);
                }
                v.drop_xattrs(&mut r)?;
                v.orphan_del(&mut r)?;
                let dir = r.is_dir()?;
                r.set_size(0)?;
                r.set_dtime(v.now.sec as u32)?;
                v.put_raw(&mut r)?;
                v.free_inode(ino, dir)?;
                push(&mut v.gone, ino)?;
                Ok(true)
            })?;
            if done {
                return Ok(());
            }
        }
    }

    /// Free the blocks behind `size` and take the inode off the orphan list.
    pub(super) fn cut(&mut self, ino: u32, size: u64) -> Result<()> {
        let from = size.div_ceil(self.bs() as u64);
        loop {
            let done = self.op(|v| {
                let mut r = v.raw(ino)?;
                let done = v.cut_blocks(&mut r, from)?;
                if done && r.nlink()? != 0 {
                    v.orphan_del(&mut r)?;
                }
                v.put_raw(&mut r)?;
                Ok(done)
            })?;
            if done {
                return Ok(());
            }
        }
    }

    /// Zero the stored bytes behind `size` in its last block, in place. Nobody else may write the file meanwhile.
    fn zero_tail(&mut self, ino: u32, size: u64) -> Result<()> {
        let bs = self.bs() as u64;
        let into = (size % bs) as usize;
        if into == 0 {
            return Ok(());
        }
        let ip = Inode::parse_any(&self.fs.sb, ino, &self.fs.inode_bytes(ino)?)?;
        if let Kind::Data(p) = self.fs.map(&ip, size / bs, 1)?.kind {
            self.zone_free(p, 1)?;
            let mut b = zeroed(self.bs())?;
            self.dev().read_at(p << self.fs.sb.block_bits, &mut b)?;
            let t = b.get_mut(into..).ok_or(Error::Invalid)?;
            if t.iter().any(|x| *x != 0) {
                t.fill(0);
                self.dev().write_at(p << self.fs.sb.block_bits, &b)?;
            }
        }
        Ok(())
    }

    fn max_size(&self) -> u64 { (LBLK_END << self.fs.sb.block_bits).min(i64::MAX as u64) }

    /// Set the size of a file. No write of its data may be under way.
    pub fn truncate(&mut self, ino: u32, size: u64) -> Result<()> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        let ip = self.stat(ino)?;
        if !ip.is_reg() {
            return Err(if ip.is_dir() { Error::IsDir } else { Error::Invalid });
        }
        if size > self.max_size() {
            return Err(Error::FileTooBig);
        }
        self.zero_tail(ino, size.min(ip.size))?;
        let shrink = size < ip.size;
        self.op(|v| {
            let mut r = v.raw(ino)?;
            r.set_size(size)?;
            r.set_mtime(v.now)?;
            r.set_ctime(v.now)?;
            if shrink && r.nlink()? != 0 {
                v.orphan_add(&mut r)?;
            }
            v.put_raw(&mut r)
        })?;
        if let Some(l) = self.live.get_mut(&ino) {
            l.size = size;
        }
        if shrink { self.cut(ino, size) } else { Ok(()) }
    }

    // ---- file data ----

    /// Prepare a write of `len` bytes at `pos`: every block has a place on the device, new ones marked as unwritten. Returns how many bytes can be
    /// written (fewer than `len` when the volume is full). When `pos` lies behind the end of the file, no write-back of it may be under way.
    pub fn begin_write(&mut self, ino: u32, pos: u64, len: u64) -> Result<u64> {
        if self.dead {
            return Err(Error::ReadOnly);
        }
        if len == 0 {
            return Ok(0);
        }
        let old = self.size(ino)?;
        if pos >= self.max_size() {
            return Err(Error::FileTooBig);
        }
        let end = pos.saturating_add(len).min(self.max_size());
        if pos > old {
            self.zero_tail(ino, old)?;
        }
        let bits = self.fs.sb.block_bits;
        let (mut l, last) = (pos >> bits, end.div_ceil(1 << bits));
        while l < last {
            match self.op(|v| v.fill_hole(ino, l, last)) {
                Ok(n) => l = n,
                Err(Error::NoSpace) if l << bits > pos => return Ok((l << bits) - pos),
                Err(e) => return Err(e),
            }
        }
        Ok(end - pos)
    }

    /// Blocks for the holes in the bytes `[off, end)`, as far as the file reaches: pages of a mapping that were written there.
    pub fn fill(&mut self, ino: u32, off: u64, end: u64) -> Result<()> {
        let bits = self.fs.sb.block_bits;
        let (mut l, last) = (off >> bits, end.min(self.size(ino)?).div_ceil(1 << bits));
        while l < last {
            l = self.op(|v| v.fill_hole(ino, l, last))?;
        }
        Ok(())
    }

    /// Give the holes in `[l, end)` unwritten blocks, as many as fit an operation; returns where to go on.
    fn fill_hole(&mut self, ino: u32, mut l: u64, end: u64) -> Result<u64> {
        let mut r = self.raw(ino)?;
        let start = l;
        while l < end && self.roomy() {
            let ip = self.parse(&r)?;
            let run = self.fs.map(&ip, l, end - l)?;
            if run.kind != Kind::Hole {
                l += run.len;
                continue;
            }
            if r.flags()? & FL_EXTENTS == 0 {
                return Err(Error::Unsupported("new blocks for a file with a block map"));
            }
            let goal = self.goal(&r, l)?;
            let (p, n) = match self.alloc_blocks(goal, run.len.min(32767) as u32) {
                Err(Error::NoSpace) if l > start => break,
                x => x?,
            };
            self.ext_insert(&mut r, Ent { l: l as u32, len: n, p, un: true })?;
            r.add_blocks(&self.fs.sb, n as i64)?;
            l += n as u64;
        }
        if !self.fs.dev.op.is_empty() {
            self.put_raw(&mut r)?;
        }
        Ok(l)
    }

    /// The caller's cache holds new data up to `end` (None: nothing landed).
    pub fn end_write(&mut self, ino: u32, end: Option<u64>) -> Result<()> {
        let Some(end) = end else { return Ok(()) };
        if let Some(l) = self.live.get_mut(&ino) {
            l.size = l.size.max(end);
        }
        self.op(|v| {
            let mut r = v.raw(ino)?;
            r.set_mtime(v.now)?;
            r.set_ctime(v.now)?;
            v.put_raw(&mut r)
        })
    }

    /// Where the bytes `[off, off + len)` of a file are, in whole sectors as `off` is. `write`: the places for new data (holes end the list).
    /// Returns the number of pieces.
    pub fn map(&self, ino: u32, off: u64, len: u64, write: bool, out: &mut [Seg]) -> Result<usize> {
        let ip = self.stat(ino)?;
        let bits = self.fs.sb.block_bits;
        let end = off.saturating_add(len).min(if write { ip.size.next_multiple_of(1 << bits) } else { ip.size });
        let (mut at, mut n) = (off, 0);
        while at < end && n < out.len() {
            let into = at & ((1 << bits) - 1);
            let (mut l, want) = (at >> bits, end.div_ceil(1 << bits));
            let run = self.fs.map(&ip, l, want - l)?;
            let dev = match run.kind {
                Kind::Data(p) => Some((p << bits) + into),
                Kind::Unwritten if write => Some((self.unwritten_at(ino, l)? << bits) + into),
                Kind::Hole if write => break,
                _ => None,
            };
            if write {
                self.zone_free((dev.unwrap_or(0)) >> bits, run.len)?;
            }
            l += run.len;
            let len = (l << bits).min(end) - at;
            if let Some(s) = out.get_mut(n) {
                *s = Seg { dev, len };
            }
            n += 1;
            at += len;
        }
        Ok(n)
    }
    fn unwritten_at(&self, ino: u32, l: u64) -> Result<u64> { self.goal(&self.raw(ino)?, l) }

    /// The device has the data of `[off, end)`: show it, and let the stored size reach it.
    pub fn wrote(&mut self, ino: u32, off: u64, end: u64) -> Result<()> {
        self.nofail = true;
        let r = self.wrote_in(ino, off, end);
        self.nofail = false;
        r
    }
    fn wrote_in(&mut self, ino: u32, off: u64, end: u64) -> Result<()> {
        let bits = self.fs.sb.block_bits;
        let end = end.min(self.size(ino)?);
        let (mut l, last) = (off >> bits, end.div_ceil(1 << bits));
        while l < last {
            l = self.op(|v| {
                let mut r = v.raw(ino)?;
                let mut n = l;
                if r.flags()? & FL_EXTENTS != 0 {
                    while n < last && v.roomy() {
                        n = v.ext_written(&mut r, n, last)?;
                    }
                } else {
                    n = last;
                }
                let grown = n == last && end > r.size()?;
                if grown {
                    r.set_size(end)?;
                }
                v.put_changed(&mut r)?;
                Ok(n)
            })?;
        }
        Ok(())
    }
    /// Store an inode if it differs from its stored state.
    fn put_changed(&mut self, r: &mut Raw) -> Result<()> { if self.fs.inode_bytes(r.ino)? == r.b { Ok(()) } else { self.put_raw(r) } }

    /// `fallocate`: blocks for the range; `keep`: the size stays.
    pub fn fallocate(&mut self, ino: u32, off: u64, len: u64, keep: bool) -> Result<()> {
        let end = off.checked_add(len).filter(|e| *e <= self.max_size()).ok_or(Error::FileTooBig)?;
        if self.begin_write(ino, off, len)? < len {
            return Err(Error::NoSpace);
        }
        if !keep && end > self.size(ino)? { self.truncate(ino, end) } else { Ok(()) }
    }

    // ---- attributes ----

    pub fn set_attr(&mut self, ino: u32, s: &Set<'_>) -> Result<()> {
        self.op(|v| {
            let mut r = v.raw(ino)?;
            if let Some(m) = s.mode {
                r.set_mode(r.mode()? & S_IFMT | m & 0o7777)?;
            }
            let mode = r.mode()?;
            if s.kill != 0 && !r.is_dir()? {
                let k = if mode & 0o2010 == 0o2010 { 0o6000 } else { 0o4000 };
                r.set_mode(mode & !(k & s.kill))?;
            }
            if s.kill_caps && !r.is_dir()? && !v.fs.no_xattrs(&v.parse(&r)?) {
                match v.xattr_in(&mut r, crate::xattr::SECURITY, b"capability", None, false, false) {
                    Err(Error::NoData) => {}
                    x => x?,
                }
            }
            r.set_owner(s.uid, s.gid)?;
            if let Some(t) = s.atime {
                r.set_atime(t)?;
            }
            if let Some(t) = s.mtime {
                r.set_mtime(t)?;
            }
            if let Some(a) = s.acl {
                match v.xattr_in(&mut r, crate::xattr::ACL_ACCESS, b"", (!a.is_empty()).then_some(a), false, false) {
                    Err(Error::NoData) => {}
                    x => x?,
                }
            }
            r.set_ctime(v.now)?;
            v.put_raw(&mut r)
        })
    }

    // ---- names ----

    fn dir_raw(&self, dir: u32) -> Result<Raw> {
        let r = self.raw(dir)?;
        if !r.is_dir()? {
            return Err(Error::NotDir);
        }
        if r.nlink()? == 0 { Err(Error::NotFound) } else { Ok(r) }
    }
    fn touch(&self, r: &mut Raw) -> Result<()> {
        r.set_mtime(self.now)?;
        r.set_ctime(self.now)
    }
    fn missing(&self, dir: &Raw, name: &[u8]) -> Result<()> {
        match self.fs.lookup(&self.parse(dir)?, name) {
            Ok(_) => Err(Error::Exists),
            Err(Error::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }
    /// One subdirectory more. A count that no longer fits becomes 1, which means "not counted".
    fn sub_add(&self, r: &mut Raw) -> Result<()> {
        let n = r.nlink()?;
        if n == 1 {
            return Ok(());
        }
        if n < LINK_MAX {
            return r.set_nlink(n + 1);
        }
        if self.fs.sb.has_ro(RO_DIR_NLINK) && r.flags()? & FL_INDEX != 0 { r.set_nlink(1) } else { Err(Error::TooManyLinks) }
    }
    fn sub_del(&self, r: &mut Raw) -> Result<()> {
        let n = r.nlink()?;
        if n > 2 { r.set_nlink(n - 1) } else { Ok(()) }
    }

    pub fn create(&mut self, dir: u32, name: &[u8], n: &New<'_>) -> Result<u32> {
        if name.len() > 255 {
            return Err(Error::NameTooLong);
        }
        self.op(|v| {
            let mut d = v.dir_raw(dir)?;
            v.missing(&d, name)?;
            let ino = v.new_inode(&d, n)?;
            if n.mode & S_IFMT == S_IFDIR {
                v.sub_add(&mut d)?;
            }
            v.dir_add(&mut d, name, ino, ftype_of(n.mode))?;
            v.touch(&mut d)?;
            v.put_raw(&mut d)?;
            Ok(ino)
        })
    }

    fn new_inode(&mut self, d: &Raw, n: &New<'_>) -> Result<u32> {
        let dir = n.mode & S_IFMT == S_IFDIR;
        let ino = self.alloc_inode(d.ino, dir)?;
        let size = self.fs.sb.inode_size as usize;
        let mut r = Raw { ino, b: zeroed(size)? };
        if size > 128 {
            put16(&mut r.b, 0x80, 32)?;
        }
        self.gen_seed = self.gen_seed.wrapping_mul(0x9E37_79B1).wrapping_add(ino | 1);
        put32(&mut r.b, 0x64, self.gen_seed.max(1))?;
        r.set_mode(n.mode)?;
        r.set_owner(Some(n.uid), Some(n.gid))?;
        r.set_nlink(1 + dir as u16)?;
        let now = self.now;
        r.set_atime(now)?;
        r.set_mtime(now)?;
        r.set_ctime(now)?;
        r.set_crtime(now)?;
        let mut flags = d.flags()? & INHERIT;
        match n.mode & S_IFMT {
            S_IFREG | S_IFDIR => {
                flags |= FL_EXTENTS;
                ext::empty_root(&mut r.b)?;
            }
            S_IFLNK => {
                let t = n.target;
                if t.is_empty() || t.contains(&0) {
                    return Err(Error::Invalid);
                }
                if t.len() >= self.bs().min(4096) {
                    return Err(Error::NameTooLong);
                }
                flags &= !0x8;
                if t.len() < 60 {
                    put(&mut r.b, 0x28, t)?;
                } else {
                    flags |= FL_EXTENTS;
                    ext::empty_root(&mut r.b)?;
                }
            }
            0o020000 | 0o060000 => {
                let (a, b) = n.rdev;
                if a >= 1 << 12 || b >= 1 << 20 {
                    return Err(Error::Invalid);
                }
                if a < 256 && b < 256 { put32(&mut r.b, 0x28, a << 8 | b)? } else { put32(&mut r.b, 0x2C, b & 0xff | a << 8 | (b & !0xff) << 12)? }
            }
            0o010000 | 0o140000 => {}
            _ => return Err(Error::Invalid),
        }
        r.set_flags(flags)?;
        // the slot must hold an inode before anything reads it
        self.put_raw(&mut r)?;
        if dir {
            self.dir_init(&mut r, d.ino)?;
        }
        if n.mode & S_IFMT == S_IFLNK {
            if flags & FL_EXTENTS != 0 {
                let goal = self.goal(&r, 0)?;
                let (p, _) = self.alloc_blocks(goal, 1)?;
                let mut b = zeroed(self.bs())?;
                put(&mut b, 0, n.target)?;
                // nothing leads to this block before the commit
                self.dev().write_at(p << self.fs.sb.block_bits, &b)?;
                self.ext_insert(&mut r, Ent { l: 0, len: 1, p, un: false })?;
                r.add_blocks(&self.fs.sb, 1)?;
            }
            r.set_size(n.target.len() as u64)?;
        }
        for (i, name, v) in n.xattrs {
            self.xattr_in(&mut r, *i, name, Some(v), false, false)?;
        }
        self.put_raw(&mut r)?;
        Ok(ino)
    }

    pub fn link(&mut self, ino: u32, dir: u32, name: &[u8]) -> Result<()> {
        if name.len() > 255 {
            return Err(Error::NameTooLong);
        }
        self.op(|v| {
            let mut r = v.raw(ino)?;
            if r.is_dir()? {
                return Err(Error::Perm);
            }
            match r.nlink()? {
                0 => return Err(Error::NotFound),
                LINK_MAX.. => return Err(Error::TooManyLinks),
                n => r.set_nlink(n + 1)?,
            }
            r.set_ctime(v.now)?;
            v.put_raw(&mut r)?;
            let mut d = v.dir_raw(dir)?;
            v.missing(&d, name)?;
            v.dir_add(&mut d, name, ino, ftype_of(r.mode()?))?;
            v.touch(&mut d)?;
            v.put_raw(&mut d)
        })
    }

    /// One name less for `ino`; without any it goes to the orphan list. True: nobody holds it any more.
    fn drop_name(&mut self, ino: u32) -> Result<bool> {
        let mut r = self.raw(ino)?;
        let n = if r.is_dir()? { 0 } else { r.nlink()?.checked_sub(1).ok_or(Error::Corrupt("link count"))? };
        r.set_nlink(n)?;
        r.set_ctime(self.now)?;
        if n == 0 {
            self.orphan_add(&mut r)?;
        }
        self.put_raw(&mut r)?;
        Ok(n == 0 && !self.live.contains_key(&ino))
    }

    /// Remove a name. Returns the inode it had.
    pub fn unlink(&mut self, dir: u32, name: &[u8], rmdir: bool) -> Result<u32> {
        if matches!(name, b"." | b"..") {
            return Err(if name == b"." { Error::Invalid } else { Error::NotEmpty });
        }
        let (ino, free) = self.op(|v| {
            let mut d = v.dir_raw(dir)?;
            let ino = v.fs.lookup(&v.parse(&d)?, name)?;
            let ip = v.fs.inode(ino)?;
            v.may_go(&ip, rmdir)?;
            v.dir_remove(&d, name)?;
            if rmdir {
                v.sub_del(&mut d)?;
            }
            v.touch(&mut d)?;
            v.put_raw(&mut d)?;
            Ok((ino, v.drop_name(ino)?))
        })?;
        if free {
            self.finish(ino);
        }
        Ok(ino)
    }
    fn may_go(&self, ip: &Inode, dir: bool) -> Result<()> {
        match (ip.is_dir(), dir) {
            (true, false) => Err(Error::IsDir),
            (false, true) => Err(Error::NotDir),
            (true, true) if ip.ino == ROOT_INO || !self.dir_empty(ip)? => Err(Error::NotEmpty),
            _ => Ok(()),
        }
    }
    /// Delete an inode whose name is gone. An error does not undo that; the orphan list keeps the rest for the next mount.
    fn finish(&mut self, ino: u32) { let _ = self.delete(ino); }

    /// Is directory `a` the directory `d`, or above it?
    fn above(&self, a: u32, mut d: u32) -> Result<bool> {
        for _ in 0..self.fs.sb.inodes_count {
            if d == a {
                return Ok(true);
            }
            if d == ROOT_INO {
                return Ok(false);
            }
            d = self.fs.lookup(&self.fs.inode(d)?, b"..")?;
        }
        Err(Error::Corrupt("directory loop"))
    }

    /// Rename; `exchange` swaps two names. Returns the inode that lost its name to this, if there was one.
    pub fn rename(&mut self, od: u32, on: &[u8], nd: u32, nn: &[u8], noreplace: bool, exchange: bool) -> Result<Option<u32>> {
        if [on, nn].iter().any(|n| matches!(*n, b"." | b"..")) {
            return Err(Error::Invalid);
        }
        if nn.len() > 255 {
            return Err(Error::NameTooLong);
        }
        let old = self.op(|v| {
            let a = v.dir_raw(od)?;
            let ino = v.fs.lookup(&v.parse(&a)?, on)?;
            let ip = v.fs.inode(ino)?;
            let other = match v.fs.lookup(&v.parse(&v.dir_raw(nd)?)?, nn) {
                Ok(i) => Some(v.fs.inode(i)?),
                Err(Error::NotFound) => None,
                Err(e) => return Err(e),
            };
            if noreplace && other.is_some() {
                return Err(Error::Exists);
            }
            if exchange && other.is_none() {
                return Err(Error::NotFound);
            }
            if other.as_ref().is_some_and(|o| o.ino == ino) {
                return Ok(None);
            }
            if od != nd && (ip.is_dir() && v.above(ino, nd)? || exchange && other.as_ref().is_some_and(|o| o.is_dir()) && v.above(other.as_ref().map_or(0, |o| o.ino), od)?) {
                return Err(Error::Invalid);
            }
            let moves = |i: &Inode| i.is_dir() && od != nd;
            if exchange {
                let o = other.ok_or(Error::NotFound)?;
                v.dir_set(&a, on, o.ino, ftype_of(o.mode))?;
                let b = v.dir_raw(nd)?;
                v.dir_set(&b, nn, ino, ftype_of(ip.mode))?;
                for (i, from, to) in [(&ip, od, nd), (&o, nd, od)] {
                    v.moved(i.ino, moves(i).then_some(to))?;
                    if moves(i) {
                        v.edit_dir(from, |v, r| v.sub_del(r))?;
                        v.edit_dir(to, |v, r| v.sub_add(r))?;
                    }
                }
                v.edit_dir(od, |_, _| Ok(()))?;
                v.edit_dir(nd, |_, _| Ok(()))?;
                return Ok(None);
            }
            let mut free = None;
            if let Some(o) = &other {
                v.may_go(o, ip.is_dir())?;
                let b = v.dir_raw(nd)?;
                v.dir_set(&b, nn, ino, ftype_of(ip.mode))?;
                if o.is_dir() {
                    v.edit_dir(nd, |v, r| v.sub_del(r))?;
                }
                free = Some((o.ino, v.drop_name(o.ino)?));
            } else {
                let mut b = v.dir_raw(nd)?;
                v.dir_add(&mut b, nn, ino, ftype_of(ip.mode))?;
                v.put_raw(&mut b)?;
            }
            // read again: the same directory may have got a block or an index
            let a = v.dir_raw(od)?;
            v.dir_remove(&a, on)?;
            v.edit_dir(od, |_, _| Ok(()))?;
            v.edit_dir(nd, |_, _| Ok(()))?;
            v.moved(ino, moves(&ip).then_some(nd))?;
            if moves(&ip) {
                v.edit_dir(od, |v, r| v.sub_del(r))?;
                v.edit_dir(nd, |v, r| v.sub_add(r))?;
            }
            Ok(free)
        })?;
        if let Some((ino, true)) = old {
            self.finish(ino);
        }
        Ok(old.map(|o| o.0))
    }
    /// Change a directory's inode; its times are set.
    fn edit_dir(&mut self, dir: u32, f: impl FnOnce(&Self, &mut Raw) -> Result<()>) -> Result<()> {
        let mut r = self.raw(dir)?;
        f(self, &mut r)?;
        self.touch(&mut r)?;
        self.put_raw(&mut r)
    }
    /// A renamed inode: its change time and, for a directory with a new parent, "..".
    fn moved(&mut self, ino: u32, parent: Option<u32>) -> Result<()> {
        let mut r = self.raw(ino)?;
        r.set_ctime(self.now)?;
        self.put_raw(&mut r)?;
        match parent {
            Some(p) => self.dir_set(&r, b"..", p, 2),
            None => Ok(()),
        }
    }
}
