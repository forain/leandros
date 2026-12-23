//! Whose ids an ACL has in getxattr and setxattr: those of the caller's user namespace, and for an overlay's own access to its
//! layers the stored kernel ids.
use xattr::*;

fn acl(ids: &[u32]) -> Vec<u8> {
    let mut v = 2u32.to_le_bytes().to_vec();
    let mut e = |t: u16, i: u32| { v.extend(t.to_le_bytes()); v.extend(4u16.to_le_bytes()); v.extend(i.to_le_bytes()); };
    e(1, u32::MAX);
    for &i in ids { e(2, i); }
    e(4, u32::MAX);
    e(0x10, u32::MAX);
    e(0x20, u32::MAX);
    v
}
type Map = fn(&IdView, &[u8], &mut [u8; ACL_INHERIT_MAX]) -> Result<usize, i32>;
fn run(f: Map, view: &IdView, v: &[u8]) -> Result<Vec<u8>, i32> {
    let mut o = [0u8; ACL_INHERIT_MAX];
    f(view, v, &mut o).map(|n| o[..n].to_vec())
}

/// Ids 0..65536 of the namespace, 65534 among them, are 100000..165536.
fn mounter(raw: bool) -> Cred {
    let mut ns = IdView { ns: 3, n: [1, 1], ext: IdView::HOST.ext };
    ns.ext[0][0] = (0, 100_000, 65_536);
    ns.ext[1][0] = (0, 100_000, 65_536);
    let mut c = Cred::new(100_000, 100_000).with_ns(ns, u64::MAX);
    c.acl_raw = raw;
    c
}

#[test]
fn a_process_sees_the_ids_of_its_namespace() {
    let c = mounter(false);
    let mine = acl(&[100_000, 101_000, 165_534]);
    assert_eq!(run(acl_from_kernel, c.acl_view(), &mine).unwrap(), acl(&[0, 1000, 65_534]));
    assert_eq!(run(acl_to_kernel, c.acl_view(), &acl(&[0, 1000, 65_534])).unwrap(), mine);
    // an id from outside reads as nobody's, and cannot be written
    assert_eq!(run(acl_from_kernel, c.acl_view(), &acl(&[7])).unwrap(), acl(&[65_534]));
    assert_eq!(run(acl_to_kernel, c.acl_view(), &acl(&[70_000])), Err(EINVAL));
}

#[test]
fn an_overlay_moves_the_stored_ids() {
    let c = mounter(true);
    // the namespace's nobody (165534), the first namespace's (65534) and an id from outside stay three different ones
    let all = acl(&[7, 65_534, 101_000, 165_534]);
    let read = run(acl_from_kernel, c.acl_view(), &all).unwrap();
    assert_eq!(read, all);
    assert_eq!(run(acl_to_kernel, c.acl_view(), &read).unwrap(), all);
    // its rights are still those of the namespace
    assert!(c.view.ns == 3 && !c.host_root && !c.view.maps_k(0, 7));
}
