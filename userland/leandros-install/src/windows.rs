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
                Ok(true) => c.clean += 1,
                Ok(false) => {}
                Err(m) => c.problems.push(format!("{p}: {m}")),
            }
        }
    }
    c
}

/// Ok(true): NTFS, clean, Windows is shut down. Ok(false): some other file system.
fn volume<F: Read + Seek>(disk: &mut F, base: u64, len: u64) -> Result<bool, String> {
    let mut bs = [0u8; 512];
    disk.seek(SeekFrom::Start(base)).and_then(|_| disk.read_exact(&mut bs)).map_err(|e| format!("cannot be read: {e}"))?;
    match ntfs::kind(&bs) {
        Kind::Other => return Ok(false),
        Kind::BitLocker => return Err("encrypted with BitLocker; note the recovery key and turn BitLocker off in Windows first".into()),
        Kind::Ntfs => {}
    }
    let s = ntfs::state(disk, base, len).map_err(|e| format!("cannot check this Windows volume ({e})"))?;
    match s.hibernation {
        Hibernation::Yes => Err("Windows is hibernated (Fast Startup counts too); in Windows run \"shutdown /s /t 0\" and start again".into()),
        Hibernation::OtherVolume => Err("in use by a hibernated Windows on another volume; shut that Windows down with \"shutdown /s /t 0\"".into()),
        Hibernation::No if s.dirty => Err("this Windows volume needs a check; run \"chkdsk /f\" on it in Windows".into()),
        Hibernation::No => Ok(true),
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
        assert_eq!((c.clean, c.problems.len()), (1, 0), "{c:?}");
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
    fn a_disk_without_windows_has_nothing_to_check() {
        let c = run(&[(gpt::ESP_TYPE, vec![]), (gpt::LINUX_TYPE, build(&Spec { vol_flags: 1, ..Default::default() }))]);
        assert_eq!((c.clean, c.problems.len()), (0, 0));
    }
}
