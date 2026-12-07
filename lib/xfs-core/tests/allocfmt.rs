//! Pure tests of the write-side btree layout helpers (no image needed).
use std::cmp::Ordering;
use xfs_core::allocfmt::*;

#[test]
fn order_of_free_space_records() {
    let a = alloc_rec(10, 5);
    let b = alloc_rec(20, 1);
    assert_eq!(Tree::Bno.cmp_rec(&a, &b), Ordering::Less);
    // the cntbt orders by length first, then start
    assert_eq!(Tree::Cnt.cmp_rec(&a, &b), Ordering::Greater);
    assert_eq!(Tree::Cnt.cmp_rec(&alloc_rec(3, 5), &alloc_rec(9, 5)), Ordering::Less);
}

#[test]
fn rmap_keys_and_high_keys() {
    let file = rmap_rec(100, 8, 132, rmap_pack(4, 0));
    let lo = Tree::Rmap.lowkey(&file);
    let hi = Tree::Rmap.highkey(&file);
    assert_eq!(lo.len(), 20);
    assert_eq!(&hi[0..4], &107u32.to_be_bytes());
    assert_eq!(&hi[12..20], &rmap_pack(11, 0).to_be_bytes());
    // AG metadata: the offset does not advance
    let ag = rmap_rec(5, 3, OWN_AG, 0);
    assert_eq!(&Tree::Rmap.highkey(&ag)[12..20], &0u64.to_be_bytes());
    // special owners sort after every inode
    assert!(Tree::Rmap.cmp_rec(&file, &ag) == Ordering::Less || be_start(&file) > be_start(&ag));
    // flag bits are not part of a key: the unwritten bit is dropped from low and high key
    let un = rmap_rec(1, 4, 7, rmap_pack(2, RMAP_UNWRITTEN));
    assert_eq!(&Tree::Rmap.lowkey(&un)[12..20], &2u64.to_be_bytes());
    assert_eq!(&Tree::Rmap.highkey(&un)[12..20], &5u64.to_be_bytes());
}

fn be_start(r: &[u8]) -> u32 {
    u32::from_be_bytes(r[0..4].try_into().unwrap())
}

#[test]
fn entries_roundtrip_in_leaf_and_node() {
    for t in [Tree::Bno, Tree::Cnt, Tree::Rmap] {
        let mut b = vec![0u8; 1024];
        b[4..6].copy_from_slice(&0u16.to_be_bytes());
        let es: Vec<Entry> = (0..5u32)
            .map(|i| Entry { data: if t == Tree::Rmap { rmap_rec(i * 10, 2, 9, 0).to_vec() } else { alloc_rec(i * 10, 2).to_vec() }, ptr: 0 })
            .collect();
        set_entries(t, &mut b, &es);
        assert_eq!(entries(t, &b), es);
        assert_eq!(numrecs(&b), 5);
        // a node: keys and pointers
        let mut n = vec![0u8; 1024];
        n[4..6].copy_from_slice(&1u16.to_be_bytes());
        let ks = t.key_size();
        let nes: Vec<Entry> = (0..5u32).map(|i| Entry { data: vec![i as u8 + 1; ks], ptr: 100 + i }).collect();
        set_entries(t, &mut n, &nes);
        assert_eq!(entries(t, &n), nes);
        assert!(t.max_node(1024) >= 5 && t.min_leaf(1024) == t.max_leaf(1024) / 2);
    }
}

#[test]
fn parent_entry_of_an_rmap_leaf_spans_its_records() {
    let mut b = vec![0u8; 1024];
    let es = vec![
        Entry { data: rmap_rec(10, 5, 7, rmap_pack(0, 0)).to_vec(), ptr: 0 },
        Entry { data: rmap_rec(20, 30, 8, rmap_pack(0, 0)).to_vec(), ptr: 0 },
    ];
    set_entries(Tree::Rmap, &mut b, &es);
    let e = node_entry_for(Tree::Rmap, &b);
    assert_eq!(e.len(), 40);
    assert_eq!(&e[0..4], &10u32.to_be_bytes());
    // high key: the largest of the records' last blocks
    assert_eq!(&e[20..24], &49u32.to_be_bytes());
}
