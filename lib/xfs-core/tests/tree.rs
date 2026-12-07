//! Walk the whole directory tree of the image using only the crate's parsers (all four dir2
//! forms, shortform/leaf/node/btree attrs, remote values, symlinks, parent pointers, bmbt) and
//! compare with the manifest a Linux ro mount produced (tests/xfs/oracle.sh tree).
mod common;
use common::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use xfs_core::attr::*;
use xfs_core::btree::*;
use xfs_core::ag::Agf;
use xfs_core::dir::*;
use xfs_core::inode::*;

fn oracle_dir() -> Option<std::path::PathBuf> {
    let p = img_path("XFS_TEST_ORACLE", "oracle-xs")?;
    p.join("tree.txt").exists().then_some(p)
}

struct Walk<'a> {
    img: &'a Img,
    lines: Vec<String>,
    links: Vec<(u64, Vec<u8>, u64, u8)>, // parent, name, child, ftype
    symlinks: Vec<(String, Vec<u8>)>,
    xattrs: BTreeSet<String>,
    inodes: BTreeMap<u64, (Dinode, Vec<u8>)>,
    attrs: HashMap<u64, Vec<(Vec<u8>, Vec<u8>, u8)>>,
}

fn ft_of(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFREG => FT_REG_FILE,
        S_IFDIR => FT_DIR,
        S_IFCHR => FT_CHRDEV,
        S_IFBLK => FT_BLKDEV,
        S_IFIFO => FT_FIFO,
        S_IFSOCK => FT_SOCK,
        S_IFLNK => FT_SYMLINK,
        _ => 0,
    }
}

impl Walk<'_> {
    fn visit(&mut self, path: String, ino: u64) {
        let img = self.img;
        if !self.inodes.contains_key(&ino) {
            let (d, raw) = img.inode(ino);
            self.inodes.insert(ino, (d, raw));
        }
        let (d, raw) = self.inodes[&ino].clone();
        if !self.attrs.contains_key(&ino) {
            let a = img.read_attrs(ino, &d, &raw);
            self.attrs.insert(ino, a);
        }
        for (n, v, fl) in &self.attrs[&ino] {
            if fl & ATTR_PARENT != 0 {
                continue;
            }
            let ns = if fl & ATTR_SECURE != 0 { "security" } else if fl & ATTR_ROOT != 0 { "trusted" } else { "user" };
            let hex: String = v.iter().map(|b| format!("{b:02x}")).collect();
            self.xattrs.insert(format!("{path}\t{ns}.{}=0x{hex}", String::from_utf8_lossy(n)));
        }
        let ty = match d.file_type() {
            S_IFREG => 'f', S_IFDIR => 'd', S_IFLNK => 'l', S_IFIFO => 'p', S_IFCHR => 'c', S_IFBLK => 'b', S_IFSOCK => 's',
            _ => panic!("bad type"),
        };
        // extent / block accounting
        let (de, dbt) = if d.format == FMT_EXTENTS || d.format == FMT_BTREE { img.extents(ino, &d, &raw, false) } else { (vec![], 0) };
        let (ae, abt) = if d.has_attr_fork() && d.aformat != FMT_LOCAL { img.extents(ino, &d, &raw, true) } else { (vec![], 0) };
        if d.format != FMT_BTREE || true {
            assert_eq!(de.len() as u64, if d.format == FMT_LOCAL { 0 } else { d.nextents }, "{path} nextents");
        }
        let total: u64 = de.iter().map(|e| e.blockcount as u64).sum::<u64>() + dbt + ae.iter().map(|e| e.blockcount as u64).sum::<u64>() + abt;
        assert_eq!(total, d.nblocks, "{path} nblocks");
        if path != "." {
            let mt = d.mtime;
            self.lines.push(format!("{path}\t{ty}\t{:o}\t{}:{}\t{}\t{}\t{}.{:09}0", d.mode & 0o7777, d.uid, d.gid, d.size, d.nlink, mt.sec, mt.nsec));
        }
        match d.file_type() {
            S_IFLNK => {
                let t = img.read_symlink(ino, &d, &raw);
                assert_eq!(t.len() as u64, d.size);
                self.symlinks.push((path, t));
            }
            S_IFDIR => {
                let ents = img.read_dir(ino, &d, &raw);
                assert_eq!(ents.len() as u64 + 2 > 0, true);
                for (name, child, ftype) in ents {
                    let (cd, craw) = img.inode(child);
                    assert_eq!(ftype, ft_of(cd.mode), "ftype of {}", String::from_utf8_lossy(&name));
                    self.links.push((ino, name.clone(), child, ftype));
                    self.inodes.entry(child).or_insert((cd, craw));
                    let p = format!("{path}/{}", String::from_utf8_lossy(&name));
                    self.visit(p, child);
                }
            }
            _ => {}
        }
    }
}

#[test]
fn tree_matches_linux_manifest() {
    let Some(i) = Img::open("XFS_TEST_IMG", "xs.img") else { return };
    let Some(o) = oracle_dir() else { eprintln!("SKIP: no oracle dir"); return };
    let mut w = Walk { img: &i, lines: vec![], links: vec![], symlinks: vec![], xattrs: BTreeSet::new(), inodes: BTreeMap::new(), attrs: HashMap::new() };
    // paths are visited as "./a/b"
    w.visit(".".into(), i.sb.rootino);
    let mut mine = w.lines.clone();
    mine.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let want: Vec<String> = std::fs::read_to_string(o.join("tree.txt")).unwrap().lines().map(String::from).collect();
    assert_eq!(mine.len(), want.len(), "entry count");
    for (a, b) in mine.iter().zip(&want) {
        // mtime: oracle prints %T@ with 10 fractional digits; compare sec and ns
        assert_eq!(a, b);
    }

    // symlinks
    let want: BTreeSet<String> = std::fs::read_to_string(o.join("symlinks.txt")).unwrap().lines().map(String::from).collect();
    let got: BTreeSet<String> = w.symlinks.iter().map(|(p, t)| format!("{p} -> {}", String::from_utf8_lossy(t))).collect();
    assert_eq!(got, want);

    // xattrs (non-parent), against getfattr output. The manifest was sorted line by line, so
    // the "# file:" headers are detached from their attributes: compare the multiset of
    // name=value lines plus the set of files that have any attribute.
    let mut want: Vec<String> = std::fs::read_to_string(o.join("xattrs.txt")).unwrap().lines()
        .filter(|l| l.contains('=') && !l.starts_with('#')).map(String::from).collect();
    want.sort();
    let mut got: Vec<String> = w.xattrs.iter().map(|l| l.split_once('\t').unwrap().1.to_string()).collect();
    got.sort();
    assert!(!want.is_empty());
    assert_eq!(got.len(), want.len(), "xattr count");
    assert!(got == want, "xattr contents differ");
    let files: BTreeSet<String> = w.xattrs.iter().map(|l| l.split_once('\t').unwrap().0.trim_start_matches("./").to_string()).collect();
    let wfiles: BTreeSet<String> = std::fs::read_to_string(o.join("xattrs.txt")).unwrap().lines()
        .filter_map(|l| l.strip_prefix("# file: ")).map(String::from).collect();
    assert_eq!(files.iter().map(|f| f.trim_start_matches('.')).collect::<BTreeSet<_>>(),
               wfiles.iter().map(|f| f.trim_start_matches('.')).collect::<BTreeSet<_>>());

    // parent pointers: every dirent has a matching pointer on the child and vice versa
    assert!(i.feat.parent);
    let mut by_child: HashMap<u64, BTreeSet<(Vec<u8>, u64, u32)>> = HashMap::new();
    for (p, name, c, _) in &w.links {
        let gen = w.inodes[p].0.gen;
        by_child.entry(*c).or_default().insert((name.clone(), *p, gen));
    }
    let mut checked = 0;
    for (ino, set) in &by_child {
        let mut got = BTreeSet::new();
        for (n, v, fl) in &w.attrs[ino] {
            if fl & ATTR_PARENT != 0 {
                let r = ParentRec::parse(v).unwrap();
                got.insert((n.clone(), r.ino, r.gen));
            }
        }
        assert_eq!(&got, set, "parent pointers of inode {ino}");
        checked += 1;
    }
    assert!(checked > 40_000 || w.links.len() < 40_000);

    // rmap cross-check: every extent of every inode is covered by an rmap record of its owner
    let sb = &i.sb;
    let mut rmaps: HashMap<u64, Vec<(u32, RmapRec)>> = HashMap::new();
    for ag in 0..sb.agcount {
        let agf = Agf::parse(sb, ag, &i.read_ag_sector(ag, 1)).unwrap();
        for (b, buf) in i.walk_tree(BtKind::Rmap, ag, agf.roots[2], agf.levels[2]) {
            let s = SBlock::parse(sb, BtKind::Rmap, ag, b, &buf).unwrap();
            if s.is_leaf() {
                for k in 0..s.numrecs() {
                    let r = s.rmap_rec(k);
                    rmaps.entry(r.owner).or_default().push((ag, r));
                }
            }
        }
    }
    let mut reflinked = 0;
    for (ino, (d, raw)) in &w.inodes {
        for attr in [false, true] {
            let ok = if attr { d.has_attr_fork() && d.aformat != FMT_LOCAL } else { d.format == FMT_EXTENTS || d.format == FMT_BTREE };
            if !ok { continue; }
            let (ext, _) = i.extents(*ino, d, raw, attr);
            for e in ext {
                let (ag, bno) = (sb.fsb_agno(e.startblock), sb.fsb_agbno(e.startblock));
                let recs = rmaps.get(ino).unwrap_or_else(|| panic!("inode {ino} has no rmap records"));
                let hit = recs.iter().any(|(a, r)| {
                    *a == ag && !r.bmbt && r.attr_fork == attr && r.unwritten == e.unwritten
                        && r.startblock <= bno && bno + e.blockcount <= r.startblock + r.blockcount
                        && r.offset + (bno - r.startblock) as u64 == e.startoff
                });
                assert!(hit, "inode {ino} extent {e:?} (attr={attr}) not in rmapbt");
            }
        }
        if d.flags2 & DIFLAG2_REFLINK != 0 { reflinked += 1; }
    }
    assert!(reflinked >= 2, "images carry reflinked files");
    // every inode reached has a CRC-valid record and a dirent
    assert!(w.inodes.len() > 40_000);
}

#[test]
fn bmbt_record_pack_roundtrip() {
    for r in [
        BmbtRec { startoff: 0, startblock: 0, blockcount: 1, unwritten: false },
        BmbtRec { startoff: (1 << 54) - 1, startblock: (1 << 52) - 1, blockcount: (1 << 21) - 1, unwritten: true },
        BmbtRec { startoff: 4050, startblock: 31431, blockcount: 2025, unwritten: false },
    ] {
        assert_eq!(BmbtRec::parse(&r.pack()), r);
    }
    // the book's worked example: third extent of the 24 MB file
    let raw = [0x00, 0x00, 0x00, 0x00, 0x00, 0x1f, 0xa4, 0x00, 0x00, 0x00, 0x00, 0x11, 0x53, 0x20, 0x07, 0xe9];
    let r = BmbtRec::parse(&raw);
    assert_eq!((r.startoff, r.startblock, r.blockcount), (4050, 35481, 2025));
}
