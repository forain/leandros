//! Wide-cursor watermarks (own skl_compute_wm) and the async-flip geometry
//! check (lane i915wm).

use crate::ddb::{cursor_wm, skl_plane_wm};
use crate::flipq::{async_check, Geom};

// HP EliteBook 840 G5 panel: 1920x1080, 148.5 MHz, htotal 2200; pcode
// latencies 2/4/8/22/30/30/40/50 us.
const LAT: [u32; 8] = [2, 4, 8, 22, 30, 30, 40, 50];
const CLK: u64 = 148_500;
const HT: u32 = 2200;

fn levels(w: &[u32; 9]) -> usize { (0..8).take_while(|&i| w[i] >> 31 != 0).count() }
fn blocks(v: u32) -> u32 { v & 0x3FF }

#[test]
fn cursor_256_needs_more_blocks_than_64() {
    let c64 = cursor_wm(&LAT, CLK, HT, 64, 32, 8);
    let c256 = cursor_wm(&LAT, CLK, HT, 256, 32, 8);
    assert!(levels(&c64) >= 1 && levels(&c256) >= 1);
    // A 256-wide line is 1024 bytes: 3 blocks per line instead of 1 (+1).
    assert!(blocks(c256[0]) >= blocks(c64[0]));
}

#[test]
fn cursor_wm_levels_fit_the_cursor_ddb() {
    for size in [64u32, 128, 256] {
        let c = cursor_wm(&LAT, CLK, HT, size, 32, 8);
        for i in 0..levels(&c) {
            let b = blocks(c[i]);
            assert!(b + (b + 9) / 10 <= 32, "size {size} level {i}: {b} blocks over 32");
        }
    }
}

#[test]
fn cursor_wm_is_its_own_not_the_planes() {
    // The plane's levels (1920 px) are computed with 31 lines of 16 blocks;
    // the 256 px cursor's blocks are its own and fit its DDB.
    let plane = skl_plane_wm(&LAT, CLK, HT, 1920, 840);
    let c = cursor_wm(&LAT, CLK, HT, 256, 32, 8);
    assert_ne!(plane, c);
    assert!(blocks(c[0]) <= 32);
    assert_eq!(c[8], 0);
}

#[test]
fn cursor_wm_stops_at_the_planes_level_count() {
    let c = cursor_wm(&LAT, CLK, HT, 64, 32, 2);
    assert_eq!(levels(&c), 2);
    assert!(c[2..].iter().all(|&v| v == 0));
}

#[test]
fn cursor_wm_no_room_is_all_off() {
    // 256 px in 3 blocks cannot fit even level 0.
    let c = cursor_wm(&LAT, CLK, HT, 256, 3, 8);
    assert_eq!(levels(&c), 0);
}

#[test]
fn async_needs_the_on_screen_geometry() {
    let a = Geom { pitch: 7680, width: 1920, height: 1080 };
    assert!(async_check(Some(a), a));
    assert!(!async_check(Some(a), Geom { pitch: 8192, ..a }));
    assert!(!async_check(Some(a), Geom { height: 1088, ..a }));
    assert!(!async_check(None, a));
}

#[test]
fn async_after_console_compares_pitch_only() {
    // The GOP surface: stride known, size not.
    let gop = Geom { pitch: 7680, width: 0, height: 0 };
    assert!(async_check(Some(gop), Geom { pitch: 7680, width: 1920, height: 1088 }));
    assert!(!async_check(Some(gop), Geom { pitch: 8192, width: 2048, height: 1080 }));
}

#[test]
fn geom_pack_roundtrip() {
    let a = Geom { pitch: 32768, width: 8192, height: 4320 };
    assert_eq!(Geom::unpack(a.pack()), Some(a));
    assert_eq!(Geom::unpack(0), None);
}
