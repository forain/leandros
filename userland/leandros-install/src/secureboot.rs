//! Will the firmware start what we install? LeandrOS' boot loader is not signed, so Secure Boot has to be off. The kernel
//! may not show the firmware's variables; then the boot loader of the running system tells: an installation gets the same
//! one, and when it is unsigned and has started here, the firmware did not check signatures.

use std::path::Path;

/// Where Linux and compatible kernels show the variables. The value follows four bytes of attributes.
pub const EFIVARS: &str = "/sys/firmware/efi/efivars";
const SECURE_BOOT: &str = "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// What the firmware says: Some(true) = it checks signatures, None = its variables cannot be read.
pub fn state(efivars: &Path) -> Option<bool> {
    match std::fs::read(efivars.join(SECURE_BOOT)).ok()?.get(4)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Does an EFI program carry a signature (an entry in its certificate table)? Not whether this firmware trusts it.
pub fn signed(pe: &[u8]) -> Result<bool, String> {
    let bytes = |o: usize, n: usize| o.checked_add(n).and_then(|e| pe.get(o..e)).ok_or("the boot loader is not an EFI program");
    let u32_at = |o: usize| bytes(o, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let hdr = u32_at(0x3C)? as usize;
    if bytes(0, 2)? != b"MZ" || bytes(hdr, 4)? != b"PE\0\0" {
        return Err("the boot loader is not an EFI program".into());
    }
    let opt = hdr + 24;
    let dirs = match bytes(opt, 2)? {
        [0x0B, 0x02] => opt + 112, // PE32+
        [0x0B, 0x01] => opt + 96,
        _ => return Err("the boot loader is not an EFI program".into()),
    };
    // Entry 4: file offset and size of the certificates.
    Ok(u32_at(dirs - 4)? > 4 && u32_at(dirs + 4 * 8 + 4)? != 0)
}

/// Gate status (`pass`, `fail`, `na`) and what to tell the person.
pub fn verdict(state: Option<bool>, signed: Result<bool, String>) -> (&'static str, String) {
    match (state, signed) {
        (Some(true), Ok(true)) => ("pass", "on; the boot loader is signed".into()),
        (Some(true), _) => (
            "fail",
            "Secure Boot is on, and LeandrOS is not signed for it: it would not start. Restart, open the firmware setup (often F2, F10, Esc or Del \
             right after power-on) and turn Secure Boot off. If Windows is on this computer, note its BitLocker recovery key first: Windows may ask \
             for it after that change"
                .into(),
        ),
        (Some(false), _) => ("pass", "off; leave it off, LeandrOS is not signed for it".into()),
        (None, Ok(false)) => (
            "pass",
            "not enforced: the firmware started this system, whose boot loader is not signed. Leave Secure Boot off, LeandrOS does not start with it".into(),
        ),
        (None, Ok(true)) => ("na", "not known; the installed system gets the boot loader that started this one".into()),
        (None, Err(e)) => ("na", format!("not known ({e}); it must be off, LeandrOS is not signed for it")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pe(plus: bool, dirs: u32, cert: u32) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C] = 0x80;
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        let opt = 0x98;
        b[opt..opt + 2].copy_from_slice(&(if plus { 0x20Bu16 } else { 0x10B }).to_le_bytes());
        let d = opt + if plus { 112 } else { 96 };
        b[d - 4..d].copy_from_slice(&dirs.to_le_bytes());
        b[d + 36..d + 40].copy_from_slice(&cert.to_le_bytes());
        b
    }

    #[test]
    fn signatures() {
        for plus in [true, false] {
            assert_eq!(signed(&pe(plus, 16, 0)), Ok(false));
            assert_eq!(signed(&pe(plus, 16, 1384)), Ok(true));
            assert_eq!(signed(&pe(plus, 4, 1384)), Ok(false), "the table ends before the certificates");
        }
        let good = pe(true, 16, 8);
        for n in 0..good.len() {
            let _ = signed(&good[..n]);
        }
        assert!(signed(&good[..0x100]).is_err() && signed(b"").is_err() && signed(&[0xFF; 512]).is_err());
    }

    #[test]
    fn firmware_variable() {
        let d = std::env::temp_dir().join(format!("lsb-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(state(&d), None);
        for (v, want) in [(&[6, 0, 0, 0, 1][..], Some(true)), (&[6, 0, 0, 0, 0], Some(false)), (&[6, 0, 0, 0], None), (&[], None)] {
            std::fs::write(d.join(SECURE_BOOT), v).unwrap();
            assert_eq!(state(&d), want);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict(Some(true), Ok(false)).0, "fail");
        assert_eq!(verdict(Some(true), Err("x".into())).0, "fail");
        assert_eq!(verdict(Some(true), Ok(true)).0, "pass");
        assert_eq!(verdict(Some(false), Ok(false)).0, "pass");
        assert_eq!(verdict(None, Ok(false)).0, "pass");
        assert_eq!(verdict(None, Ok(true)).0, "na");
        assert_eq!(verdict(None, Err("x".into())).0, "na");
    }
}
