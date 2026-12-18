//! Table-driven size-tolerance cases for the `user_args` GPU backends
//! (Linux `drm_ioctl()`: copy min(user, kernel) in and out, zero-fill the
//! rest). Mirrors what the backends' read_user/write_user do with `avail()`.

use crate::uapi_window::{avail, enter};

/// The backend helpers over a plain buffer standing in for user memory:
/// `read` zero-extends, `write` truncates.
fn read(tid: u32, mem: &[u8], base: usize, addr: usize, n: usize) -> Vec<u8> {
    let k = avail(|| tid, (base + addr) as u64, n);
    let mut v = vec![0u8; n];
    v[..k].copy_from_slice(&mem[addr..addr + k]);
    v
}

fn write(tid: u32, mem: &mut [u8], base: usize, addr: usize, data: &[u8]) {
    let k = avail(|| tid, (base + addr) as u64, data.len());
    mem[addr..addr + k].copy_from_slice(&data[..k]);
}

#[test]
fn sizes_smaller_equal_larger() {
    // (kernel struct size, user sizes) for a handful of ioctl-shaped structs.
    let table: &[(usize, &[usize])] = &[
        (16, &[8, 12, 16, 24, 64]),   // GETPARAM-like
        (24, &[16, 20, 24, 32]),      // CREATE_EXT-like
        (88, &[40, 64, 88, 96]),      // CHANNEL_ALLOC-like
        (64, &[0, 1, 63, 64, 72]),    // EXECBUFFER2-like
    ];
    for (tid, &(kern, users)) in table.iter().enumerate() {
        let tid = tid as u32 + 100;
        for &user in users {
            let mut mem = vec![0xA5u8; user.max(kern) + 32];
            let canary = mem.len() - 32;
            let g = enter(tid, 0x1000, user.min(kern), kern);
            // Read: caller's bytes, then zeros up to the kernel size.
            let got = read(tid, &mem, 0x1000, 0, kern);
            let n = user.min(kern);
            assert!(got[..n].iter().all(|&b| b == 0xA5), "kern {kern} user {user}: in");
            assert!(got[n..].iter().all(|&b| b == 0), "kern {kern} user {user}: zero-fill");
            // Write the whole kernel struct back: only min() lands.
            write(tid, &mut mem, 0x1000, 0, &vec![0x11u8; kern]);
            assert!(mem[..n].iter().all(|&b| b == 0x11), "kern {kern} user {user}: out");
            assert!(mem[n..].iter().all(|&b| b == 0xA5), "kern {kern} user {user}: out is truncated");
            assert!(mem[canary..].iter().all(|&b| b == 0xA5));
            drop(g);
        }
    }
}

#[test]
fn outside_window_and_other_threads_unaffected() {
    let _g = enter(7, 0x2000, 8, 16).unwrap();
    // Another thread, same addresses: no clamp.
    assert_eq!(avail(|| 8, 0x2000, 16), 16);
    // Same thread, a nested pointer elsewhere: no clamp.
    assert_eq!(avail(|| 7, 0x9000, 16), 16);
    assert_eq!(avail(|| 7, 0x1ff0, 16), 16);
    // Inside: stops at the caller's length; past it nothing.
    assert_eq!(avail(|| 7, 0x2000, 16), 8);
    assert_eq!(avail(|| 7, 0x2004, 4), 4);
    assert_eq!(avail(|| 7, 0x2008, 4), 0);
}

#[test]
fn guard_closes_window_and_slots_recycle() {
    for _ in 0..1000 {
        let g = enter(9, 0x3000, 4, 16).unwrap();
        assert_eq!(avail(|| 9, 0x3000, 16), 4);
        drop(g);
        assert_eq!(avail(|| 9, 0x3000, 16), 16);
    }
    assert!(enter(0, 0, 0, 0).is_none());
}

#[test]
fn second_window_refused_and_reset_clears_dead_owner() {
    let g = enter(21, 0x5000, 4, 16).unwrap();
    assert!(enter(21, 0x6000, 4, 16).is_none());
    // Access outside the window is not clamped by it.
    assert_eq!(avail(|| 21, 0x6000, 16), 16);
    // A dead owner's window (guard never ran) is closed by the next owner of the tid.
    core::mem::forget(g);
    crate::uapi_window::reset(|| 21);
    assert_eq!(avail(|| 21, 0x5000, 16), 16);
    assert!(enter(21, 0x5000, 4, 16).is_some());
}
