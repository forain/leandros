//! A layer with a small table of files (FUSE, NFS): it forgets those not used for long, and the overlay looks them up again.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use fscore::stack::Layer;
use fscore::testfs::RamFs;
use fscore::*;
use overlay_server::OvlFs;

const ROOM: usize = 8;
const FILES: usize = 5 * ROOM;

fn cx() -> Cx { Cx::root() }

#[derive(Default)]
struct Table { /** number -> (the file, last use, opens) */ known: BTreeMap<u64, (Ino, u64, u32)>, clock: u64, next: u64, most: usize, lost: usize }
/// A RamFs that knows `ROOM` files besides the root. `other`: a file that was forgotten comes back with another number.
struct Small { ram: Arc<RamFs>, other: bool, t: Mutex<Table> }
impl Small {
    fn new(ram: Arc<RamFs>, other: bool) -> Arc<Small> { Arc::new(Small { ram, other, t: Mutex::new(Table { next: 1 << 20, ..Table::default() }) }) }
    fn real(&self, i: Ino) -> R<Ino> {
        if i == self.ram.root() { return Ok(i); }
        let mut t = self.t.lock().unwrap();
        t.clock += 1;
        let now = t.clock;
        let Some(k) = t.known.get_mut(&i.0) else { t.lost += 1; return Err(ESTALE) };
        k.1 = now;
        Ok(k.0)
    }
    fn number(&self, r: Ino) -> Ino {
        let mut t = self.t.lock().unwrap();
        t.clock += 1;
        let now = t.clock;
        if let Some((i, k)) = t.known.iter_mut().find(|(_, k)| k.0 == r) { k.1 = now; return Ino(*i); }
        if t.known.len() >= ROOM {
            let old = t.known.iter().filter(|(_, k)| k.2 == 0).min_by_key(|(_, k)| k.1).map(|(i, _)| *i);
            if let Some(i) = old { t.known.remove(&i); }
        }
        t.next += 1;
        let i = if self.other { t.next } else { r.0 };
        t.known.insert(i, (r, now, 0));
        t.most = t.most.max(t.known.len());
        Ino(i)
    }
    fn lost(&self) -> usize { std::mem::take(&mut self.t.lock().unwrap().lost) }
}
impl SuperOps for Small {
    fn info(&self) -> FsInfo { self.ram.info() }
    fn root(&self) -> Ino { self.ram.root() }
    fn statfs(&self) -> R<StatFs> { self.ram.statfs() }
    fn sync_fs(&self, w: bool) -> R<()> { self.ram.sync_fs(w) }
    fn iget(&self, i: Ino, g: Gen) -> R<Attr> { self.ram.iget(self.real(i)?, g) }
}
impl InodeOps for Small {
    fn lookup(&self, d: Ino, n: &[u8], cx: &Cx) -> R<Entry> { let e = self.ram.lookup(self.real(d)?, n, cx)?; Ok(Entry { ino: self.number(e.ino), ..e }) }
    fn getattr(&self, i: Ino) -> R<Attr> { self.ram.getattr(self.real(i)?) }
    fn setattr(&self, _: Ino, _: &SetAttr, _: &Cx) -> R<Attr> { Err(EROFS) }
    fn readdir(&self, d: Ino, c: u64, p: bool, s: &mut dyn DirSink) -> R<()> { self.ram.readdir(self.real(d)?, c, p, s) }
    fn readlink(&self, i: Ino, o: &mut Vec<u8>) -> R<()> { self.ram.readlink(self.real(i)?, o) }
    fn create(&self, _: Ino, _: &[u8], _: NewNode<'_>, _: u32, _: &Cx) -> R<Entry> { Err(EROFS) }
    fn link(&self, _: Ino, _: Ino, _: &[u8], _: &Cx) -> R<Entry> { Err(EROFS) }
    fn unlink(&self, _: Ino, _: &[u8], _: bool, _: &Cx) -> R<()> { Err(EROFS) }
    fn rename(&self, _: Ino, _: &[u8], _: Ino, _: &[u8], _: RenameFlags, _: &Cx) -> R<()> { Err(EROFS) }
}
impl FileOps for Small {
    fn open(&self, i: Ino, _: u32, _: &Cx) -> R<(Fh, OpenFlags)> { self.real(i)?; self.t.lock().unwrap().known.get_mut(&i.0).unwrap().2 += 1; Ok((Fh(i.0), OpenFlags(0))) }
    fn release(&self, i: Ino, _: Fh) { self.t.lock().unwrap().known.get_mut(&i.0).expect("an open file is kept").2 -= 1; }
    fn read_file(&self, i: Ino, _: Fh, off: u64, dst: *mut u8, len: usize, _: &Cx) -> R<usize> { self.read_user(i, off, dst, len) }
    fn read_user(&self, i: Ino, off: u64, dst: *mut u8, len: usize) -> R<usize> { self.ram.read_user(self.real(i)?, off, dst, len) }
    fn fsync(&self, _: Ino, _: Fh, _: bool) -> R<()> { Ok(()) }
}
impl AddressSpaceOps for Small {}

/// `d/e/f00`... with their names as content, in the lower layer.
fn lower() -> Arc<RamFs> {
    let ram = RamFs::new();
    let d = ram.create(ram.root(), b"d", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    let e = ram.create(d, b"e", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    for i in 0..FILES {
        let n = name(i);
        let f = ram.create(e, n.as_bytes(), NewNode::Reg, 0o644, &cx()).unwrap().ino;
        assert_eq!(ram.write_file(f, Fh(0), 0, n.as_ptr(), n.len(), &cx()).unwrap(), n.len());
    }
    ram
}
fn name(i: usize) -> String { format!("f{i:02}") }
fn read(o: &OvlFs, i: Ino) -> R<String> { let mut b = [0u8; 16]; let n = o.read_run(i, 0, &mut b)?; Ok(String::from_utf8_lossy(&b[..n]).into()) }
fn at(o: &OvlFs, path: &str) -> R<Ino> { let mut i = o.root(); for n in path.split('/') { i = o.lookup(i, n.as_bytes(), &cx())?.ino; } Ok(i) }
struct Count(usize);
impl DirSink for Count { fn push(&mut self, _: &[u8], _: Ino, _: DirKind, _: u64, _: Option<Entry>) -> bool { self.0 += 1; true } }

fn read_only(low: &Arc<Small>) -> Arc<OvlFs> {
    let empty = RamFs::new();
    OvlFs::new_for(vec![Layer::new(low.clone(), low.root()), Layer::new(empty.clone(), empty.root())], false, false, cx(), None, false).unwrap()
}
fn writable(low: &Arc<Small>) -> Arc<OvlFs> {
    let up = RamFs::new();
    let w = up.create(up.root(), b"w", NewNode::Dir, 0o755, &cx()).unwrap().ino;
    let layers = vec![Layer::new(up.clone(), up.root()), Layer::new(low.clone(), low.root())];
    OvlFs::new_rw(layers, false, cx(), Layer::new(up, w)).unwrap_or_else(|e| panic!("{e:?}"))
}
/// Every file is looked at once, so the table is full of the last ones.
fn walk(o: &OvlFs) -> (Ino, Vec<Ino>) {
    let e = at(o, "d/e").unwrap();
    (e, (0..FILES).map(|i| o.lookup(e, name(i).as_bytes(), &cx()).unwrap().ino).collect())
}

#[test]
fn the_first_files_are_read_again_after_a_long_walk() {
    for other in [false, true] {
        for make in [read_only, writable] {
            let low = Small::new(lower(), other);
            let o = make(&low);
            let (e, files) = walk(&o);
            low.lost();
            for (i, f) in files.iter().enumerate() {
                assert_eq!(read(&o, *f).unwrap(), name(i));
                assert_eq!(o.getattr(*f).unwrap().size, 3);
            }
            assert!(low.lost() >= FILES - ROOM, "nothing was forgotten");
            // Its directory was forgotten, and the one above.
            let mut n = Count(0);
            o.readdir(e, 0, false, &mut n).unwrap();
            assert_eq!(n.0, FILES + 2);
            let _ = walk(&o);
            let (fh, _) = o.open(files[0], 0, &cx()).unwrap();
            let _ = walk(&o); // an open file is kept
            let mut b = [0u8; 3];
            assert_eq!(o.read_file(files[0], fh, 0, b.as_mut_ptr(), 3, &cx()), Ok(3));
            assert_eq!(&b, b"f00");
            o.release(files[0], fh);
            assert!(low.t.lock().unwrap().most <= ROOM);
        }
    }
}

#[test]
fn a_forgotten_file_is_changed() {
    for other in [false, true] {
        let low = Small::new(lower(), other);
        let o = writable(&low);
        let (e, files) = walk(&o);
        o.setattr(files[0], &SetAttr { mask: sa::MODE, mode: 0o600, ..SetAttr::default() }, &cx()).unwrap();
        assert_eq!((o.getattr(files[0]).unwrap().mode & 0o777, read(&o, files[0]).unwrap()), (0o600, name(0)));
        o.unlink(e, name(1).as_bytes(), false, &cx()).unwrap();
        assert_eq!(o.lookup(e, name(1).as_bytes(), &cx()).err(), Some(ENOENT));
        o.rename(e, name(2).as_bytes(), o.root(), b"moved", RenameFlags(0), &cx()).unwrap();
        assert_eq!(read(&o, at(&o, "moved").unwrap()).unwrap(), name(2));
        assert_eq!(o.lookup(e, name(2).as_bytes(), &cx()).err(), Some(ENOENT));
        o.link(files[3], o.root(), b"second", &cx()).unwrap();
        assert_eq!(read(&o, at(&o, "second").unwrap()).unwrap(), name(3));
        let _ = walk_rest(&o, e);
        o.create(e, b"new", NewNode::Reg, 0o644, &cx()).unwrap();
        let mut n = Count(0);
        o.readdir(e, 0, false, &mut n).unwrap();
        assert_eq!(n.0, FILES + 2 - 2 + 1);
    }
}
fn walk_rest(o: &OvlFs, e: Ino) -> usize { (4..FILES).filter(|i| o.lookup(e, name(*i).as_bytes(), &cx()).is_ok()).count() }

/// A file that is not there any more, or another one under its name, is not taken for it.
#[test]
fn only_the_same_file_counts() {
    let ram = lower();
    let low = Small::new(ram.clone(), true);
    let o = read_only(&low);
    let (_, files) = walk(&o);
    let d = ram.lookup(ram.root(), b"d", &cx()).unwrap().ino;
    let e = ram.lookup(d, b"e", &cx()).unwrap().ino;
    ram.unlink(e, name(0).as_bytes(), false, &cx()).unwrap();
    ram.unlink(e, name(2).as_bytes(), false, &cx()).unwrap();
    ram.create(e, name(2).as_bytes(), NewNode::Reg, 0o644, &cx()).unwrap();
    assert_eq!(read(&o, files[0]), Err(ESTALE));
    assert_eq!(read(&o, files[2]), Err(ESTALE));
    assert_eq!(o.getattr(files[0]).err(), Some(ESTALE));
    assert_eq!(read(&o, files[1]).unwrap(), name(1));
}

/// `d/e/f00`... `dirs` directories with FILES files each, on layers without a table of their own.
fn wide(dirs: usize, rw: bool) -> (Arc<RamFs>, Arc<OvlFs>) {
    let ram = RamFs::new();
    for d in 0..dirs {
        let d = ram.create(ram.root(), format!("d{d}").as_bytes(), NewNode::Dir, 0o755, &cx()).unwrap().ino;
        for i in 0..FILES {
            let n = name(i);
            let f = ram.create(d, n.as_bytes(), NewNode::Reg, 0o644, &cx()).unwrap().ino;
            ram.write_file(f, Fh(0), 0, n.as_ptr(), n.len(), &cx()).unwrap();
        }
    }
    let up = RamFs::new();
    let o = if rw {
        let w = up.create(up.root(), b"w", NewNode::Dir, 0o755, &cx()).unwrap().ino;
        OvlFs::new_rw(vec![Layer::new(up.clone(), up.root()), Layer::new(ram.clone(), ram.root())], false, cx(), Layer::new(up, w)).unwrap()
    } else { OvlFs::new_for(vec![Layer::new(ram.clone(), ram.root()), Layer::new(up.clone(), up.root())], false, false, cx(), None, false).unwrap() };
    (ram, o)
}
const LIMIT: usize = 64;
const DIRS: usize = 20;
/// Look at every file of the directories from `from` on; the most nodes there were.
fn see(o: &OvlFs, from: usize) -> usize {
    let mut most = 0;
    for d in from..DIRS { for i in 0..FILES { at(o, &format!("d{d}/{}", name(i))).unwrap(); most = most.max(o.nodes()); } }
    most
}

#[test]
fn unused_nodes_are_given_up_above_the_limit() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    for rw in [false, true] {
        let (_ram, o) = wide(DIRS, rw);
        o.set_max_nodes(LIMIT);
        let (told, dropped) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(std::collections::BTreeSet::new())));
        let t = told.clone();
        o.set_forgot(Arc::new(move || { t.fetch_add(1, SeqCst); }));
        let p = dropped.clone();
        o.set_inval(Arc::new(move |i, _, _| { p.lock().unwrap().insert(i); }));
        let (dir, open, idle) = (at(&o, "d0").unwrap(), at(&o, "d0/f00").unwrap(), at(&o, "d1/f01").unwrap());
        let (dfh, _) = o.open(dir, 0, &cx()).unwrap();
        let (fh, _) = o.open(open, 0, &cx()).unwrap();
        let d2 = at(&o, "d2").unwrap();
        let (d2fh, _) = o.open(d2, 0, &cx()).unwrap();
        let mapped = at(&o, "d3/f03").unwrap();
        assert!(o.map_target(mapped, Fh(0), false).unwrap().is_none());
        let most = see(&o, 4);
        assert!(most <= LIMIT + LIMIT / 4 + 2, "{most} nodes");
        assert!((1..100).contains(&told.load(SeqCst)), "{told:?}");
        // What is open or mapped stays, with the directories above it.
        assert_eq!(read(&o, open).unwrap(), "f00");
        assert_eq!(read(&o, mapped).unwrap(), "f03");
        let mut n = Count(0);
        o.readdir(d2, 0, false, &mut n).unwrap();
        assert_eq!(n.0, FILES + 2);
        assert_eq!(o.fsync(d2, d2fh, false), Ok(()));
        // The others come back with the number they had.
        assert_eq!(o.getattr(idle).err(), Some(ESTALE));
        assert!(dropped.lock().unwrap().contains(&idle.0));
        assert_eq!(at(&o, "d1/f01").unwrap(), idle);
        assert_eq!(read(&o, idle).unwrap(), "f01");
        o.release(open, fh);
        o.release(dir, dfh);
        o.release(d2, d2fh);
        see(&o, 4);
        assert_eq!(o.getattr(open).err(), Some(ESTALE));
        assert_eq!(o.getattr(d2).err(), Some(ESTALE));
    }
}

/// A file that was copied up has the number of the lower one, which a new lookup would not give it: it goes later than the others.
#[test]
fn changed_files_keep_their_number_longer() {
    let (_ram, o) = wide(DIRS, true);
    o.set_max_nodes(LIMIT);
    let f = at(&o, "d0/f00").unwrap();
    o.setattr(f, &SetAttr { mask: sa::MODE, mode: 0o600, ..SetAttr::default() }, &cx()).unwrap();
    see(&o, 1);
    assert_eq!(at(&o, "d0/f00").unwrap(), f);
    // With nothing but such files the table still ends, at twice the limit.
    let mut most = 0;
    for d in 0..DIRS {
        for i in 0..FILES {
            let f = at(&o, &format!("d{d}/{}", name(i))).unwrap();
            o.setattr(f, &SetAttr { mask: sa::MODE, mode: 0o600, ..SetAttr::default() }, &cx()).unwrap();
            most = most.max(o.nodes());
        }
    }
    assert!(most <= 2 * LIMIT + LIMIT / 4 + 2, "{most} nodes");
    let f = at(&o, "d0/f00").unwrap();
    assert_eq!((o.getattr(f).unwrap().mode & 0o777, read(&o, f).unwrap()), (0o600, name(0)));
}
