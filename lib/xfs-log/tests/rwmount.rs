//! Lane xfsw7a: failure paths of a read-write mount, as the kernel's xfs server drives the library: setattr then fsync
//! (log force), an I/O error at EVERY device write of the run (log records, home writes, the unmount record), then what
//! the design promises (xfsrw-wiring.md 3.4):
//!   * the failing operation or the unmount reports the error, the mount is shut down;
//!   * after the shutdown every mutation gives EIO, nothing more reaches the device, reads keep working;
//!   * the unmount of a shut-down mount works, writes nothing and reports the log as dirty;
//!   * the device as it lies then (base + every write that completed) replays with our recovery, and what it shows is
//!     a state between the old attributes and the final ones, never torn;
//!   * the mount that did not fail ends clean.
//! Needs XFS_RWGATE_DIR (tests/xfs/rwgateimg.sh, `ok.img`); nothing is written to it.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_log::ops_ns::*;
use xfs_log::rwgate::*;
use xfs_log::*;

#[path = "common/sim.rs"]
mod sim;
use sim::SimDev;

const NOW: (i64, u32) = (1_700_000_000, 5);

struct FileDev(File);
impl BlockDev for FileDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
}

fn base() -> Option<std::path::PathBuf> {
    match std::env::var("XFS_RWGATE_DIR") {
        Ok(d) => Some(std::path::Path::new(&d).join("ok.img")),
        Err(_) => {
            eprintln!("SKIP: XFS_RWGATE_DIR not set");
            None
        }
    }
}

const CFG: NsCfg = NsCfg { read_only: false };

/// The modes the file goes through (the last one is the final state of a run that did not fail).
const MODES: [u16; 4] = [0o600, 0o640, 0o751, 0o444];

/// One mount: create /f, chmod it four times (fsync after each), chown, utimes, unmount. Stops at the first error.
fn run(xl: &mut XLog<SimDev>) -> std::result::Result<u64, LogError> {
    let root = xl.sb.rootino;
    let f = create_file(xl, &CFG, root, b"f", 0o644, &Creds { uid: 0, gid: 0, umask: 0 }, None, NOW)?;
    xl.log_force()?;
    for m in MODES {
        setattr(xl, &CFG, f, &SetAttr { mode: Some(m), ..Default::default() }, NOW)?;
        xl.log_force()?;
    }
    setattr(xl, &CFG, f, &SetAttr { uid: Some(1000), gid: Some(1000), kill_suid: true, ..Default::default() }, NOW)?;
    setattr(xl, &CFG, f, &SetAttr { atime: Some((5, 6)), mtime: Some((7, 8)), ..Default::default() }, NOW)?;
    xl.log_force()?;
    xl.unmount()?;
    Ok(f)
}

fn mode_of(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[2], b[3]]) & 0o7777
}


#[test]
fn an_io_error_at_every_device_write_shuts_down_cleanly() {
    let Some(img) = base() else { return };
    let sb = rw_gate(&FileDev(File::open(&img).unwrap())).unwrap_or_else(|r| panic!("{}", r.message()));
    // the run without a fault: how many writes, and the clean end
    let mut xl = XLog::open(SimDev::new(File::open(&img).unwrap()), sb.clone()).unwrap();
    let f_ino = run(&mut xl).unwrap();
    let (total, flushes) = (xl.dev.nwrites, xl.dev.nflushes);
    assert!(total > 8 && flushes > 2, "{total} {flushes}");
    // XFS_RWMOUNT_OUT: keep every failed image there, tests/xfs/xfsrw-test.sh has Linux replay and check each one
    let keep = std::env::var("XFS_RWMOUNT_OUT").ok().map(std::path::PathBuf::from);
    let tmp = std::env::temp_dir().join(format!("xfsrwmount-{}.img", std::process::id()));
    let (mut shut, mut replayed) = (0, 0);
    for k in 0..total + flushes {
        let mut xl = XLog::open(SimDev::new(File::open(&img).unwrap()), sb.clone()).unwrap();
        // the writes first, then the cache flushes
        if k < total { xl.dev.fail_write = Some(k) } else { xl.dev.fail_flush = Some(k - total) }
        let r = run(&mut xl);
        assert!(r.is_err(), "write {k}: the fault was not seen");
        assert!(xl.is_shutdown(), "write {k}: not shut down after {:?}", r);
        shut += 1;
        let before = xl.dev.nwrites;
        let root = xl.sb.rootino;
        // every mutation gives EIO, nothing reaches the device
        let e = setattr(&mut xl, &CFG, root, &SetAttr { mode: Some(0o700), ..Default::default() }, NOW).unwrap_err();
        assert_eq!(errno(&e), 5, "write {k}: setattr after shutdown: {e:?}");
        assert_eq!(errno(&create_file(&mut xl, &CFG, root, b"g", 0o644, &Creds { uid: 0, gid: 0, umask: 0 }, None, NOW).unwrap_err()), 5);
        assert_eq!(errno(&xl.log_force().unwrap_err()), 5);
        // reads keep working
        assert!(xl.inode_view(root).is_ok(), "write {k}: read after shutdown");
        // the unmount works, reports a dirty log and writes nothing
        assert_eq!(end_mount(&mut xl), Ended::Dirty);
        assert_eq!(xl.dev.nwrites, before, "write {k}: wrote after the shutdown");
        // the device as it lies replays with our recovery, to a state between the old and the final one
        std::fs::copy(&img, &tmp).unwrap();
        let o = std::fs::OpenOptions::new().write(true).open(&tmp).unwrap();
        for (a, s) in &xl.dev.ov {
            o.write_at(s, a * 512).unwrap();
        }
        let dev = FileDev(File::open(&tmp).unwrap());
        let rec = recover_with(&dev, &sb, &Limits::for_free_memory(1 << 30)).unwrap_or_else(|e| panic!("write {k}: replay: {e:?}"));
        let (ag, bno, off) = xfs_core::inode::inode_location(&sb, f_ino);
        let byte = sb.agb_byte(ag, bno) + off as u64;
        let mut raw = [0u8; 512];
        dev.0.read_at(&mut raw, byte & !511).unwrap();
        if let Some(sec) = rec.sectors.get(&(byte / 512)) {
            raw.copy_from_slice(&sec[..]);
        }
        let ib = &raw[(byte % 512) as usize..];
        if ib[0..2] == *b"IN" {
            let m = mode_of(ib);
            assert!(m == 0 || m == 0o644 || MODES.contains(&m), "write {k}: torn mode {m:o}");
        }
        if let Some(d) = &keep {
            std::fs::copy(&tmp, d.join(format!("fault-{k:03}.img"))).unwrap();
        }
        replayed += 1;
    }
    let _ = std::fs::remove_file(&tmp);
    eprintln!("rwmount: {shut} faults of {total} writes and {flushes} flushes shut down, {replayed} images replayed");
}

/// An inode whose checksum is wrong on disk is refused, by the reader and by the writer: taken in, a chmod would write it
/// back with a fresh checksum and the damage would look valid for ever.
#[test]
fn an_inode_with_a_bad_checksum_is_not_laundered() {
    let Some(img) = base() else { return };
    let sb = rw_gate(&FileDev(File::open(&img).unwrap())).unwrap_or_else(|r| panic!("{}", r.message()));
    let root = sb.rootino;
    let (ag, bno, off) = xfs_core::inode::inode_location(&sb, root);
    let byte = sb.agb_byte(ag, bno) + off as u64;
    let mut xl = XLog::open(SimDev::new(File::open(&img).unwrap()), sb).unwrap();
    assert!(xl.inode_view(root).is_ok());
    let mut sec = [0u8; 512];
    xl.dev.read(byte / 512, &mut sec).unwrap();
    sec[(byte % 512) as usize + 12] ^= 1; // the group id
    xl.dev.ov.insert(byte / 512, sec);
    assert_eq!(errno(&xl.inode_view(root).unwrap_err()), 117);
    let e = setattr(&mut xl, &CFG, root, &SetAttr { mode: Some(0o700), ..Default::default() }, NOW).unwrap_err();
    assert_eq!(errno(&e), 117);
    assert!(!xl.is_shutdown());
    assert_eq!(xl.dev.nwrites, 0);
}
