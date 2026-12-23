//! renameat2(RENAME_EXCHANGE) through `Serve`: which file a trailing slash and the sticky bit are about.
use fscore::proto::*;
use fscore::serve::{Host, Serve};
use fscore::testfs::RamFs;
use fscore::*;
use ipc::Message;
use std::sync::Mutex;

struct H { uid: u32, paths: Mutex<Vec<&'static [u8]>> }
impl Host for H {
    fn cred(&self, _: u32) -> xattr::Cred {
        xattr::Cred::new(self.uid, self.uid)
    }
    fn cstr<'a>(&self, p: u64) -> &'a [u8] { self.paths.lock().unwrap()[p as usize - 1] }
    fn put(&self, _: u64, _: &[u8]) -> bool { true }
    fn write_stat(&self, _: u64, _: u64, _: &Attr) {}
    fn write_statfs(&self, _: u64, _: &StatFs) {}
    fn now_ns(&self) -> u64 { 0 }
    fn strict_links(&self) -> bool { false }
    fn redirect(&self, _: &[u8], _: &[u8]) {}
}

fn exchange(sv: &Serve, uid: u32, a: &'static str, b: &'static str) -> i64 {
    let h = H { uid, paths: Mutex::new(vec![a.as_bytes(), b.as_bytes()]) };
    let mut m = Message::empty();
    m.tag = VFS_RENAME;
    for (i, v) in [1u64, 2, RenameFlags::EXCHANGE as u64].iter().enumerate() { m.data[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes()); }
    i64::from_le_bytes(sv.handle(&h, &m, 1).data[0..8].try_into().unwrap())
}

#[test]
fn slash_and_sticky_go_by_the_file_that_has_the_name() {
    let fs = RamFs::new();
    let sv = Serve::new(fs.clone(), "/");
    let cx = Cx::default();
    let root = fs.root();
    let mk = |d: Ino, n: &str, dir: bool, mode: u32, uid: u32| {
        let i = fs.create(d, n.as_bytes(), if dir { NewNode::Dir } else { NewNode::Reg }, mode, &cx).unwrap().ino;
        fs.setattr(i, &SetAttr { mask: sa::MODE | sa::UID | sa::GID, mode, uid, gid: uid, ..SetAttr::default() }, &cx).unwrap();
        i
    };
    let at = |d: Ino, n: &str| fs.lookup(d, n.as_bytes(), &cx).unwrap().ino;
    let (file, dir) = (mk(root, "file", false, 0o644, 0), mk(root, "dir", true, 0o755, 0));
    assert_eq!(exchange(&sv, 0, "/file/", "/dir"), -20);
    assert_eq!(exchange(&sv, 0, "/dir", "/file/"), -20);
    assert_eq!((at(root, "file"), at(root, "dir")), (file, dir));
    assert_eq!(exchange(&sv, 0, "/file", "/dir/"), 0);
    assert_eq!((at(root, "file"), at(root, "dir")), (dir, file));
    assert_eq!(exchange(&sv, 0, "/file/", "/dir"), 0);
    assert_eq!(exchange(&sv, 0, "/file", "/no/"), -2);

    // User 1000 may take his file out of a sticky directory, whoever owns what comes in; not somebody else's.
    let (st, open) = (mk(root, "sticky", true, 0o1777, 0), mk(root, "open", true, 0o777, 0));
    let (mine, _theirs, other) = (mk(st, "mine", false, 0o644, 1000), mk(st, "theirs", false, 0o644, 2000), mk(open, "other", false, 0o644, 2000));
    assert_eq!(exchange(&sv, 1000, "/sticky/theirs", "/open/other"), -1);
    assert_eq!(exchange(&sv, 1000, "/open/other", "/sticky/theirs"), -1);
    assert_eq!(exchange(&sv, 1000, "/sticky/mine", "/open/other"), 0);
    assert_eq!((at(st, "mine"), at(open, "other")), (other, mine));
}
