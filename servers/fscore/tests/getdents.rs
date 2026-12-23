//! `Serve::getdents_direct`: only what is a name goes to a program (Linux `verify_dirent_name`).
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::{Arc, Mutex};

struct H { out: Mutex<Vec<u8>> }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred { xattr::Cred::ROOT }
    fn cstr<'a>(&self, _: u64) -> &'a [u8] { b"/" }
    fn put(&self, _: u64, b: &[u8]) -> bool { *self.out.lock().unwrap() = b.to_vec(); true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

/// A RamFs whose root lists `names`, whatever they are.
struct Listed { ram: Arc<RamFs>, names: Vec<&'static [u8]> }
impl SuperOps for Listed {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(i, g) }
}
impl InodeOps for Listed {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.lookup(d, n, cx) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.ram.getattr(i) }
    fn setattr(&self, i: Ino, s: &SetAttr, cx: &Cx) -> R<Attr> { self.ram.setattr(i, s, cx) }
    fn readdir(&self, _: Ino, c: u64, _: bool, s: &mut dyn DirSink) -> R<()> {
        for (i, n) in self.names.iter().enumerate().skip(c as usize) {
            if !s.push(n, Ino(100 + i as u64), DirKind::Reg, i as u64 + 1, None) { break; }
        }
        Ok(())
    }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(i, o) }
    fn create(&self, d: Ino, n: &[u8], k: NewNode<'_>, m: u32, cx: &Cx) -> R<Entry> { self.ram.create(d, n, k, m, cx) }
    fn link(&self, i: Ino, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { self.ram.link(i, d, n, cx) }
    fn unlink(&self, d: Ino, n: &[u8], r: bool, cx: &Cx) -> R<()> { self.ram.unlink(d, n, r, cx) }
    fn rename(&self, od: Ino, on: &[u8], nd: Ino, nn: &[u8], f: RenameFlags, cx: &Cx) -> R<()> { self.ram.rename(od, on, nd, nn, f, cx) }
}
impl FileOps for Listed { fn fsync(&self, i: Ino, f: Fh, d: bool) -> R<()> { self.ram.fsync(i, f, d) } }
impl AddressSpaceOps for Listed {}

/// The results of up to `calls` calls on the root, until the end of the list: names, or an errno.
fn list(names: &[&'static [u8]], calls: usize) -> Vec<Result<Vec<Vec<u8>>, i64>> {
    let sv = Serve::new(Arc::new(Listed { ram: RamFs::new(), names: names.to_vec() }), "/");
    sv.set_direct_open(true);
    let h = H { out: Mutex::new(vec![]) };
    let mut m = Message::empty();
    m.tag = VFS_OPEN;
    m.data[8..16].copy_from_slice(&0o200000u64.to_le_bytes()); // O_DIRECTORY
    let fd = i64::from_le_bytes(sv.handle(&h, &m, 1).data[0..8].try_into().unwrap());
    assert!(fd >= 0, "open: {fd}");
    let mut res = vec![];
    for _ in 0..calls {
        let n = sv.getdents_direct(&h, fd as usize, 0, 4096).expect("served directly");
        if n == 0 { break; }
        if n < 0 { res.push(Err(n)); continue; }
        let b = h.out.lock().unwrap().clone();
        let (mut at, mut v) = (0, vec![]);
        while at < n as usize {
            let len = u16::from_le_bytes([b[at + 16], b[at + 17]]) as usize;
            v.push(b[at + 19..at + len].iter().copied().take_while(|c| *c != 0).collect());
            at += len;
        }
        res.push(Ok(v));
    }
    res
}

#[test]
fn names_are_listed() {
    assert_eq!(list(&[b".", b"a", b"b c"], 5), [Ok(vec![b".".to_vec(), b"a".to_vec(), b"b c".to_vec()])]);
}

#[test]
fn the_list_ends_before_what_is_no_name() {
    for bad in [&b""[..], b"/", b"a/b", b"../x"] {
        assert_eq!(list(&[b"a", bad, b"z"], 3), [Ok(vec![b"a".to_vec()]), Err(-5), Err(-5)]);
        assert_eq!(list(&[bad], 1), [Err(-5)]);
    }
}
