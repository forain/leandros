//! Damaged images: random bytes in the metadata of images without checksums (so that the damage reaches the parsers), then
//! everything is read. Any error is fine; a panic (debug builds check arithmetic), a hang or a huge allocation is not.
mod common;
use common::*;
use ext4_core::fs::ROOT_INO;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
}

fn image(ext4: bool, journal: bool) -> (Vec<u8>, Vec<usize>) {
    let mut im = Img::new(1024, 700, ext4);
    im.csum = false;
    im.ro &= !0x400;
    let pieces: Vec<_> = (0..9u32).map(|i| (i * 40, vec![i as u8; 1500])).collect();
    im.file(12, 340 * 1024, &pieces);
    im.inode(13, 0o120777, 1, 11, 0, b"some/target", &[]);
    let mut body = vec![0u8; 60];
    p32(&mut body, 0, 0xEA02_0000);
    body[4..8].copy_from_slice(&[1, 1, 30, 0]);
    p32(&mut body, 12, 5);
    body[20] = b'x';
    im.file(15, 10, &[(0, vec![3; 10])]);
    if ext4 { im.inode(16, 0o100644, 1, 0, 0, &[], &body); }
    im.dir(14, 2, &[(15, 1, "inner"), (12, 1, "again")]);
    let mut root = vec![(12, 1, "big"), (13, 7, "link"), (14, 2, "dir")];
    if ext4 { root.push((16, 1, "attr")); }
    let d = im.dir(2, 2, &root);
    let mut spots = vec![1024, 2048, im.at(d), im.inode_off(2), im.inode_off(12), im.inode_off(12) + 0x28, im.inode_off(13), im.inode_off(14), im.inode_off(16)];
    if journal {
        let mut j = Jnl::new(&mut im, 30, 20, 3, 1);
        let old = im.b[im.at(d)..im.at(d) + 1024].to_vec();
        for i in 0..4u32 {
            let b = j.tx(&mut im, &[Rec::Block(d, &old), Rec::Block(690 + i, &[1; 1024]), Rec::Revoke(691)], true);
            spots.extend(b.iter().map(|b| *b as usize * 1024));
        }
        spots.extend([im.inode_off(8), j.start as usize * 1024, j.start as usize * 1024]);
    }
    (im.finish(), spots)
}

fn read_all(img: Vec<u8>) {
    let Ok(fs) = open(&img) else { return };
    let _ = fs.counts(false);
    let _ = walk_max(&fs, 1 << 20);
    for ino in (ROOT_INO..=20).filter(|i| *i == 2 || *i > 10) {
        let Ok(ip) = fs.inode(ino) else { continue };
        for x in fs.xattrs(&ip).unwrap_or_default() {
            let _ = fs.xattr_value(&ip, &x).map(|v| ext4_core::xattr::acl_to_posix(&v));
        }
        let _ = fs.lookup(&ip, b"inner");
        let _ = fs.readlink(&ip);
        let _ = (fs.seek(&ip, 1, true), fs.seek(&ip, 1, false));
        let mut b = [0; 100];
        let _ = fs.read(&ip, ip.size.saturating_sub(50), &mut b);
        let _ = fs.read(&ip, u64::MAX - 10, &mut b);
    }
}

#[test]
fn random_damage() {
    for (ext4, journal) in [(false, false), (true, false), (false, true), (true, true)] {
        let (img, spots) = image(ext4, journal);
        assert!(walk(&open(&img).unwrap()).unwrap().contains_key("/dir/inner"));
        let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ (ext4 as u64) << 1 ^ journal as u64);
        for _ in 0..4000 {
            let mut x = img.clone();
            for _ in 0..1 + r.below(5) {
                // mostly the first bytes of a structure, where the fields are
                let near = [16, 64, 256, 1024][r.below(4)];
                let at = spots[r.below(spots.len())] + r.below(near);
                x[at] = [0, 1, 0x7f, 0x80, 0xff, r.next() as u8][r.below(6)];
            }
            read_all(x);
        }
    }
}

#[test]
fn truncated_images() {
    let (img, _) = image(true, true);
    for n in (0..img.len()).step_by(3111) {
        read_all(img[..n].to_vec());
    }
}
