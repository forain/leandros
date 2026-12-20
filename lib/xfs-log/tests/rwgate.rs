//! Lane xfsw7a: the read-write mount gate (src/rwgate.rs) on one image per rule. Needs XFS_RWGATE_DIR (tests/xfs/rwgateimg.sh):
//! `ok.img` passes, `<rule>.img` fails exactly that rule, and no image changes by one byte (hash before == after).
//! The rule `log-dirty` has no file: its image is made here from the writer's own dirty log.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_log::rwgate::*;
use xfs_log::*;

#[path = "common/sim.rs"]
mod sim;
use sim::SimDev;

struct FileDev(File);
impl BlockDev for FileDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map_err(|_| LogError::Io)?;
        Ok(())
    }
}

/// `set_gate_break` is one switch for the whole process and the tests run in parallel: each test holds this.
static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn dir() -> Option<std::path::PathBuf> {
    match std::env::var("XFS_RWGATE_DIR") {
        Ok(d) => Some(d.into()),
        Err(_) => {
            eprintln!("SKIP: XFS_RWGATE_DIR not set (run tests/xfs/xfs-rwgate-test.sh)");
            None
        }
    }
}

/// Hash of a sparse file: its allocated extents and the size (the images are 1 GiB files).
fn hash(p: &std::path::Path) -> u64 {
    let out = std::process::Command::new("sha256sum").arg(p).output().unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    u64::from_str_radix(&s[..16], 16).unwrap()
}

fn gate(p: &std::path::Path) -> std::result::Result<xfs_core::sb::Superblock, Refusal> {
    rw_gate(&FileDev(File::open(p).unwrap()))
}

#[test]
fn the_clean_volume_passes() {
    let Some(d) = dir() else { return };
    let _g = GATE.lock().unwrap_or_else(|e| e.into_inner());
    set_gate_break(0);
    let sb = gate(&d.join("ok.img")).unwrap_or_else(|r| panic!("{}", r.message()));
    assert_eq!(sb.blocksize, 4096);
}

#[test]
fn every_rule_refuses_its_image_and_writes_nothing() {
    let Some(d) = dir() else { return };
    let _g = GATE.lock().unwrap_or_else(|e| e.into_inner());
    set_gate_break(0);
    let mut seen = vec![];
    for rule in RULES {
        if *rule == "log-dirty" {
            continue;
        }
        let p = d.join(format!("{rule}.img"));
        assert!(p.exists(), "no image for rule {rule}");
        let before = hash(&p);
        let r = gate(&p).expect_err(&format!("{rule}: the gate let the image through"));
        assert_eq!(r.rule, *rule, "{rule}: refused for another reason: {}", r.message());
        assert!(r.message().contains(rule) && !r.detail.is_empty());
        assert_eq!(hash(&p), before, "{rule}: the image changed");
        seen.push(*rule);
    }
    assert_eq!(seen.len(), RULES.len() - 1);
}

/// A log that holds a transaction no unmount record covers: the writer's own crash image.
#[test]
fn a_dirty_log_is_refused_and_a_clean_one_after_unmount_is_not() {
    let Some(d) = dir() else { return };
    let _g = GATE.lock().unwrap_or_else(|e| e.into_inner());
    set_gate_break(0);
    let base = d.join("ok.img");
    let sb = gate(&base).unwrap();
    let mut xl = XLog::open(SimDev::new(File::open(&base).unwrap()), sb).unwrap();
    let mut tp = xl.trans_alloc(4096).unwrap();
    let root = xl.sb.rootino;
    xl.inode_mut(&mut tp, root).unwrap()[2] ^= 0; // touch the cache entry
    xl.log_inode(&mut tp, root).unwrap();
    xl.trans_commit(tp).unwrap();
    xl.log_force().unwrap();
    let img = d.join("log-dirty.tmp.img");
    let apply = |ov: &std::collections::BTreeMap<u64, [u8; 512]>| {
        std::fs::copy(&base, &img).unwrap();
        let o = std::fs::OpenOptions::new().write(true).open(&img).unwrap();
        for (a, s) in ov {
            o.write_at(s, a * 512).unwrap();
        }
    };
    apply(&xl.dev.ov);
    let r = gate(&img).expect_err("dirty log passed");
    assert_eq!(r.rule, "log-dirty", "{}", r.message());
    assert_eq!(end_mount(&mut xl), Ended::Clean);
    apply(&xl.dev.ov);
    gate(&img).unwrap_or_else(|r| panic!("clean after unmount: {}", r.message()));
    let _ = std::fs::remove_file(&img);
}

/// Control: with the rmapbt rule switched off the image without rmapbt passes, so the test above does check the rule.
#[test]
fn negative_control_without_the_rmapbt_rule_the_image_passes() {
    let Some(d) = dir() else { return };
    let _g = GATE.lock().unwrap_or_else(|e| e.into_inner());
    let p = d.join("rmapbt.img");
    set_gate_break(GATE_BREAK_NO_RMAPBT);
    let r = gate(&p);
    set_gate_break(0);
    assert!(r.is_ok(), "the control did not take: {:?}", r.err().map(|r| r.message()));
}

/// Rules that share a name with another one: a refcount root of level 0 is damage (not "no tree"), and a device that ends
/// before the volume is refused at the mount.
#[test]
fn a_missing_refcount_root_and_a_short_device_are_refused() {
    let Some(d) = dir() else { return };
    let _g = GATE.lock().unwrap_or_else(|e| e.into_inner());
    let base = d.join("ok.img");
    let sb = gate(&base).unwrap();
    let mut dev = SimDev::new(File::open(&base).unwrap());
    let a = sb.agb_daddr(1, 0) + 1;
    let mut s = [0u8; 512];
    dev.read(a, &mut s).unwrap();
    s[92..96].fill(0);
    xfs_core::crc::update_cksum(&mut s, 216);
    dev.ov.insert(a, s);
    assert_eq!(rw_gate(&dev).unwrap_err().rule, "reflink-shared");
    let mut dev = SimDev::new(File::open(&base).unwrap());
    dev.fail_read = Some(sb.dblocks * 8 - 1);
    assert_eq!(rw_gate(&dev).unwrap_err().rule, "superblock");
}
