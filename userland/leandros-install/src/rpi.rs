//! Installation on a Raspberry Pi 5: an MBR disk whose FAT32 partition holds what the firmware loads (config.txt,
//! cmdline.txt, kernel, initrd, device tree, overlays), then the f2fs root, the home and the console log.
//! There is no EFI partition and no Limine here, and only whole disks are taken: no installation next to another system.
//!
//! The board is known by the medium the system started from: on aarch64, the root's disk has an MBR and next to the root
//! a FAT partition with the firmware's files. Everything else stays with the PC code.

use crate::contents;
use crate::copy;
use crate::dev::Dev;
use crate::disks::{self, Kind, Part};
use crate::esp;
use crate::gpt::{self, SECTOR};
use crate::install::{self, euid_is_root, round_up, Opts};
use crate::mkhome;
use crate::plan::{self, DiskInfo, GIB, LOG_BYTES, MIB, MIN_HOME_BYTES, MIN_ROOT_BYTES};
use crate::progress::{esc, Out};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};

pub const BOARD: &str = "rpi5";
pub const BOOT_BYTES: u64 = 512 * MIB;
/// Room for the FAT itself and for the next kernel.
const BOOT_SPARE: u64 = 16 * MIB;
/// An MBR counts sectors in 32 bits: what lies behind that is not used.
const MBR_MAX: u64 = u32::MAX as u64;

/// The medium this system started from.
#[derive(Clone, Debug)]
pub struct Medium {
    pub disk: String,
    pub boot: Part,
    pub root: Part,
    /// Size of the root file system.
    pub fs_bytes: u64,
}

// ── Which medium did we start from? ─────────────────────────────────────────

/// Device of the f2fs volume in force: the one below the overlay of a live session, else `/`.
fn mount_source(mounts: &str) -> Option<String> {
    let mut root = None;
    let mut live = None;
    for l in mounts.lines() {
        let mut w = l.split_whitespace();
        if let (Some(src), Some(at), Some("f2fs")) = (w.next(), w.next(), w.next()) {
            match at {
                "/" => root = Some(src.to_string()),
                "/run/live/ro" => live = Some(src.to_string()),
                _ => {}
            }
        }
    }
    live.or(root)
}

/// One partition that could be the root.
#[derive(Clone, Debug, PartialEq)]
struct Cand {
    disk: String,
    pno: u32,
    dev: String,
    uuid: String,
    label: String,
}

/// The candidates that are the root of this boot. The mounted device decides when it is known; without it more than one
/// answer is possible (a copied disk).
fn roots(src: Option<&str>, spec: Option<&str>, all: &[Cand]) -> Result<Vec<Cand>, String> {
    let named: Vec<Cand> = match spec {
        Some(s) if s.starts_with("PARTUUID=") => all.iter().filter(|c| c.uuid.eq_ignore_ascii_case(&s[9..])).cloned().collect(),
        Some(s) if s.starts_with("LABEL=") => all.iter().filter(|c| c.label == s[6..]).cloned().collect(),
        Some(s) => all.iter().filter(|c| c.dev == s).cloned().collect(),
        None => Vec::new(),
    };
    if let Some(m) = src.and_then(|s| all.iter().find(|c| c.dev == s)) {
        if !named.is_empty() && !named.contains(m) {
            return Err(format!("{} is the running system, but the command line names {}", m.dev, named[0].dev));
        }
        return Ok(vec![m.clone()]);
    }
    Ok(named)
}

/// Label of an f2fs volume from its first 4 KiB.
fn f2fs_label(h: &[u8]) -> String {
    if h.len() < 2048 || h[1024..1028] != [0x10, 0x20, 0xf5, 0xf2] {
        return String::new();
    }
    let u: Vec<u16> = h[1024 + 124..2048].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&u)
}

fn is_fat(k: &Kind) -> bool {
    matches!(k, Kind::Other(t) if ["mbr-0b", "mbr-0c", "mbr-0e"].contains(&t.as_str()))
}

/// Are these the files of a Raspberry Pi 5 boot partition?
fn has_pi_files(names: &[String]) -> bool {
    let n: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let has = |w: &str| n.iter().any(|x| x == w);
    has("config.txt") && has("cmdline.txt") && n.iter().any(|x| x.starts_with("bcm2712") && x.ends_with(".dtb"))
}

fn open_part(p: &Part, writable: bool) -> std::io::Result<Dev> {
    Dev::open_window(&disks::node(&p.disk), p.start, p.size, writable)
}

fn top_names(p: &Part) -> std::io::Result<Vec<String>> {
    let d = open_part(p, false)?;
    let fs = fatfs::FileSystem::new(d.handle(), fatfs::FsOptions::new())?;
    let v: std::io::Result<Vec<String>> = fs.root_dir().iter().map(|e| e.map(|e| e.file_name())).collect();
    v
}

/// The boot partition on the root's disk, when that disk is laid out for a Raspberry Pi 5.
fn boot_part(disk: &str) -> Option<Part> {
    disks::scan_disk(disk).into_iter().find(|p| is_fat(&p.kind) && top_names(p).map_or(false, |n| has_pi_files(&n)))
}

/// The medium this system started from, if this is a Raspberry Pi; None on a PC. An error means a Raspberry Pi whose
/// medium is not known for certain: then nothing may be written.
pub fn medium(names: &[String]) -> Result<Option<Medium>, String> {
    if !cfg!(target_arch = "aarch64") {
        return Ok(None);
    }
    let mut all = Vec::new();
    let mut parts = Vec::new();
    for d in names {
        let ps = disks::scan_disk(d);
        let ids = plan::part_uuids(d);
        for p in ps {
            let label = File::open(disks::node(d)).and_then(|mut f| contents::head(&mut f, p.start, p.size.min(4096))).map(|h| f2fs_label(&h)).unwrap_or_default();
            let uuid = ids.iter().find(|i| i.0 == p.pno).map(|i| i.1.clone()).unwrap_or_default();
            all.push(Cand { disk: d.clone(), pno: p.pno, dev: p.dev.clone(), uuid, label });
            parts.push(p);
        }
    }
    let src = mount_source(&plan::read_to_string("/proc/mounts"));
    let spec = plan::boot_root_spec();
    let found = match roots(src.as_deref(), spec.as_deref(), &all) {
        Ok(v) => v,
        // The PC code has its own answer to this where no disk is a Raspberry Pi's.
        Err(e) => return if names.iter().any(|d| boot_part(d).is_some()) { Err(e) } else { Ok(None) },
    };
    let pi: Vec<(Cand, Part)> = found.iter().filter_map(|c| boot_part(&c.disk).map(|b| (c.clone(), b))).collect();
    let Some((c, boot)) = pi.first().cloned() else { return Ok(None) };
    if found.len() > 1 {
        let l: Vec<&str> = found.iter().map(|c| c.dev.as_str()).collect();
        return Err(format!("{} carry the same identity, so the medium this system started from is not known; unplug the copy", l.join(" and ")));
    }
    let root = parts.into_iter().find(|p| p.disk == c.disk && p.pno == c.pno).ok_or("the root partition vanished")?;
    let sb = copy::read_sb(&disks::node(&c.disk), root.start).map_err(|e| format!("root superblock of {}: {}", c.dev, e))?;
    Ok(Some(Medium { disk: c.disk, boot, root, fs_bytes: sb.bytes() }))
}

pub fn is_pi() -> bool {
    !matches!(medium(&disks::whole_disks()), Ok(None))
}

// ── Layout ──────────────────────────────────────────────────────────────────

/// (first sector, sectors) of each partition.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub boot: (u64, u64),
    pub root: (u64, u64),
    pub log: (u64, u64),
    pub home: (u64, u64),
    /// Part of the disk lies behind what an MBR can name.
    pub capped: bool,
}

impl Layout {
    pub fn compute(disk_bytes: u64, fs_bytes: u64, root_gib: Option<u64>) -> Result<Layout, String> {
        let least = round_up(fs_bytes + GIB, MIB);
        let total = disk_bytes.min(MBR_MAX * SECTOR);
        let end = (total / MIB * MIB).saturating_sub(MIB); // the last MiB stays free
        let root_at = MIB + BOOT_BYTES;
        let room = end.saturating_sub(root_at + LOG_BYTES + MIN_HOME_BYTES);
        let root = match root_gib {
            Some(g) => {
                let r = g.checked_mul(GIB).ok_or("--root-gib is too large")?;
                if r < fs_bytes {
                    return Err(format!("--root-gib too small for the {} MiB root volume", fs_bytes >> 20));
                }
                r
            }
            None if room >= MIN_ROOT_BYTES.max(least) => MIN_ROOT_BYTES.max(least),
            None => least,
        };
        if root > room {
            return Err(format!("too small: at least {} MiB are needed", (root + root_at + LOG_BYTES + MIN_HOME_BYTES + 2 * MIB) >> 20));
        }
        let (log_at, home_at) = (end - LOG_BYTES, root_at + root);
        let s = |a: u64, l: u64| (a / SECTOR, l / SECTOR);
        Ok(Layout { boot: s(MIB, BOOT_BYTES), root: s(root_at, root), log: s(log_at, LOG_BYTES), home: s(home_at, log_at - home_at), capped: disk_bytes > total })
    }

    /// Sector 0. The numbers are those of the PC layout: 1 boot, 2 root, 3 log, 4 home.
    pub fn mbr(&self, sig: u32) -> [u8; 512] {
        let mut m = [0u8; 512];
        m[440..444].copy_from_slice(&sig.to_le_bytes());
        for (i, (active, ptype, p)) in [(true, 0x0cu8, self.boot), (false, 0x83, self.root), (false, 0xda, self.log), (false, 0x83, self.home)].iter().enumerate() {
            let e = &mut m[446 + 16 * i..462 + 16 * i];
            e[0] = if *active { 0x80 } else { 0 };
            e[1..4].copy_from_slice(&[0xfe, 0xff, 0xff]);
            e[4] = *ptype;
            e[5..8].copy_from_slice(&[0xfe, 0xff, 0xff]);
            e[8..12].copy_from_slice(&(p.0 as u32).to_le_bytes());
            e[12..16].copy_from_slice(&(p.1 as u32).to_le_bytes());
        }
        m[510] = 0x55;
        m[511] = 0xaa;
        m
    }
}

fn disk_sig(name: &str) -> Option<u32> {
    let mut b = [0u8; 512];
    File::open(disks::node(name)).ok()?.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b[440..444].try_into().unwrap()))
}

/// A disk signature that no attached disk has: it is the identity of the installation, the root is found by it.
fn new_sig(used: &[u32]) -> Result<u32, String> {
    for _ in 0..64 {
        let g = gpt::random_guid().map_err(|e| e.to_string())?;
        let s = u32::from_le_bytes(g[0..4].try_into().unwrap());
        if s != 0 && s != u32::MAX && !used.contains(&s) {
            return Ok(s);
        }
    }
    Err("no random disk signature".into())
}

/// cmdline.txt of the installed system: one line, its own root, nothing that only the live medium needs.
pub fn rewrite_cmdline(text: &str, root_partuuid: &str) -> String {
    let line: Vec<&str> = text.lines().filter(|l| !l.trim_start().starts_with('#')).flat_map(|l| l.split_whitespace()).filter(|t| !t.starts_with("sdhci.trust=")).collect();
    esp::fix_cmdline(&line.join(" "), root_partuuid, None) + "\n"
}

// ── Which disks can be taken? ───────────────────────────────────────────────

struct Facts<'a> {
    boot: bool,
    mounted: bool,
    size: u64,
    bus: &'a str,
    ro: bool,
    block: u64,
}

/// Why a disk is not offered ("" = it is). A card that LeandrOS does not own reads as read-only until the installation.
fn refusal(f: &Facts, fs_bytes: u64, root_gib: Option<u64>) -> String {
    if f.boot {
        "boot disk".into()
    } else if f.mounted {
        "has mounted partitions".into()
    } else if f.size == 0 {
        "unknown size".into()
    } else if f.bus == "nvme" {
        "NVMe is not supported on a Raspberry Pi yet".into()
    } else if f.block != 512 {
        format!("{}-byte sectors are not supported on a Raspberry Pi", f.block)
    } else if f.ro && f.bus != "mmc" {
        "read-only".into()
    } else {
        Layout::compute(f.size, fs_bytes, root_gib).err().unwrap_or_default()
    }
}

pub fn gather(names: &[String], m: Result<Option<Medium>, String>) -> Vec<DiskInfo> {
    gather_for(names, m, None)
}

fn gather_for(names: &[String], m: Result<Option<Medium>, String>, root_gib: Option<u64>) -> Vec<DiskInfo> {
    let mounted = plan::mounted_disks(names);
    names
        .iter()
        .map(|n| {
            let f = Facts {
                boot: matches!(&m, Ok(Some(m)) if &m.disk == n),
                mounted: mounted.contains(n),
                size: plan::disk_size(n),
                bus: plan::bus_of(n),
                ro: plan::sys_u64(n, "ro").unwrap_or(0) != 0,
                block: plan::sys_u64(n, "queue/logical_block_size").filter(|b| *b != 0).unwrap_or(512),
            };
            let reason = match &m {
                Err(e) => e.clone(),
                Ok(None) => "not a Raspberry Pi".into(),
                Ok(Some(m)) => refusal(&f, m.fs_bytes, root_gib),
            };
            DiskInfo {
                name: n.clone(),
                dev: disks::node(n),
                size: f.size,
                bus: plan::bus_of(n),
                model: plan::model_of(n),
                removable: plan::sys_u64(n, "removable").unwrap_or(0) != 0 || plan::on_usb(n),
                ro: f.ro,
                boot: f.boot,
                mounted: f.mounted,
                parts: disks::scan_disk(n),
                eligible: reason.is_empty(),
                reason,
                gaps: Vec::new(),
                dualboot: false,
                dualboot_reason: "not offered on a Raspberry Pi".into(),
                reinstall: false,
                shrink: None,
                finish: "",
                board: BOARD,
            }
        })
        .collect()
}

// ── Installation ────────────────────────────────────────────────────────────

/// Let the kernel read the partition table again.
fn reread(f: &File) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while unsafe { libc::ioctl(f.as_raw_fd(), 0x125F as _, 0) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EBUSY) || std::time::Instant::now() > until {
                return Err(e);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let _ = f;
    Ok(())
}

/// The kernel's idea of a partition must be the new one: a node left from the old table points somewhere else.
fn check_extent(node: &str, want: (u64, u64)) -> Result<(), String> {
    let n = node.trim_start_matches("/dev/");
    match (plan::sys_u64(n, "start"), plan::sys_u64(n, "size")) {
        (Some(a), Some(l)) if (a, l) != want => Err(format!("{node} still has the extent of the old partition table ({a}+{l}, not {}+{})", want.0, want.1)),
        _ => Ok(()),
    }
}

fn read_cmdline(src: &Dev) -> std::io::Result<String> {
    let fs = fatfs::FileSystem::new(src.handle(), fatfs::FsOptions::new())?;
    let mut s = String::new();
    fs.root_dir().open_file("cmdline.txt")?.read_to_string(&mut s)?;
    Ok(s)
}

pub fn install(o: &Opts, m: &Medium) -> Result<(), String> {
    if o.dualboot || o.reinstall || o.use_free || o.after_shrink {
        return Err("on a Raspberry Pi only a whole disk can be taken (--mode dualboot and its options are for a PC)".into());
    }
    let out = Out { json: o.json };
    if !o.dry_run && !euid_is_root() {
        return Err("must run as root".into());
    }
    let target = o.target.clone().ok_or("--target /dev/X is required")?;
    let tname = target.strip_prefix("/dev/").unwrap_or(&target).to_string();
    let target = disks::node(&tname);
    let names = disks::whole_disks();
    if !names.contains(&tname) {
        return Err(format!("{} is not a whole disk", target));
    }
    if tname == m.disk {
        return Err(format!("refusing {}: boot disk", target));
    }
    let info = gather_for(&names, Ok(Some(m.clone())), o.root_gib).into_iter().find(|d| d.name == tname).ok_or("target disk vanished")?;
    if !info.eligible {
        return Err(format!("refusing {}: {}", target, info.reason));
    }
    let l = Layout::compute(info.size, m.fs_bytes, o.root_gib)?;
    let sdisk = disks::node(&m.disk);
    let sb = copy::read_sb(&sdisk, m.root.start).map_err(|e| format!("boot root superblock: {}", e))?;
    let used: Vec<u32> = names.iter().filter_map(|n| disk_sig(n)).collect();
    let sig = new_sig(&used)?;
    let root_pu = format!("{:08x}-02", sig);
    out.event(
        &format!(
            "{{\"ev\":\"plan\",\"target\":\"{}\",\"bus\":\"{}\",\"size\":{},\"root_partuuid\":\"{}\",\"esp_start\":{},\"esp_sectors\":{},\"root_start\":{},\"root_sectors\":{},\"home_start\":{},\"home_sectors\":{},\"log_start\":{},\"log_sectors\":{},\"f2fs_bytes\":{},\"nvme_rw\":false,\"board\":\"{}\"}}",
            esc(&target), info.bus, info.size, root_pu, l.boot.0, l.boot.1, l.root.0, l.root.1, l.home.0, l.home.1, l.log.0, l.log.1, sb.bytes(), BOARD
        ),
        &format!(
            "plan: {} ({} MiB, {}), Raspberry Pi 5\n  p1 boot {} MiB @ sector {}\n  p2 root {} MiB @ sector {} (f2fs volume {} MiB)\n  p3 log  {} MiB @ sector {}\n  p4 home {} MiB @ sector {}\n  root PARTUUID {}",
            target, info.size >> 20, info.bus, l.boot.1 / 2048, l.boot.0, l.root.1 / 2048, l.root.0, sb.bytes() >> 20,
            l.log.1 / 2048, l.log.0, l.home.1 / 2048, l.home.0, root_pu
        ),
    );
    if l.capped {
        out.info("Only the first 2 TiB of this disk are used: the partition table a Raspberry Pi starts from cannot name more");
    }
    install::emit_setup(o, &out);
    let src = open_part(&m.boot, false).map_err(|e| format!("boot partition: {}", e))?;
    let old = read_cmdline(&src).map_err(|e| format!("cmdline.txt of the boot medium: {}", e))?;
    let need = esp::tree_bytes(&src).map_err(|e| format!("boot partition: {}", e))?;
    if need > BOOT_BYTES - BOOT_SPARE {
        return Err(format!("the boot files ({} MiB) do not fit the new boot partition", need >> 20));
    }
    {
        let mut f = File::open(&target).map_err(|e| format!("{}: {}", target, e))?;
        out.info(&format!("{} will be erased; on it now: {}", target, contents::describe(&mut f, SECTOR, info.size)));
    }
    if o.dry_run {
        let new = rewrite_cmdline(&old, &root_pu);
        out.event(&format!("{{\"ev\":\"conf\",\"old\":\"{}\",\"new\":\"{}\"}}", esc(&old), esc(&new)), &format!("cmdline.txt after rewrite:\n{}", new));
        out.event("{\"ev\":\"done\",\"dry_run\":true}", "dry run: nothing written");
        return Ok(());
    }
    if !o.yes {
        return Err("refusing to write without --yes".into());
    }
    install::need_account(o)?;

    if info.bus == "mmc" {
        install::enable_card_write(&target)?;
    }
    let io = |e: std::io::Error| e.to_string();
    let mut disk = OpenOptions::new().read(true).write(true).open(&target).map_err(|e| format!("{}: {}", target, e))?;
    // A kernel that cannot take a new table here would mount the new root at the old place: found out before writing.
    reread(&disk).map_err(|e| format!("the kernel does not read the partition table of {} again ({}); nothing was written", target, e))?;

    // 1. Partition table. No old file system stays at the place of the boot partition, no old GPT at either end.
    out.step("gpt", 0);
    let zeros = vec![0u8; MIB as usize];
    for at in [0, (info.size - MIB) & !4095, l.boot.0 * SECTOR] {
        let n = zeros.len().min((info.size - at) as usize);
        disk.seek(SeekFrom::Start(at)).map_err(io)?;
        disk.write_all(&zeros[..n]).map_err(io)?;
    }
    disk.sync_all().map_err(io)?;
    disk.seek(SeekFrom::Start(0)).map_err(io)?;
    disk.write_all(&l.mbr(sig)).map_err(io)?;
    disk.sync_all().map_err(io)?;
    copy::flush_dev(&disk);
    reread(&disk).map_err(|e| format!("partition table of {}: {}", target, e))?;
    out.step("gpt", 100);

    // 2. log partition: zero the slot header pages
    out.step("log", 0);
    let slot = (LOG_BYTES / 4).min(16 << 20) & !4095;
    for s in 0..4u64 {
        disk.seek(SeekFrom::Start(l.log.0 * SECTOR + s * slot)).map_err(io)?;
        disk.write_all(&zeros[..4096]).map_err(io)?;
    }
    disk.sync_all().map_err(io)?;
    out.step("log", 100);

    // 3. home
    out.step("home", 0);
    let huuid = mkhome::random_uuid().map_err(io)?;
    mkhome::write_home_at_for(&mut disk, l.home.0 * SECTOR, l.home.1 * SECTOR, &huuid, mkhome::now(), &install::home_user(o)).map_err(|e| format!("home: {}", e))?;
    disk.sync_all().map_err(io)?;
    out.step("home", 100);

    // 4. root
    out.step("root", 0);
    let root_at = l.root.0 * SECTOR;
    let mut guard = copy::RoGuard::new().map_err(|e| format!("remount / read-only: {}", e))?;
    let cr = copy::copy_root(&sdisk, m.root.start, &target, root_at, &sb, o.zero_fill, |p| out.step("root", p));
    let rw = guard.release();
    let cr = cr.map_err(|e| format!("root copy: {}", e))?;
    rw.map_err(|e| format!("remount / read-write: {}", e))?;
    out.info(&format!("root: wrote {} MiB, skipped {} MiB of zeros", cr.written >> 20, cr.skipped >> 20));

    // 5. verify
    if !o.no_verify {
        out.step("verify", 0);
        copy::verify_root(&target, root_at, sb.bytes(), &cr.sha256, |p| out.step("verify", p)).map_err(|e| e.to_string())?;
        out.step("verify", 100);
    }
    disk.sync_all().map_err(io)?;
    copy::flush_dev(&disk);

    // 6. identity, account, time zone, keyboard
    let node = crate::setup::ensure_part_node(&target, 2, root_at, l.root.1 * SECTOR)?;
    check_extent(&node, l.root)?;
    crate::setup::apply(&node, o.setup.as_ref(), &out)?;
    disk.sync_all().map_err(io)?;
    copy::flush_dev(&disk);

    // 7. The boot partition, last: an interrupted installation does not start.
    out.step("esp", 0);
    let dst = Dev::open_window(&target, l.boot.0 * SECTOR, l.boot.1 * SECTOR, true).map_err(io)?;
    let r = esp::copy_tree(&src, &dst, *b"RPI5BOOT   ", &[], |p| p.eq_ignore_ascii_case("cmdline.txt"), |t| rewrite_cmdline(t, &root_pu), |p| out.step("esp", p))
        .map_err(|e| format!("boot partition: {}", e))?;
    out.info(&format!("boot partition: {} files, {} bytes, rewrote {}", r.files, r.bytes, r.confs.join(",")));
    disk.sync_all().map_err(io)?;
    copy::flush_dev(&disk);
    out.info("Shut down and remove the USB stick before the next start. A card in the SD slot starts before a USB disk; the boot order of the board was not changed");
    out.event(
        &format!(
            "{{\"ev\":\"done\",\"target\":\"{}\",\"root_partuuid\":\"{}\",\"disk_guid\":\"{:08x}\",\"root_sha256\":\"{}\"{},\"board\":\"{}\"}}",
            esc(&target), root_pu, sig, copy::hex(&cr.sha256), if o.setup.is_some() { ",\"personalized\":true" } else { "" }, BOARD
        ),
        &format!("done: root PARTUUID {} (root sha256 {})", root_pu, copy::hex(&cr.sha256)),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: u64 = 6 * GIB;

    fn whole(l: &Layout, disk: u64) {
        let p = [l.boot, l.root, l.home, l.log];
        assert_eq!(p[0].0, 2048);
        for w in p.windows(2) {
            assert_eq!(w[0].0 + w[0].1, w[1].0, "{l:?}");
        }
        assert!(p.iter().all(|x| x.0 % 2048 == 0 && x.1 % 2048 == 0));
        assert!((l.log.0 + l.log.1) * SECTOR + MIB <= disk && l.log.0 + l.log.1 <= MBR_MAX);
        assert!(l.home.1 * SECTOR >= MIN_HOME_BYTES);
    }

    #[test]
    fn layouts() {
        let l = Layout::compute(15_500_000_000, FS, None).unwrap();
        whole(&l, 15_500_000_000);
        assert_eq!(l.root.1 * SECTOR, FS + GIB); // a 16 GB card
        let l = Layout::compute(31_900_000_000, FS, None).unwrap();
        whole(&l, 31_900_000_000);
        assert_eq!(l.root.1 * SECTOR, MIN_ROOT_BYTES);
        let l = Layout::compute(4_000_000_000_000, FS, None).unwrap();
        whole(&l, 4_000_000_000_000);
        assert!(l.capped);
        assert_eq!(Layout::compute(31_900_000_000, FS, Some(20)).unwrap().root.1 * SECTOR, 20 * GIB);
        for (d, g) in [(8_000_000_000, None), (31_900_000_000, Some(5)), (31_900_000_000, Some(29)), (31_900_000_000, Some(u64::MAX)), (0, None), (MIB, None)] {
            assert!(Layout::compute(d, FS, g).is_err(), "{d} {g:?}");
        }
        // The size the message asks for is enough.
        let e = Layout::compute(8_000_000_000, FS, None).unwrap_err();
        let mib: u64 = e.split_whitespace().find_map(|w| w.parse().ok()).unwrap();
        whole(&Layout::compute(mib * MIB, FS, None).unwrap(), mib * MIB);
    }

    #[test]
    fn partition_table() {
        let l = Layout::compute(31_900_000_000, FS, None).unwrap();
        let m = l.mbr(0x1234_abcd);
        assert_eq!(m[440..444], [0xcd, 0xab, 0x34, 0x12]);
        assert_eq!(m[446], 0x80);
        assert!([462, 478, 494].iter().all(|&o| m[o] == 0));
        let e = contents::mbr_entries(&m);
        let want = [(0x0c, l.boot), (0x83, l.root), (0xda, l.log), (0x83, l.home)];
        for (i, (t, p)) in want.iter().enumerate() {
            assert_eq!(e[i], (i + 1, *t, p.0 as u32, p.1 as u32));
        }
        assert_eq!(m[510..], [0x55, 0xaa]);
    }

    #[test]
    fn signatures() {
        let a = new_sig(&[]).unwrap();
        assert!(a != 0 && new_sig(&[a]).unwrap() != a);
    }

    #[test]
    fn command_line() {
        let live = "# comment root=no\nroot=PARTUUID=11111111-02 console=tty1 sdhci.trust=11111111-02 leandros.live=1\n";
        assert_eq!(rewrite_cmdline(live, "22222222-02"), "root=PARTUUID=22222222-02 console=tty1\n");
        assert_eq!(rewrite_cmdline("root=LABEL=leandros-root", "2-02"), "root=PARTUUID=2-02\n");
        assert_eq!(rewrite_cmdline("a=1\r\nb=2\r\n", "2-02"), "root=PARTUUID=2-02 a=1 b=2\n");
    }

    #[test]
    fn which_disks() {
        let ok = Facts { boot: false, mounted: false, size: 32 * GIB, bus: "sd", ro: false, block: 512 };
        assert_eq!(refusal(&ok, FS, None), "");
        assert_eq!(refusal(&Facts { bus: "mmc", ro: true, ..ok }, FS, None), ""); // unlocked later
        assert_eq!(refusal(&Facts { boot: true, ..ok }, FS, None), "boot disk");
        assert_eq!(refusal(&Facts { mounted: true, ..ok }, FS, None), "has mounted partitions");
        assert_eq!(refusal(&Facts { ro: true, ..ok }, FS, None), "read-only");
        assert_eq!(refusal(&Facts { size: 0, ..ok }, FS, None), "unknown size");
        assert!(refusal(&Facts { size: 8 * GIB, ..ok }, FS, None).starts_with("too small"));
        assert!(refusal(&Facts { bus: "nvme", ..ok }, FS, None).contains("NVMe"));
        assert!(refusal(&Facts { block: 4096, ..ok }, FS, None).contains("4096"));
    }

    #[test]
    fn running_system() {
        let live = "/dev/sda2 /run/live/ro f2fs ro 0 0\noverlay / overlay rw 0 0\n";
        assert_eq!(mount_source(live).as_deref(), Some("/dev/sda2"));
        assert_eq!(mount_source("/dev/mmcblk0p2 / f2fs rw 0 0\n/dev/sdb4 /home f2fs rw 0 0").as_deref(), Some("/dev/mmcblk0p2"));
        assert_eq!(mount_source("overlay / overlay rw 0 0"), None);
        let c = |disk: &str, uuid: &str| Cand { disk: disk.into(), pno: 2, dev: disks::part_dev(disk, 2), uuid: uuid.into(), label: "leandros-root".into() };
        let all = [c("mmcblk0", "0000000a-02"), c("sda", "0000000b-02"), c("sdb", "0000000b-02")];
        let on = |src, spec| roots(src, spec, &all).map(|v| v.iter().map(|c| c.disk.clone()).collect::<Vec<_>>());
        assert_eq!(on(Some("/dev/sdb2"), Some("PARTUUID=0000000B-02")).unwrap(), ["sdb"]);
        assert_eq!(on(Some("/dev/sda2"), Some("LABEL=leandros-root")).unwrap(), ["sda"]);
        assert!(on(Some("/dev/sda2"), Some("PARTUUID=0000000a-02")).is_err());
        assert_eq!(on(Some("/dev/root"), Some("PARTUUID=0000000b-02")).unwrap(), ["sda", "sdb"]); // a copied stick: refused by medium()
        assert_eq!(on(None, Some("PARTUUID=0000000a-02")).unwrap(), ["mmcblk0"]);
        assert!(on(None, None).unwrap().is_empty());
    }

    #[test]
    fn boot_files() {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(has_pi_files(&v(&["CONFIG.TXT", "cmdline.txt", "bcm2712-rpi-5-b.dtb", "kernel.img"])));
        assert!(!has_pi_files(&v(&["config.txt", "cmdline.txt", "bcm2711-rpi-4-b.dtb"])));
        assert!(!has_pi_files(&v(&["EFI", "limine.conf"])));
        assert!(is_fat(&Kind::Other("mbr-0c".into())) && !is_fat(&Kind::Linux));
        let mut h = vec![0u8; 4096];
        assert_eq!(f2fs_label(&h), "");
        h[1024..1028].copy_from_slice(&[0x10, 0x20, 0xf5, 0xf2]);
        for (i, c) in "leandros-root".encode_utf16().enumerate() {
            h[1148 + 2 * i..1150 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        assert_eq!(f2fs_label(&h), "leandros-root");
    }
}
