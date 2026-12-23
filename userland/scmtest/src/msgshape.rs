//! The shapes of a message and of the addresses and numbers a socket call
//! hands back: many iovecs, a full control buffer, spliced data with
//! credentials, a result that cannot be stored.

use super::*;

#[cfg(target_arch = "aarch64")] const SYS_SPLICE: usize = 76;
#[cfg(target_arch = "x86_64")]  const SYS_SPLICE: usize = 275;
#[cfg(target_arch = "aarch64")] const SYS_PIPE2: usize = 59;
#[cfg(target_arch = "x86_64")]  const SYS_PIPE2: usize = 293;

const SO_PASSCRED: usize = 16;
const SCM_CREDENTIALS: i32 = 2;
const EFAULT: i32 = 14;
const EMSGSIZE: i32 = 90;
/// Never mapped.
const NOWHERE: usize = 8;

unsafe fn passcred(fd: i32) {
    let on = 1i32;
    syscall6(SYS_SETSOCKOPT, fd as usize, SOL_SOCKET as usize, SO_PASSCRED, &on as *const i32 as usize, 4, 0);
}

/// socketpair with an array that cannot be stored: EFAULT, and no descriptor stays.
unsafe fn pair_without_a_result() -> bool {
    let mut a = [-1i32; 2];
    if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, a.as_mut_ptr()) != 0 { return false; }
    close(a[0]); close(a[1]);
    let mut ok = true;
    for _ in 0..8 {
        if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, NOWHERE as *mut i32) != -1 || get_errno() != EFAULT { ok = false; }
    }
    let mut b = [-1i32; 2];
    if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, b.as_mut_ptr()) != 0 { return false; }
    if a != b { dbg2(b"[shape] pair is %ld %ld, was lower\n\0", b[0] as i64, b[1] as i64); ok = false; }
    // The two numbers are the two ends of one connection.
    let c = 7u8;
    let mut d = 0u8;
    if raw_send(b[0], &c, 1, 0) != 1 || raw_recv(b[1], &mut d, 1, MSG_DONTWAIT) != 1 || d != 7 { ok = false; }
    close(b[0]); close(b[1]);
    ok
}

/// One stream sendmsg and one recvmsg over 40 iovecs; 1025 are EMSGSIZE.
unsafe fn many_iovecs() -> bool {
    let mut sv = [-1i32; 2];
    if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) != 0 { return false; }
    let mut out = [0u8; 40];
    let mut inp = [0u8; 40];
    let mut iov = [iovec { iov_base: core::ptr::null_mut(), iov_len: 0 }; 40];
    let mut mh: msghdr = core::mem::zeroed();
    for i in 0..40 {
        out[i] = i as u8 + 1;
        iov[i] = iovec { iov_base: out.as_mut_ptr().add(i), iov_len: 1 };
    }
    mh.msg_iov = iov.as_mut_ptr();
    mh.msg_iovlen = 40;
    let s = raw_sendmsg(sv[0], &mh, 0);
    for i in 0..40 { iov[i].iov_base = inp.as_mut_ptr().add(i); }
    let r = raw_recvmsg(sv[1], &mut mh, MSG_DONTWAIT);
    let mut ok = s == 40 && r == 40 && inp == out;
    if !ok { dbg2(b"[shape] 40 iovecs: sent %ld received %ld\n\0", s as i64, r as i64); }
    mh.msg_iovlen = 1025;
    if raw_sendmsg(sv[0], &mh, 0) != -1 || get_errno() != EMSGSIZE { ok = false; }
    if raw_recvmsg(sv[1], &mut mh, MSG_DONTWAIT) != -1 || get_errno() != EMSGSIZE { ok = false; }
    close(sv[0]); close(sv[1]);
    ok
}

/// 253 descriptors and the credentials in one message, both ways.
unsafe fn full_control() -> bool {
    #[repr(C, align(8))]
    struct Big([u8; 1064]);
    let mut sv = [-1i32; 2];
    if raw_socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) != 0 { return false; }
    passcred(sv[1]);
    let mut c = Big([0; 1064]);
    let p = c.0.as_mut_ptr();
    core::ptr::write(p as *mut cmsghdr, cmsghdr { cmsg_len: cmsg_len(253 * 4), cmsg_level: SOL_SOCKET, cmsg_type: SCM_RIGHTS });
    for i in 0..253 { core::ptr::write(p.add(16 + i * 4) as *mut i32, sv[0]); }
    let at = cmsg_space(253 * 4);
    core::ptr::write(p.add(at) as *mut cmsghdr, cmsghdr { cmsg_len: cmsg_len(12), cmsg_level: SOL_SOCKET, cmsg_type: SCM_CREDENTIALS });
    let ids = [syscall0(nr::GETPID) as u32, syscall0(nr::GETUID) as u32, syscall0(nr::GETGID) as u32];
    core::ptr::write(p.add(at + 16) as *mut [u32; 3], ids);
    let mut byte = 1u8;
    let mut iov = iovec { iov_base: &mut byte, iov_len: 1 };
    let mut mh: msghdr = core::mem::zeroed();
    mh.msg_iov = &mut iov;
    mh.msg_iovlen = 1;
    mh.msg_control = p;
    mh.msg_controllen = at + cmsg_space(12);
    let s = raw_sendmsg(sv[0], &mh, 0);
    if s != 1 { dbg2(b"[shape] full control: sendmsg %ld errno %ld\n\0", s as i64, get_errno() as i64); }
    let mut ok = s == 1;
    if ok {
        core::ptr::write_bytes(p, 0, 1064);
        mh.msg_controllen = 1064;
        let r = raw_recvmsg(sv[1], &mut mh, MSG_DONTWAIT);
        let n = mh.msg_controllen;
        ok = r == 1 && mh.msg_flags & MSG_CTRUNC == 0 && n >= at + cmsg_len(12)
            && core::ptr::read(p.add(at + 16) as *const [u32; 3]) == ids;
        if !ok { dbg2(b"[shape] full control: recvmsg %ld control %ld\n\0", r as i64, n as i64); }
        if (*(p as *const cmsghdr)).cmsg_type == SCM_RIGHTS {
            for i in 0..253 { let f = *(p.add(16 + i * 4) as *const i32); if f > 2 { close(f); } }
        }
    }
    close(sv[0]); close(sv[1]);
    ok
}

/// splice from a pipe to a peer that wants credentials.
unsafe fn splice_with_credentials() -> bool {
    let mut ok = true;
    for kind in [SOCK_STREAM, SOCK_SEQPACKET] {
        let mut sv = [-1i32; 2];
        let mut pp = [-1i32; 2];
        if raw_socketpair(AF_UNIX, kind, 0, sv.as_mut_ptr()) != 0 { return false; }
        if syscall2(SYS_PIPE2, pp.as_mut_ptr() as usize, 0) != 0 { return false; }
        passcred(sv[1]);
        write(pp[1], b"spliced".as_ptr(), 7);
        let n = syscall6(SYS_SPLICE, pp[0] as usize, 0, sv[0] as usize, 0, 7, 0);
        let mut b = [0u8; 16];
        let r = raw_recv(sv[1], b.as_mut_ptr(), 16, MSG_DONTWAIT);
        if n != 7 || r != 7 || &b[..7] != b"spliced" {
            dbg2(b"[shape] splice %ld received %ld\n\0", n as i64, r as i64);
            ok = false;
        }
        close(sv[0]); close(sv[1]); close(pp[0]); close(pp[1]);
    }
    ok
}

/// An address that cannot be stored is EFAULT; accept leaves no descriptor.
unsafe fn address_without_a_place() -> bool {
    let l = raw_socket(AF_INET, SOCK_STREAM, 0);
    let mut a = sockaddr_in::new([127, 0, 0, 1], 0);
    let mut len = 16u32;
    if l < 0 || raw_bind_in(l, &a) != 0 || raw_listen(l, 1) != 0 || raw_getsockname(l, &mut a, &mut len) != 0 { return false; }
    let mut ok = raw_getsockname(l, NOWHERE as *mut sockaddr_in, &mut len) == -1 && get_errno() == EFAULT;
    if !ok { dbg0(b"[shape] getsockname without a place is not EFAULT\n\0"); }
    let c = raw_socket(AF_INET, SOCK_STREAM, 0);
    if raw_connect_in(c, &a) != 0 { return false; }
    len = 16;
    let r = syscall3(SYS_ACCEPT, l as usize, NOWHERE, &mut len as *mut u32 as usize);
    if r != -(EFAULT as isize) { dbg1(b"[shape] accept without a place -> %ld\n\0", r as i64); ok = false; }
    // The connection went with the call.
    let mut b = 0u8;
    let e = raw_recv(c, &mut b, 1, 0);
    if e > 0 { ok = false; }
    close(c); close(l);
    ok
}

/// The number of failed tests.
pub unsafe fn run() -> i32 {
    let mut failures = 0;
    if !report(b"socketpair_without_a_result\0", pair_without_a_result()) { failures += 1; }
    if !report(b"msg_many_iovecs\0", many_iovecs()) { failures += 1; }
    if !report(b"msg_full_control\0", full_control()) { failures += 1; }
    if !report(b"splice_with_credentials\0", splice_with_credentials()) { failures += 1; }
    if !report(b"address_without_a_place\0", address_without_a_place()) { failures += 1; }
    failures
}
