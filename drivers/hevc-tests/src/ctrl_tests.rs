//! The checks of the V4L2 stateless controls (`rpi_hevc/ctrl.rs`).
use super::ctrl::*;

const TILES: u64 = 1 << 11;
const UNIFORM: u64 = 1 << 20;

/// A PPS control with `cols` / `rows` tiles and the given `*_minus1` tables.
fn pps(cols: u8, rows: u8, w: &[u8], h: &[u8]) -> Vec<u8> {
    let mut p = vec![0u8; 64];
    p[8] = cols - 1;
    p[9] = rows - 1;
    p[10..10 + w.len()].copy_from_slice(w);
    p[30..30 + h.len()].copy_from_slice(h);
    p
}

#[test]
fn tile_tables() {
    assert_eq!(tile_bounds(&pps(3, 2, &[9, 9], &[9]), 0, 30, 17).unwrap(), (vec![0, 30], vec![0, 17]), "no tiles: the table is not read");
    assert_eq!(tile_bounds(&pps(3, 2, &[9, 4], &[9]), TILES, 30, 17).unwrap(), (vec![0, 10, 15, 30], vec![0, 10, 17]));
    assert_eq!(tile_bounds(&pps(4, 1, &[], &[]), TILES | UNIFORM, 30, 17).unwrap(), (vec![0, 7, 15, 22, 30], vec![0, 17]));
    for (what, p) in [
        ("columns fill the picture, none left for the last", pps(3, 1, &[14, 14], &[])),
        ("columns past the picture", pps(3, 1, &[255, 255], &[])),
        ("rows past the picture", pps(1, 2, &[], &[17])),
        ("more columns than CTBs", pps(20, 1, &[0; 19], &[])),
    ] {
        let ctb_w = if what.starts_with("more") { 19 } else { 30 };
        assert!(tile_bounds(&p, TILES, ctb_w, 17).is_err(), "{what}");
    }
    assert!(tile_bounds(&pps(21, 1, &[], &[]), TILES, 64, 64).is_err() && tile_bounds(&pps(1, 23, &[], &[]), TILES, 64, 64).is_err());
}

#[test]
fn dpb_entries() {
    let dec = |n: u8| { let mut d = vec![0u8; 64 + 16 * 16]; d[8] = n; d };
    assert_eq!(dpb_count(&dec(0)), Ok(0));
    assert_eq!(dpb_count(&dec(16)), Ok(16));
    assert!(dpb_count(&dec(17)).is_err() && dpb_count(&dec(255)).is_err() && dpb_count(&[]).is_err());
}

#[test]
fn scaling_matrix_control() {
    assert!(!matrix_present(None) && !matrix_present(Some(&[0; MATRIX_SIZE - 1])));
    let b: Vec<u8> = (0..MATRIX_SIZE).map(|i| (i % 251) as u8).collect();
    assert!(matrix_present(Some(&b)));
    let m = scaling_matrix(&b);
    assert_eq!((m.l4[5][15], m.l8[0][0], m.l16[0][0]), (b[95], b[96], b[480]));
    assert_eq!((m.l32[0][0], m.l32[1][63]), (b[864], b[991]));
    assert_eq!((m.dc16[0], m.dc32[1]), (b[992], b[999]));
}
