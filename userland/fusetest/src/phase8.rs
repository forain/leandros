//! Phase 8: syncfs(2) on an overlay reaches the mounts of its layers (lane xfsw3). A /tmp directory is a layer without a mount
//! server (port 0): syncfs failed with ENOTCONN. A FUSE layer took the sync for the fsync of its open file 0: EBADF.
//! Runs while the phase-1 daemon serves /tmp/fusemnt with no file open on it.
use super::*;

#[cfg(target_arch = "x86_64")] const SYS_SYNCFS8: usize = 306;
#[cfg(target_arch = "aarch64")] const SYS_SYNCFS8: usize = 267;
const OVL: &[u8] = b"/tmp/ovs_m\0";

/// Mount the overlay, syncfs(2) an open directory of it, unmount. The answer of syncfs, or -1000 when a step before it failed.
unsafe fn ovl_syncfs(opts: &[u8]) -> isize {
    if mount(b"overlay\0".as_ptr(), OVL.as_ptr(), b"overlay\0".as_ptr(), 0, opts.as_ptr()) != 0 {
        say(b"  overlay mount errno="); num(get_errno() as i64); say(b"\n");
        return -1000;
    }
    let d = open(OVL.as_ptr(), O_RDONLY, 0);
    let r = if d >= 0 { syscall1(SYS_SYNCFS8, d as usize) } else { -1000 };
    if d >= 0 { close(d); }
    if umount2(OVL.as_ptr(), 0) != 0 { say(b"  overlay umount errno="); num(get_errno() as i64); say(b"\n"); return -1000; }
    if r != 0 { say(b"  syncfs="); num(r as i64); say(b"\n"); }
    r
}

pub unsafe fn phase8() {
    for d in [OVL, b"/tmp/ovs_l\0", b"/tmp/ovs_u\0", b"/tmp/ovs_w\0"] { mkdir(d.as_ptr(), 0o755); }
    verdict(b"syncfs_overlay_tmpfs_layers", ovl_syncfs(b"lowerdir=/tmp/ovs_l,upperdir=/tmp/ovs_u,workdir=/tmp/ovs_w\0") == 0);
    // /usr is on the root volume (its own port, synced through its message handler): only the FUSE layer can fail
    verdict(b"syncfs_overlay_root_layer_control", ovl_syncfs(b"lowerdir=/usr/bin:/usr/lib\0") == 0);
    verdict(b"syncfs_overlay_fuse_layer", ovl_syncfs(b"lowerdir=/tmp/fusemnt:/usr/lib\0") == 0);
}
