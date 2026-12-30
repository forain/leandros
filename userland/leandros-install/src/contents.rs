//! What a disk holds, in one line: said before a whole disk is erased.
use std::io::{Read, Seek, SeekFrom};

use crate::gpt::Gpt;

/// The first bytes that [`kind`] looks at: the first ZFS label is the last thing in them.
const HEAD: usize = 0x40000;
/// Partitions named in the line.
const MOST: usize = 12;

/// The first `HEAD` bytes of the `len` bytes at `base`; zeros follow when there are fewer.
pub fn head<F: Read + Seek>(f: &mut F, base: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut v = vec![0u8; len.min(HEAD as u64) as usize];
    f.seek(SeekFrom::Start(base))?;
    f.read_exact(&mut v)?;
    v.resize(HEAD, 0);
    Ok(v)
}

/// File system, or container of one, by its signature.
pub fn kind(h: &[u8]) -> Option<&'static str> {
    let at = |o: usize, m: &[u8]| h.get(o..o + m.len()) == Some(m);
    Some(match () {
        _ if at(0, b"LUKS\xba\xbe") => "LUKS (encrypted)",
        _ if (0..4).any(|s| at(s * 512, b"LABELONE")) => "LVM",
        _ if at(4096, &[0xfc, 0x4e, 0x2b, 0xa9]) || at(0, &[0xfc, 0x4e, 0x2b, 0xa9]) => "Linux RAID",
        _ if at(0, b"XFSB") => "XFS",
        _ if at(3, b"NTFS    ") => "NTFS",
        _ if at(3, b"-FVE-FS-") => "BitLocker (encrypted)",
        _ if at(3, b"EXFAT   ") => "exFAT",
        _ if at(1024 + 56, &[0x53, 0xef]) => "ext2/3/4",
        _ if at(1024, &[0x10, 0x20, 0xf5, 0xf2]) => "F2FS",
        _ if at(0x10040, b"_BHRfS_M") => "Btrfs",
        _ if at(4086, b"SWAPSPACE2") => "swap",
        _ if at(0x8001, b"CD001") => "ISO9660",
        _ if at(510, &[0x55, 0xaa]) && (at(82, b"FAT32   ") || at(54, b"FAT1")) => "FAT",
        // An uberblock of the label, in one of the 1 KiB steps of its ring; either byte order.
        _ if (0x20000..HEAD).step_by(1024).any(|o| at(o, &[0x0c, 0xb1, 0xba, 0, 0, 0, 0, 0]) || at(o, &[0, 0, 0, 0, 0, 0xba, 0xb1, 0x0c])) => "ZFS",
        _ => return None,
    })
}

/// Where a system that was put to sleep on disk marks its swap partition: the last bytes of the
/// first page, for the page sizes a Linux has.
const SLEEPING: [&[u8]; 4] = [b"S1SUSPEND", b"S2SUSPEND", b"ULSUSPEND", b"LINHIB0001"];
const PAGES: [u64; 3] = [4096, 16384, 65536];

/// Partition numbers of the swap areas that hold a hibernation image. Such a system comes back with
/// what it had read of the disk, the EFI partition included, and writes from that. A partition that
/// cannot be read is an error. A swap file, or swap inside LVM or LUKS, is not seen.
pub fn hibernated<F: Read + Seek>(f: &mut F, g: &Gpt) -> Result<Vec<usize>, String> {
    let mut v = Vec::new();
    for (i, e) in g.used() {
        let base = e.first.checked_mul(g.ss);
        let len = e.last.checked_sub(e.first).and_then(|n| n.checked_add(1)).and_then(|n| n.checked_mul(g.ss));
        let (Some(base), Some(len)) = (base, len) else { return Err(format!("p{} has impossible bounds", i + 1)) };
        for page in PAGES.into_iter().filter(|&p| p <= len) {
            let mut b = [0u8; 10];
            let at = base.checked_add(page - 10).ok_or_else(|| format!("p{} has impossible bounds", i + 1))?;
            f.seek(SeekFrom::Start(at)).and_then(|_| f.read_exact(&mut b)).map_err(|e| format!("p{} cannot be read: {e}", i + 1))?;
            if SLEEPING.iter().any(|s| b.starts_with(s)) {
                v.push(i + 1);
                break;
            }
        }
    }
    Ok(v)
}

/// The four entries of an MBR: (number, type, first sector, sectors), empty ones left out.
pub fn mbr_entries(s0: &[u8]) -> Vec<(usize, u8, u32, u32)> {
    let le = |o: usize| u32::from_le_bytes(s0[o..o + 4].try_into().unwrap());
    (0..4).map(|i| 446 + 16 * i).enumerate().filter(|&(_, o)| s0[o + 4] != 0).map(|(i, o)| (i + 1, s0[o + 4], le(o + 8), le(o + 12))).collect()
}

fn size_text(b: u64) -> String {
    match b { b if b >= 1 << 30 => format!("{} GiB", b >> 30), b if b >= 1 << 20 => format!("{} MiB", b >> 20), b => format!("{} KiB", b >> 10) }
}

fn part<F: Read + Seek>(f: &mut F, size: u64, no: usize, name: &str, first: u64, len: u64) -> String {
    let k = match head(f, first, len.min(size.saturating_sub(first))) { Ok(h) => kind(&h).unwrap_or("no known file system"), Err(_) => "cannot be read" };
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name = if name.is_empty() { name } else { format!(" \"{name}\"") };
    format!("p{no}{name} {k}, {}", size_text(len))
}

/// One line on what is on the disk: kind of table, partitions, their file systems and sizes.
pub fn describe<F: Read + Seek>(f: &mut F, ss: u64, size: u64) -> String {
    let h = match head(f, 0, size) { Ok(h) => h, Err(e) => return format!("it cannot be read ({e})") };
    let mbr = if h[510..512] == [0x55, 0xaa] { mbr_entries(&h) } else { Vec::new() };
    let (table, all, l) = if !mbr.is_empty() && mbr.iter().all(|e| e.1 != 0xee) {
        // The boot sector of these ends like an MBR, with code where the entries would be. Any other signature is older than
        // the MBR: the partitions are what counts.
        if let Some(k) = kind(&h[..512]).filter(|k| ["FAT", "exFAT", "NTFS", "BitLocker (encrypted)"].contains(k)) { return format!("no partition table, {k} on the whole disk ({})", size_text(size)); }
        let l = mbr.iter().map(|&(no, t, first, n)| match t {
            5 | 0xf | 0x85 => format!("p{no} extended, {}", size_text(n as u64 * ss)),
            _ => part(f, size, no, "", first as u64 * ss, n as u64 * ss),
        }).collect();
        ("MBR", mbr.len(), l)
    } else {
        match Gpt::read(f, ss, size / ss) {
            Ok(g) => {
                let u = g.used();
                let l: Vec<_> = u.iter().take(MOST).map(|(i, e)| part(f, size, i + 1, &e.name, e.first * ss, (e.last - e.first + 1) * ss)).collect();
                ("GPT", u.len(), l)
            }
            Err(_) if !mbr.is_empty() => return format!("a damaged GPT ({})", size_text(size)),
            Err(_) => return match kind(&h) {
                Some(k) => format!("no partition table, {k} on the whole disk ({})", size_text(size)),
                None => format!("no partition table and no known file system ({})", size_text(size)),
            },
        }
    };
    let more = if all > l.len() { format!("; and {} more", all - l.len()) } else { String::new() };
    format!("{table}, {all} partition(s){}{}{more}", if l.is_empty() { "" } else { ": " }, l.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn put(d: &mut [u8], o: usize, b: &[u8]) { d[o..o + b.len()].copy_from_slice(b); }

    #[test]
    fn whole_disks_without_a_table() {
        for (o, m, want) in [(0, &b"LUKS\xba\xbe"[..], "LUKS"), (512, b"LABELONE", "LVM"), (0, b"XFSB", "XFS"), (3, b"NTFS    ", "NTFS"),
                             (1080, &[0x53, 0xef], "ext"), (0x10040, b"_BHRfS_M", "Btrfs"), (3, b"-FVE-FS-", "BitLocker"),
                             (0x8001, b"CD001", "ISO9660"), (0x20000 + 5 * 1024, &[0x0c, 0xb1, 0xba, 0, 0, 0, 0, 0], "ZFS"),
                             (0x3fc00, &[0, 0, 0, 0, 0, 0xba, 0xb1, 0x0c], "ZFS")] {
            let mut d = vec![0u8; 1 << 20];
            put(&mut d, o, m);
            let t = describe(&mut Cursor::new(&d), 512, 1 << 20);
            assert!(t.starts_with("no partition table") && t.contains(want), "{t}");
        }
        let d = vec![0u8; 1 << 20];
        assert!(describe(&mut Cursor::new(&d), 512, 1 << 20).contains("no known file system"));
        assert!(describe(&mut Cursor::new(&d[..100]), 512, 1 << 20).contains("cannot be read"));
    }

    #[test]
    fn hibernation_marks_in_swap() {
        let total = 4096u64;
        let p = |first, last| crate::gpt::PartSpec { ptype: crate::gpt::LINUX_TYPE, guid: [1; 16], first, last, name: "x", attrs: 0 };
        let t = crate::gpt::build(total, &[7; 16], &[p(1024, 2047), p(2048, 2055)]);
        let mut d = vec![0u8; total as usize * 512];
        put(&mut d, 512, &t.primary_hdr);
        put(&mut d, 1024, &t.entries);
        let g = Gpt::read(&mut Cursor::new(&d), 512, total).unwrap();
        assert_eq!(hibernated(&mut Cursor::new(&d), &g), Ok(vec![]));
        put(&mut d, 1024 * 512 + 4086, b"SWAPSPACE2");
        assert_eq!(hibernated(&mut Cursor::new(&d), &g), Ok(vec![]));
        for (page, mark) in [(4096, &b"S1SUSPEND"[..]), (4096, b"S2SUSPEND"), (16384, b"ULSUSPEND"), (65536, b"LINHIB0001")] {
            let mut h = d.clone();
            put(&mut h, 1024 * 512 + page - 10, mark);
            assert_eq!(hibernated(&mut Cursor::new(&h), &g), Ok(vec![1]), "{page}");
        }
        // The second partition is one page long: nothing behind it is taken for its mark.
        let mut h = d.clone();
        put(&mut h, 2048 * 512 + 16374, b"S1SUSPEND");
        assert_eq!(hibernated(&mut Cursor::new(&h), &g), Ok(vec![]));
        assert!(hibernated(&mut Cursor::new(&d[..1200 * 512]), &g).unwrap_err().contains("p2 cannot be read"));
    }

    #[test]
    fn partitions_of_an_mbr() {
        let mut d = vec![0u8; 4 << 20];
        put(&mut d, 510, &[0x55, 0xaa]);
        for (i, t, first, n) in [(0usize, 7u8, 2048u32, 2048u32), (2, 5, 4096, 4096)] {
            let o = 446 + 16 * i;
            d[o + 4] = t;
            put(&mut d, o + 8, &first.to_le_bytes());
            put(&mut d, o + 12, &n.to_le_bytes());
        }
        put(&mut d, (1 << 20) + 3, b"NTFS    ");
        let t = describe(&mut Cursor::new(&d), 512, 4 << 20);
        assert_eq!(t, "MBR, 2 partition(s): p1 NTFS, 1 MiB; p3 extended, 2 MiB");
        assert_eq!(mbr_entries(&d).len(), 2);
        // What filled the disk before it was partitioned does not hide the partitions.
        for (o, m) in [(1080, &[0x53, 0xef][..]), (512, b"LABELONE"), (0x10040, b"_BHRfS_M"), (0x8001, b"CD001"), (0, b"XFSB")] {
            let mut old = d.clone();
            put(&mut old, o, m);
            assert_eq!(describe(&mut Cursor::new(&old), 512, 4 << 20), t);
        }
        // A volume without a table, whose boot code looks like entries.
        for (o, m, want) in [(3, &b"NTFS    "[..], "NTFS"), (3, b"EXFAT   ", "exFAT"), (3, b"-FVE-FS-", "BitLocker"), (82, b"FAT32   ", "FAT")] {
            let mut vol = d.clone();
            put(&mut vol, o, m);
            let t = describe(&mut Cursor::new(&vol), 512, 4 << 20);
            assert!(t.starts_with(&format!("no partition table, {want}")), "{t}");
        }
    }
}
