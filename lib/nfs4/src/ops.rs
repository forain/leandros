//! The file operations, one COMPOUND each.
//!
//! A request changes at most one thing. What follows the change (attributes) is a convenience: if it fails, the change is still
//! reported as done, because repeating the request would do it twice.
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::attr::{self, Attrs, SetAttrs};
use crate::client::*;
use crate::env::errno::*;
use crate::proto::*;
use crate::rpc::Cred;
use crate::xdr::Enc;

/// A looked-up or created object; `attrs` is `None` if the server could not deliver them.
#[derive(Clone, Copy, Debug)]
pub struct Node { pub fh: FileHandle, pub attrs: Option<Attrs>, pub cinfo: Option<(u64, u64)> }

/// What CREATE makes (files are made by OPEN).
#[derive(Clone, Copy, Debug)]
pub enum Kind<'a> { Dir, Symlink(&'a [u8]), Blk(u32, u32), Chr(u32, u32), Sock, Fifo }

pub struct DirEnt<'a> { pub cookie: u64, pub name: &'a [u8], pub attrs: Attrs }
/// `last`: the cookie to go on after (also past entries that were skipped).
pub struct Dir { pub verf: [u8; 8], pub eof: bool, pub last: u64 }

#[derive(Clone, Copy, Debug)]
pub struct Written { pub count: usize, pub stable: bool, pub verf: [u8; 8], pub attrs: Option<Attrs> }

fn arr8(b: &[u8]) -> Res<[u8; 8]> { b.try_into().map_err(|_| Error::IO) }
fn name_ok(n: &[u8]) -> Res<()> { if n.len() > NAME_MAX { Err(Error::Os(36)) } else if valid_name(n) { Ok(()) } else { Err(Error::Os(EINVAL)) } }
fn some_attrs(r: &mut Rd) -> Option<Attrs> { r.getattr().ok().filter(Attrs::usable) }

impl Client {
    /// Walk to the exported directory and learn the server's limits.
    pub fn mount_root(&self, path: &[u8]) -> Res<(FileHandle, Attrs)> {
        let c = Cred::ROOT;
        let (mut fh, mut a) = self.run(&c, Shape::READ, &|b| { b.op(op::PUTROOTFH); b.op(op::GETFH); b.getattr(&attr::STAT); },
            &|r| { r.op(op::PUTROOTFH)?; Ok((r.getfh()?, r.getattr()?)) })?;
        for n in path.split(|&b| b == b'/').filter(|n| !n.is_empty() && *n != b".") {
            let x = self.lookup(&c, &fh, n)?;
            fh = x.fh;
            a = x.attrs.ok_or(Error::IO)?;
        }
        if !a.usable() { return Err(Error::IO); }
        if a.ftype != ft::DIR { return Err(Error::Nfs(st::NOTDIR)); }
        let l = self.run(&c, Shape::READ, &|b| { b.putfh(&fh); b.getattr(&attr::LIMITS); }, &|r| { r.op(op::PUTFH)?; r.getattr() })?;
        self.set_limits(|m| {
            let cut = |have: u32, max: u64| if max == 0 { have } else { (have as u64).min(max.max(4096)) as u32 & !4095 };
            m.rsize = cut(m.rsize, l.maxread);
            m.wsize = cut(m.wsize, l.maxwrite);
            m.lease_ns = (if l.lease_s == 0 { 90 } else { l.lease_s.clamp(3, 3600) }) as u64 * 1_000_000_000;
            m.name_max = if l.maxname == 0 { NAME_MAX as u32 } else { l.maxname.min(NAME_MAX as u32) };
            m.xattr = l.xattr;
        });
        Ok((fh, a))
    }

    pub fn lookup(&self, cred: &Cred, dir: &FileHandle, name: &[u8]) -> Res<Node> {
        name_ok(name)?;
        self.run(cred, Shape::READ, &|b| { b.putfh(dir); b.name(op::LOOKUP, name); b.op(op::GETFH); b.getattr(&attr::STAT); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::LOOKUP)?;
            let fh = r.getfh()?;
            let a = r.getattr()?;
            if !a.usable() { return Err(Error::IO); }
            Ok(Node { fh, attrs: Some(a), cinfo: None })
        })
    }

    pub fn getattr(&self, cred: &Cred, fh: &FileHandle) -> Res<Attrs> {
        self.run(cred, Shape::READ, &|b| { b.putfh(fh); b.getattr(&attr::STAT); }, &|r| {
            r.op(op::PUTFH)?;
            let a = r.getattr()?;
            if a.usable() { Ok(a) } else { Err(Error::IO) }
        })
    }

    pub fn statfs(&self, cred: &Cred, fh: &FileHandle) -> Res<Attrs> {
        self.run(cred, Shape::READ, &|b| { b.putfh(fh); b.getattr(&attr::STATFS); }, &|r| { r.op(op::PUTFH)?; r.getattr() })
    }

    /// The `acc` bits of `want` that are allowed, and fresh attributes.
    pub fn access(&self, cred: &Cred, fh: &FileHandle, want: u32) -> Res<(u32, Option<Attrs>)> {
        self.run(cred, Shape::READ, &|b| { b.putfh(fh); b.op(op::ACCESS).u32(want); b.getattr(&attr::STAT); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::ACCESS)?;
            let (known, ok) = (r.d.u32()?, r.d.u32()?);
            // What the server cannot tell is allowed here and decided by the operation itself.
            Ok((want & (ok | !known), some_attrs(r)))
        })
    }

    pub fn readlink(&self, cred: &Cred, fh: &FileHandle) -> Res<Vec<u8>> {
        self.run(cred, Shape { reply: 4096, ..Shape::READ }, &|b| { b.putfh(fh); b.op(op::READLINK); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::READLINK)?;
            let t = r.d.opaque(4095)?;
            if t.is_empty() || t.contains(&0) { return Err(Error::IO); }
            let mut v = Vec::new();
            v.try_reserve_exact(t.len()).map_err(|_| Error::NOMEM)?;
            v.extend_from_slice(t);
            Ok(v)
        })
    }

    /// One READDIR of up to `bytes`. `sink` gets each entry and returns false to stop. Names that cannot exist are skipped.
    pub fn readdir(&self, cred: &Cred, dir: &FileHandle, cookie: u64, verf: [u8; 8], bytes: usize, sink: &mut dyn FnMut(DirEnt) -> bool) -> Res<Dir> {
        let bytes = bytes.clamp(4096, (self.limits().rsize as usize).max(4096));
        let sink = core::cell::RefCell::new(sink);
        self.run(cred, Shape { reply: bytes, ..Shape::READ }, &|b| {
            b.putfh(dir);
            let e = b.op(op::READDIR);
            e.u64(cookie);
            e.fixed(&verf);
            e.u32(bytes as u32 / 4);
            e.u32(bytes as u32);
            e.bitmap(&attr::LIST);
        }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::READDIR)?;
            let verf = arr8(r.d.fixed(8)?)?;
            let (mut stopped, mut last, mut resume, mut n) = (false, cookie, cookie, 0);
            while r.d.bool()? {
                let (c, name) = (r.d.u64()?, r.d.opaque(1024)?);
                let attrs = Attrs::dec(&mut r.d)?;
                // Cookies 0..2 are reserved; a repeated one would list for ever.
                if c <= 2 || c == last { return Err(Error::IO); }
                last = c;
                n += 1;
                if !stopped && valid_name(name) { stopped = !(sink.borrow_mut())(DirEnt { cookie: c, name, attrs }); }
                if !stopped { resume = c; }
            }
            let eof = r.d.bool()?;
            if n == 0 && !eof { return Err(Error::IO); }
            Ok(Dir { verf, eof: eof && !stopped, last: resume })
        })
    }

    /// Make a directory, link, device, socket or FIFO.
    pub fn create(&self, cred: &Cred, dir: &FileHandle, name: &[u8], kind: Kind, set: &SetAttrs) -> Res<Node> {
        name_ok(name)?;
        let send = if let Kind::Symlink(t) = kind { t.len() } else { 0 };
        self.run(cred, Shape { send, ..Shape::ONCE }, &|b| {
            b.putfh(dir);
            let e = b.op(op::CREATE);
            match kind {
                Kind::Dir => e.u32(ft::DIR),
                Kind::Symlink(t) => { e.u32(ft::LNK); e.opaque(t); }
                Kind::Blk(a, i) => { e.u32(ft::BLK); e.u32(a); e.u32(i); }
                Kind::Chr(a, i) => { e.u32(ft::CHR); e.u32(a); e.u32(i); }
                Kind::Sock => e.u32(ft::SOCK),
                Kind::Fifo => e.u32(ft::FIFO),
            }
            e.opaque(name);
            set.enc(e);
            b.op(op::GETFH);
            b.getattr(&attr::STAT);
        }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::CREATE)?;
            let cinfo = r.cinfo()?;
            r.d.bitmap()?;
            Ok(Node { fh: r.getfh().map_err(|_| Error::IO)?, attrs: some_attrs(r), cinfo })
        })
    }

    /// Create the file `name` and open it; EEXIST if it exists.
    pub fn open_create(&self, cred: &Cred, dir: &FileHandle, name: &[u8], access: u32, set: &SetAttrs) -> Res<Opened> {
        name_ok(name)?;
        self.open_with(cred, dir, access, &|e: &mut Enc| { e.u32(1); e.u32(1); set.enc(e); e.u32(0); e.opaque(name); })
    }
    /// Open whatever is called `name` now.
    pub fn open_name(&self, cred: &Cred, dir: &FileHandle, name: &[u8], access: u32) -> Res<Opened> {
        name_ok(name)?;
        self.open_with(cred, dir, access, &|e: &mut Enc| { e.u32(0); e.u32(0); e.opaque(name); })
    }
    pub fn open_fh(&self, cred: &Cred, fh: &FileHandle, access: u32) -> Res<Opened> {
        self.open_with(cred, fh, access, &|e: &mut Enc| { e.u32(0); e.u32(4); })
    }

    /// Read at most `out.len()` (and `rsize`) bytes; (count, end of file).
    pub fn read(&self, o: &Open, off: u64, out: &mut [u8]) -> Res<(usize, bool)> {
        let want = out.len().min(self.limits().rsize as usize);
        let out = core::cell::RefCell::new(out);
        self.run_open(&[o], Shape { reply: want, ..Shape::READ }, &|b, s| { b.putfh(&o.fh); let e = b.op(op::READ); s[0].enc(e); e.u64(off); e.u32(want as u32); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::READ)?;
            let eof = r.d.bool()?;
            let d = r.d.opaque(want)?;
            if d.is_empty() && !eof && want != 0 { return Err(Error::IO); }
            out.borrow_mut()[..d.len()].copy_from_slice(d);
            Ok((d.len(), eof))
        })
    }

    /// Write at most `wsize` bytes. `sync`: on stable storage before the reply.
    pub fn write(&self, o: &Open, off: u64, data: &[u8], sync: bool) -> Res<Written> { self.settled(&o.fh)?; self.write_run(o, &[(off, data)], 0, self.limits().wsize as usize, sync) }

    /// One WRITE of the bytes from `parts[0]` + `skip` on, as far as the parts follow each other, at most `max`.
    fn write_run(&self, o: &Open, parts: &[(u64, &[u8])], skip: usize, max: usize, sync: bool) -> Res<Written> {
        let off = parts[0].0 + skip as u64;
        let mut len = parts[0].1.len() - skip;
        for w in parts.windows(2) {
            if len >= max || w[0].0 + w[0].1.len() as u64 != w[1].0 { break; }
            len += w[1].1.len();
        }
        let len = len.min(max);
        self.run_data(&[o], Shape { send: len, ..Shape::ONCE }, &|b, s| {
            b.putfh(&o.fh);
            let e = b.op(op::WRITE);
            s[0].enc(e);
            e.u64(off);
            e.u32(if sync { FILE_SYNC } else { UNSTABLE });
            e.u32(len as u32);
            let (mut left, mut skip) = (len, skip);
            for (_, d) in parts {
                if left == 0 { break; }
                let d = &d[skip..];
                let n = d.len().min(left);
                e.raw(&d[..n]);
                left -= n;
                skip = 0;
            }
            e.raw(&[0; 3][..(4 - len % 4) % 4]);
            b.getattr(&attr::STAT);
        }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::WRITE)?;
            let (count, how) = (r.d.u32()? as usize, r.d.u32()?);
            if count > len || (count == 0 && len != 0) || how > FILE_SYNC || (sync && how != FILE_SYNC) { return Err(Error::IO); }
            let verf = arr8(r.d.fixed(8)?)?;
            Ok(Written { count, stable: how == FILE_SYNC, verf, attrs: some_attrs(r) })
        })
    }

    /// Make unstable writes durable; the data is safe only if the verifier equals the one of each write.
    pub fn commit(&self, cred: &Cred, fh: &FileHandle) -> Res<([u8; 8], Option<Attrs>)> {
        self.run(cred, Shape::READ, &|b| { b.putfh(fh); let e = b.op(op::COMMIT); e.u64(0); e.u32(0); b.getattr(&attr::STAT); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::COMMIT)?;
            let v = arr8(r.d.fixed(8)?)?;
            Ok((v, some_attrs(r)))
        })
    }

    /// Write all of `parts` (offset, data; ascending) to stable storage; the attributes afterwards. Neighbouring parts share a request,
    /// writes lost by a server restart are repeated, and without memory for a large request smaller ones are used.
    pub fn write_stable(&self, o: &Open, parts: &[(u64, &[u8])]) -> Res<Option<Attrs>> {
        self.settled(&o.fh)?;
        let mut max = self.limits().wsize as usize;
        let total: usize = parts.iter().map(|p| p.1.len()).sum();
        let one = total <= max && parts.windows(2).all(|w| w[0].0 + w[0].1.len() as u64 == w[1].0);
        for _ in 0..8 {
            let (mut verf, mut lost, mut unstable, mut attrs) = (None, false, false, None);
            let (mut i, mut skip) = (0, 0);
            while i < parts.len() {
                if skip >= parts[i].1.len() { skip -= parts[i].1.len(); i += 1; continue; }
                let w = match self.write_run(o, &parts[i..], skip, max, one) {
                    Err(Error::NOMEM) if max > 4096 => { max = (max / 2).max(4096); continue; }
                    w => w?,
                };
                skip += w.count;
                attrs = w.attrs;
                if !w.stable { unstable = true; lost |= *verf.get_or_insert(w.verf) != w.verf; }
            }
            if !unstable { return Ok(attrs); }
            let (v, a) = self.commit(o.cred(), &o.fh)?;
            if Some(v) == verf && !lost { return Ok(a); }
        }
        Err(Error::IO)
    }

    /// Set attributes; a size change uses `open` if there is one (the server may allow it only then).
    pub fn setattr(&self, cred: &Cred, fh: &FileHandle, open: Option<&Open>, set: &SetAttrs) -> Res<Option<Attrs>> {
        let build = |b: &mut Ops, s: &Stateid| { b.putfh(fh); let e = b.op(op::SETATTR); s.enc(e); set.enc(e); b.getattr(&attr::STAT); };
        let parse = |r: &mut Rd| { r.op(op::PUTFH)?; r.op(op::SETATTR)?; r.d.bitmap()?; Ok(some_attrs(r)) };
        if set.size.is_some() { self.settled(fh)?; }
        match open {
            Some(o) if set.size.is_some() => self.run_data(&[o], Shape::ONCE, &|b, s| build(b, &s[0]), &parse),
            _ => self.run_as(Who::User, cred, Shape::ONCE, set.size.map(|_| Late::Data(fh)), &|b| build(b, &Stateid::ANON), &parse),
        }
    }

    pub fn remove(&self, cred: &Cred, dir: &FileHandle, name: &[u8]) -> Res<Option<(u64, u64)>> {
        name_ok(name)?;
        self.run(cred, Shape::ONCE, &|b| { b.putfh(dir); b.name(op::REMOVE, name); }, &|r| { r.op(op::PUTFH)?; r.op(op::REMOVE)?; r.cinfo() })
    }

    pub fn rename(&self, cred: &Cred, from: &FileHandle, old: &[u8], to: &FileHandle, new: &[u8]) -> Res<[Option<(u64, u64)>; 2]> {
        name_ok(old)?;
        name_ok(new)?;
        self.run(cred, Shape::ONCE, &|b| { b.putfh(from); b.op(op::SAVEFH); b.putfh(to); let e = b.op(op::RENAME); e.opaque(old); e.opaque(new); }, &|r| {
            for o in [op::PUTFH, op::SAVEFH, op::PUTFH, op::RENAME] { r.op(o)?; }
            Ok([r.cinfo()?, r.cinfo()?])
        })
    }

    pub fn link(&self, cred: &Cred, fh: &FileHandle, dir: &FileHandle, name: &[u8]) -> Res<Option<(u64, u64)>> {
        name_ok(name)?;
        self.run(cred, Shape::ONCE, &|b| { b.putfh(fh); b.op(op::SAVEFH); b.putfh(dir); b.name(op::LINK, name); }, &|r| {
            for o in [op::PUTFH, op::SAVEFH, op::PUTFH, op::LINK] { r.op(o)?; }
            r.cinfo()
        })
    }

    // ---- 4.2 ----

    /// SEEK_DATA / SEEK_HOLE. `None`: no data from `off` on.
    pub fn seek(&self, o: &Open, off: u64, hole: bool) -> Res<Option<u64>> {
        self.run_open(&[o], Shape::READ, &|b, s| { b.putfh(&o.fh); let e = b.op(op::SEEK); s[0].enc(e); e.u64(off); e.u32(hole as u32); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::SEEK)?;
            let (eof, at) = (r.d.bool()?, r.d.u64()?);
            if eof && !hole { return Ok(None); }
            if at < off || at > i64::MAX as u64 { return Err(Error::IO); }
            Ok(Some(at))
        })
    }

    /// ALLOCATE, or DEALLOCATE (`punch`).
    pub fn allocate(&self, o: &Open, off: u64, len: u64, punch: bool) -> Res<()> {
        let code = if punch { op::DEALLOCATE } else { op::ALLOCATE };
        self.settled(&o.fh)?;
        self.run_data(&[o], Shape::ONCE, &|b, s| { b.putfh(&o.fh); let e = b.op(code); s[0].enc(e); e.u64(off); e.u64(len); }, &|r| { r.op(op::PUTFH)?; r.op(code) })
    }

    /// Share a range between two files of the server (reflink).
    pub fn clone_range(&self, src: &Open, soff: u64, dst: &Open, doff: u64, len: u64) -> Res<()> {
        self.settled(&dst.fh)?;
        self.run_data(&[dst, src], Shape::ONCE, &|b, s| {
            b.putfh(&src.fh);
            b.op(op::SAVEFH);
            b.putfh(&dst.fh);
            let e = b.op(op::CLONE);
            s[1].enc(e);
            s[0].enc(e);
            for v in [soff, doff, len] { e.u64(v); }
        }, &|r| { for o in [op::PUTFH, op::SAVEFH, op::PUTFH, op::CLONE] { r.op(o)?; } Ok(()) })
    }

    /// Copy inside the server, synchronously; the number of bytes copied, stable when this returns.
    pub fn copy(&self, src: &Open, soff: u64, dst: &Open, doff: u64, len: u64) -> Res<u64> {
        self.settled(&dst.fh)?;
        for _ in 0..8 {
            let (n, how, verf) = self.run_data(&[dst, src], Shape::ONCE, &|b, s| {
                b.putfh(&src.fh);
                b.op(op::SAVEFH);
                b.putfh(&dst.fh);
                let e = b.op(op::COPY);
                s[1].enc(e);
                s[0].enc(e);
                for v in [soff, doff, len] { e.u64(v); }
                e.bool(true); // consecutive
                e.bool(true); // synchronous
                e.u32(0); // no other source server
            }, &|r| {
                for o in [op::PUTFH, op::SAVEFH, op::PUTFH, op::COPY] { r.op(o)?; }
                // A callback id means the copy runs on in the background, which nobody asked for.
                if r.d.u32()? != 0 { return Err(Error::Nfs(st::NOTSUPP)); }
                let (n, how) = (r.d.u64()?, r.d.u32()?);
                if n > len { return Err(Error::IO); }
                Ok((n, how, arr8(r.d.fixed(8)?)?))
            })?;
            if n == 0 || how == FILE_SYNC || self.commit(dst.cred(), &dst.fh)?.0 == verf { return Ok(n); }
        }
        Err(Error::IO)
    }

    pub fn getxattr(&self, cred: &Cred, fh: &FileHandle, name: &[u8]) -> Res<Vec<u8>> {
        self.run(cred, Shape { reply: 65536, ..Shape::READ }, &|b| { b.putfh(fh); b.name(op::GETXATTR, name); }, &|r| {
            r.op(op::PUTFH)?;
            r.op(op::GETXATTR)?;
            let d = r.d.opaque(65536)?;
            let mut v = Vec::new();
            v.try_reserve_exact(d.len()).map_err(|_| Error::NOMEM)?;
            v.extend_from_slice(d);
            Ok(v)
        })
    }
    /// `how`: 0 = create or replace, 1 = create only, 2 = replace only.
    pub fn setxattr(&self, cred: &Cred, fh: &FileHandle, name: &[u8], val: &[u8], how: u32) -> Res<()> {
        self.run(cred, Shape { send: val.len(), ..Shape::ONCE }, &|b| { b.putfh(fh); let e = b.op(op::SETXATTR); e.u32(how); e.opaque(name); e.opaque(val); },
            &|r| { r.op(op::PUTFH)?; r.op(op::SETXATTR) })
    }
    pub fn removexattr(&self, cred: &Cred, fh: &FileHandle, name: &[u8]) -> Res<()> {
        self.run(cred, Shape::ONCE, &|b| { b.putfh(fh); b.name(op::REMOVEXATTR, name); }, &|r| { r.op(op::PUTFH)?; r.op(op::REMOVEXATTR) })
    }
    /// All names, each followed by a zero byte and preceded by `prefix`.
    pub fn listxattr(&self, cred: &Cred, fh: &FileHandle, prefix: &[u8]) -> Res<Vec<u8>> {
        let (mut out, mut cookie) = (Vec::new(), 0u64);
        loop {
            let (next, eof, part) = self.run(cred, Shape { reply: 65536, ..Shape::READ }, &|b| { b.putfh(fh); let e = b.op(op::LISTXATTRS); e.u64(cookie); e.u32(65536); }, &|r| {
                r.op(op::PUTFH)?;
                r.op(op::LISTXATTRS)?;
                let next = r.d.u64()?;
                let n = r.d.u32()?;
                let mut part = Vec::new();
                for _ in 0..n {
                    let k = r.d.opaque(NAME_MAX)?;
                    if k.is_empty() || k.contains(&0) || k.len() + prefix.len() > NAME_MAX { continue; }
                    part.try_reserve(prefix.len() + k.len() + 1).map_err(|_| Error::NOMEM)?;
                    part.extend_from_slice(prefix);
                    part.extend_from_slice(k);
                    part.push(0);
                }
                Ok((next, r.d.bool()?, part))
            })?;
            if out.len() + part.len() > 65536 { return Err(Error::Os(7)); }
            out.try_reserve(part.len()).map_err(|_| Error::NOMEM)?;
            out.extend_from_slice(&part);
            if eof { return Ok(out); }
            if next == cookie || part.is_empty() { return Err(Error::IO); }
            cookie = next;
        }
    }

    /// Return the open even if the caller only wanted it for a moment.
    pub fn with_open<T>(&self, o: Arc<Open>, f: impl FnOnce(&Open) -> Res<T>) -> Res<T> { let r = f(&o); self.close(&o); r }
}
