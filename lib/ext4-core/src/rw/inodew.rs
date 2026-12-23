//! Inodes as bytes, for changes; the orphan list.
use super::*;
use crate::inode::*;

/// The stored bytes of one inode.
pub(super) struct Raw {
    pub ino: u32,
    pub b: Vec<u8>,
}

impl Raw {
    pub fn mode(&self) -> Result<u16> { le16(&self.b, 0) }
    pub fn is_dir(&self) -> Result<bool> { Ok(self.mode()? & S_IFMT == S_IFDIR) }
    pub fn set_mode(&mut self, m: u16) -> Result<()> { put16(&mut self.b, 0, m) }
    pub fn nlink(&self) -> Result<u16> { le16(&self.b, 0x1A) }
    pub fn set_nlink(&mut self, n: u16) -> Result<()> { put16(&mut self.b, 0x1A, n) }
    pub fn flags(&self) -> Result<u32> { le32(&self.b, 0x20) }
    pub fn set_flags(&mut self, f: u32) -> Result<()> { put32(&mut self.b, 0x20, f) }
    pub fn size(&self) -> Result<u64> { Ok(le32(&self.b, 4)? as u64 | if self.mode()? & S_IFMT == S_IFREG { (le32(&self.b, 0x6C)? as u64) << 32 } else { 0 }) }
    pub fn set_size(&mut self, n: u64) -> Result<()> {
        put32(&mut self.b, 4, n as u32)?;
        if self.mode()? & S_IFMT == S_IFREG { put32(&mut self.b, 0x6C, (n >> 32) as u32) } else { Ok(()) }
    }
    pub fn set_owner(&mut self, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        for (v, lo, hi) in [(uid, 2, 0x78), (gid, 0x18, 0x7A)] {
            if let Some(v) = v {
                put16(&mut self.b, lo, v as u16)?;
                put16(&mut self.b, hi, (v >> 16) as u16)?;
            }
        }
        Ok(())
    }
    /// The next inode of the orphan list, or the time of the deletion.
    pub fn dtime(&self) -> Result<u32> { le32(&self.b, 0x14) }
    pub fn set_dtime(&mut self, v: u32) -> Result<()> { put32(&mut self.b, 0x14, v) }
    pub fn file_acl(&self) -> Result<u64> { Ok(le32(&self.b, 0x68)? as u64 | (le16(&self.b, 0x76)? as u64) << 32) }
    pub fn set_file_acl(&mut self, v: u64) -> Result<()> {
        put32(&mut self.b, 0x68, v as u32)?;
        put16(&mut self.b, 0x76, (v >> 32) as u16)
    }
    pub fn seed(&self, sb: &Super) -> Result<u32> { Ok(crc32c(crc32c(sb.csum_seed, &self.ino.to_le_bytes()), sub(&self.b, 0x64, 4)?)) }

    fn extra(&self) -> Result<usize> { if self.b.len() > 128 { Ok(le16(&self.b, 0x80)? as usize) } else { Ok(0) } }
    fn set_time(&mut self, lo: usize, ext: usize, t: Time) -> Result<()> {
        let has = self.b.len() > 128 && ext + 4 <= 128 + self.extra()?;
        let (s, e) = split_time(t, has);
        put32(&mut self.b, lo, s)?;
        if has { put32(&mut self.b, ext, e) } else { Ok(()) }
    }
    pub fn set_atime(&mut self, t: Time) -> Result<()> { self.set_time(0x08, 0x8C, t) }
    pub fn set_mtime(&mut self, t: Time) -> Result<()> { self.set_time(0x10, 0x88, t) }
    pub fn set_ctime(&mut self, t: Time) -> Result<()> { self.set_time(0x0C, 0x84, t) }
    pub fn set_crtime(&mut self, t: Time) -> Result<()> { if self.b.len() > 128 && self.extra()? >= 24 { self.set_time(0x90, 0x94, t) } else { Ok(()) } }

    /// Count `n` blocks more (or less) as used by the inode.
    pub fn add_blocks(&mut self, sb: &Super, n: i64) -> Result<()> {
        let huge = sb.has_ro(RO_HUGE_FILE);
        let per = (sb.block_size() / 512) as u64;
        let mut v = le32(&self.b, 0x1C)? as u64 | if huge { (le16(&self.b, 0x74)? as u64) << 32 } else { 0 };
        if huge && self.flags()? & FL_HUGE_FILE != 0 {
            v = v.checked_mul(per).ok_or(Error::Corrupt("inode: block count"))?;
        }
        v = v.checked_add_signed(n * per as i64).ok_or(Error::Corrupt("inode: block count"))?;
        if v >> if huge { 48 } else { 32 } != 0 {
            return Err(Error::FileTooBig);
        }
        self.set_flags(self.flags()? & !FL_HUGE_FILE)?;
        put32(&mut self.b, 0x1C, v as u32)?;
        if huge { put16(&mut self.b, 0x74, (v >> 32) as u16) } else { Ok(()) }
    }
}

impl<D: BlockDevMut> RwFs<D> {
    /// An inode for a change; its checksum is verified.
    pub(super) fn raw(&self, ino: u32) -> Result<Raw> {
        let b = self.fs.inode_bytes(ino)?;
        Inode::parse_any(&self.fs.sb, ino, &b)?;
        Ok(Raw { ino, b })
    }
    pub(super) fn parse(&self, r: &Raw) -> Result<Inode> {
        // `parse` checks the checksum, which a changed inode gets when it is stored
        let mut b = copied(&r.b)?;
        self.seal_inode(r.ino, &mut b)?;
        Inode::parse_any(&self.fs.sb, r.ino, &b)
    }
    fn seal_inode(&self, ino: u32, b: &mut [u8]) -> Result<()> {
        if !self.csum() {
            return Ok(());
        }
        let wide = b.len() > 128 && le16(b, 0x80)? >= 4;
        put16(b, 0x7C, 0)?;
        if wide {
            put16(b, 0x82, 0)?;
        }
        let seed = crc32c(crc32c(self.fs.sb.csum_seed, &ino.to_le_bytes()), sub(b, 0x64, 4)?);
        let c = crc32c(seed, b);
        put16(b, 0x7C, c as u16)?;
        if wide { put16(b, 0x82, (c >> 16) as u16) } else { Ok(()) }
    }
    pub(super) fn put_raw(&mut self, r: &mut Raw) -> Result<()> {
        self.seal_inode(r.ino, &mut r.b)?;
        let (blk, off) = self.fs.inode_pos(r.ino)?;
        self.edit(blk, |b| put(b, off, &r.b))
    }

    fn keep_orphans(&mut self) -> Result<()> {
        if self.orphans_before.is_none() {
            let mut v = Vec::new();
            v.try_reserve_exact(self.orphans.len()).map_err(|_| Error::NoMem)?;
            v.extend_from_slice(&self.orphans);
            self.orphans_before = Some(v);
        }
        Ok(())
    }
    /// Put an inode on the orphan list: a crash finishes its deletion or truncation. The caller stores `r`.
    pub(super) fn orphan_add(&mut self, r: &mut Raw) -> Result<()> {
        if self.orphans.contains(&r.ino) {
            return Ok(());
        }
        self.keep_orphans()?;
        r.set_dtime(self.orphans.last().copied().unwrap_or(0))?;
        push(&mut self.orphans, r.ino)?;
        let ino = r.ino;
        self.edit_super(|b| put32(b, SB_LAST_ORPHAN, ino))
    }
    /// Take it off again. The caller stores `r`.
    pub(super) fn orphan_del(&mut self, r: &mut Raw) -> Result<()> {
        let Some(i) = self.orphans.iter().position(|o| *o == r.ino) else { return Ok(()) };
        self.keep_orphans()?;
        let next = if i > 0 { self.orphans.get(i - 1).copied().unwrap_or(0) } else { 0 };
        match self.orphans.get(i + 1).copied() {
            None => self.edit_super(|b| put32(b, SB_LAST_ORPHAN, next))?,
            Some(n) => {
                let mut p = self.raw(n)?;
                p.set_dtime(next)?;
                self.put_raw(&mut p)?;
            }
        }
        self.orphans.remove(i);
        r.set_dtime(0)
    }

    /// Finish what a crash interrupted: delete the inodes without a name, cut the others to their size.
    pub(super) fn work_off_orphans(&mut self) -> Result<()> {
        let mut raw = [0u8; SB_SIZE];
        self.fs.read_bytes(SB_OFFSET, &mut raw)?;
        let mut ino = le32(&raw, SB_LAST_ORPHAN)?;
        let mut v = Vec::new();
        while ino != 0 {
            if ino < self.fs.sb.first_ino || v.len() >= self.fs.sb.inodes_count as usize {
                return Err(Error::Corrupt("orphan list"));
            }
            push(&mut v, ino)?;
            ino = self.raw(ino)?.dtime()?;
        }
        v.reverse();
        self.orphans = v;
        while let Some(ino) = self.orphans.last().copied() {
            let r = self.raw(ino)?;
            if r.nlink()? == 0 {
                self.delete(ino)?;
            } else {
                let size = r.size()?;
                self.cut(ino, size)?;
            }
        }
        self.gone.clear();
        self.commit()
    }
}
