//! What the kernel needs to ask the modprobe program for a module (`kmod.helper=1`): the alias strings and the tiny program
//! that becomes modprobe. Pure code, tested on the host.

extern crate alloc;
use alloc::{string::String, vec::Vec};

/// Whether the kernel asks modprobe: `kmod.helper=1` or `=0` says so; without either it does in a build that has modules,
/// as Linux does, and not in one that has none.
pub fn wanted(option: Option<&str>, modules: bool) -> bool {
    match option {
        Some("1") => true,
        Some("0") => false,
        _ => modules,
    }
}

/// `mount`/`fsopen` of an unknown type.
pub fn fs_alias(fstype: &str) -> String { alloc::format!("fs-{fstype}") }
/// An open of a character device number that nothing claims.
pub fn char_alias(major: u32, minor: u32) -> String { alloc::format!("char-major-{major}-{minor}") }
/// A device-tree device that nothing claims. The kernel knows neither its node's name nor its type here.
pub fn of_alias(compat: &str) -> String { alloc::format!("of:N*T*C{compat}") }
/// An interface without a driver. The enumerator knows neither the device's release and class nor the interface number: 0.
pub fn usb_alias(vid: u16, pid: u16, class: u8, sub: u8, proto: u8) -> String {
    alloc::format!("usb:v{vid:04X}p{pid:04X}d0000dc00dsc00dp00ic{class:02X}isc{sub:02X}ip{proto:02X}in00")
}

/// A PCI function, as Linux writes it. `class`: class, subclass and programming interface, 24 bits.
pub fn pci_alias(vendor: u16, device: u16, subvendor: u16, subdevice: u16, class: u32) -> String {
    alloc::format!("pci:v{vendor:08X}d{device:08X}sv{subvendor:08X}sd{subdevice:08X}bc{:02X}sc{:02X}i{:02X}",
                   class >> 16 & 0xff, class >> 8 & 0xff, class & 0xff)
}

/// The order in which the devices that were found before the root file system are asked for once it is there
/// (`CONFIG_MODULES_ON_ROOT`): what the login screen needs first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage { Display, Input, Rest }

/// The stage of a PCI function: display controllers (class 03), input devices (class 09), all others.
pub fn pci_stage(class: u32) -> Stage {
    match class >> 16 & 0xff { 0x03 => Stage::Display, 0x09 => Stage::Input, _ => Stage::Rest }
}

/// A PCI function that disks hang on: mass storage (class 01) or an SD host controller (0805).
pub fn disk_controller(class: u32) -> bool { class >> 16 & 0xff == 0x01 || class >> 8 & 0xffff == 0x0805 }

/// The stage of a USB device: one with a HID interface is an input device.
pub fn usb_stage(ifs: &[UsbIf]) -> Stage {
    if ifs.iter().any(|i| i.0 == 0x03) { Stage::Input } else { Stage::Rest }
}

/// Split `names` into the fewest runs, in order, that each fit a starter with `head` before them in argv. A name that
/// fits none is a run by itself (its starter cannot be made, which the caller reports).
pub fn batches(head: &[&str], envp: &[&str], names: &[String]) -> Vec<core::ops::Range<usize>> {
    let fixed = starter_size(head.iter().map(|s| s.len()), envp.iter().map(|s| s.len()));
    let mut out = Vec::new();
    let (mut from, mut size) = (0, fixed);
    for (i, n) in names.iter().enumerate() {
        let one = 8 + n.len() + 1;
        if i > from && size + one > PAGE { out.push(from..i); from = i; size = fixed; }
        size += one;
    }
    if from < names.len() { out.push(from..names.len()); }
    out
}

/// Bytes of a starter for strings of these lengths.
fn starter_size(argv: impl Iterator<Item = usize>, envp: impl Iterator<Item = usize>) -> usize {
    let (mut n, mut total) = (0, DATA);
    for l in argv { n += 1; total += l + 1; }
    total += (n + 1) * 8;
    n = 0;
    for l in envp { n += 1; total += l + 1; }
    total + (n + 1) * 8
}

/// What a USB interface is asked by: class, subclass, protocol.
pub type UsbIf = (u8, u8, u8);

/// The kind of a USB device: devices of the same kind need the same modules.
#[derive(PartialEq, Eq, Debug)]
pub struct UsbKind { pub vid: u16, pub pid: u16, pub ifs: Vec<UsbIf> }

impl UsbKind {
    /// Each interface once, in the order of the device. None: no memory.
    pub fn new(vid: u16, pid: u16, all: &[UsbIf]) -> Option<UsbKind> {
        let mut ifs = Vec::new();
        ifs.try_reserve_exact(all.len()).ok()?;
        for i in all { if !ifs.contains(i) { ifs.push(*i); } } // bounded: interfaces of one device
        Some(UsbKind { vid, pid, ifs })
    }
}

/// The answer to a device that needs modules.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Join {
    /// The caller asks for them, then calls [`UsbRequests::end`].
    New,
    /// They are being asked for; the ticket is reported with the others.
    Joined,
    /// They are being asked for, for longer than anybody waits.
    Over,
    NoMemory,
}

struct UsbRequest { kind: alloc::sync::Arc<UsbKind>, tickets: Vec<u32>, over: bool }

/// The USB devices that modprobe is being asked for: one request for each kind, however often such a device is plugged in.
pub struct UsbRequests(Vec<UsbRequest>);

impl UsbRequests {
    pub const fn new() -> Self { UsbRequests(Vec::new()) }

    pub fn join(&mut self, kind: &alloc::sync::Arc<UsbKind>, ticket: u32) -> Join {
        if let Some(r) = self.0.iter_mut().find(|r| r.kind == *kind) {
            if r.over { return Join::Over; }
            if r.tickets.try_reserve(1).is_err() { return Join::NoMemory; }
            r.tickets.push(ticket);
            return Join::Joined;
        }
        let mut tickets = Vec::new();
        if self.0.try_reserve(1).is_err() || tickets.try_reserve(1).is_err() { return Join::NoMemory; }
        tickets.push(ticket);
        self.0.push(UsbRequest { kind: kind.clone(), tickets, over: false });
        Join::New
    }

    /// Nobody waits for the request any longer, but it still runs. Some, the first time: the tickets to report.
    pub fn over(&mut self, kind: &UsbKind) -> Option<Vec<u32>> {
        let r = self.0.iter_mut().find(|r| *r.kind == *kind && !r.over)?;
        r.over = true;
        Some(core::mem::take(&mut r.tickets))
    }

    /// The request has ended: the tickets to report.
    pub fn end(&mut self, kind: &UsbKind) -> Vec<u32> {
        match self.0.iter().position(|r| *r.kind == *kind) { Some(i) => self.0.swap_remove(i).tickets, None => Vec::new() }
    }
}

/// The processor the starter is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch { X86_64, Aarch64 }

/// Where the starter's only page is mapped.
pub const STARTER_BASE: u64 = 0x40_0000;
const PAGE: usize = 4096;
const CODE: usize = 64 + 56;
const DATA: usize = CODE + 128;

/// A static ELF program of one read-only page that does `execve(argv[0], argv, envp)` and, when that fails, exits with the
/// errno.
/// None: too long for the page, or a string with a NUL.
pub fn starter(arch: Arch, argv: &[&str], envp: &[&str]) -> Option<Vec<u8>> {
    if argv.is_empty() || argv.iter().chain(envp).any(|s| s.as_bytes().contains(&0)) { return None; }
    let argv_at = DATA;
    let envp_at = argv_at + (argv.len() + 1) * 8;
    let mut str_at = envp_at + (envp.len() + 1) * 8;
    let total = starter_size(argv.iter().map(|s| s.len()), envp.iter().map(|s| s.len()));
    if total > PAGE { return None; }
    let mut b = alloc::vec![0u8; total];
    let path = STARTER_BASE + str_at as u64;
    for (table, list) in [(argv_at, argv), (envp_at, envp)] {
        for (i, s) in list.iter().enumerate() {
            put(&mut b, table + i * 8, &(STARTER_BASE + str_at as u64).to_le_bytes());
            put(&mut b, str_at, s.as_bytes());
            str_at += s.len() + 1;
        }
    }
    // ELF header, then one PT_LOAD (R+X) over the whole file.
    let machine: u16 = match arch { Arch::X86_64 => 62, Arch::Aarch64 => 183 };
    put(&mut b, 0, &[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    put(&mut b, 16, &2u16.to_le_bytes());
    put(&mut b, 18, &machine.to_le_bytes());
    put(&mut b, 20, &1u32.to_le_bytes());
    put(&mut b, 24, &(STARTER_BASE + CODE as u64).to_le_bytes());
    put(&mut b, 32, &64u64.to_le_bytes());
    put(&mut b, 52, &64u16.to_le_bytes());
    put(&mut b, 54, &56u16.to_le_bytes());
    put(&mut b, 56, &1u16.to_le_bytes());
    put(&mut b, 64, &1u32.to_le_bytes());
    put(&mut b, 68, &5u32.to_le_bytes());
    put(&mut b, 80, &STARTER_BASE.to_le_bytes());
    put(&mut b, 88, &STARTER_BASE.to_le_bytes());
    put(&mut b, 96, &(total as u64).to_le_bytes());
    put(&mut b, 104, &(total as u64).to_le_bytes());
    put(&mut b, 112, &(PAGE as u64).to_le_bytes());
    let args = [path, STARTER_BASE + argv_at as u64, STARTER_BASE + envp_at as u64];
    let code = match arch { Arch::X86_64 => code_x86(args), Arch::Aarch64 => code_arm(args) };
    put(&mut b, CODE, &code);
    Some(b)
}

fn put(b: &mut [u8], at: usize, v: &[u8]) { b[at..at + v.len()].copy_from_slice(v); }

fn code_x86(args: [u64; 3]) -> Vec<u8> {
    let mut c = Vec::new();
    // mov edi/esi/edx, imm32 (every address is below 4 GiB)
    for (op, a) in [0xbfu8, 0xbe, 0xba].into_iter().zip(args) { c.push(op); c.extend_from_slice(&(a as u32).to_le_bytes()); }
    c.extend_from_slice(&[0xb8, 59, 0, 0, 0, 0x0f, 0x05]); // execve
    c.extend_from_slice(&[0xf7, 0xd8, 0x89, 0xc7, 0xb8, 231, 0, 0, 0, 0x0f, 0x05, 0x0f, 0x0b]); // exit_group(-eax); ud2
    c
}

fn code_arm(args: [u64; 3]) -> Vec<u8> {
    let movz = |r: u32, v: u32| 0xd280_0000 | (v & 0xffff) << 5 | r;
    let mut c: Vec<u32> = Vec::new();
    for (r, a) in args.into_iter().enumerate() {
        c.push(movz(r as u32, a as u32));
        c.push(0xf2a0_0000 | (a as u32 >> 16) << 5 | r as u32); // movk, lsl 16
    }
    // execve; neg x0, x0; exit_group; brk
    c.extend_from_slice(&[movz(8, 221), 0xd400_0001, 0xcb00_03e0, movz(8, 94), 0xd400_0001, 0xd420_0000]);
    c.into_iter().flat_map(u32::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_by_default_where_there_are_modules() {
        assert!(wanted(None, true) && !wanted(None, false));
        assert!(wanted(Some("1"), false) && !wanted(Some("0"), true));
        assert!(wanted(Some("yes"), true) && !wanted(Some("yes"), false));
    }

    #[test] fn aliases_as_linux_writes_them() {
        assert_eq!(fs_alias("vfat"), "fs-vfat");
        assert_eq!(char_alias(10, 230), "char-major-10-230");
        assert_eq!(of_alias("brcm,bcm4329-fmac"), "of:N*T*Cbrcm,bcm4329-fmac");
        assert_eq!(usb_alias(0x46d, 0x82d, 0xe, 2, 0), "usb:v046Dp082Dd0000dc00dsc00dp00ic0Eisc02ip00in00");
    }

    #[test] fn pci_alias_and_stages() {
        assert_eq!(pci_alias(0x8086, 0x10d3, 0x8086, 0, 0x020000), "pci:v00008086d000010D3sv00008086sd00000000bc02sc00i00");
        assert_eq!(pci_stage(0x030000), Stage::Display);
        assert_eq!(pci_stage(0x038000), Stage::Display);
        assert_eq!(pci_stage(0x098000), Stage::Input);
        assert_eq!(pci_stage(0x010802), Stage::Rest);
        for c in [0x010802, 0x010601, 0x080501] { assert!(disk_controller(c)); }
        for c in [0x020000, 0x080000, 0x0c0330] { assert!(!disk_controller(c)); }
        assert_eq!(usb_stage(&[(8, 6, 80), (3, 1, 1)]), Stage::Input);
        assert_eq!(usb_stage(&[(0xe, 1, 0), (0xe, 2, 0)]), Stage::Rest);
        assert_eq!(usb_stage(&[]), Stage::Rest);
    }

    #[test] fn batches_fit_the_starter_and_keep_the_order() {
        let (head, env) = (["/usr/sbin/modprobe", "-q", "-a", "--"], ["HOME=/", "TERM=linux", "PATH=/sbin:/usr/sbin:/bin:/usr/bin"]);
        let names: Vec<String> = (0..200u16).map(|i| pci_alias(0x8086, i, 0x1af4, i, 0x020000)).collect();
        let runs = batches(&head, &env, &names);
        assert!(runs.len() > 1 && runs.len() < 6, "{}", runs.len());
        let mut next = 0;
        for r in &runs {
            assert_eq!(r.start, next);
            next = r.end;
            let argv: Vec<&str> = head.iter().copied().chain(names[r.clone()].iter().map(|s| s.as_str())).collect();
            assert!(starter(Arch::X86_64, &argv, &env).is_some());
            // One more would not fit, or there is no more.
            if r.end < names.len() {
                let mut more = argv.clone();
                more.push(&names[r.end]);
                assert!(starter(Arch::X86_64, &more, &env).is_none());
            }
        }
        assert_eq!(next, names.len());
        assert!(batches(&head, &env, &[]).is_empty());
        assert_eq!(batches(&head, &env, &names[..3]), [0..3]);
        // A name that fits no starter stands alone, between the others.
        let odd = [names[0].clone(), "x".repeat(5000), names[1].clone()];
        assert_eq!(batches(&head, &env, &odd), [0..1, 1..2, 2..3]);
    }

    #[test] fn one_usb_request_for_each_kind() {
        let kind = |pid, ifs: &[UsbIf]| alloc::sync::Arc::new(UsbKind::new(1, pid, ifs).unwrap());
        let (a, b) = (kind(2, &[(8, 6, 80), (3, 0, 0), (8, 6, 80)]), kind(3, &[(8, 6, 80)]));
        assert_eq!(a.ifs, [(8, 6, 80), (3, 0, 0)]);
        let mut r = UsbRequests::new();
        assert_eq!(r.join(&a, 1), Join::New);
        // Plugged in again while the first request runs.
        assert_eq!(r.join(&kind(2, &a.ifs), 2), Join::Joined);
        assert_eq!(r.join(&b, 3), Join::New);
        assert_eq!(r.join(&kind(3, &[(8, 6, 98)]), 4), Join::New);
        assert_eq!(r.end(&b), [3]);
        assert_eq!(r.join(&b, 5), Join::New);
        // It takes too long: all are reported once, later ones do not wait and start nothing.
        assert_eq!(r.over(&a), Some(alloc::vec![1, 2]));
        assert_eq!(r.over(&a), None);
        for t in 6..100 { assert_eq!(r.join(&a, t), Join::Over); }
        assert!(r.end(&a).is_empty());
        assert_eq!(r.join(&a, 100), Join::New);
    }

    fn at(b: &[u8], va: u64) -> &[u8] { &b[(va - STARTER_BASE) as usize..] }
    fn word(b: &[u8]) -> u64 { u64::from_le_bytes(b[..8].try_into().unwrap()) }
    fn list(b: &[u8], mut va: u64) -> Vec<String> {
        let mut v = Vec::new();
        while word(at(b, va)) != 0 {
            let s = at(b, word(at(b, va)));
            v.push(String::from_utf8(s[..s.iter().position(|&c| c == 0).unwrap()].to_vec()).unwrap());
            va += 8;
        }
        v
    }

    #[test] fn starter_names_its_program_and_lists() {
        let (av, ev) = (["/usr/sbin/modprobe", "-q", "--", "fs-x"], ["HOME=/", "TERM=linux"]);
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let b = starter(arch, &av, &ev).unwrap();
            let entry = word(&b[24..]);
            let c = at(&b, entry);
            let a: Vec<u64> = match arch {
                Arch::X86_64 => (0..3).map(|i| u32::from_le_bytes(c[i * 5 + 1..i * 5 + 5].try_into().unwrap()) as u64).collect(),
                Arch::Aarch64 => (0..3).map(|i| {
                    let w = |n: usize| u32::from_le_bytes(c[n * 4..n * 4 + 4].try_into().unwrap());
                    assert_eq!((w(2 * i) & 31, w(2 * i + 1) & 31), (i as u32, i as u32));
                    (w(2 * i) >> 5 & 0xffff | (w(2 * i + 1) >> 5 & 0xffff) << 16) as u64
                }).collect(),
            };
            assert_eq!(a[0], word(at(&b, a[1])), "the path is argv[0]");
            assert_eq!(list(&b, a[1]), av);
            assert_eq!(list(&b, a[2]), ev);
            assert_eq!(word(&b[96..]), b.len() as u64);
        }
    }

    #[test] fn starter_refuses_what_does_not_fit() {
        assert!(starter(Arch::X86_64, &[], &[]).is_none());
        assert!(starter(Arch::X86_64, &["a\0b"], &[]).is_none());
        assert!(starter(Arch::Aarch64, &["/x", &"y".repeat(4096)], &[]).is_none());
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[test] fn starter_runs() {
        use std::{io::Write, os::unix::fs::PermissionsExt, process::Command};
        let run = |n: &str, argv: &[&str]| {
            let p = std::env::temp_dir().join(format!("kmod-starter-{}-{n}", std::process::id()));
            let mut f = std::fs::File::create(&p).unwrap();
            f.write_all(&starter(Arch::X86_64, argv, &["A=b"]).unwrap()).unwrap();
            drop(f);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            let o = Command::new(&p).env("LEAK", "1").output().unwrap();
            std::fs::remove_file(&p).unwrap();
            (o.status.code(), String::from_utf8(o.stdout).unwrap())
        };
        assert_eq!(run("ok", &["/bin/sh", "-c", "echo $A.$LEAK.$1", "x", "y z"]), (Some(0), "b..y z\n".into()));
        assert_eq!(run("no", &["/nonexistent/x"]), (Some(2), String::new()));
    }
}
