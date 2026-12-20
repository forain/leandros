//! Unit tests of the in-core fork operations and the format constants of the block mapping (lane
//! xfsbmap). The transactional paths are covered by the crash matrix (tests/xfs/xfsbmap-test.sh).
use xfs_log::*;

fn e(off: u64, fsb: u64, len: u32, unw: bool) -> Ext {
    Ext { off, fsb, len, unw }
}

#[test]
fn merge_only_when_both_files_and_disk_continue_with_equal_state() {
    let mut v = vec![e(4, 104, 2, false), e(0, 100, 4, false), e(6, 106, 1, true), e(7, 200, 1, true)];
    norm(&mut v);
    assert_eq!(v, vec![e(0, 100, 6, false), e(6, 106, 1, true), e(7, 200, 1, true)]);
}

#[test]
fn holes_cut_and_convert() {
    let mut f = Fork { exts: vec![e(2, 50, 4, false), e(10, 70, 2, true)], ..Default::default() };
    assert_eq!(f.holes(0, 14), vec![(0, 2), (6, 4), (12, 2)]);
    assert_eq!(f.lookup(5), Some(e(2, 50, 4, false)));
    assert_eq!(f.lookup(6), None);
    // a hole punched in the middle splits the extent, the removed piece is clipped
    let gone = f.cut(3, 2).unwrap();
    assert_eq!(gone, vec![e(3, 51, 2, false)]);
    assert_eq!(f.exts, vec![e(2, 50, 1, false), e(5, 53, 1, false), e(10, 70, 2, true)]);
    // converting part of an unwritten extent splits it; converting back merges again
    let ch = f.set_unw(10, 1, false).unwrap();
    assert_eq!(ch, vec![e(10, 70, 1, true)]);
    assert_eq!(f.exts[2..], [e(10, 70, 1, false), e(11, 71, 1, true)]);
    f.set_unw(11, 1, false).unwrap();
    assert_eq!(f.exts[2..], [e(10, 70, 2, false)]);
    assert!(f.insert(e(2, 90, 1, false)).is_err(), "mapping over a mapped range is refused");
}

/// The BUI extent flag bits and type codes against the header of the installed xfsprogs.
#[test]
fn bui_constants_match_the_linux_header() {
    let Ok(h) = std::fs::read_to_string("/usr/include/xfs/xfs_log_format.h") else { return };
    assert!(h.contains("#define XFS_BMAP_EXTENT_UNWRITTEN\t(1U << 30)"));
    assert_eq!(BUI_UNWRITTEN, 1 << 30);
    assert_eq!((LI_BUI_MAP, LI_BUI_UNMAP), (1, 2));
    assert_eq!((LI_BUI, LI_BUD), (0x1244, 0x1245));
}
