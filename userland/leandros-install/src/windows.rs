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
#[derive(Default, Debug)]
pub struct Check {
    /// NTFS volumes that are clean and not hibernated.
    pub clean: usize,
    /// How many of them have an installed Windows.
    pub systems: usize,
    /// Reasons not to install, one sentence each.
    pub problems: Vec<String>,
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
            let (base, len) = (e.first * g.ss, (e.last - e.first + 1) * g.ss);
            match volume(disk, base, len) {
                Ok(Some(windows)) => { c.clean += 1; c.systems += windows as usize }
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

/// `target`: the disk to install on. `esp`: does an ESP of it hold Windows' boot manager? That Windows may live on another
/// disk, so then `others` counts too: every other disk by name, or why it could not be looked at.
pub fn verdict(target: &Check, esp: Result<bool, String>, others: &[(String, Result<Check, String>)]) -> Verdict {
    let mut problems = target.problems.clone();
    let (mut clean, mut systems) = (target.clean, target.systems);
    let boots = match esp {
        Ok(b) => b,
        Err(e) => { problems.push(format!("cannot tell whether Windows starts from this disk ({e})")); false }
    };
    if boots {
        for (name, r) in others {
            match r {
                Ok(c) => {
                    clean += c.clean;
                    systems += c.systems;
                    problems.extend(c.problems.iter().map(|p| format!("{name} {p}")));
                }
                Err(e) => problems.push(format!("{name} cannot be checked for Windows ({e})")),
            }
        }
        if systems == 0 && problems.is_empty() {
            problems.push("the ESP holds Windows' boot manager, but no disk has a volume with Windows on it, so it is unknown whether that Windows is \
                           hibernated; connect its disk, or remove EFI/Microsoft from the ESP if that Windows is gone".into());
        }
    }
    if !problems.is_empty() {
        Verdict::Refuse(problems.join("; "))
    } else if clean > 0 {
        Verdict::Pass(format!("{clean} NTFS volume(s), clean, not hibernated, not encrypted"))
    } else {
        Verdict::NotApplicable("no Windows volume on this disk".into())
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

/// Ok(Some): NTFS, clean, Windows is shut down; true when a Windows is installed on it. Ok(None): some other file system.
fn volume<F: Read + Seek>(disk: &mut F, base: u64, len: u64) -> Result<Option<bool>, String> {
    let mut bs = [0u8; 512];
    disk.seek(SeekFrom::Start(base)).and_then(|_| disk.read_exact(&mut bs)).map_err(|e| format!("cannot be read: {e}"))?;
    match ntfs::kind(&bs) {
        Kind::Other => return Ok(None),
        Kind::BitLocker => return Err("encrypted with BitLocker; note the recovery key and turn BitLocker off in Windows first".into()),
        Kind::Ntfs => {}
    }
    let s = ntfs::state(disk, base, len).map_err(|e| format!("cannot check this Windows volume ({e})"))?;
    match s.hibernation {
        Hibernation::Yes => Err("Windows is hibernated (Fast Startup counts too); in Windows run \"shutdown /s /t 0\" and start again".into()),
        Hibernation::OtherVolume => Err("in use by a hibernated Windows on another volume; shut that Windows down with \"shutdown /s /t 0\"".into()),
        Hibernation::No if s.dirty => Err("this Windows volume needs a check; run \"chkdsk /f\" on it in Windows".into()),
        Hibernation::No => Ok(Some(s.windows)),
    }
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
        assert_eq!((c.clean, c.systems, c.problems.len()), (1, 1, 0), "{c:?}");
        let c = run(&[(BASIC_DATA_TYPE, build(&Spec { data: true, ..Default::default() }))]);
        assert_eq!((c.clean, c.systems, c.problems.len()), (1, 0, 0), "{c:?}");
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
            assert!(c.problems[i].starts_with(&format!("p{}", i + 1)) && c.problems[i].contains(want), "{i}: {}", c.problems[i]);
        }
    }

    #[test]
    fn windows_on_another_disk_counts() {
        let c = |clean, p: &[&str]| Check { clean, systems: clean, problems: p.iter().map(|s| s.to_string()).collect() };
        let other = |r| [("sdb".to_string(), r)];
        let refuses = |v: Verdict, want: &str| matches!(&v, Verdict::Refuse(m) if m.contains(want)) || panic!("{v:?}");
        // Only an ESP that starts Windows makes the other disks count.
        assert!(matches!(verdict(&c(0, &[]), Ok(false), &other(Ok(c(0, &["p2: hibernated"])))), Verdict::NotApplicable(_)));
        assert!(refuses(verdict(&c(0, &[]), Ok(true), &other(Ok(c(0, &["p2: hibernated"])))), "sdb p2: hibernated"));
        assert!(refuses(verdict(&c(1, &[]), Ok(true), &other(Ok(c(1, &["p2: hibernated"])))), "sdb p2: hibernated"));
        assert!(matches!(verdict(&c(0, &[]), Ok(true), &other(Ok(c(1, &[])))), Verdict::Pass(_)));
        // A volume without Windows says nothing about the Windows that starts from here.
        let data = Check { clean: 2, ..Default::default() };
        assert!(refuses(verdict(&data, Ok(true), &other(Ok(c(0, &[])))), "unknown whether"));
        assert!(matches!(verdict(&data, Ok(true), &other(Ok(c(1, &[])))), Verdict::Pass(_)));
        assert!(matches!(verdict(&data, Ok(false), &[]), Verdict::Pass(_)));
        // Undecided is a refusal.
        assert!(refuses(verdict(&c(0, &[]), Ok(true), &other(Ok(c(0, &[])))), "unknown whether"));
        assert!(refuses(verdict(&c(1, &[]), Ok(true), &other(Err("read error".into()))), "sdb cannot be checked"));
        assert!(refuses(verdict(&c(0, &[]), Err("bad FAT".into()), &[]), "bad FAT"));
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
