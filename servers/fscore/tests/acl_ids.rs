//! An ACL that kernel code reads and writes through the syscalls' path with a mounter's credential keeps its kernel ids.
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

#[test]
fn ids_come_back() {
    // ids 0..65536 of the namespace are 100000..165536
    let mut ns = IdView { ns: 3, n: [1, 1], ext: IdView::HOST.ext };
    ns.ext[0][0] = (0, 100_000, 65_536);
    ns.ext[1][0] = (0, 100_000, 65_536);
    let mine = acl(&[100_000, 101_000]);
    // what getxattr shows the mounter, and back
    assert_eq!(run(acl_from_kernel, &ns, &mine).unwrap(), acl(&[0, 1000]));
    assert_eq!(run(acl_reread, &ns, &acl(&[0, 1000])).unwrap(), mine);
    // what setxattr must get so that it stores the same
    let pass = run(acl_for_caller, &ns, &mine).unwrap();
    assert_eq!(run(acl_to_kernel, &ns, &pass).unwrap(), mine);
    // an id from outside: read as nobody's, and refused for writing
    let seen = run(acl_from_kernel, &ns, &acl(&[7])).unwrap();
    assert_eq!(run(acl_reread, &ns, &seen).unwrap(), acl(&[65_534]));
    assert_eq!(run(acl_for_caller, &ns, &acl(&[7])), Err(EINVAL));
}
