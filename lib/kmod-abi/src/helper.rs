//! What the kernel needs to ask the modprobe program for a module (`kmod.helper=1`): the alias strings and the tiny program
//! that becomes modprobe. Pure code, tested on the host.

extern crate alloc;
use alloc::{string::String, vec::Vec};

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
    let total = str_at + argv.iter().chain(envp).map(|s| s.len() + 1).sum::<usize>();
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

    #[test] fn aliases_as_linux_writes_them() {
        assert_eq!(fs_alias("vfat"), "fs-vfat");
        assert_eq!(char_alias(10, 230), "char-major-10-230");
        assert_eq!(of_alias("brcm,bcm4329-fmac"), "of:N*T*Cbrcm,bcm4329-fmac");
        assert_eq!(usb_alias(0x46d, 0x82d, 0xe, 2, 0), "usb:v046Dp082Dd0000dc00dsc00dp00ic0Eisc02ip00in00");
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
