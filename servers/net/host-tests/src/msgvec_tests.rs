//! Lengths of a message as a program gives them (`msgvec.rs`).

use crate::msgvec::{cmsgs, grow, CMSG_HDR_LEN};

fn msg(len: usize, level: i32, ty: i32, data: &[u8]) -> Vec<u8> {
    let mut v = len.to_ne_bytes().to_vec();
    v.extend_from_slice(&level.to_ne_bytes());
    v.extend_from_slice(&ty.to_ne_bytes());
    v.extend_from_slice(data);
    v
}

#[test]
fn grow_adds_up_to_the_limit() {
    let max = |t: usize| t <= 100;
    assert_eq!(grow(0, 0, max), Some(0));
    assert_eq!(grow(60, 40, max), Some(100));
    assert_eq!(grow(60, 41, max), None);
}

#[test]
fn grow_refuses_a_sum_that_does_not_fit_a_usize() {
    for have in [1usize, 16, 100] {
        assert_eq!(grow(have, usize::MAX, |_| true), None);
        assert_eq!(grow(have, usize::MAX - have + 1, |t| t <= 100), None);
    }
}

#[test]
fn walks_messages_with_padding() {
    let mut b = msg(CMSG_HDR_LEN + 2, 17, 103, &[1, 2, 0, 0, 0, 0, 0, 0]);
    b.extend(msg(CMSG_HDR_LEN + 4, 1, 1, &[9, 0, 0, 0]));
    let v: Vec<_> = cmsgs(&b).collect();
    assert_eq!(v, vec![Ok((17, 103, &[1u8, 2][..])), Ok((1, 1, &[9u8, 0, 0, 0][..]))]);
}

#[test]
fn a_last_message_needs_no_padding() {
    let b = msg(CMSG_HDR_LEN + 1, 1, 1, &[7]);
    assert_eq!(cmsgs(&b).collect::<Vec<_>>(), vec![Ok((1, 1, &[7u8][..]))]);
}

#[test]
fn a_message_of_a_wrong_length_ends_the_walk() {
    for len in [0, CMSG_HDR_LEN - 1, CMSG_HDR_LEN + 9, usize::MAX - 8, usize::MAX] {
        let mut b = msg(CMSG_HDR_LEN, 1, 5, &[]);
        b.extend(msg(len, 1, 1, &[0; 8]));
        assert_eq!(cmsgs(&b).collect::<Vec<_>>(), vec![Ok((1, 5, &[][..])), Err(())], "len {len}");
    }
}

#[test]
fn a_rest_shorter_than_a_header_is_ignored() {
    assert_eq!(cmsgs(&[0xff; CMSG_HDR_LEN - 1]).count(), 0);
    let mut b = msg(CMSG_HDR_LEN, 1, 5, &[]);
    b.extend([0xff; 15]);
    assert_eq!(cmsgs(&b).count(), 1);
}
