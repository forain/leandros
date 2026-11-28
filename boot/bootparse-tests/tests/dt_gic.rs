//! GICv2 node of a QEMU `virt,gic-version=2,virtualization=on` DTB: the four `reg` entries
//! (GICD, GICC, GICH, GICV) and the maintenance PPI in `interrupts`.
use boot::device_tree::for_each_compatible_at;

#[test]
fn gicv2_regs_and_maintenance() {
    let raw = include_bytes!("data/virt-gicv2.dtb");
    let mut buf = vec![0u64; raw.len() / 8 + 1];
    let p = buf.as_mut_ptr() as *mut u8;
    unsafe { core::ptr::copy_nonoverlapping(raw.as_ptr(), p, raw.len()); }
    let mut got = None;
    unsafe {
        for_each_compatible_at(p as usize, &mut |n| {
            if n.compat.starts_with(b"arm,cortex-a15-gic") { got = Some((n.regs, n.regs_n, n.interrupts.to_vec())); }
        });
    }
    let (regs, n, intr) = got.expect("gic node");
    assert_eq!(n, 4);
    assert_eq!(regs[0], (0x0800_0000, 0x1_0000));
    assert_eq!(regs[1], (0x0801_0000, 0x1_0000));
    assert_eq!(regs[2], (0x0803_0000, 0x1_0000));
    assert_eq!(regs[3], (0x0804_0000, 0x1_0000));
    assert_eq!(intr, [0, 0, 0, 1, 0, 0, 0, 9, 0, 0, 0, 4]);
}
