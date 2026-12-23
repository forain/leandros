use super::vgpu_replay::*;

const CREATE_2D: u32 = 0x0101;
const UNREF: u32 = 0x0102;
const ATTACH: u32 = 0x0106;
const CREATE_BLOB: u32 = 0x010c;

fn cmd(ty: u32, ctx: u32, id: u32, w28: u32) -> Vec<u8> {
    let mut v = vec![0u8; 40];
    for (o, x) in [(0, ty), (16, ctx), (24, id), (28, w28)] { v[o..o + 4].copy_from_slice(&x.to_le_bytes()); }
    v
}

/// Resources 16, 17, 18: created, with pages.
fn three() -> Replay {
    let mut r = Replay::new();
    for id in 16..19 {
        r.note(&cmd(CREATE_2D, 0, id, 1), &[]);
        r.note(&cmd(ATTACH, 0, id, 1), &[id as u8]);
    }
    r
}

fn ids(r: &mut Replay) -> Vec<u32> {
    let mut v = Vec::new();
    assert!(r.resend(|c| { v.push(c.resource_id); Sent::Done }));
    v
}

#[test]
fn freed_pages_are_never_sent_again() {
    let mut r = three();
    // The driver does this before it tries RESOURCE_UNREF, so a device that takes no command changes nothing.
    r.forget(17);
    assert_eq!(ids(&mut r), [16, 16, 18, 18]);
    assert!(r.is_2d(16) && !r.is_2d(17));
    // Pages for a resource that is not in the list do not bring it back.
    r.note(&cmd(ATTACH, 0, 17, 1), &[]);
    assert_eq!(ids(&mut r), [16, 16, 18, 18]);
}

#[test]
fn the_list_stays_for_the_next_sleep() {
    let mut r = three();
    assert_eq!(ids(&mut r), ids(&mut r));
}

#[test]
fn the_first_timeout_ends_it() {
    let mut r = three();
    let mut n = 0;
    assert!(!r.resend(|_| { n += 1; if n == 3 { Sent::TimedOut } else { Sent::Done } }));
    assert_eq!(n, 3);
    assert_eq!(ids(&mut r).len(), 6);
}

#[test]
fn a_refused_resource_goes_as_a_whole_and_the_others_are_sent_once() {
    for refused in [CREATE_2D, ATTACH] {
        let mut r = three();
        let mut sent = Vec::new();
        assert!(!r.resend(|c| {
            sent.push(c.resource_id);
            if c.resource_id == 17 && c.head[..4] == refused.to_le_bytes() { Sent::Refused } else { Sent::Done }
        }));
        assert_eq!(sent, if refused == ATTACH { vec![16, 16, 17, 17, 18, 18] } else { vec![16, 16, 17, 18, 18] });
        assert_eq!(ids(&mut r), [16, 16, 18, 18]);
    }
}

#[test]
fn only_what_can_be_made_again_is_kept() {
    let mut r = Replay::new();
    r.note(&cmd(CREATE_BLOB, 0, 20, 1), &[1]);
    r.note(&cmd(CREATE_BLOB, 3, 21, 1), &[1]); // lives in a context
    r.note(&cmd(CREATE_BLOB, 0, 22, 2), &[1]); // the host's memory
    r.note(&cmd(UNREF, 0, 23, 0), &[]);
    assert_eq!(ids(&mut r), [20]);
    assert!(!r.is_2d(20));
    assert!(!Replay::makes(UNREF) && Replay::makes(CREATE_BLOB));
}
