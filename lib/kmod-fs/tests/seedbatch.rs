//! `kapi_serve_seed_fill_v` batch validation: one bad entry anywhere rejects the whole batch before anything is seeded.
use kmod_fs::abi::KSeedEnt;
use kmod_fs::adapter::seed_batch_valid;

fn good<'a>(name: &'a [u8], e: &'a fscore::Entry) -> KSeedEnt {
    KSeedEnt { size: core::mem::size_of::<KSeedEnt>() as u32, _pad: 0, name: name.as_ptr(), nlen: name.len(), ent: e }
}

#[test]
fn batch_with_bad_middle_entry_is_rejected_whole() {
    let e: fscore::Entry = unsafe { core::mem::zeroed() };
    let (a, b, c) = (b"a".as_slice(), b"b".as_slice(), b"c".as_slice());
    let ok = [good(a, &e), good(b, &e), good(c, &e)];
    assert!(seed_batch_valid(&ok));
    assert!(seed_batch_valid(&[]));

    let mut bad_size = ok; bad_size[1].size = 1;
    assert!(!seed_batch_valid(&bad_size));
    let mut null_ent = ok; null_ent[1].ent = core::ptr::null();
    assert!(!seed_batch_valid(&null_ent));
    let mut null_name = ok; null_name[1].name = core::ptr::null();
    assert!(!seed_batch_valid(&null_name));
    // A null name with nlen == 0 is the empty name: fine.
    let mut empty = ok; empty[1].name = core::ptr::null(); empty[1].nlen = 0;
    assert!(seed_batch_valid(&empty));
}
