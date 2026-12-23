use kvm::vgic::abi_shim::*;
use kvm::vgic::its::*;
use kvm::vgic::lr::*;
use kvm::vgic::*;

const DIST: u64 = 0x0800_0000;
const REDIST: u64 = 0x080a_0000;
const ITS: u64 = 0x0808_0000;
const QUEUE: u64 = 0x4000_0000;
const PROP: u64 = 0x4001_0000;

struct Mem { base: u64, bytes: Vec<u8> }
impl GuestMem for Mem {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        let o = match gpa.checked_sub(self.base) { Some(o) => o as usize, None => return false };
        if o + buf.len() > self.bytes.len() { return false; }
        buf.copy_from_slice(&self.bytes[o..o + buf.len()]);
        true
    }
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        let o = match gpa.checked_sub(self.base) { Some(o) => o as usize, None => return false };
        if o + buf.len() > self.bytes.len() { return false; }
        self.bytes[o..o + buf.len()].copy_from_slice(buf);
        true
    }
}
fn mem() -> Mem { Mem { base: QUEUE, bytes: vec![0; 0x8_0000] } }

fn gic(vcpus: usize) -> Vgic {
    let mut g = Vgic::new(Version::V3, 96, vcpus);
    g.its = Some(Its::new());
    g.attr_set(GRP_ADDR, V3_ADDR_DIST, &mut { DIST }).unwrap();
    g.attr_set(GRP_ADDR, V3_ADDR_REDIST, &mut { REDIST }).unwrap();
    g.attr_set(GRP_CTRL, CTRL_INIT, &mut 0).unwrap();
    let mut m = mem();
    g.its_attr_access(GRP_ADDR, 4, &mut { ITS }, true, &mut m).unwrap();
    g
}
fn w(g: &mut Vgic, m: &mut Mem, gpa: u64, len: usize, v: u64) {
    let mut v = v;
    assert!(g.mmio_mem(0, gpa, len, true, &mut v, m), "write {gpa:#x}");
}
fn r(g: &mut Vgic, gpa: u64, len: usize) -> u64 {
    let mut v = 0;
    assert!(g.mmio_mem(0, gpa, len, false, &mut v, &mut NoMem), "read {gpa:#x}");
    v
}
fn put(m: &mut Mem, slot: usize, c: [u64; 4]) {
    for (i, q) in c.iter().enumerate() { let o = (QUEUE - m.base) as usize + slot * 32 + i * 8; m.bytes[o..o + 8].copy_from_slice(&q.to_le_bytes()); }
}

/// Bring the ITS up (queue 4 KiB at QUEUE, property table at PROP, LPIs on) and run `cmds`.
fn run(g: &mut Vgic, m: &mut Mem, cmds: &[[u64; 4]]) {
    w(g, m, DIST, 4, 2);
    w(g, m, REDIST + 0x70, 8, PROP | 15);
    for v in 0..g.nr_vcpus as u64 { w(g, m, REDIST + v * 0x2_0000, 4, 1); }
    w(g, m, ITS + 0x80, 8, QUEUE | 1u64 << 63); // size 0 => one page
    w(g, m, ITS, 4, 1);
    let first = r(g, ITS + 0x90, 8) as usize / 32;
    for (i, c) in cmds.iter().enumerate() { put(m, first + i, *c); }
    w(g, m, ITS + 0x88, 8, ((first + cmds.len()) * 32) as u64);
}
fn cmd(op: u64, dev: u64, d1: u64, d2: u64) -> [u64; 4] { [op | dev << 32, d1, d2, 0] }
fn setup(g: &mut Vgic, m: &mut Mem, eid: u64, intid: u64, vcpu: u64) {
    m.bytes[(PROP - QUEUE) as usize + (intid - 8192) as usize] = 0xa1; // prio 0xa0, enabled
    run(g, m, &[
        cmd(0x08, 5, 7, 1 << 63 | 0x1000),                 // MAPD dev 5, 8 events
        cmd(0x09, 0, 0, 1 << 63 | vcpu << 16 | 3),          // MAPC icid 3 -> vcpu
        cmd(0x0a, 5, eid | intid << 32, 3),                 // MAPTI
        cmd(0x05, 0, 0, 0),                                 // SYNC
    ]);
}

#[test]
fn identification_and_lpi_bits() {
    let mut g = gic(2);
    assert_eq!(r(&mut g, DIST + 4, 4) as u32 >> 17 & 1, 1); // GICD_TYPER.LPIS
    assert_eq!(r(&mut g, DIST + 4, 4) as u32 >> 19 & 0x1f, 15);
    assert_eq!(r(&mut g, REDIST + 8, 8) & 1, 1); // GICR_TYPER.PLPIS
    assert_eq!(r(&mut g, ITS + 8, 8) & 1, 1);
    assert_eq!(r(&mut g, ITS, 4) >> 31, 1); // quiescent
    assert_eq!(r(&mut g, ITS + 0x100, 8) >> 56 & 7, 1); // BASER0 = devices
    assert_eq!(r(&mut g, ITS + 0x108, 8) >> 56 & 7, 4); // BASER1 = collections
    assert_eq!(r(&mut g, ITS + 0xffe8, 4), 0x3b);
}

#[test]
fn no_its_keeps_old_typer() {
    let mut g = Vgic::new(Version::V3, 96, 1);
    g.attr_set(GRP_ADDR, V3_ADDR_DIST, &mut { DIST }).unwrap();
    g.attr_set(GRP_ADDR, V3_ADDR_REDIST, &mut { REDIST }).unwrap();
    g.attr_set(GRP_CTRL, CTRL_INIT, &mut 0).unwrap();
    assert_eq!(r(&mut g, DIST + 4, 4) as u32 >> 17 & 1, 0);
    assert_eq!(r(&mut g, REDIST + 8, 8) & 1, 0);
}

#[test]
fn mapti_msi_delivers_through_lr() {
    let mut g = gic(2);
    let mut m = mem();
    setup(&mut g, &mut m, 2, 8200, 1);
    assert_eq!(r(&mut g, ITS + 0x90, 8), 4 * 32); // all four commands consumed
    assert!(!g.pending(1));
    let kicks = g.its_msi(5, 2).unwrap();
    assert_eq!(kicks, 1 << 1);
    assert!(g.pending(1) && !g.pending(0));
    let mut lrs = [0u64; 4];
    g.flush(1, &mut lrs, &V3Codec);
    let e = V3Codec.decode(lrs[0]);
    assert_eq!((e.intid, e.prio, e.pending, e.group1), (8200, 0xa0, true, true));
    // The guest takes it: LR retires, nothing pending afterwards.
    g.fold(1, &[0; 4], 0xf, &V3Codec);
    assert!(!g.pending(1));
}

#[test]
fn unlisted_pending_lpi_is_relatched() {
    let mut g = gic(1);
    let mut m = mem();
    setup(&mut g, &mut m, 0, 9000, 0);
    g.its_msi(5, 0).unwrap();
    let mut lrs = [0u64; 2];
    g.flush(0, &mut lrs, &V3Codec);
    assert!(!g.pending(0)); // in an LR now
    g.fold(0, &lrs, 0x2, &V3Codec); // vCPU left before taking it
    assert!(g.pending(0));
}

#[test]
fn disabled_lpi_and_inv() {
    let mut g = gic(1);
    let mut m = mem();
    setup(&mut g, &mut m, 1, 8300, 0);
    m.bytes[(PROP - QUEUE) as usize + (8300 - 8192)] = 0xa0; // clear the enable bit
    run_more(&mut g, &mut m, &[cmd(0x0c, 5, 1, 0)]); // INV
    g.its_msi(5, 1).unwrap();
    assert!(!g.pending(0)); // pending but disabled
    m.bytes[(PROP - QUEUE) as usize + (8300 - 8192)] = 0xa1;
    run_more(&mut g, &mut m, &[[0x0d, 0, 3, 0]]); // INVALL icid 3
    assert!(g.pending(0));
}

fn run_more(g: &mut Vgic, m: &mut Mem, cmds: &[[u64; 4]]) {
    let at = r(g, ITS + 0x90, 8) as usize / 32;
    for (i, c) in cmds.iter().enumerate() { put(m, at + i, *c); }
    w(g, m, ITS + 0x88, 8, ((at + cmds.len()) * 32) as u64);
}

#[test]
fn movi_clear_int_discard() {
    let mut g = gic(2);
    let mut m = mem();
    setup(&mut g, &mut m, 0, 8192, 0);
    run_more(&mut g, &mut m, &[
        cmd(0x09, 0, 0, 1 << 63 | 1 << 16 | 4), // MAPC icid 4 -> vcpu 1
        cmd(0x03, 5, 0, 0),                      // INT
    ]);
    assert!(g.pending(0));
    run_more(&mut g, &mut m, &[cmd(0x04, 5, 0, 0)]); // CLEAR
    assert!(!g.pending(0));
    run_more(&mut g, &mut m, &[cmd(0x03, 5, 0, 0), cmd(0x01, 5, 0, 4)]); // INT, MOVI -> icid 4 (vcpu 1)
    assert!(g.pending(1) && !g.pending(0));
    run_more(&mut g, &mut m, &[[0x0e, 0, 1 << 16, 0 << 16]]); // MOVALL vcpu1 -> vcpu0
    assert!(g.pending(0) && !g.pending(1));
    run_more(&mut g, &mut m, &[cmd(0x0f, 5, 0, 0)]); // DISCARD
    assert!(!g.pending(0));
    assert!(g.its_msi(5, 0).is_err());
}

#[test]
fn bad_mappings_are_ignored_and_reset_clears() {
    let mut g = gic(1);
    let mut m = mem();
    run(&mut g, &mut m, &[
        cmd(0x0a, 9, 0 | 8200 << 32, 3), // MAPTI on an unmapped device
        cmd(0x08, 9, 1, 1 << 63),        // MAPD ok
        cmd(0x0a, 9, 0 | 8200 << 32, 3), // MAPTI: collection 3 unmapped
        cmd(0x09, 0, 0, 1 << 63 | 5 << 16 | 3), // MAPC to a vCPU that does not exist
        cmd(0x0a, 9, 7 | 8200 << 32, 3), // event id 7 >= 4 events
    ]);
    assert!(g.its_msi(9, 0).is_err() && g.its_msi(9, 7).is_err());
    setup(&mut g, &mut m, 0, 8200, 0);
    assert!(g.its_msi(5, 0).is_ok());
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESET, &mut 0, true, &mut NoMem).unwrap();
    assert!(g.its_msi(5, 0).is_err() && !g.pending(0));
}

#[test]
fn attrs() {
    let mut g = gic(1);
    assert!(Vgic::its_attr_has(GRP_ITS_REGS, 0x80).is_ok());
    assert!(Vgic::its_attr_has(GRP_ITS_REGS, 0x84).is_err());
    assert!(Vgic::its_attr_has(GRP_ADDR, V3_ADDR_DIST).is_err());
    let mut v = 0;
    g.its_attr_access(GRP_ADDR, 4, &mut v, false, &mut NoMem).unwrap();
    assert_eq!(v, ITS);
    assert!(g.its_attr_access(GRP_ADDR, 4, &mut { ITS + 0x20000 }, true, &mut NoMem).is_err()); // already set
    // A saved CBASER/CWRITER pair restores through the register attribute.
    g.its_attr_access(GRP_ITS_REGS, 0x80, &mut { QUEUE | 1 << 63 }, true, &mut NoMem).unwrap();
    g.its_attr_access(GRP_ITS_REGS, 0x80, &mut v, false, &mut NoMem).unwrap();
    assert_eq!(v, QUEUE | 1 << 63);
}

const DEVTAB: u64 = QUEUE + 0x2_0000;
const COLTAB: u64 = QUEUE + 0x3_0000;
const ITT: u64 = QUEUE + 0x4_0000;
const PEND: u64 = QUEUE + 0x5_0000;

#[test]
fn dte_ite_cte_encodings() {
    // Bit positions from vgic-its.c: DTE valid 63 | next 62:49 | ITT>>8 at 48:5 | size 4:0.
    let d = dte_encode(3, 0x4_0100, 4);
    assert_eq!(d, 1 << 63 | 3 << 49 | (0x4_0100u64 >> 8) << 5 | 3);
    assert_eq!(dte_decode(d), (true, 3, 0x4_0100, 4));
    assert_eq!(dte_decode(0).0, false);
    assert_eq!(dte_decode(dte_encode(1 << 20, 0x100, 1)).1, 0x3fff); // clamped to the field
    let i = ite_encode(2, 8200, 3);
    assert_eq!(i, 2 << 48 | 8200 << 16 | 3);
    assert_eq!(ite_decode(i), (2, 8200, 3));
    let c = cte_encode(1, 3);
    assert_eq!(c, 1 << 63 | 1 << 16 | 3);
    assert_eq!(cte_decode(c), (true, 1, 3));
    assert!(!cte_decode(0).0);
}

fn tables_up(g: &mut Vgic, m: &mut Mem) {
    // Device table: 1 page of 64K at DEVTAB, flat; collection table at COLTAB.
    w(g, m, ITS + 0x100, 8, 1 << 63 | DEVTAB);
    w(g, m, ITS + 0x108, 8, 1 << 63 | COLTAB);
    w(g, m, REDIST + 0x78, 8, PEND);
    w(g, m, REDIST + 0x2_0000 + 0x78, 8, PEND + 0x4000);
}

fn populate(g: &mut Vgic, m: &mut Mem) {
    for (intid, eid) in [(8200u64, 2u64), (8300, 5)] { m.bytes[(PROP - QUEUE) as usize + (intid - 8192) as usize] = 0xa1; let _ = eid; }
    run(g, m, &[
        cmd(0x08, 5, 7, 1 << 63 | ITT),
        cmd(0x08, 9, 3, 1 << 63 | (ITT + 0x1000)),
        cmd(0x09, 0, 0, 1 << 63 | 1 << 16 | 3),
        cmd(0x09, 0, 0, 1 << 63 | 0 << 16 | 4),
        cmd(0x0a, 5, 2 | 8200 << 32, 3),
        cmd(0x0a, 5, 5 | 8300 << 32, 4),
        cmd(0x0a, 9, 1 | 8200 << 32 | 0, 3),
    ]);
}

#[test]
fn save_restore_tables_roundtrip() {
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m);
    // dev 9 / event 1 re-maps LPI 8200; keep one LPI per event for the check below.
    g.its_msi(5, 5).unwrap(); // LPI 8300 pending on vcpu 0
    g.its_attr_access(GRP_CTRL, CTRL_ITS_SAVE_TABLES, &mut 0, true, &mut m).unwrap();
    g.save_pending_tables(&mut m).unwrap();
    // Raw layout: DTE 5 -> next offset 4 (to dev 9), DTE 9 last, ITE 2 -> next 3.
    let rd = |m: &Mem, gpa: u64| u64::from_le_bytes(m.bytes[(gpa - QUEUE) as usize..][..8].try_into().unwrap());
    assert_eq!(rd(&m, DEVTAB + 5 * 8), dte_encode(4, ITT, 8));
    assert_eq!(rd(&m, DEVTAB + 9 * 8), dte_encode(0, ITT + 0x1000, 4));
    assert_eq!(rd(&m, ITT + 2 * 8), ite_encode(3, 8200, 3));
    assert_eq!(rd(&m, ITT + 5 * 8), ite_encode(0, 8300, 4));
    assert_eq!(rd(&m, COLTAB), cte_encode(1, 3));
    assert_eq!(rd(&m, COLTAB + 8), cte_encode(0, 4));
    assert_eq!(rd(&m, COLTAB + 16), 0);
    assert_eq!(m.bytes[(PEND - QUEUE) as usize + 8300 / 8] >> (8300 % 8) & 1, 1); // vcpu 0's table
    assert_eq!(m.bytes[(PEND + 0x4000 - QUEUE) as usize + 8200 / 8] >> (8200 % 8) & 1, 0);

    // Reset (model wiped), restore, and the same MSI reaches the same LPI.
    w(&mut g, &mut m, REDIST, 4, 0); // EnableLPIs off
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESET, &mut 0, true, &mut m).unwrap();
    assert!(g.its_msi(5, 2).is_err());
    tables_up(&mut g, &mut m);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).unwrap();
    w(&mut g, &mut m, ITS, 4, 1);
    assert!(!g.pending(0)); // pending is only read on EnableLPIs
    w(&mut g, &mut m, REDIST, 4, 1);
    assert!(g.pending(0), "saved pending LPI 8300 read from PENDBASER");
    let mut lrs = [0u64; 4];
    g.flush(0, &mut lrs, &V3Codec);
    assert_eq!(V3Codec.decode(lrs[0]).intid, 8300);
    g.fold(0, &[0; 4], 0xf, &V3Codec);
    assert!(!g.pending(0));
    let k = g.its_msi(5, 2).unwrap(); // dev 5 event 2 -> LPI 8200 on collection 3 = vcpu 1
    assert!(k & 2 != 0);
    g.flush(1, &mut lrs, &V3Codec);
    assert_eq!(V3Codec.decode(lrs[0]).intid, 8200);
}

fn map_dev(g: &mut Vgic, m: &mut Mem, dev: u64, size: u64) {
    run(g, m, &[cmd(0x08, dev, size, 1 << 63 | ITT)]);
}

#[test]
fn mapd_rejects_oversized_ids() {
    let mut g = gic(1);
    let mut m = mem();
    // Event-ID bits > 16 (size field 16 => 17 bits) are refused; 16 bits are fine.
    map_dev(&mut g, &mut m, 5, 16);
    assert!(g.its_msi(5, 0).is_err()); // not mapped (no ITE) but check device absence via MAPTI below
    run(&mut g, &mut m, &[cmd(0x09, 0, 0, 1 << 63 | 3), cmd(0x0a, 5, 70000 | 8200 << 32, 3)]);
    assert!(g.its_msi(5, 70000).is_err(), "17-bit device not created");
    run(&mut g, &mut m, &[cmd(0x08, 6, 15, 1 << 63 | ITT), cmd(0x0a, 6, 65535 | 8201 << 32, 3)]);
    assert!(g.its_msi(6, 65535).is_ok(), "16-bit device accepted");
    // DeviceID beyond the advertised Devbits (and beyond the 64K flat table) is refused.
    run(&mut g, &mut m, &[cmd(0x08, 0x1_0005, 3, 1 << 63 | ITT), cmd(0x0a, 0x1_0005, 0 | 8202 << 32, 3)]);
    assert!(g.its_msi(0x1_0005, 0).is_err() && g.its_msi(5, 0).is_err());
    // Table smaller than the DeviceID: one 64K page holds 8192 entries.
    run(&mut g, &mut m, &[cmd(0x08, 9000, 3, 1 << 63 | ITT), cmd(0x0a, 9000, 0 | 8203 << 32, 3)]);
    assert!(g.its_msi(9000, 0).is_err());
    assert_eq!((r(&mut g, ITS + 0x8, 8) >> 13) & 0x1f, 15); // Devbits stays consistent
    assert_eq!((r(&mut g, ITS + 0x8, 8) >> 8) & 0x1f, 15); // IDbits
}

#[test]
fn restore_rejects_oversized_ids_and_leaves_no_state() {
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    let put64 = |m: &mut Mem, gpa: u64, v: u64| m.bytes[(gpa - QUEUE) as usize..][..8].copy_from_slice(&v.to_le_bytes());
    put64(&mut m, COLTAB, cte_encode(0, 3));
    put64(&mut m, DEVTAB + 5 * 8, dte_encode(0, ITT, 17)); // 17 event-ID bits
    assert!(g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).is_err());
    assert!(g.its_msi(5, 0).is_err());
    // A valid DTE past the advertised DeviceID range: 16 pages of table, device 0x10000.
    let mut g = gic(2);
    let mut m = mem();
    let big = QUEUE + 0x10_0000;
    m.bytes.resize(0x30_0000, 0);
    w(&mut g, &mut m, ITS + 0x100, 8, 1 << 63 | big | 15);
    w(&mut g, &mut m, ITS + 0x108, 8, 1 << 63 | COLTAB);
    put64(&mut m, COLTAB, cte_encode(0, 3));
    put64(&mut m, big + 0x10000 * 8, dte_encode(0, ITT, 3));
    assert_eq!(g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m), Err(EINVAL));
    // A failure after a good device leaves nothing behind.
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    put64(&mut m, COLTAB, cte_encode(0, 3));
    put64(&mut m, DEVTAB + 5 * 8, dte_encode(9 - 5, ITT, 3));
    put64(&mut m, DEVTAB + 9 * 8, dte_encode(0, ITT + 0x1000, 17));
    put64(&mut m, ITT + 2 * 8, ite_encode(0, 8200, 3));
    w(&mut g, &mut m, ITS, 4, 1);
    assert!(g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).is_err());
    assert!(g.its_msi(5, 2).is_err());
}

#[test]
fn baser_page_size_is_forced_to_64k() {
    let mut g = gic(2);
    let mut m = mem();
    // Guest tries 4K pages (field 0) and 16K (1); both read back as 64K (2).
    for ps in [0u64, 1] {
        w(&mut g, &mut m, ITS + 0x100, 8, 1 << 63 | DEVTAB | ps << 8);
        assert_eq!((r(&mut g, ITS + 0x100, 8) >> 8) & 3, 2);
        w(&mut g, &mut m, ITS + 0x108, 8, 1 << 63 | COLTAB | ps << 8);
        assert_eq!((r(&mut g, ITS + 0x108, 8) >> 8) & 3, 2);
    }
}

#[test]
fn unmap_zeroes_guest_tables_and_restore_stops_after_last() {
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_SAVE_TABLES, &mut 0, true, &mut m).unwrap();
    let rd = |m: &Mem, gpa: u64| u64::from_le_bytes(m.bytes[(gpa - QUEUE) as usize..][..8].try_into().unwrap());
    assert_ne!(rd(&m, ITT + 5 * 8), 0);
    run_more(&mut g, &mut m, &[cmd(0x0f, 5, 5, 0)]); // DISCARD dev 5 event 5
    assert_eq!(rd(&m, ITT + 5 * 8), 0, "DISCARD clears the guest ITE");
    run_more(&mut g, &mut m, &[cmd(0x08, 9, 3, 0 | ITT + 0x1000)]); // MAPD V=0
    assert_eq!(rd(&m, DEVTAB + 9 * 8), 0, "MAPD V=0 clears the guest DTE");
    assert_eq!(rd(&m, ITT + 0x1000 + 8), 0);
    // Restore from the cleared tables must not bring dev 9 / event 5 back.
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESET, &mut 0, true, &mut m).unwrap();
    tables_up(&mut g, &mut m);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).unwrap();
    w(&mut g, &mut m, ITS, 4, 1);
    assert!(g.its_msi(9, 1).is_err() && g.its_msi(5, 5).is_err());
    assert!(g.its_msi(5, 2).is_ok());
}

#[test]
fn restore_after_redist_enable_delivers_saved_pending_lpi() {
    // QEMU order: GICR_CTLR.EnableLPIs=1 first, then RESTORE_TABLES.
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m);
    g.its_msi(5, 5).unwrap();
    g.its_attr_access(GRP_CTRL, CTRL_ITS_SAVE_TABLES, &mut 0, true, &mut m).unwrap();
    g.save_pending_tables(&mut m).unwrap();
    w(&mut g, &mut m, REDIST, 4, 0);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESET, &mut 0, true, &mut m).unwrap();
    tables_up(&mut g, &mut m);
    w(&mut g, &mut m, REDIST + 0x70, 8, PROP | 15);
    w(&mut g, &mut m, REDIST, 4, 1); // enable first: no LPIs exist yet
    w(&mut g, &mut m, ITS, 4, 1);    // any later mmio_mem runs the (empty) deferred sync
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).unwrap();
    assert!(g.pending(0), "LPI 8300 created by restore reads its pending bit");
}

#[test]
fn ptz_skips_enable_sync_but_not_lpi_add() {
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m); // LPI 8300 on vcpu 0, nothing pending yet
    assert!(!g.pending(0));
    m.bytes[(PEND - QUEUE) as usize + 8300 / 8] = 1 << (8300 % 8);
    // EnableLPIs 0 -> 1 with PTZ set: the table is not read.
    w(&mut g, &mut m, REDIST, 4, 0);
    w(&mut g, &mut m, REDIST + 0x78, 8, PEND | 1 << 62);
    w(&mut g, &mut m, REDIST, 4, 1);
    w(&mut g, &mut m, ITS, 4, 1);
    assert!(!g.pending(0), "PTZ: enable sync skipped");
    // Without PTZ the same transition reads it.
    w(&mut g, &mut m, REDIST, 4, 0);
    w(&mut g, &mut m, REDIST + 0x78, 8, PEND);
    w(&mut g, &mut m, REDIST, 4, 1);
    w(&mut g, &mut m, ITS, 4, 1);
    assert!(g.pending(0));
    // MAPTI of a new LPI with PTZ set still reads its bit (Linux vgic_add_lpi).
    g.fold(0, &[0; 4], 0xf, &V3Codec);
    let mut lrs = [0u64; 4];
    g.flush(0, &mut lrs, &V3Codec);
    g.fold(0, &[0; 4], 0xf, &V3Codec);
    assert!(!g.pending(0));
    m.bytes[(PROP - QUEUE) as usize + (8400 - 8192)] = 0xa1;
    m.bytes[(PEND - QUEUE) as usize + 8400 / 8] = 1 << (8400 % 8);
    w(&mut g, &mut m, REDIST + 0x78, 8, PEND | 1 << 62);
    run_more(&mut g, &mut m, &[cmd(0x0a, 5, 7 | 8400 << 32, 4)]);
    w(&mut g, &mut m, ITS, 4, 1);
    assert!(g.pending(0));
}

#[test]
fn msi_to_unmapped_collection_does_not_latch() {
    let mut g = gic(2);
    let mut m = mem();
    setup(&mut g, &mut m, 2, 8200, 1);
    run_more(&mut g, &mut m, &[cmd(0x09, 0, 0, 3)]); // MAPC V=0
    assert_eq!(g.its_msi(5, 2), Err(kvm::irqfd::ENOENT));
    assert!(!g.pending(1));
    run_more(&mut g, &mut m, &[cmd(0x09, 0, 0, 1 << 63 | 1 << 16 | 3), cmd(0x05, 0, 0, 0)]); // MAPC again
    assert!(!g.pending(1), "the early MSI must not be delivered by a later MAPC");
}

#[test]
fn msi_ebusy_when_its_or_lpis_disabled() {
    let mut g = gic(2);
    let mut m = mem();
    setup(&mut g, &mut m, 2, 8200, 1);
    w(&mut g, &mut m, REDIST + 0x2_0000, 4, 0); // vcpu 1: EnableLPIs = 0
    assert_eq!(g.its_msi(5, 2), Err(abi_shim::EBUSY));
    w(&mut g, &mut m, REDIST + 0x2_0000, 4, 1);
    assert!(g.its_msi(5, 2).is_ok());
    w(&mut g, &mut m, ITS, 4, 0); // GITS_CTLR.Enabled = 0
    assert_eq!(g.its_msi(5, 2), Err(abi_shim::EBUSY));
}

#[test]
fn translation_frame_reads_zero_and_writes_are_ignored() {
    let mut g = gic(2);
    let mut m = mem();
    setup(&mut g, &mut m, 2, 8200, 1);
    let mut v = 0xdead_beef_u64;
    assert!(g.mmio_mem(0, ITS + 0x1_0040, 4, false, &mut v, &mut NoMem));
    assert_eq!(v, 0);
    let mut v = 2u64;
    assert!(g.mmio_mem(0, ITS + 0x1_0040, 4, true, &mut v, &mut m));
    assert!(!g.pending(1));
}

#[test]
fn iidr_restore_write_does_not_enable_and_qemu_order_restores() {
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_SAVE_TABLES, &mut 0, true, &mut m).unwrap();
    g.save_pending_tables(&mut m).unwrap();

    // Fresh vGIC, QEMU's post-load order: IIDR, CBASER, CREADR, CWRITER, BASER[n], RESTORE_TABLES, CTLR.
    let mut g = gic(2);
    let mut v = 0x0200_143bu64;
    g.its_attr_access(GRP_ITS_REGS, 0x4, &mut v, true, &mut m).unwrap();
    let mut c = 0;
    g.its_attr_access(GRP_ITS_REGS, 0x0, &mut c, false, &mut m).unwrap();
    assert_eq!(c & 1, 0, "IIDR write must not enable the ITS");
    for (off, val) in [(0x80u64, QUEUE | 1 << 63), (0x90, 0), (0x88, 0), (0x100, 1 << 63 | DEVTAB), (0x108, 1 << 63 | COLTAB)] {
        g.its_attr_access(GRP_ITS_REGS, off, &mut { val }, true, &mut m).unwrap();
        let mut rb = 0;
        g.its_attr_access(GRP_ITS_REGS, off, &mut rb, false, &mut m).unwrap();
        if off == 0x80 { assert_eq!(rb, val, "CBASER readback"); }
        if off == 0x100 || off == 0x108 { assert_eq!(rb & 0xffff_ffff_f000, val & 0xffff_ffff_f000, "BASER{off:#x} readback"); }
    }
    w(&mut g, &mut m, REDIST + 0x78, 8, PEND);
    w(&mut g, &mut m, REDIST + 0x2_0000 + 0x78, 8, PEND + 0x4000);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).unwrap();
    g.its_attr_access(GRP_ITS_REGS, 0x0, &mut { 1 }, true, &mut m).unwrap();
    w(&mut g, &mut m, REDIST, 4, 1);
    w(&mut g, &mut m, REDIST + 0x2_0000, 4, 1);
    g.its_msi(5, 2).unwrap();
    g.its_msi(5, 5).unwrap();
    g.its_msi(9, 1).unwrap();
}

/// A page-sized window repeated over all of guest memory, so that every address is readable (contents: `page`).
struct Everywhere { page: Vec<u8> }
impl GuestMem for Everywhere {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        let o = (gpa & 0xfff) as usize;
        buf.copy_from_slice(&self.page[o..o + buf.len()]);
        true
    }
    fn write(&mut self, _gpa: u64, _buf: &[u8]) -> bool { true }
}

#[test]
fn invall_reads_the_property_table() {
    let mut g = gic(2);
    let mut m = mem();
    setup(&mut g, &mut m, 1, 8192 + 700, 1);
    m.bytes[(PROP - QUEUE) as usize + 700] = 0x40; // disabled, priority 0x40
    run(&mut g, &mut m, &[cmd(0x0d, 0, 0, 3)]);
    assert!(!g.lpis[&8892].irq.enabled);
    assert_eq!(g.lpis[&8892].irq.prio, 0x40);
    m.bytes[(PROP - QUEUE) as usize + 700] = 0x81;
    run(&mut g, &mut m, &[cmd(0x0d, 0, 0, 3)]);
    assert!(g.lpis[&8892].irq.enabled);
    assert_eq!(g.lpis[&8892].irq.prio, 0x80);
}

#[test]
fn guest_cannot_move_creadr() {
    let mut g = gic(1);
    let mut m = mem();
    setup(&mut g, &mut m, 0, 8200, 0);
    w(&mut g, &mut m, ITS + 0x90, 8, 0);
    assert_eq!(r(&mut g, ITS + 0x90, 8), 4 * 32);
    // save/restore does
    g.its_attr_access(GRP_ITS_REGS, 0x90, &mut 0x40, true, &mut NoMem).unwrap();
    assert_eq!(r(&mut g, ITS + 0x90, 8), 0x40);
}

#[test]
fn a_long_command_queue_runs_in_bounded_passes() {
    let mut g = gic(1);
    let mut m = mem();
    setup(&mut g, &mut m, 0, 8200, 0);
    // 20000 mapped LPIs make every command expensive: 126 INVALLs do not fit in one pass.
    for i in 0..20000u32 { g.lpis.insert(10000 + i, Lpi { irq: g.lpis[&8200].irq, vcpu: 0 }); }
    let first = r(&mut g, ITS + 0x90, 8) as usize / 32;
    for i in 0..120 { put(&mut m, first + i, cmd(0x0d, 0, 0, 3)); }
    let end = ((first + 120) * 32) as u64;
    w(&mut g, &mut m, ITS + 0x88, 8, end);
    assert!(g.its_queued());
    let mut last = r(&mut g, ITS + 0x90, 8);
    assert!(last > first as u64 * 32 && last < end);
    let mut passes = 1;
    while g.its_step(&mut m) {
        let now = r(&mut g, ITS + 0x90, 8);
        assert!(now > last && (now - last) / 32 <= (ITS_PASS_WORK / 20000 + 1) as u64);
        last = now;
        passes += 1;
    }
    assert!(passes >= 10, "{passes}");
    assert_eq!(r(&mut g, ITS + 0x90, 8), end);
}

#[test]
fn an_unreadable_queue_stops_until_the_next_doorbell() {
    let mut g = gic(1);
    let mut m = mem();
    setup(&mut g, &mut m, 0, 8200, 0);
    let mut v = 5 * 32u64;
    assert!(g.mmio_mem(0, ITS + 0x88, 8, true, &mut v, &mut NoMem));
    assert!(!g.its_queued(), "must not be retried for ever");
    assert_eq!(r(&mut g, ITS + 0x90, 8), 4 * 32);
    put(&mut m, 4, cmd(0x05, 0, 0, 0));
    w(&mut g, &mut m, ITS + 0x88, 8, 5 * 32);
    assert_eq!(r(&mut g, ITS + 0x90, 8), 5 * 32);
}

#[test]
fn event_mappings_are_limited() {
    let mut g = gic(1);
    let mut m = mem();
    setup(&mut g, &mut m, 0, 8200, 0);
    // Two devices with 2^16 events each, every event mapped to the same LPI.
    run(&mut g, &mut m, &[cmd(0x08, 6, 15, 1 << 63 | 0x1000), cmd(0x08, 7, 15, 1 << 63 | 0x1000)]);
    let mut done = 0u64;
    for dev in [6u64, 7] {
        for eid in 0..65536u64 / 100 {
            let cmds: Vec<[u64; 4]> = (0..100).map(|k| cmd(0x0a, dev, (eid * 100 + k) | 8300 << 32, 3)).collect();
            w(&mut g, &mut m, ITS, 4, 0);
            w(&mut g, &mut m, ITS + 0x80, 8, QUEUE | 1u64 << 63); // queue back to slot 0
            for (i, c) in cmds.iter().enumerate() { put(&mut m, i, *c); }
            w(&mut g, &mut m, ITS + 0x88, 8, 100 * 32);
            w(&mut g, &mut m, ITS, 4, 1);
            while g.its_step(&mut m) {}
            done += 100;
        }
    }
    assert!(done > MAX_ITES as u64);
    // The last event was not mapped: its MSI finds nothing. An early one still works.
    assert!(g.its_msi(7, 65499).is_err());
    assert!(g.its_msi(6, 5).is_ok());
    // Unmapping device 6 makes room again.
    run(&mut g, &mut m, &[cmd(0x08, 6, 15, 0), cmd(0x0a, 7, 65499 | 8301 << 32, 3)]);
    while g.its_step(&mut m) {}
    assert!(g.its_msi(7, 65499).is_ok());
}

#[test]
fn restore_of_endless_tables_is_refused() {
    let mut g = gic(1);
    let mut m = Everywhere { page: vec![0; 4096] };
    // Every device-table entry: valid, next = 1, 16 event-id bits, an ITT without a single used entry.
    for i in 0..256 { m.page[i * 8..i * 8 + 8].copy_from_slice(&dte_encode(1, 0x800, 16).to_le_bytes()); }
    g.its_attr_access(GRP_ITS_REGS, 0x100, &mut (1u64 << 63 | 0x4000_0000 | 7), true, &mut m).unwrap();
    assert_eq!(g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m), Err(EINVAL));
}

/// ITT of device 6 in the test below: 1024 events of 8 bytes.
const ITT2: u64 = QUEUE + 0x7_0000;

/// The vGIC state behind a "lock", and guest memory that must not be touched while it is held: an access can sleep.
struct Locked { g: Vgic, held: std::rc::Rc<std::cell::Cell<bool>> }
impl VgicCell for Locked {
    fn with<R>(&mut self, f: impl FnOnce(&mut Vgic) -> R) -> R {
        assert!(!self.held.replace(true), "nested");
        let r = f(&mut self.g);
        self.held.set(false);
        r
    }
}
struct Sleepy { m: Mem, held: std::rc::Rc<std::cell::Cell<bool>>, accesses: usize }
impl GuestMem for Sleepy {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool { assert!(!self.held.get()); self.accesses += 1; self.m.read(gpa, buf) }
    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool { assert!(!self.held.get()); self.accesses += 1; self.m.write(gpa, buf) }
}
impl Sleepy {
    fn count(&mut self) -> usize { core::mem::take(&mut self.accesses) }
}

#[test]
fn guest_memory_is_never_touched_under_the_lock() {
    let held = std::rc::Rc::new(std::cell::Cell::new(false));
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m); // device 5, LPIs on, queue running
    for i in 0..300u32 { m.bytes[(PROP - QUEUE) as usize + 1000 + i as usize] = 0xa1; }
    let mut g = Locked { g, held: held.clone() };
    let mut m = Sleepy { m, held, accesses: 0 };
    // Each batch of commands goes to the start of the queue.
    let queue = |g: &mut Locked, m: &mut Sleepy, cmds: &[[u64; 4]]| {
        for (i, c) in cmds.iter().enumerate() { put(&mut m.m, i, *c); }
        for (off, len, v) in [(0, 4, 0), (0x80, 8, QUEUE | 1u64 << 63), (0x88, 8, cmds.len() as u64 * 32), (0, 4, 1)] {
            assert!(g.mmio_mem(0, ITS + off, len, true, &mut { v }, m));
        }
        while g.its_step(m) {}
        assert!(m.count() >= cmds.len());
        assert_eq!(r(&mut g.g, ITS + 0x90, 8), cmds.len() as u64 * 32);
    };
    queue(&mut g, &mut m, &[cmd(0x08, 6, 9, 1 << 63 | ITT2)]); // MAPD dev 6, 1024 events
    let mapti: Vec<[u64; 4]> = (0..300u64).map(|e| cmd(0x0a, 6, e * 2 | (9192 + e) << 32, 4)).collect();
    for c in mapti.chunks(100) { queue(&mut g, &mut m, c); }
    let lpis = g.g.lpis.len();
    assert!(lpis >= 300);
    for i in 0..300 { m.m.bytes[(PROP - QUEUE) as usize + 1000 + i] = 0x81; }
    queue(&mut g, &mut m, &[cmd(0x0d, 0, 0, 4), cmd(0x0c, 6, 598, 0)]); // INVALL, INV
    assert!((9192..9492).all(|i| g.g.lpis[&i].irq.enabled && g.g.lpis[&i].irq.prio == 0x80));

    for e in 0..300 { g.g.its_msi(6, e * 2).unwrap(); }
    g.its_attr_access(GRP_CTRL, CTRL_ITS_SAVE_TABLES, &mut 0, true, &mut m).unwrap();
    assert!(m.count() > 300);
    g.save_pending_tables(&mut m).unwrap();
    assert!(m.count() >= 300);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESET, &mut 0, true, &mut m).unwrap();
    tables_up(&mut g.g, &mut m.m);
    g.its_attr_access(GRP_CTRL, CTRL_ITS_RESTORE_TABLES, &mut 0, true, &mut m).unwrap();
    assert!(m.count() > 300);
    assert_eq!(g.g.lpis.len(), lpis);
    assert!((9192..9492).all(|i| g.g.lpis[&i].irq.enabled && g.g.lpis[&i].irq.latch));
}

#[test]
fn an_msi_between_enable_and_table_read_is_kept() {
    let mut g = gic(2);
    let mut m = mem();
    tables_up(&mut g, &mut m);
    populate(&mut g, &mut m); // event 5 of device 5 -> LPI 8300 on vCPU 0
    w(&mut g, &mut m, REDIST, 4, 0);
    g.lpis.get_mut(&8300).unwrap().irq.latch = true; // left over from before
    assert!(g.mmio_state(0, REDIST, 4, true, &mut 1));
    assert!(g.its_work());
    assert!(!g.lpis[&8300].irq.latch, "the table replaces the old latch");
    g.its_msi(5, 5).unwrap();
    g.lpi_pending_sync(&mut m);
    assert!(!g.its_work());
    assert!(g.lpis[&8300].irq.latch);
}
