//! Directory name hashes of the hashed-tree directories (legacy, half MD4, TEA; signed and unsigned characters).

pub const LEGACY: u8 = 0;
pub const HALF_MD4: u8 = 1;
pub const TEA: u8 = 2;
/// Added to the version of the volume when its superblock says that characters are unsigned.
pub const UNSIGNED: u8 = 3;

fn ch(b: u8, unsigned: bool) -> u32 {
    if unsigned { b as u32 } else { b as i8 as i32 as u32 }
}

/// The next `out.len() * 4` characters as words, padded with the length.
fn words(s: &[u8], out: &mut [u32], unsigned: bool) {
    let l = s.len() as u32;
    let mut pad = l | (l << 8);
    pad |= pad << 16;
    let mut chunks = s.chunks(4);
    for w in out.iter_mut() {
        *w = pad;
        for b in chunks.next().unwrap_or(&[]) {
            *w = ch(*b, unsigned).wrapping_add(*w << 8);
        }
    }
}

fn half_md4(buf: &mut [u32; 4], x: &[u32; 8]) {
    const K2: u32 = 0x5A82_7999;
    const K3: u32 = 0x6ED9_EBA1;
    fn f(x: u32, y: u32, z: u32) -> u32 { z ^ (x & (y ^ z)) }
    fn g(x: u32, y: u32, z: u32) -> u32 { (x & y).wrapping_add((x ^ y) & z) }
    fn h(x: u32, y: u32, z: u32) -> u32 { x ^ y ^ z }
    const R: [([usize; 8], [u32; 4]); 3] = [
        ([0, 1, 2, 3, 4, 5, 6, 7], [3, 7, 11, 19]),
        ([1, 3, 5, 7, 0, 2, 4, 6], [3, 5, 9, 13]),
        ([3, 7, 2, 6, 1, 5, 0, 4], [3, 9, 11, 15]),
    ];
    let mut s = *buf;
    for (r, (order, rot)) in R.iter().enumerate() {
        let (func, k): (fn(u32, u32, u32) -> u32, u32) = [(f as fn(u32, u32, u32) -> u32, 0), (g, K2), (h, K3)][r];
        for (i, w) in order.iter().enumerate() {
            // the four registers rotate: a, d, c, b, a, ...
            let a = (4 - i % 4) % 4;
            let v = func(s[(a + 1) % 4], s[(a + 2) % 4], s[(a + 3) % 4]);
            s[a] = s[a].wrapping_add(v).wrapping_add(x[*w]).wrapping_add(k).rotate_left(rot[i % 4]);
        }
    }
    for (b, v) in buf.iter_mut().zip(s) {
        *b = b.wrapping_add(v);
    }
}

fn tea(buf: &mut [u32; 4], x: &[u32; 4]) {
    let (mut a, mut b, mut sum) = (buf[0], buf[1], 0u32);
    for _ in 0..16 {
        sum = sum.wrapping_add(0x9E37_79B9);
        a = a.wrapping_add((b << 4).wrapping_add(x[0]) ^ b.wrapping_add(sum) ^ (b >> 5).wrapping_add(x[1]));
        b = b.wrapping_add((a << 4).wrapping_add(x[2]) ^ a.wrapping_add(sum) ^ (a >> 5).wrapping_add(x[3]));
    }
    buf[0] = buf[0].wrapping_add(a);
    buf[1] = buf[1].wrapping_add(b);
}

/// The hash of `name` for hash `version` (0..=5; the unsigned variants are 3..=5). None: unknown version.
pub fn name_hash(name: &[u8], version: u8, seed: &[u32; 4]) -> Option<u32> {
    let mut buf = [0x6745_2301u32, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476];
    if seed.iter().any(|w| *w != 0) {
        buf = *seed;
    }
    let unsigned = version >= UNSIGNED;
    let h = match version % UNSIGNED {
        _ if version > 5 => return None,
        LEGACY => {
            let (mut h0, mut h1) = (0x12A3_FE2Du32, 0x37AB_E8F9u32);
            for b in name {
                let mut h = h1.wrapping_add(h0 ^ ch(*b, unsigned).wrapping_mul(7_152_373));
                if h & 0x8000_0000 != 0 {
                    h = h.wrapping_sub(0x7FFF_FFFF);
                }
                h1 = h0;
                h0 = h;
            }
            h0 << 1
        }
        HALF_MD4 => {
            let mut rest = name;
            while !rest.is_empty() {
                let mut w = [0u32; 8];
                words(rest, &mut w, unsigned);
                half_md4(&mut buf, &w);
                rest = rest.get(32..).unwrap_or(&[]);
            }
            buf[1]
        }
        _ => {
            let mut rest = name;
            while !rest.is_empty() {
                let mut w = [0u32; 4];
                words(rest, &mut w, unsigned);
                tea(&mut buf, &w);
                rest = rest.get(16..).unwrap_or(&[]);
            }
            buf[0]
        }
    };
    let h = h & !1;
    // the largest value marks the end of a listing
    Some(if h == 0xFFFF_FFFE { 0xFFFF_FFFC } else { h })
}
