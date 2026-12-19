//! GICv2 virtualization-frame discovery from the device tree (modsplit2 K5): the kernel half shared by the in-kernel
//! KVM body (`kvm::kenv`) and the module's `kapi_kvm_a64_gicv2_dt`.

/// GICv2 virtualization frames `(GICH, GICV, maintenance INTID)` from the device-tree GIC node, or, on the
/// Pi 5 when the firmware DT omits them, the standard GIC-400 layout relative to GICD.
pub fn gicv2_dt_frames() -> Option<(usize, usize, u32)> {
    let mut found: Option<(usize, usize, u32)> = None;
    unsafe {
        boot::device_tree::for_each_compatible(&mut |n| {
            let c = n.compat;
            let is_gic = c.split(|&b| b == 0).any(|x| x == b"arm,gic-400" || x == b"arm,cortex-a15-gic" || x == b"arm,cortex-a7-gic");
            if found.is_some() || !is_gic || n.regs_n < 4 { return; }
            let mut maint = 0u32;
            if n.interrupts.len() >= 12 {
                let w = |i: usize| u32::from_be_bytes([n.interrupts[i], n.interrupts[i + 1], n.interrupts[i + 2], n.interrupts[i + 3]]);
                maint = match w(0) { 1 => 16 + w(4), 0 => 32 + w(4), _ => 0 };
            }
            found = Some((n.regs[2].0 as usize, n.regs[3].0 as usize, maint));
        });
    }
    if found.is_none() && cfg!(feature = "rpi5") {
        let d = arch_aarch64::gic::gicd_base();
        found = Some((d + 0x3000, d + 0x5000, 25));
    }
    found
}
