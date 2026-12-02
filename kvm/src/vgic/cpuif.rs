//! Guest-visible CPU interface registers (KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS on GICv3, GRP_CPU_REGS
//! on GICv2) against the vCPU's real virtual-interface state: ICH_VMCR/AP0R/AP1R (GICv3) or
//! GICH_VMCR/APR (GICv2). Mirrors Linux vgic-sys-reg-v3.c, vgic_v3_get/set_vmcr and vgic-v2.c.
use super::attr::*;
use crate::hw::IchState;

const EINVAL: i32 = 22;

const VENG0: u64 = 1;
const VENG1: u64 = 1 << 1;
const VCBPR: u64 = 1 << 4;
const VEOIM: u64 = 1 << 9;
fn field(v: u64, shift: u32, mask: u64) -> u64 { v >> shift & mask }
fn put(v: &mut u64, shift: u32, mask: u64, x: u64) { *v = *v & !(mask << shift) | (x & mask) << shift; }

/// One ICC_* register of a GICv3 vCPU. `vtr` is ICH_VTR_EL2 (read-only ICC_CTLR fields).
pub fn v3_sysreg(ich: &mut IchState, vtr: u64, reg: u64, write: bool, val: &mut u64) -> Result<(), i32> {
    let vm = &mut ich.vmcr;
    let bit = |m: u64| (*vm & m != 0) as u64;
    match reg {
        ICC_PMR_EL1 => if write { put(vm, 24, 0xff, *val) } else { *val = field(*vm, 24, 0xff) },
        ICC_BPR0_EL1 => if write { put(vm, 21, 7, *val) } else { *val = field(*vm, 21, 7) },
        ICC_BPR1_EL1 => if write {
            if *vm & VCBPR == 0 { put(vm, 18, 7, *val) }
        } else if *vm & VCBPR != 0 {
            *val = field(*vm, 21, 7) // CBPR: group 1 uses BPR0
        } else {
            *val = field(*vm, 18, 7)
        },
        ICC_IGRPEN0_EL1 => if write { put(vm, 0, 1, *val) } else { *val = bit(VENG0) },
        ICC_IGRPEN1_EL1 => if write { put(vm, 1, 1, *val) } else { *val = bit(VENG1) },
        ICC_SRE_EL1 => if !write { *val = 7 },
        ICC_CTLR_EL1 => {
            if write {
                put(vm, 4, 1, *val & 1); // CBPR
                put(vm, 9, 1, *val >> 1 & 1); // EOImode
            } else {
                *val = bit(VCBPR) | bit(VEOIM) << 1
                    | (vtr >> 29 & 7) << 8 // PRIbits
                    | (vtr >> 23 & 7) << 11 // IDbits
                    | (vtr >> 22 & 1) << 14 // SEIS
                    | (vtr >> 21 & 1) << 15; // A3V
            }
        }
        x if (ICC_AP0R0_EL1..ICC_AP0R0_EL1 + 4).contains(&x) => {
            let s = &mut ich.ap0r[(x - ICC_AP0R0_EL1) as usize];
            if write { *s = *val as u32 as u64 } else { *val = *s }
        }
        x if (ICC_AP1R0_EL1..ICC_AP1R0_EL1 + 4).contains(&x) => {
            let s = &mut ich.ap1r[(x - ICC_AP1R0_EL1) as usize];
            if write { *s = *val as u32 as u64 } else { *val = *s }
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// One GICC register (GRP_CPU_REGS offset) of a GICv2 vCPU, from GICH_VMCR/APR.
/// GICH_VMCR: [31:27] PriMask, [23:21] BP, [20:18] ABP, [9] EOIm, [4:0] CTLR bits.
pub fn v2_cpu(ich: &mut IchState, off: u64, write: bool, val: &mut u64) -> Result<(), i32> {
    let vm = &mut ich.vmcr;
    match off {
        0x00 => if write { put(vm, 0, 0x21f, *val) } else { *val = field(*vm, 0, 0x21f) },
        0x04 => if write { put(vm, 27, 0x1f, *val >> 3) } else { *val = field(*vm, 27, 0x1f) << 3 },
        0x08 => if write { put(vm, 21, 7, *val) } else { *val = field(*vm, 21, 7) },
        0x1c => if write { put(vm, 18, 7, *val) } else { *val = field(*vm, 18, 7) },
        0xd0 => if write { ich.ap0r[0] = *val as u32 as u64 } else { *val = ich.ap0r[0] },
        _ => if !write { *val = 0 },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ich() -> IchState { IchState { hcr: 0, vmcr: 0, elrsr: 0, lr: [0; 16], ap0r: [0; 4], ap1r: [0; 4] } }
    #[test]
    fn v3_roundtrip() {
        let mut a = ich();
        for (r, v) in [(ICC_PMR_EL1, 0xf0u64), (ICC_BPR0_EL1, 2), (ICC_IGRPEN1_EL1, 1), (ICC_CTLR_EL1, 2)] {
            let mut x = v;
            v3_sysreg(&mut a, 0, r, true, &mut x).unwrap();
        }
        assert_eq!(a.vmcr, 0xf0 << 24 | 2 << 21 | 2 | 1 << 9);
        let mut o = 0;
        v3_sysreg(&mut a, 0, ICC_PMR_EL1, false, &mut o).unwrap();
        assert_eq!(o, 0xf0);
    }
    #[test]
    fn v2_pmr() {
        let mut a = ich();
        let mut x = 0xf8;
        v2_cpu(&mut a, 4, true, &mut x).unwrap();
        let mut o = 0;
        v2_cpu(&mut a, 4, false, &mut o).unwrap();
        assert_eq!(o, 0xf8);
    }
}
