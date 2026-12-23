//! Images made by mkfs.ext4 (content through `-d`), compared file by file; hashed directories made by `e2fsck -D`; logs
//! written by debugfs, compared with what e2fsck's own recovery leaves. The tools are black boxes here.
mod common;
use common::walk;
use ext4_core::fs::{Fs, Options};
use ext4_core::sb::Kind;
use ext4_core::{xattr, BlockDev, Error, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Disk(fs::File, u64);
impl BlockDev for Disk {
    fn len_bytes(&self) -> u64 { self.1 }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> { self.0.read_exact_at(buf, off).map_err(|_| Error::Io) }
}
fn open_as(p: &Path, kind: Kind) -> Result<Fs<Disk>> {
    let f = fs::File::open(p).unwrap();
    let n = f.metadata().unwrap().len();
    Fs::open(Disk(f, n), Options { kind, noload: false })
}
fn open(p: &Path) -> Fs<Disk> { open_as(p, Kind::Ext4).unwrap_or_else(|e| panic!("{}: {e}", p.display())) }

fn tools() -> bool {
    let ok = ["mkfs.ext4", "debugfs", "e2fsck", "tune2fs", "dumpe2fs"].iter().all(|t| Command::new(t).arg("-V").output().is_ok());
    if !ok {
        assert!(std::env::var_os("EXT4CORE_NEED_TOOLS").is_none(), "e2fsprogs missing");
        eprintln!("SKIP: e2fsprogs is not installed");
    }
    ok
}
/// Runs a tool; `ok` = largest good exit code (e2fsck answers 1 for "corrected").
fn run(ok: i32, tool: &str, args: &[&str]) -> String {
    let o = Command::new(tool).args(args).env("LC_ALL", "C").output().unwrap();
    let t = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.code().is_some_and(|c| c <= ok), "{tool} {args:?}: {t}");
    t
}
fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}
fn bytes(n: usize, mut x: u64) -> Vec<u8> {
    x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect()
}

type Tree = BTreeMap<String, (u16, u64, Vec<u8>)>;

/// The source tree and what a reader must show of it.
fn source(d: &Path, many: usize) -> Tree {
    let mut t = Tree::new();
    let mut file = |p: &str, c: Vec<u8>, mode: u32| {
        let f = d.join(p);
        fs::write(&f, &c).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(mode)).unwrap();
        t.insert(format!("/{p}"), (0o100000 | mode as u16, c.len() as u64, c));
    };
    fs::create_dir_all(d.join("sub/deep")).unwrap();
    fs::create_dir(d.join("many")).unwrap();
    file("empty", vec![], 0o644);
    // around the limits of inline data (60 bytes in the inode, about 100 more in its attribute area)
    for n in [1, 59, 60, 61, 100, 150, 200] { file(&format!("tiny{n}"), bytes(n, n as u64), 0o600); }
    file("sub/one", bytes(5000, 1), 0o4755);
    file("sub/deep/big", bytes(3_000_000, 2), 0o640);
    file("name with spaces äöü 日本", b"x".to_vec(), 0o444);
    file(&"n".repeat(255), b"long name".to_vec(), 0o644);
    for i in 0..many { file(&format!("many/entry number {i}"), if i % 50 == 0 { bytes(i, i as u64) } else { vec![] }, 0o644); }
    // data, a hole, data
    let mut f = fs::File::create(d.join("sparse")).unwrap();
    let (a, b) = (bytes(4096, 7), bytes(4096, 8));
    f.write_all(&a).unwrap();
    f.seek(SeekFrom::Start(20 << 20)).unwrap();
    f.write_all(&b).unwrap();
    fs::set_permissions(d.join("sparse"), fs::Permissions::from_mode(0o644)).unwrap();
    let mut c = a;
    c.resize(20 << 20, 0);
    c.extend(b);
    t.insert("/sparse".into(), (0o100644, c.len() as u64, c));
    for n in [5usize, 59, 60, 61, 100, 900] {
        let target = "t/".repeat(n / 2) + if n % 2 == 1 { "x" } else { "" };
        symlink(&target, d.join(format!("link{n}"))).unwrap();
        t.insert(format!("/link{n}"), (0o120777, n as u64, target.into_bytes()));
    }
    for p in ["sub", "sub/deep", "many"] {
        fs::set_permissions(d.join(p), fs::Permissions::from_mode(0o755)).unwrap();
        t.insert(format!("/{p}"), (0o040755, 0, vec![]));
    }
    t
}

fn compare(what: &str, fs: &Fs<Disk>, want: &Tree) {
    let mut have = walk(fs).unwrap_or_else(|e| panic!("{what}: {e}"));
    have.remove("/lost+found").expect("lost+found");
    assert!(have.keys().eq(want.keys()), "{what}: other names");
    for (p, w) in want { assert!(have[p] == *w, "{what}: {p} differs (mode {:o} size {})", have[p].0, have[p].1); }
}

fn number(text: &str, key: &str) -> u64 {
    text.lines().find_map(|l| l.strip_prefix(key)).unwrap_or_else(|| panic!("no {key}")).trim().parse().unwrap()
}

#[test]
fn feature_matrix() {
    if !tools() { return; }
    let d = dir("matrix");
    let src = d.join("src");
    fs::create_dir(&src).unwrap();
    let want = source(&src, 700);
    let sets: [(&str, Kind, &[&str]); 19] = [
        ("default", Kind::Ext4, &[]),
        ("ext2", Kind::Ext2, &["-t", "ext2"]),
        ("ext2-1k-128", Kind::Ext2, &["-t", "ext2", "-b", "1024", "-I", "128"]),
        ("ext3-1k", Kind::Ext3, &["-t", "ext3", "-b", "1024"]),
        ("ext3-4k", Kind::Ext3, &["-t", "ext3", "-b", "4096"]),
        ("ext4-1k", Kind::Ext4, &["-b", "1024"]),
        ("ext4-2k", Kind::Ext4, &["-b", "2048"]),
        ("ext4-64k", Kind::Ext4, &["-b", "65536"]),
        ("inline", Kind::Ext4, &["-O", "inline_data"]),
        ("inline-1k", Kind::Ext4, &["-O", "inline_data", "-b", "1024", "-I", "1024"]),
        ("meta_bg", Kind::Ext4, &["-O", "meta_bg,^resize_inode", "-b", "1024"]),
        ("meta_bg-32", Kind::Ext4, &["-O", "meta_bg,^resize_inode,^64bit", "-b", "1024"]),
        ("bigalloc", Kind::Ext4, &["-O", "bigalloc", "-C", "16384"]),
        ("uninit_bg", Kind::Ext4, &["-O", "^metadata_csum,uninit_bg"]),
        ("uninit_bg-32", Kind::Ext4, &["-O", "^metadata_csum,uninit_bg,^64bit", "-b", "1024"]),
        ("seed", Kind::Ext4, &["-O", "metadata_csum_seed", "-U", "random"]),
        ("super2", Kind::Ext4, &["-O", "sparse_super2,large_dir,ea_inode,encrypt,project,quota"]),
        ("no-extents", Kind::Ext4, &["-O", "^extent,^64bit"]),
        ("no-filetype", Kind::Ext4, &["-O", "^filetype", "-b", "1024"]),
    ];
    for (name, kind, args) in sets {
        let img = d.join("img");
        let _ = fs::remove_file(&img);
        let mut a = vec!["-q", "-F", "-E", "root_owner=0:0", "-d", src.to_str().unwrap()];
        a.extend_from_slice(args);
        a.extend([img.to_str().unwrap(), "96M"]);
        run(0, "mkfs.ext4", &a);
        for round in ["linear", "hashed"] {
            if round == "hashed" { run(1, "e2fsck", &["-fyD", img.to_str().unwrap()]); }
            let v = open_as(&img, kind).unwrap_or_else(|e| panic!("{name}: {e}"));
            compare(&format!("{name}, {round}"), &v, &want);
            let many = v.inode(v.lookup(&v.inode(2).unwrap(), b"many").unwrap()).unwrap();
            // one 64 KiB block holds all the names, and a directory of one block gets no index
            if round == "hashed" && name != "ext4-64k" { assert!(many.has(ext4_core::inode::FL_INDEX), "{name}: e2fsck -D made no index"); }
            let info = run(0, "dumpe2fs", &["-h", img.to_str().unwrap()]);
            let c = v.counts(true).unwrap();
            assert_eq!((c.blocks, c.inodes, c.free_inodes), (number(&info, "Block count:"), number(&info, "Inode count:"), number(&info, "Free inodes:")), "{name}");
            assert_eq!(c.free, number(&info, "Free blocks:"), "{name}");
            if let Some(o) = info.lines().find_map(|l| l.strip_prefix("Overhead clusters:")) {
                // our own count, used when the superblock has none, against the one mkfs stored
                let mut sb = v.sb.clone();
                let stored = o.trim().parse::<u64>().unwrap() << sb.cluster_bits;
                assert_eq!(c.blocks - v.counts(false).unwrap().blocks, stored, "{name}: stored overhead");
                sb.overhead_clusters = 0;
                if sb.cluster_bits == 0 {
                    let j = info.lines().find_map(|l| l.strip_prefix("Total journal blocks:")).map_or(0, |n| n.trim().parse().unwrap());
                    assert_eq!(sb.overhead(j), stored, "{name}: counted overhead");
                }
            }
        }
    }
    // -t ext2 / ext3 on a volume they cannot have
    run(0, "mkfs.ext4", &["-q", "-F", d.join("img").to_str().unwrap(), "16M"]);
    for k in [Kind::Ext2, Kind::Ext3] { assert!(matches!(open_as(&d.join("img"), k).err(), Some(Error::Unsupported(_)))); }
}

#[test]
fn hashed_directories() {
    if !tools() { return; }
    let d = dir("hashed");
    let src = d.join("src");
    fs::create_dir_all(src.join("d")).unwrap();
    // enough for two index levels with 1 KiB blocks; bytes >= 0x80 tell the signed from the unsigned hashes
    let names: Vec<String> = (0..20_000).map(|i| match i % 3 { 0 => format!("f{i}"), 1 => format!("größe-{i}-{}", "y".repeat(i % 60)), _ => format!("{i:030}") }).collect();
    for n in &names { fs::write(src.join("d").join(n), b"").unwrap(); }
    let img = d.join("img");
    let i = img.to_str().unwrap();
    for alg in ["half_md4", "tea", "legacy"] {
        for (sign, features) in [("signed_directory_hash", "^metadata_csum"), ("unsigned_directory_hash", "metadata_csum"), ("signed_directory_hash", "large_dir")] {
            let _ = fs::remove_file(&img);
            run(0, "mkfs.ext4", &["-q", "-F", "-b", "1024", "-N", "24000", "-O", features, "-d", src.to_str().unwrap(), i, "64M"]);
            run(0, "tune2fs", &["-E", &format!("hash_alg={alg}"), i]);
            // the sign flag of the superblock, which tune2fs has no option for
            run(0, "debugfs", &["-w", "-R", &format!("set_super_value flags {}", if sign.starts_with("un") { 2 } else { 1 }), i]);
            run(1, "e2fsck", &["-fyD", i]);
            let v = open(&img);
            let dp = v.inode(v.lookup(&v.inode(2).unwrap(), b"d").unwrap()).unwrap();
            assert!(dp.has(ext4_core::inode::FL_INDEX));
            let mut seen = BTreeMap::new();
            // one entry per call: every cookie continues exactly
            let mut cookie = 0;
            loop {
                let mut got = false;
                v.readdir(&dp, cookie, &mut |n, ino, _, next| {
                    if got { return false; }
                    assert!(seen.insert(n.to_vec(), ino).is_none());
                    cookie = next;
                    got = true;
                    true
                }).unwrap();
                if !got { break; }
            }
            assert_eq!(seen.len(), names.len() + 2);
            for n in &names { assert_eq!(v.lookup(&dp, n.as_bytes()), Ok(seen[n.as_bytes()]), "{alg} {sign} {features}: {n}"); }
            assert_eq!(v.lookup(&dp, b"f1"), Err(Error::NotFound));
            assert_eq!(v.lookup(&dp, b".."), Ok(2));
        }
    }
}

#[test]
fn attributes() {
    if !tools() { return; }
    let d = dir("attrs");
    let img = d.join("img");
    let i = img.to_str().unwrap();
    let (small, mid) = (bytes(40, 1), bytes(900, 2));
    // `ea_set -f` reads one block at most, so the value that needs an inode of its own goes on the command line, as text
    let big: Vec<u8> = bytes(20_000, 3).iter().map(|b| b'a' + b % 26).collect();
    for (n, v) in [("small", &small), ("mid", &mid)] { fs::write(d.join(n), v).unwrap(); }
    run(0, "mkfs.ext4", &["-q", "-F", "-O", "ea_inode", i, "16M"]);
    let mut cmds = format!("write {}/small f\n", d.display());
    for (n, k) in [("small", "user.small"), ("mid", "trusted.mid")] { cmds += &format!("ea_set -f {}/{n} f {k}\n", d.display()); }
    cmds += "mknod c c 300 1000\nmknod b b 8 1\nmknod p p\n";
    fs::write(d.join("cmds"), cmds).unwrap();
    run(0, "debugfs", &["-w", "-f", d.join("cmds").to_str().unwrap(), i]);
    run(0, "debugfs", &["-w", "-R", &format!("ea_set f security.big {}", std::str::from_utf8(&big).unwrap()), i]);
    let v = open(&img);
    let root = v.inode(2).unwrap();
    let get = |n: &str| v.inode(v.lookup(&root, n.as_bytes()).unwrap()).unwrap();
    let ip = get("f");
    let all: BTreeMap<_, _> = v.xattrs(&ip).unwrap().iter().map(|x| ((x.index, x.name.clone()), v.xattr_value(&ip, x).unwrap())).collect();
    assert_eq!(all[&(xattr::USER, b"small".to_vec())], small);
    assert_eq!(all[&(xattr::TRUSTED, b"mid".to_vec())], mid);
    assert_eq!(all[&(xattr::SECURITY, b"big".to_vec())], big);
    assert_eq!(get("c").rdev(), (300, 1000));
    assert_eq!(get("b").rdev(), (8, 1));
    assert_eq!(get("p").kind(), 0o010000);
}

#[test]
fn logs_written_by_debugfs() {
    if !tools() { return; }
    let d = dir("logs");
    let src = d.join("src");
    fs::create_dir(&src).unwrap();
    let base = source(&src, 30);
    let old = &base["/sub/deep/big"].2;
    for (name, mk, jo) in [
        ("csum v3", vec!["-b", "1024"], "jo -c"),
        ("csum v3 32", vec!["-b", "4096", "-O", "^64bit"], "jo -c"),
        ("csum v2", vec!["-b", "1024"], "jo -c -v 2"),
        ("plain", vec!["-b", "4096", "-O", "^metadata_csum"], "jo"),
        ("ext3", vec!["-t", "ext3", "-b", "1024"], "jo"),
    ] {
        let (dirty, clean) = (d.join("dirty"), d.join("clean"));
        let _ = fs::remove_file(&dirty);
        let mut a = vec!["-q", "-F", "-d", src.to_str().unwrap()];
        a.extend(&mk);
        a.extend([dirty.to_str().unwrap(), "64M"]);
        run(0, "mkfs.ext4", &a);
        // `bmap` and not `blocks`: that one lists the indirect blocks too
        let block = |n: usize| -> u32 {
            let t = run(0, "debugfs", &["-R", &format!("bmap /sub/deep/big {n}"), dirty.to_str().unwrap()]);
            t.lines().find_map(|l| l.trim().parse().ok()).unwrap_or_else(|| panic!("{name}: bmap: {t}"))
        };
        let blocks: Vec<u32> = (0..31).map(block).collect();
        let bs = number(&run(0, "dumpe2fs", &["-h", dirty.to_str().unwrap()]), "Block size:") as usize;
        // two transactions over the same file blocks, one block that starts with the log's magic number, one revoke
        let mut one = bytes(bs * 5, 100);
        one[bs..bs + 4].copy_from_slice(&common::J_MAGIC.to_be_bytes());
        let two = bytes(bs * 2, 101);
        fs::write(d.join("one"), &one).unwrap();
        fs::write(d.join("two"), &two).unwrap();
        let l = |b: &[u32]| b.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
        let cmds = format!("{jo}\njw -b {} {}/one\njw -b {} -r {} {}/two\njc\n", l(&blocks[20..25]), d.display(), l(&[blocks[20], blocks[30]]), blocks[23], d.display());
        fs::write(d.join("cmds"), &cmds).unwrap();
        run(0, "debugfs", &["-w", "-f", d.join("cmds").to_str().unwrap(), dirty.to_str().unwrap()]);
        fs::copy(&dirty, &clean).unwrap();
        let out = run(1, "e2fsck", &["-fy", clean.to_str().unwrap()]);
        assert!(out.contains("recovering journal"), "{name}: {out}");
        let (a, b) = (open(&dirty), open(&clean));
        assert!(a.replayed().0 >= 2, "{name}: {:?}", a.replayed());
        assert_eq!(b.replayed(), (0, 0));
        let (ta, tb) = (walk(&a).unwrap(), walk(&b).unwrap());
        assert!(ta == tb, "{name}: our replay and e2fsck's differ");
        let new = &ta["/sub/deep/big"].2;
        assert!(new[20 * bs..21 * bs] == two[..bs] && new[21 * bs..22 * bs] == one[bs..2 * bs] && new[30 * bs..31 * bs] == two[bs..], "{name}");
        assert!(new[23 * bs..24 * bs] == old[23 * bs..24 * bs], "{name}: the revoked block");
    }
}

/// Fast commits after a log written by debugfs: our view and what e2fsck's own replay leaves. Files only: for new directories e2fsck asks for a repair.
#[test]
fn fast_commits_like_e2fsck() {
    if !tools() { return; }
    let d = dir("fast");
    let src = d.join("src");
    fs::create_dir(&src).unwrap();
    source(&src, 300);
    for (name, mk) in [("csum", vec!["-b", "1024"]), ("4k", vec!["-b", "4096"]), ("plain", vec!["-b", "4096", "-O", "^metadata_csum"])] {
        let (dirty, clean) = (d.join("dirty"), d.join("clean"));
        let _ = fs::remove_file(&dirty);
        let img = dirty.to_str().unwrap();
        let mut a = vec!["-q", "-F", "-O", "fast_commit", "-d", src.to_str().unwrap()];
        a.extend(&mk);
        a.extend([img, "64M"]);
        run(0, "mkfs.ext4", &a);
        let ask = |q: &str| run(0, "debugfs", &["-R", q, img]);
        let last = |q: &str| -> u32 { ask(q).split_whitespace().rev().find_map(|w| w.parse().ok()).unwrap_or_else(|| panic!("{name}: {q}")) };
        let bs = number(&run(0, "dumpe2fs", &["-h", img]), "Block size:") as usize;
        // a transaction, so that there is something to recover
        let one = bytes(bs, 100);
        fs::write(d.join("one"), &one).unwrap();
        let cmds = format!("jo{}\njw -b {} {}/one\njc\n", if name == "plain" { "" } else { " -c" }, last("bmap /sub/deep/big 20"), d.display());
        fs::write(d.join("cmds"), &cmds).unwrap();
        run(0, "debugfs", &["-w", "-f", d.join("cmds").to_str().unwrap(), img]);
        // the state after it names the inodes; the journal superblock says where the area is and gets the feature
        let v = open(&dirty);
        let at = |p: &str| p.split('/').fold(2, |i, n| v.lookup(&v.inode(i).unwrap(), n.as_bytes()).unwrap());
        let (sub, deep, many, big, one_) = (at("sub"), at("sub/deep"), at("many"), at("sub/deep/big"), at("sub/one"));
        let raw = |i: u32| v.inode(i).unwrap();
        let f = fs::OpenOptions::new().read(true).write(true).open(&dirty).unwrap();
        let home = last("bmap <8> 0") as u64 * bs as u64;
        let mut j = vec![0; 1024];
        f.read_exact_at(&mut j, home).unwrap();
        let be = |j: &[u8], o: usize| u32::from_be_bytes(j[o..o + 4].try_into().unwrap());
        let (max, inc) = (be(&j, 0x10), be(&j, 0x28) | 0x20);
        let area = match be(&j, 0x54) { 0 => 256, n => n };
        common::b32(&mut j, 0x28, inc);
        if inc & 0x18 != 0 {
            common::b32(&mut j, 0xFC, 0);
            let c = ext4_core::crc::crc32c(!0, &j);
            common::b32(&mut j, 0xFC, c);
        }
        f.write_all_at(&j, home).unwrap();
        let free: Vec<u32> = ask("ffb 6").split_whitespace().filter_map(|w| w.parse().ok()).collect();
        let new: Vec<u32> = ask("ffi").split_whitespace().filter_map(|w| w.parse().ok()).collect();
        assert!(free.len() >= 6 && !new.is_empty(), "{name}: {free:?} {new:?}");
        for (i, b) in free.iter().enumerate() { f.write_all_at(&bytes(bs, 200 + i as u64), *b as u64 * bs as u64).unwrap(); }
        let mut c = common::Fc::new(bs, be(&j, 0x18).wrapping_add(v.replayed().0));
        let size = |n: usize| (n * bs) as u32;
        c.inode(new[0], 7, 0o100600, 1, size(3) - 10, common::EXTENTS, &[]);
        for i in 0..3 { c.add(new[0], i, 1, free[i as usize]); }
        c.create(sub, "new", new[0]);
        c.commit();
        c.link(deep, "again", new[0]);
        c.inode(new[0], 7, 0o100600, 2, size(3) - 10, common::EXTENTS, &[]);
        c.unlink(sub, "one", one_);
        c.link(many, "moved", one_);
        c.add(big, 7, 1, free[4]);
        c.del(big, 30, 4000);
        c.inode(big, raw(big).generation, 0o100640, 1, size(30), common::EXTENTS, &[]);
        c.commit();
        c.unlink(sub, "new", new[0]); // no tail: it never happened
        assert!(c.b.len() / bs < area as usize - 2);
        for (i, b) in c.b.chunks(bs).enumerate() {
            f.write_all_at(b, last(&format!("bmap <8> {}", max - area + 1 + i as u32)) as u64 * bs as u64).unwrap();
        }
        drop((v, f));
        fs::copy(&dirty, &clean).unwrap();
        let out = run(1, "e2fsck", &["-fy", clean.to_str().unwrap()]);
        assert!(out.contains("recovering journal"), "{name}: {out}");
        let (a, b) = (open(&dirty), open(&clean));
        assert_eq!((a.fast_commits(), b.fast_commits()), (2, 0), "{name}");
        let (ta, tb) = (walk(&a).unwrap(), walk(&b).unwrap());
        for n in ["/sub/new", "/sub/deep/again", "/many/moved"] { assert!(ta.contains_key(n), "{name}: {n}"); }
        assert!(!ta.contains_key("/sub/one"));
        assert_eq!(ta.keys().collect::<Vec<_>>(), tb.keys().collect::<Vec<_>>(), "{name}: {out}");
        for (k, x) in &ta { assert!(*x == tb[k], "{name}: {k} differs from e2fsck's replay"); }
        let new = &ta["/sub/deep/big"].2;
        assert!(new.len() == 30 * bs && new[7 * bs..8 * bs] == bytes(bs, 204) && new[20 * bs..21 * bs] == one, "{name}");
    }
}
