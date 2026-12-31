//! The picture `pi.kms.planetest` shows for a person to judge (pure, host-tested): eight colour
//! bars (white, yellow, cyan, green, magenta, red, blue, black), a grey ramp below them and a
//! black letter F on the white bar, which reads the right way round only when nothing is mirrored.
//! The same picture is built as ARGB8888 and as NV12 (BT.709, limited range): shown side by side,
//! the two look alike when the HVS converts the colours as it should.

pub const W: u32 = 480;
pub const H: u32 = 272;

const BARS: [u32; 8] = [0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x000000];

/// The F: its stem and its two arms, in pixels of the picture.
fn in_f(x: u32, y: u32) -> bool {
    let stem = (12..22).contains(&x) && (16..104).contains(&y);
    let top = (12..52).contains(&x) && (16..28).contains(&y);
    let middle = (12..42).contains(&x) && (52..64).contains(&y);
    stem || top || middle
}

/// 0x00RRGGBB of pixel (x, y).
pub fn rgb(x: u32, y: u32) -> u32 {
    if in_f(x, y) { return 0; }
    if y >= H * 3 / 4 {
        let g = (x * 16 / W).min(15) * 17;
        return g << 16 | g << 8 | g;
    }
    BARS[(x * 8 / W).min(7) as usize]
}

pub fn argb(x: u32, y: u32) -> u32 { 0xff00_0000 | rgb(x, y) }

fn div_round(a: i64, b: i64) -> i64 { if a >= 0 { (a + b / 2) / b } else { -((-a + b / 2) / b) } }

/// BT.709 limited range `(Y, Cb, Cr)` of 0x00RRGGBB.
pub fn ycbcr709(c: u32) -> (u8, u8, u8) {
    let (r, g, b) = ((c >> 16 & 255) as i64, (c >> 8 & 255) as i64, (c & 255) as i64);
    let luma = 2126 * r + 7152 * g + 722 * b; // 10000 x the full-range luma
    let y = 16 + div_round(219 * luma, 255 * 10000);
    let cb = 128 + div_round(224 * (b * 10000 - luma), 18556 * 255);
    let cr = 128 + div_round(224 * (r * 10000 - luma), 15748 * 255);
    (y as u8, cb as u8, cr as u8)
}

/// Bytes of the NV12 picture: the luma plane, then the chroma plane (both `W` bytes per row).
pub const NV12_BYTES: usize = (W * H * 3 / 2) as usize;

/// Byte `i` of the NV12 picture.
pub fn nv12(i: usize) -> u8 {
    let (i, luma) = (i as u32, W * H);
    if i < luma { return ycbcr709(rgb(i % W, i / W)).0; }
    let at = i - luma;
    // One Cb, Cr pair per 2x2 block, taken from its top left pixel.
    let (x, y) = (at % W & !1, at / W * 2);
    let (_, cb, cr) = ycbcr709(rgb(x, y));
    if at & 1 == 0 { cb } else { cr }
}
