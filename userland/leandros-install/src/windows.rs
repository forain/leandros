//! What Windows left on the target disk, looked at before a dual-boot install
//! writes anything (gate W1). Read only; the NTFS part is `ntfs.rs`.
//!
//! A Windows that is hibernated (its default "shut down", Fast Startup, is a
//! hibernation too) keeps the partition table and its file systems in the saved
//! image and writes from that state when it resumes. BitLocker asks for its
//! recovery key once Secure Boot is turned off, which our unsigned boot loader
//! needs. Both are the person's to solve in Windows; nothing is worked around.

use crate::gpt::{self, Gpt};
use crate::ntfs::{self, Hibernation, Kind};
use std::io::{Read, Seek, SeekFrom};

pub const BASIC_DATA_TYPE: [u8; 16] = gpt::guid_le(0xEBD0A0A2, 0xB9E5, 0x4433, [0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7]);
const LDM_META_TYPE: [u8; 16] = gpt::guid_le(0x5808C8AA, 0x7E8F, 0x42E0, [0x85, 0xD2, 0xE1, 0xE9, 0x04, 0x34, 0xCF, 0xB3]);
const LDM_DATA_TYPE: [u8; 16] = gpt::guid_le(0xAF9B60A0, 0x1431, 0x4F62, [0xBC, 0x68, 0x33, 0x11, 0x71, 0x4A, 0x69, 0xAD]);
const SPACES_TYPE: [u8; 16] = gpt::guid_le(0xE75CAF8F, 0xF680, 0x4CEE, [0xAF, 0xA3, 0xB0, 0x01, 0xE5, 0x6E, 0xFC, 0x2D]);

/// Windows' own boot manager on the ESP; its presence marks a Windows ESP.
pub const BOOTMGR: &str = "EFI/Microsoft/Boot/bootmgfw.efi";

/// Result of looking at every Windows partition of a disk.
#[derive(Default, Debug, Clone)]
pub struct Check {
    /// NTFS volumes that are clean and not hibernated.
    pub clean: usize,
    /// Those of them that have an installed Windows, for the person to recognise.
    pub systems: Vec<String>,
    /// Reasons not to install, one sentence each.
    pub problems: Vec<String>,
}

fn size_text(b: u64) -> String { if b >= 1 << 30 { format!("{} GiB", b >> 30) } else { format!("{} MiB", b >> 20) } }

/// First byte and length of a partition that lies on its disk. The table may be anybody's.
fn bounds(g: &Gpt, e: &gpt::Entry) -> Option<(u64, u64)> {
    if e.first > e.last || e.last >= g.total { return None; }
    Some((e.first.checked_mul(g.ss)?, (e.last - e.first + 1).checked_mul(g.ss)?))
}

pub fn check<F: Read + Seek>(disk: &mut F, g: &Gpt) -> Check {
    let mut c = Check::default();
    for (i, e) in g.used() {
        let p = format!("p{}", i + 1);
        if e.ptype == LDM_META_TYPE || e.ptype == LDM_DATA_TYPE {
            c.problems.push(format!("{p} belongs to a Windows dynamic disk (not supported)"));
        } else if e.ptype == SPACES_TYPE {
            c.problems.push(format!("{p} belongs to Windows Storage Spaces (not supported)"));
        } else if e.ptype == BASIC_DATA_TYPE {
            let Some((base, len)) = bounds(g, &e) else {
                c.problems.push(format!("{p} reaches outside the disk (damaged partition table)"));
                continue;
            };
            let (label, r) = volume(disk, base, len);
            let p = if label.is_empty() { format!("{p} ({})", size_text(len)) } else { format!("{p} \"{label}\" ({})", size_text(len)) };
            match r {
                Ok(Some(windows)) => {
                    c.clean += 1;
                    if windows { c.systems.push(p) }
                }
                Ok(None) => {}
                Err(m) => c.problems.push(format!("{p}: {m}")),
            }
        }
    }
    c
}

/// What gate W1 says.
#[derive(Debug, PartialEq)]
pub enum Verdict { NotApplicable(String), Pass(String), Refuse(String) }

/// `target`: the disk to install on, by name. `esp`: does an ESP of it hold Windows' boot manager? That Windows may live on
/// another disk, so then `others` counts too: every other disk by name, or why it could not be looked at.
pub fn verdict(target: (&str, &Check), esp: Result<bool, String>, others: &[(String, Result<Check, String>)]) -> Verdict {
    let on = |disk: &str, l: &[String]| l.iter().map(|v| format!("{disk} {v}")).collect::<Vec<_>>();
    let mut problems = on(target.0, &target.1.problems);
    let mut systems = on(target.0, &target.1.systems);
    let mut clean = target.1.clean;
    let boots = match esp {
        Ok(b) => b,
        Err(e) => { problems.push(format!("cannot tell whether Windows starts from this disk ({e})")); false }
    };
    if boots {
        for (name, r) in others {
            match r {
                Ok(c) => {
                    clean += c.clean;
                    systems.extend(on(name, &c.systems));
                    problems.extend(on(name, &c.problems));
                }
                Err(e) => problems.push(format!("{name} cannot be checked for Windows ({e})")),
            }
        }
        if systems.is_empty() && problems.is_empty() {
            problems.push("the ESP holds Windows' boot manager, but no disk has a volume with Windows on it, so it is unknown whether that Windows is \
                           hibernated; connect its disk, or remove EFI/Microsoft from the ESP if that Windows is gone".into());
        }
    }
    if !problems.is_empty() {
        Verdict::Refuse(problems.join("; "))
    } else if !systems.is_empty() {
        let which = if boots { "; if the Windows you use is another one, connect its disk and check again" } else { "" };
        Verdict::Pass(format!("the Windows on {} is shut down and not encrypted ({clean} clean NTFS volume(s) in all){which}", systems.join(" and on ")))
    } else if clean > 0 {
        Verdict::Pass(format!("{clean} NTFS volume(s), clean, not hibernated, not encrypted, none with an installed Windows"))
    } else {
        Verdict::NotApplicable("no Windows volume on this disk".into())
    }
}

/// Another disk, for [`lost_by_erasing`].
pub struct OtherDisk {
    pub name: String,
    /// It has an ESP with Windows' boot manager of its own.
    pub starts_itself: bool,
    pub check: Result<Check, String>,
}

/// What to say before a whole disk is erased.
#[derive(Debug, PartialEq)]
pub enum Erase { Fine(String), Ask(String) }

/// The disk to erase has no GPT that counts: `sector0` is its first sector, `gpt` why the GPT cannot be read, None when there is
/// a valid one. A Windows that starts the old way (BIOS) keeps its boot partition on a disk with an MBR and may itself be on
/// another disk, so only a disk without a partition table is fine; `whole`: what fills such a disk. None: a proper GPT disk.
pub fn erase_by_sector0(sector0: Result<&[u8], String>, gpt: Option<&str>, whole: Option<&str>) -> Option<Erase> {
    let what = match sector0 {
        Ok(s) if s.get(510..512) != Some(&[0x55, 0xAA]) => match (gpt, whole) {
            (None, _) => "it has a GPT, but not the first sector that belongs to one".to_string(),
            (_, Some(k)) if k.starts_with("NTFS") || k.starts_with("BitLocker") => format!("it has no partition table, but {k} on the whole disk"),
            (_, Some(k)) => return Some(Erase::Fine(format!("no Windows starts from this disk: it has no partition table, but {k} on the whole disk"))),
            (_, None) => return Some(Erase::Fine("no Windows starts from this disk: it has no partition table".into())),
        },
        Ok(s) => {
            let types: Vec<u8> = crate::contents::mbr_entries(s).iter().map(|e| e.1).collect();
            match gpt {
                None if types == [0xEE] => return None,
                Some(why) if types.contains(&0xEE) => format!("its partition table is damaged: {why}"),
                _ => "its first sector has an MBR that is not just the guard of a GPT, and may start a Windows through the BIOS".into(),
            }
        }
        Err(e) => format!("it cannot be read: {e}"),
    };
    Some(Erase::Ask(format!("cannot tell whether a Windows on another disk starts from this one ({what}); that Windows would not start any more")))
}

/// Which Windows on another disk will not start any more when the disk `target` is erased, because the ESP that starts it is
/// there? `esp` as for [`verdict`]. A Windows on the erased disk itself goes with it, which the person knows.
pub fn lost_by_erasing(target: &Check, esp: Result<bool, String>, others: &[OtherDisk]) -> Erase {
    let none = "no Windows on another disk starts from this one";
    if esp == Ok(false) { return Erase::Fine(none.into()); }
    let mut on = Vec::new();
    for o in others.iter().filter(|o| !o.starts_itself) {
        match &o.check {
            Ok(c) if !c.systems.is_empty() => on.push(format!("{} {}", o.name, c.systems.join(", "))),
            // Encrypted, hibernated or damaged: it may well be a Windows.
            Ok(c) if !c.problems.is_empty() => on.push(format!("{} (not certain: {})", o.name, c.problems.join(", "))),
            Ok(_) => {}
            Err(e) => on.push(format!("{} (not certain: it cannot be read, {e})", o.name)),
        }
    }
    let after = "will not start any more once this disk is erased; its files stay, but its start has to be repaired with a Windows setup medium";
    if !on.is_empty() {
        let may = if esp.is_ok() { "holds Windows' boot manager" } else { "cannot be read and may hold Windows' boot manager" };
        return Erase::Ask(format!("the EFI partition of this disk {may}: a Windows on {} {after}", on.join(" and on ")));
    }
    let known = !target.systems.is_empty() || !target.problems.is_empty()
        || others.iter().any(|o| o.check.as_ref().is_ok_and(|c| !c.systems.is_empty()));
    match esp {
        Err(e) => Erase::Fine(format!("not certain: {e}; but no Windows was found on another connected disk")),
        Ok(_) if known => Erase::Fine(none.into()),
        Ok(_) => Erase::Ask(format!("the EFI partition of this disk holds Windows' boot manager, but no connected disk has its Windows: a Windows on a disk that is not connected {after}")),
    }
}

/// [`check`] for a disk that may have no GPT: a Windows started by UEFI is never on one of those.
pub fn check_other<F: Read + Seek>(disk: &mut F, ss: u64, size: u64) -> Result<Check, String> {
    let mut s0 = vec![0u8; ss.max(512) as usize];
    disk.seek(SeekFrom::Start(0)).and_then(|_| disk.read_exact(&mut s0)).map_err(|e| e.to_string())?;
    match Gpt::read(disk, ss, size / ss) {
        Ok(g) => Ok(check(disk, &g)),
        // A protective entry: there should be a GPT.
        Err(e) if s0[510..512] == [0x55, 0xAA] && (0..4).any(|i| s0[446 + 16 * i + 4] == 0xEE) => Err(format!("damaged GPT: {e}")),
        Err(_) => Ok(Check::default()),
    }
}

/// The volume's name and: Ok(Some): NTFS, clean, Windows is shut down; true when a Windows is installed on it. Ok(None): some
/// other file system.
fn volume<F: Read + Seek>(disk: &mut F, base: u64, len: u64) -> (String, Result<Option<bool>, String>) {
    let mut bs = [0u8; 512];
    let no = |r| (String::new(), r);
    if let Err(e) = disk.seek(SeekFrom::Start(base)).and_then(|_| disk.read_exact(&mut bs)) { return no(Err(format!("cannot be read: {e}"))); }
    match ntfs::kind(&bs) {
        Kind::Other => return no(Ok(None)),
        Kind::BitLocker => return no(Err("encrypted with BitLocker; note the recovery key and turn BitLocker off in Windows first".into())),
        Kind::Ntfs => {}
    }
    let s = match ntfs::state(disk, base, len) { Ok(s) => s, Err(e) => return no(Err(format!("cannot check this Windows volume ({e})"))) };
    let r = match s.hibernation {
        Hibernation::Yes => Err("Windows is hibernated (Fast Startup counts too); in Windows run \"shutdown /s /t 0\" and start again".into()),
        Hibernation::OtherVolume => Err("in use by a hibernated Windows on another volume; shut that Windows down with \"shutdown /s /t 0\"".into()),
        Hibernation::No if s.dirty => Err("this Windows volume needs a check; run \"chkdsk /f\" on it in Windows".into()),
        Hibernation::No => Ok(Some(s.windows)),
    };
    (s.label, r)
}

/// Windows makes its own volumes smaller; nothing here does. `boot`: the first sector of a partition somebody wants to change.
pub fn refuse_to_change(part: &str, boot: &[u8]) -> Result<(), String> {
    match ntfs::kind(boot) {
        Kind::Other => Ok(()),
        Kind::Ntfs | Kind::BitLocker => Err(format!(
            "{part} is a Windows volume, LeandrOS never changes one: in Windows open Disk Management, right-click the volume, choose \"Shrink Volume\", \
             leave the new space unallocated, shut down with \"shutdown /s /t 0\" and install with --use-free"
        )),
    }
}

/// What a Windows keeps free when it makes room: it needs space for its updates.
const WINDOWS_KEEPS: u64 = 20 << 30;

/// How to get `need` bytes of unallocated space on this disk in Windows, when a volume that is shut down cleanly has them.
/// Windows shrinks its own volume best: it moves files out of the way and knows which it cannot move.
pub fn shrink_advice<F: Read + Seek>(disk: &mut F, g: &Gpt, need: u64) -> Option<String> {
    let mut best: Option<(u64, usize, String, u64)> = None;
    for (i, e) in g.used().into_iter().filter(|(_, e)| e.ptype == BASIC_DATA_TYPE) {
        let Some((base, len)) = bounds(g, &e) else { continue };
        let (label, Ok(Some(_))) = volume(disk, base, len) else { continue };
        let Ok(free) = ntfs::free(disk, base, len) else { continue };
        if best.as_ref().is_none_or(|b| free > b.0) {
            best = Some((free, i + 1, label, len));
        }
    }
    let (free, n, label, len) = best?;
    let name = if label.is_empty() { format!("p{n}") } else { format!("p{n} \"{label}\"") };
    let name = format!("{name} ({}, {} free)", size_text(len), size_text(free));
    if free < need.saturating_add(WINDOWS_KEEPS) {
        return Some(format!("The Windows volume {name} has too little free space to make room; free up space in Windows first"));
    }
    // Disk Management counts in units of 1 MiB; two more for the alignment at both ends.
    let mib = need.div_ceil(1 << 20) + 2;
    Some(format!(
        "Windows can make room: in Windows open Disk Management, right-click the volume {name}, choose \"Shrink Volume\", enter at least {mib} MB, \
         leave the new space unallocated, then shut down with \"shutdown /s /t 0\""
    ))
}

/// How the person gives LeandrOS a place in the firmware's boot menu. The
/// installer does not write firmware variables; Windows stays the default.
pub fn boot_help(efi_name: &str) -> String {
    format!(
        "Windows still starts by default. To add LeandrOS to the firmware's boot menu, start Windows, open a command prompt as \
         administrator and run: bcdedit /copy {{bootmgr}} /d LeandrOS   then, with the identifier it prints: \
         bcdedit /set {{identifier}} path \\EFI\\leandros\\{efi_name}   and   bcdedit /set {{fwbootmgr}} displayorder {{identifier}} /addlast   \
         (bcdedit /delete {{identifier}} removes it). \
         Secure Boot must be off in the firmware setup, LeandrOS is not signed for it."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ntfs::testimg::{build, header, Spec, LEN};

    /// A disk whose partitions hold the given (type, content).
    fn disk(parts: &[([u8; 16], Vec<u8>)]) -> (std::io::Cursor<Vec<u8>>, Gpt) {
        let n = LEN / 512;
        let total = 4096 + n * (parts.len() as u64 + 1);
        let specs: Vec<gpt::PartSpec> = parts
            .iter()
            .enumerate()
            .map(|(i, (t, _))| gpt::PartSpec { ptype: *t, guid: [i as u8 + 1; 16], first: 2048 + i as u64 * n, last: 2047 + (i as u64 + 1) * n, name: "x", attrs: 0 })
            .collect();
        let t = gpt::build(total, &[9; 16], &specs);
        let mut d = vec![0u8; (total * 512) as usize];
        d[..512].copy_from_slice(&t.mbr);
        d[512..1024].copy_from_slice(&t.primary_hdr);
        d[1024..1024 + t.entries.len()].copy_from_slice(&t.entries);
        let end = d.len() - 512;
        d[end..].copy_from_slice(&t.backup_hdr);
        let e = end - t.entries.len();
        d[e..end].copy_from_slice(&t.entries);
        for (s, (_, c)) in specs.iter().zip(parts) {
            let at = s.first as usize * 512;
            d[at..at + c.len()].copy_from_slice(c);
        }
        let mut c = std::io::Cursor::new(d);
        let g = Gpt::read(&mut c, 512, total).unwrap();
        (c, g)
    }
    fn run(parts: &[([u8; 16], Vec<u8>)]) -> Check {
        let (mut d, g) = disk(parts);
        check(&mut d, &g)
    }

    #[test]
    fn a_shut_down_windows_passes() {
        let c = run(&[(gpt::ESP_TYPE, vec![]), (BASIC_DATA_TYPE, build(&Spec { hiber: header(b"wake"), ..Default::default() })), (BASIC_DATA_TYPE, vec![0; 512])]);
        assert_eq!((c.clean, c.problems.len()), (1, 0), "{c:?}");
        assert_eq!(c.systems, ["p2 \"Disk C\" (1 MiB)"]);
        let c = run(&[(BASIC_DATA_TYPE, build(&Spec { data: true, ..Default::default() }))]);
        assert_eq!((c.clean, c.systems.len(), c.problems.len()), (1, 0, 0), "{c:?}");
    }

    #[test]
    fn every_reason_to_refuse() {
        let mut fve = vec![0u8; 512];
        fve[3..11].copy_from_slice(b"-FVE-FS-");
        let mut broken = build(&Spec::default());
        broken[40 * 4096] = b'X';
        let c = run(&[
            (BASIC_DATA_TYPE, build(&Spec { hiber: header(b"hibr"), ..Default::default() })),
            (BASIC_DATA_TYPE, build(&Spec { vol_flags: 1, ..Default::default() })),
            (BASIC_DATA_TYPE, build(&Spec { hiber: Some(vec![0; 64]), ..Default::default() })),
            (BASIC_DATA_TYPE, fve),
            (BASIC_DATA_TYPE, broken),
            (LDM_META_TYPE, vec![]),
            (LDM_DATA_TYPE, vec![]),
            (SPACES_TYPE, vec![]),
        ]);
        assert_eq!(c.clean, 0);
        for (i, want) in ["hibernated", "chkdsk", "another volume", "BitLocker", "cannot check", "dynamic", "dynamic", "Storage Spaces"].iter().enumerate() {
            assert!(i >= 3 || c.problems[i].contains("\"Disk C\" (1 MiB)"), "{i}: {}", c.problems[i]);
            assert!(c.problems[i].starts_with(&format!("p{}", i + 1)) && c.problems[i].contains(want), "{i}: {}", c.problems[i]);
        }
    }

    #[test]
    fn a_partition_beyond_the_disk_is_refused() {
        let (mut d, _) = disk(&[(BASIC_DATA_TYPE, build(&Spec::default()))]);
        // The same table read as of a smaller disk, with its own backup gone.
        let total = d.get_ref().len() as u64 / 512;
        let g = Gpt::read(&mut d, 512, total).unwrap();
        let mut short = g.clone();
        short.total = 2048;
        let c = check(&mut d, &short);
        assert_eq!((c.clean, c.problems.len()), (0, 1), "{c:?}");
        assert!(c.problems[0].contains("outside the disk"), "{c:?}");
    }

    #[test]
    fn windows_on_another_disk_counts() {
        let c = |clean, p: &[&str]| Check { clean, systems: (0..clean).map(|i| format!("p{}", i + 3)).collect(), problems: p.iter().map(|s| s.to_string()).collect() };
        let other = |r| [("sdb".to_string(), r)];
        let refuses = |v: Verdict, want: &str| matches!(&v, Verdict::Refuse(m) if m.contains(want)) || panic!("{v:?}");
        // Only an ESP that starts Windows makes the other disks count.
        assert!(matches!(verdict(("sda", &c(0, &[])), Ok(false), &other(Ok(c(0, &["p2: hibernated"])))), Verdict::NotApplicable(_)));
        assert!(refuses(verdict(("sda", &c(0, &[])), Ok(true), &other(Ok(c(0, &["p2: hibernated"])))), "sdb p2: hibernated"));
        assert!(refuses(verdict(("sda", &c(1, &[])), Ok(true), &other(Ok(c(1, &["p2: hibernated"])))), "sdb p2: hibernated"));
        assert!(matches!(verdict(("sda", &c(0, &[])), Ok(true), &other(Ok(c(1, &[])))), Verdict::Pass(_)));
        // A volume without Windows says nothing about the Windows that starts from here.
        let data = Check { clean: 2, ..Default::default() };
        assert!(refuses(verdict(("sda", &data), Ok(true), &other(Ok(c(0, &[])))), "unknown whether"));
        assert!(matches!(verdict(("sda", &data), Ok(true), &other(Ok(c(1, &[])))), Verdict::Pass(_)));
        assert!(matches!(verdict(("sda", &data), Ok(false), &[]), Verdict::Pass(_)));
        // Undecided is a refusal.
        assert!(refuses(verdict(("sda", &c(0, &[])), Ok(true), &other(Ok(c(0, &[])))), "unknown whether"));
        assert!(refuses(verdict(("sda", &c(1, &[])), Ok(true), &other(Err("read error".into()))), "sdb cannot be checked"));
        assert!(refuses(verdict(("sda", &c(0, &[])), Err("bad FAT".into()), &[]), "bad FAT"));
    }

    #[test]
    fn room_is_made_in_windows() {
        let ntfs = |s: Spec| (BASIC_DATA_TYPE, build(&s));
        let ask = |parts: &[([u8; 16], Vec<u8>)], need| { let (mut d, g) = disk(parts); shrink_advice(&mut d, &g, need) };
        // The volume of the tests has 620 KiB free: never enough.
        let m = ask(&[ntfs(Spec::default())], 1 << 30).unwrap();
        assert!(m.contains("p1 \"Disk C\"") && m.contains("too little"), "{m}");
        // Nothing is said about volumes that Windows has to look after first, nor about other file systems.
        assert_eq!(ask(&[ntfs(Spec { vol_flags: 1, ..Default::default() })], 1), None);
        assert_eq!(ask(&[ntfs(Spec { hiber: header(b"hibr"), ..Default::default() })], 1), None);
        assert_eq!(ask(&[(BASIC_DATA_TYPE, vec![0; LEN as usize])], 1), None);
        assert_eq!(ask(&[], 1), None);
    }

    #[test]
    fn a_windows_volume_is_never_changed() {
        let mut fve = vec![0u8; 512];
        fve[3..11].copy_from_slice(b"-FVE-FS-");
        for boot in [build(&Spec::default()), build(&Spec { hiber: header(b"hibr"), ..Default::default() }), fve] {
            let m = refuse_to_change("/dev/sda3", &boot[..512]).unwrap_err();
            assert!(m.contains("/dev/sda3") && m.contains("Shrink Volume") && m.contains("--use-free"), "{m}");
        }
        assert_eq!(refuse_to_change("/dev/sda3", &[0; 512]), Ok(()));
    }

    #[test]
    fn says_which_windows_was_checked() {
        let c = |s: &str| Check { clean: 1, systems: vec![s.into()], problems: vec![] };
        let v = verdict(("sda", &c("p3 \"OS\" (90 GiB)")), Ok(true), &[("sdb".into(), Ok(c("p2 \"Old\" (40 GiB)")))]);
        assert!(matches!(&v, Verdict::Pass(m) if m.contains("sda p3 \"OS\" (90 GiB) and on sdb p2 \"Old\"") && m.contains("another one")), "{v:?}");
    }

    #[test]
    fn erasing_the_disk_that_starts_another_ones_windows() {
        let c = |s: &[&str], p: &[&str]| Check { clean: s.len(), systems: s.iter().map(|v| v.to_string()).collect(), problems: p.iter().map(|v| v.to_string()).collect() };
        let other = |starts_itself, check| [OtherDisk { name: "sdb".into(), starts_itself, check }];
        let ask = |e: Erase| match e { Erase::Ask(m) => m, Erase::Fine(m) => panic!("fine: {m}") };
        let fine = |e: Erase| match e { Erase::Fine(m) => m, Erase::Ask(m) => panic!("asks: {m}") };
        let (none, win) = (c(&[], &[]), c(&["p2 \"OS\""], &[]));
        assert!(ask(lost_by_erasing(&none, Ok(true), &other(false, Ok(win.clone())))).contains("sdb p2 \"OS\""));
        ask(lost_by_erasing(&win, Ok(true), &other(false, Ok(win.clone()))));
        assert!(ask(lost_by_erasing(&none, Ok(true), &other(false, Ok(c(&[], &["p2: encrypted"]))))).contains("encrypted"));
        assert!(ask(lost_by_erasing(&none, Ok(true), &other(false, Err("read error".into())))).contains("read error"));
        assert!(ask(lost_by_erasing(&none, Err("bad FAT".into()), &other(false, Ok(win.clone())))).contains("may hold"));
        // Its disk is not connected.
        assert!(ask(lost_by_erasing(&none, Ok(true), &other(false, Ok(none.clone())))).contains("not connected"));
        // The other disk starts by itself; the only Windows is on the erased disk; no Windows starts from here.
        fine(lost_by_erasing(&none, Ok(true), &other(true, Ok(win.clone()))));
        fine(lost_by_erasing(&win, Ok(true), &other(false, Ok(none.clone()))));
        fine(lost_by_erasing(&none, Ok(false), &other(false, Ok(win))));
        assert!(fine(lost_by_erasing(&none, Err("bad FAT".into()), &other(false, Ok(none.clone())))).contains("not certain: bad FAT"));
    }

    #[test]
    fn erasing_a_disk_by_its_first_sector() {
        let mut s = [0u8; 512];
        let bad = Some("bad CRC");
        let fine = |r| matches!(r, Some(Erase::Fine(_)));
        let asks = |r: Option<Erase>, want: &str| matches!(&r, Some(Erase::Ask(m)) if m.contains("cannot tell") && m.contains(want)) || panic!("{r:?}");
        assert!(fine(erase_by_sector0(Ok(&s), bad, None)));
        assert!(matches!(erase_by_sector0(Ok(&s), bad, Some("LVM")), Some(Erase::Fine(m)) if m.contains("LVM")));
        assert!(asks(erase_by_sector0(Ok(&s), bad, Some("NTFS")), "NTFS"));
        assert!(asks(erase_by_sector0(Ok(&s), None, None), "first sector"));
        s[510..].copy_from_slice(&[0x55, 0xAA]);
        s[446 + 4] = 7;
        assert!(asks(erase_by_sector0(Ok(&s), bad, None), "BIOS"));
        // An old GPT that is still valid says nothing about a disk that was given an MBR later.
        assert!(asks(erase_by_sector0(Ok(&s), None, None), "BIOS"));
        s[446 + 16 + 4] = 0xEE;
        assert!(asks(erase_by_sector0(Ok(&s), None, None), "BIOS"));
        s[446 + 4] = 0;
        assert_eq!(erase_by_sector0(Ok(&s), None, None), None);
        assert!(asks(erase_by_sector0(Ok(&s), bad, None), "bad CRC"));
        assert!(asks(erase_by_sector0(Err("read error".into()), bad, None), "read error"));
    }

    #[test]
    fn other_disks_with_and_without_a_gpt() {
        let (mut d, _) = disk(&[(BASIC_DATA_TYPE, build(&Spec { hiber: header(b"hibr"), ..Default::default() }))]);
        let len = d.get_ref().len() as u64;
        assert_eq!(check_other(&mut d, 512, len).unwrap().problems.len(), 1);
        // Both tables gone, the protective MBR still there.
        let end = len as usize;
        d.get_mut()[512..1024].fill(0);
        d.get_mut()[end - 512..].fill(0);
        assert!(check_other(&mut d, 512, len).is_err());
        let mut plain = std::io::Cursor::new(vec![0u8; 1 << 20]);
        let c = check_other(&mut plain, 512, 1 << 20).unwrap();
        assert_eq!((c.clean, c.problems.len()), (0, 0));
        assert!(check_other(&mut std::io::Cursor::new(vec![0u8; 100]), 512, 1 << 20).is_err());
    }

    #[test]
    fn a_disk_without_windows_has_nothing_to_check() {
        let c = run(&[(gpt::ESP_TYPE, vec![]), (gpt::LINUX_TYPE, build(&Spec { vol_flags: 1, ..Default::default() }))]);
        assert_eq!((c.clean, c.problems.len()), (0, 0));
    }
}
