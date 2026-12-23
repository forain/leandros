//! Storing extended attributes: in the inode as far as they fit, the rest in one block.
use super::inodew::Raw;
use super::*;
use crate::xattr::MAGIC as X_MAGIC;

struct Attr {
    index: u8,
    name: Vec<u8>,
    val: Vec<u8>,
}
impl Attr {
    fn entry(&self) -> usize { 16 + self.name.len().next_multiple_of(4) }
    fn value(&self) -> usize { self.val.len().next_multiple_of(4) }
    fn hash(&self) -> u32 {
        let h = self.name.iter().fold(0u32, |h, c| h.rotate_left(5) ^ *c as u32);
        self.val.chunks(4).fold(h, |h, w| {
            let mut x = [0u8; 4];
            x.iter_mut().zip(w).for_each(|(a, b)| *a = *b);
            h.rotate_left(16) ^ u32::from_le_bytes(x)
        })
    }
}

/// Write the attributes into `b`: entries from `at` on, values from the end; offsets count from `base`.
fn lay_out(b: &mut [u8], at: usize, base: usize, v: &[&Attr]) -> Result<()> {
    let (mut o, mut end) = (at, b.len());
    for a in v {
        end -= a.value();
        put(b, o, &[a.name.len() as u8, a.index])?;
        put16(b, o + 2, if a.val.is_empty() { 0 } else { (end - base) as u16 })?;
        put32(b, o + 8, a.val.len() as u32)?;
        put32(b, o + 12, a.hash())?;
        put(b, o + 16, &a.name)?;
        put(b, end, &a.val)?;
        o += a.entry();
    }
    Ok(())
}

/// `system.posix_acl_*` as Linux passes it (version 2) to the stored form (version 1).
pub fn acl_from_posix(v: &[u8]) -> Result<Vec<u8>> {
    if v.len() < 4 || (v.len() - 4) % 8 != 0 || le32(v, 0)? != 2 {
        return Err(Error::Invalid);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(v.len()).map_err(|_| Error::NoMem)?;
    out.extend_from_slice(&1u32.to_le_bytes());
    for e in v.get(4..).unwrap_or(&[]).chunks_exact(8) {
        out.extend_from_slice(sub(e, 0, 4)?);
        match le16(e, 0)? {
            2 | 8 => out.extend_from_slice(sub(e, 4, 4)?),
            1 | 4 | 0x10 | 0x20 => {}
            _ => return Err(Error::Invalid),
        }
    }
    Ok(out)
}

impl<D: BlockDevMut> RwFs<D> {
    /// Set (`val`) or remove an attribute, given by name space index and the rest of its name. An ACL comes in its stored form.
    /// `create`/`replace`: fail when it exists / when it does not.
    pub fn set_xattr(&mut self, ino: u32, index: u8, name: &[u8], val: Option<&[u8]>, create: bool, replace: bool) -> Result<()> {
        if self.fs.sb.compat & COMPAT_EXT_ATTR == 0 {
            return Err(Error::Unsupported("no ext_attr feature"));
        }
        self.op(|v| {
            let mut r = v.raw(ino)?;
            v.xattr_in(&mut r, index, name, val, create, replace)?;
            r.set_ctime(v.now)?;
            v.put_raw(&mut r)
        })
    }

    /// `set_xattr` as part of an operation. The caller stores `r`.
    pub(super) fn xattr_in(&mut self, r: &mut Raw, index: u8, name: &[u8], val: Option<&[u8]>, create: bool, replace: bool) -> Result<()> {
        let ip = self.parse(r)?;
        let mut all: Vec<Attr> = Vec::new();
        let mut found = false;
        for x in self.fs.xattrs(&ip)? {
            let mine = x.index == index && x.name == name;
            found |= mine;
            if !mine {
                let val = self.fs.xattr_value(&ip, &x)?;
                push(&mut all, Attr { index: x.index, name: x.name, val })?;
            }
        }
        match val {
            _ if found && create => return Err(Error::Exists),
            _ if !found && (replace || val.is_none()) => return Err(Error::NoData),
            Some(d) => push(&mut all, Attr { index, name: copied(name)?, val: copied(d)? })?,
            None => {}
        }

        let size = r.b.len();
        let body = if size > 128 { 128 + le16(&r.b, 0x80)? as usize } else { size };
        let bs = self.bs();
        // In the inode: magic number, entries, four zero bytes, values.
        let mut room = (size - body).saturating_sub(8);
        let mut room2 = bs - 32 - 4;
        let (mut inside, mut outside): (Vec<&Attr>, Vec<&Attr>) = (Vec::new(), Vec::new());
        for a in &all {
            let n = a.entry() + a.value();
            if n <= room {
                room -= n;
                push(&mut inside, a)?;
            } else if n <= room2 {
                room2 -= n;
                push(&mut outside, a)?;
            } else {
                return Err(Error::NoSpace);
            }
        }
        if size - body >= 8 {
            let b = wr(&mut r.b, body, size - body)?;
            b.fill(0);
            if !inside.is_empty() {
                put32(b, 0, X_MAGIC)?;
                lay_out(b, 4, 4, &inside)?;
            }
        }
        self.xattr_block(r, outside)
    }

    fn xattr_block(&mut self, r: &mut Raw, mut v: Vec<&Attr>) -> Result<()> {
        let old = r.file_acl()?;
        let mut at = old;
        if old != 0 {
            let ip = self.parse(r)?;
            let b = self.fs.acl_block(&ip)?;
            self.zone_free(old, 1)?;
            let refs = le32(&b, 4)?;
            if refs == 0 {
                return Err(Error::Corrupt("attribute block without an owner"));
            }
            if refs > 1 || v.is_empty() {
                self.drop_block(r, old, refs, b)?;
                at = 0;
            }
        }
        if v.is_empty() {
            return Ok(());
        }
        if at == 0 {
            let goal = self.fs.sb.group_first_block((r.ino - 1) / self.fs.sb.inodes_per_group);
            at = self.alloc_blocks(goal, 1)?.0;
            r.add_blocks(&self.fs.sb, 1)?;
            r.set_file_acl(at)?;
        }
        v.sort_by(|a, b| (a.index, a.name.len(), &a.name).cmp(&(b.index, b.name.len(), &b.name)));
        let mut b = zeroed(self.bs())?;
        put32(&mut b, 0, X_MAGIC)?;
        put32(&mut b, 4, 1)?;
        put32(&mut b, 8, 1)?;
        let h = v.iter().map(|a| a.hash()).try_fold(0u32, |h, x| if x == 0 { None } else { Some(h.rotate_left(16) ^ x) });
        put32(&mut b, 12, h.unwrap_or(0))?;
        lay_out(&mut b, 32, 0, &v)?;
        self.seal_xattrs(at, &mut b)?;
        self.put(at, b)
    }
    fn seal_xattrs(&self, blk: u64, b: &mut [u8]) -> Result<()> {
        if !self.csum() {
            return Ok(());
        }
        put32(b, 16, 0)?;
        let c = crc32c(crc32c(self.fs.sb.csum_seed, &blk.to_le_bytes()), b);
        put32(b, 16, c)
    }
    /// One owner less for an attribute block.
    fn drop_block(&mut self, r: &mut Raw, blk: u64, refs: u32, mut b: Vec<u8>) -> Result<()> {
        if refs > 1 {
            put32(&mut b, 4, refs - 1)?;
            self.seal_xattrs(blk, &mut b)?;
            self.put(blk, b)?;
        } else {
            self.free_blocks(blk, 1, true)?;
        }
        r.add_blocks(&self.fs.sb, -1)?;
        r.set_file_acl(0)
    }
    /// An inode that goes away leaves its attribute block.
    pub(super) fn drop_xattrs(&mut self, r: &mut Raw) -> Result<()> {
        if r.file_acl()? == 0 { Ok(()) } else { self.xattr_block(r, Vec::new()) }
    }
}
