//! XDR, RPC and attribute coding against bytes written down by hand.
use nfs4::attr::{self, at, Attrs, SetAttrs, SetTime};
use nfs4::proto::{valid_name, FileHandle};
use nfs4::rpc::{call_header, finish, reply_header, Cred};
use nfs4::xdr::{Bad, Dec, Enc};

#[test]
fn opaque_is_padded_and_bounded() {
    let mut e = Enc::new();
    e.opaque(b"abcde");
    e.u64(1);
    assert_eq!(e.buf, b"\0\0\0\x05abcde\0\0\0\0\0\0\0\0\0\0\x01");
    let mut d = Dec::new(&e.buf);
    assert_eq!((d.opaque(5), d.u64(), d.left(), d.u32()), (Ok(&b"abcde"[..]), Ok(1), 0, Err(Bad)));
    assert_eq!(Dec::new(&e.buf).opaque(4), Err(Bad));
    assert_eq!(Dec::new(&[0xff; 8]).opaque(usize::MAX), Err(Bad));
    assert_eq!(Dec::new(&[0, 0, 0, 2]).bool(), Err(Bad));
}

#[test]
fn bitmaps_have_no_trailing_zero_words() {
    let mut e = Enc::new();
    e.bitmap(&[0x10, 0, 0]);
    e.bitmap(&[0; 3]);
    assert_eq!(e.buf, [0, 0, 0, 1, 0, 0, 0, 0x10, 0, 0, 0, 0]);
    assert_eq!(Dec::new(&[0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).bitmap(), Err(Bad));
}

#[test]
fn call_header_layout() {
    let mut e = Enc::new();
    call_header(&mut e, 0x11223344, &Cred::new(1000, 100, &[4, 24]), b"box");
    finish(&mut e);
    let w: Vec<u32> = e.buf.chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect();
    assert_eq!(w, [0x8000_0000 | (e.buf.len() as u32 - 4), 0x11223344, 0, 2, 100003, 4, 1, 1, 32, 0, 3, u32::from_be_bytes(*b"box\0"), 1000, 100, 2, 4, 24, 0, 0]);
    assert_eq!(Cred::new(0, 0, &[1; 40]).groups().len(), 16);
}

#[test]
fn reply_header_errors() {
    let r = |w: &[u32]| { let b: Vec<u8> = w.iter().flat_map(|v| v.to_be_bytes()).collect(); reply_header(&mut Dec::new(&b), 7) };
    assert_eq!(r(&[7, 1, 0, 0, 0, 0]), Ok(()));
    assert_eq!(r(&[8, 1, 0, 0, 0, 0]), Err(5));
    assert_eq!(r(&[7, 1, 1, 1, 5]), Err(13));
    assert_eq!(r(&[7, 1, 0, 0, 0, 2, 4, 4]), Err(93));
    assert_eq!(r(&[7, 1, 0, 0, 4000]), Err(5));
}

#[test]
fn attributes() {
    // Bits in ascending order: TYPE, SIZE, OWNER, TIME_MODIFY.
    let mut b = Enc::new();
    b.u32(1); b.u64(u64::MAX); b.opaque(b"root@example.org"); b.i64(-2); b.u32(999_999_999);
    let mut e = Enc::new();
    e.bitmap(&[1 << 1 | 1 << 4, 1 << 4 | 1 << 21, 0]);
    e.opaque(&b.buf);
    let a = Attrs::dec(&mut Dec::new(&e.buf)).unwrap();
    assert_eq!((a.ftype, a.size, a.uid, a.gid, a.mtime_ns), (1, i64::MAX as u64, 0, 65534, -1_000_000_001));
    assert!(a.has(at::SIZE) && !a.has(at::MODE) && !a.usable());
    // One byte more than the attributes need, and an attribute nobody asked for.
    b.u32(0);
    let mut e = Enc::new();
    e.bitmap(&[1 << 1 | 1 << 4, 1 << 4 | 1 << 21, 0]);
    e.opaque(&b.buf);
    assert_eq!(Attrs::dec(&mut Dec::new(&e.buf)), Err(Bad));
    assert_eq!(Attrs::dec(&mut Dec::new(&[0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0, 0])), Err(Bad));
    assert!(attr::has(&attr::LIST, at::FILEHANDLE) && attr::has(&attr::STAT, at::TIME_MODIFY));
}

/// Owners are numbers; the number that means "no id" and everything unknown is nobody.
#[test]
fn owners() {
    for (s, id) in [(&b"1000"[..], 1000), (b"root@example.org", 0), (b"4294967294", 4294967294), (b"4294967295", 65534), (b"4294967296", 65534), (b"-1", 65534), (b"", 65534), (b"someone", 65534)] {
        let mut b = Enc::new();
        b.opaque(s);
        let mut e = Enc::new();
        e.bitmap(&[0, 1 << (at::OWNER - 32), 0]);
        e.opaque(&b.buf);
        assert_eq!(Attrs::dec(&mut Dec::new(&e.buf)).unwrap().uid, id, "{s:?}");
    }
}

#[test]
fn set_attributes_in_bit_order() {
    let mut e = Enc::new();
    SetAttrs { mode: Some(0o644), uid: Some(12), size: Some(9), mtime: Some(SetTime::At(1_500_000_000)), atime: Some(SetTime::Now), gid: None }.enc(&mut e);
    let w: Vec<u32> = e.buf.chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect();
    assert_eq!(w, [2, 1 << 4, 1 << 1 | 1 << 4 | 1 << 16 | 1 << 22, 40, 0, 9, 0o644, 2, u32::from_be_bytes(*b"12\0\0"), 0, 1, 0, 1, 500_000_000]);
}

#[test]
fn names_and_handles() {
    assert!(valid_name(b"a") && valid_name(&[0xff; 255]) && !valid_name(&[b'a'; 256]));
    assert!(FileHandle::new(&[1; 128]).is_some() && FileHandle::new(&[1; 129]).is_none() && FileHandle::new(b"").is_none());
}
