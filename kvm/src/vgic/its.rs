//! In-kernel GICv3 ITS model (the minimum Linux KVM provides) and the LPI state it feeds.
//!
//! The device/ITT/collection tables are kept here; SAVE/RESTORE_TABLES move them to and from guest
//! memory in Linux's ABI rev 0 layout (`vgic_its_save_tables_v0`), and the LPI pending bits go to
//! and from each redistributor's PENDBASER table. Guest memory is reached through `GuestMem` for the command queue and the
//! LPI property table. LPIs are ordinary `Irq`s keyed by INTID (>= 8192) so the LR flush/fold
//! machinery treats them like any edge interrupt.
use super::*;
use alloc::collections::BTreeMap;

pub const LPI_BASE: u32 = 8192;
/// ITS frame: control (64K) + translation (64K).
pub const ITS_REGION: u64 = 0x2_0000;
pub const GITS_TRANSLATER: u64 = 0x1_0040;
const LPI_ID_BITS: u32 = 16;
/// DeviceID width advertised in GITS_TYPER.Devbits (Linux VITS_TYPER_DEVBITS).
const DEV_ID_BITS: u32 = 16;
const ENOENT: i32 = 2;
const EFAULT: i32 = 14;
const ENOSPC: i32 = 28;
/// Event mappings one ITS holds. An LPI may be mapped by one event only, so a guest never needs more than
/// there are LPIs.
pub const MAX_ITES: usize = 1 << LPI_ID_BITS;
/// Work one pass over the command queue may do with the vGIC lock held, in LPIs looked at. Every command can walk
/// all mapped LPIs; the rest of the queue waits for the next pass.
pub const ITS_PASS_WORK: usize = 1 << 17;
/// Interrupt translation entries one RESTORE_TABLES reads at most.
const RESTORE_MAX_ITES_READ: u64 = 1 << 22;

pub trait GuestMem {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool;
    /// Write guest memory (SAVE_TABLES / SAVE_PENDING_TABLES). Default: not writable.
    fn write(&mut self, _gpa: u64, _buf: &[u8]) -> bool { false }
}
pub struct NoMem;

/// Reads single bytes of a guest table in ascending order, 512 at a time (a chunk never crosses a page, so it is
/// readable exactly when the byte is).
struct TableBytes { at: Option<u64>, ok: bool, buf: [u8; 512] }
impl TableBytes {
    fn new() -> Self { TableBytes { at: None, ok: false, buf: [0; 512] } }
    fn get(&mut self, mem: &mut dyn GuestMem, gpa: u64) -> Option<u8> {
        let chunk = gpa & !511;
        if self.at != Some(chunk) {
            self.ok = mem.read(chunk, &mut self.buf);
            self.at = Some(chunk);
        }
        if self.ok { Some(self.buf[(gpa & 511) as usize]) } else { None }
    }
}
impl GuestMem for NoMem {
    fn read(&mut self, _gpa: u64, _buf: &mut [u8]) -> bool { false }
}

pub struct Lpi {
    pub irq: Irq,
    /// Target vCPU (usize::MAX while its collection is unmapped).
    pub vcpu: usize,
}

#[derive(Clone, Copy)]
struct Ite { intid: u32, icid: u32 }

struct Dev { nevents: u32, itt_addr: u64, ites: BTreeMap<u32, Ite> }

pub struct Its {
    pub base: Option<u64>,
    pub inited: bool,
    enabled: bool,
    cbaser: u64,
    cwriter: u64,
    creadr: u64,
    baser: [u64; 8],
    devs: BTreeMap<u32, Dev>,
    colls: BTreeMap<u32, usize>,
    /// Entries in all `Dev::ites` together (at most `MAX_ITES`).
    nites: usize,
    /// The command at CREADR could not be read: wait for the next CWRITER/CTLR write.
    stalled: bool,
}

/// Read-only: entry size (52:48), type (58:56) and the page size (9:8, always 64K as `vgic_sanitise_its_baser`).
const BASER_RO: u64 = (0x1f << 48) | (7 << 56) | (3 << 8);
fn baser_reset(n: usize) -> u64 {
    // 64K pages; type 1 = device, 4 = collection; 8-byte entries.
    let ty = match n { 0 => 1u64, 1 => 4, _ => 0 };
    if ty == 0 { 0 } else { (ty << 56) | (7 << 48) | (2 << 8) }
}

impl Its {
    pub fn new() -> Self {
        let mut baser = [0u64; 8];
        for (n, b) in baser.iter_mut().enumerate() { *b = baser_reset(n); }
        Its { base: None, inited: false, enabled: false, cbaser: 0, cwriter: 0, creadr: 0, baser,
              devs: BTreeMap::new(), colls: BTreeMap::new(), nites: 0, stalled: false }
    }
    fn qsize(&self) -> u64 { ((self.cbaser & 0xff) + 1) * 4096 }
    /// Commands wait between CREADR and CWRITER and can be run.
    fn queued(&self) -> bool {
        self.enabled && !self.stalled && self.cbaser >> 63 != 0 && self.creadr != self.cwriter && self.cwriter < self.qsize()
    }
    /// Take device `dev` out of the table together with its events.
    fn dev_remove(&mut self, dev: u32) -> Option<Dev> {
        let d = self.devs.remove(&dev)?;
        self.nites -= d.ites.len();
        Some(d)
    }
}

impl Vgic {
    pub fn has_its(&self) -> bool { self.its.is_some() }

    fn prop_addr(&self) -> u64 { self.propbaser & 0x000f_ffff_ffff_f000 }

    /// Reload enable/priority of LPI `intid` from the property table.
    fn lpi_load_prop(&mut self, intid: u32, mem: &mut dyn GuestMem) {
        let idbits = (self.propbaser & 0x1f) as u32 + 1;
        let mut b = [0u8; 1];
        let ok = (intid - LPI_BASE) < (1u32 << idbits.min(31)) && self.prop_addr() != 0
            && mem.read(self.prop_addr() + (intid - LPI_BASE) as u64, &mut b);
        if let Some(l) = self.lpis.get_mut(&intid) {
            l.irq.enabled = ok && b[0] & 1 != 0;
            l.irq.prio = b[0] & 0xfc;
        }
    }

    fn lpi_remove(&mut self, intid: u32) { self.lpis.remove(&intid); }

    fn lpi_add(&mut self, intid: u32, vcpu: usize, mem: &mut dyn GuestMem) {
        let mut irq = Irq::new();
        irq.group1 = true;
        irq.edge = true;
        // `vgic_add_lpi` -> `vgic_v3_lpi_sync_pending_status`: a new LPI picks up its pending bit
        // from a redistributor that already has LPIs enabled (QEMU restores the GIC before the ITS).
        // PTZ only gates the EnableLPIs sync, not this path.
        let mut pend = false;
        if vcpu < self.nr_vcpus && self.cpus[vcpu].lpi_en {
            let base = self.cpus[vcpu].pendbaser & 0x000f_ffff_ffff_0000;
            let mut b = [0u8; 1];
            if base != 0 && mem.read(base + (intid / 8) as u64, &mut b) { pend = b[0] >> (intid % 8) & 1 != 0; }
        }
        irq.latch = pend;
        self.lpis.insert(intid, Lpi { irq, vcpu });
        self.lpi_load_prop(intid, mem);
        if pend { self.kick_one(vcpu); }
    }

    /// Zero the guest-visible ITE of `eid` in ITT `itt` (best effort, as Linux clears it on unmap).
    fn zap_ite(mem: &mut dyn GuestMem, itt: u64, eid: u32) { let _ = mem.write(itt + eid as u64 * ESZ, &[0u8; 8]); }

    /// Translate (device, event) into the mapped LPI.
    fn its_lookup(&self, dev: u32, eid: u32) -> Option<Ite> {
        self.its.as_ref()?.devs.get(&dev)?.ites.get(&eid).copied()
    }

    /// MSI write (GITS_TRANSLATER semantics): raise the LPI mapped by (dev, eid).
    pub fn its_msi(&mut self, dev: u32, eid: u32) -> Result<KickMask, i32> {
        let its = self.its.as_ref().ok_or(abi_shim::EINVAL)?;
        if !its.enabled { return Err(abi_shim::EBUSY); }
        let ite = self.its_lookup(dev, eid).ok_or(ENOENT)?;
        // Linux `vgic_its_resolve_lpi`: an unmapped collection returns 0 without pending the LPI
        // (a later MAPC must not deliver it; reported as 0 like an unmapped event); a redistributor with LPIs off gives -EBUSY.
        let v = self.lpis.get(&ite.intid).ok_or(ENOENT)?.vcpu;
        if v >= self.nr_vcpus { return Err(ENOENT); }
        if !self.cpus[v].lpi_en { return Err(abi_shim::EBUSY); }
        if let Some(l) = self.lpis.get_mut(&ite.intid) { l.irq.latch = true; }
        self.kick_one(v);
        Ok(self.take_kicks())
    }

    fn its_cmd(&mut self, c: [u64; 4], mem: &mut dyn GuestMem) {
        let dev = (c[0] >> 32) as u32;
        let eid = c[1] as u32;
        let icid = (c[2] & 0xffff) as u32;
        match c[0] & 0xff {
            0x08 => { // MAPD
                let valid = c[2] >> 63 != 0;
                let bits = (c[1] & 0x1f) as u32 + 1;
                // E_ITS_MAPD_DEVICE_OOR / E_ITS_MAPD_ITTSIZE_OOR: the command is dropped.
                if dev as u64 >> DEV_ID_BITS != 0 { return; }
                let Some(dte) = self.dte_gpa(dev as u64, mem) else { return };
                if valid && bits > LPI_ID_BITS { return; }
                let nevents = 1u32 << bits.min(LPI_ID_BITS);
                if let Some(old) = self.its.as_mut().unwrap().dev_remove(dev) {
                    for (eid, ite) in old.ites.iter() { self.lpi_remove(ite.intid); Self::zap_ite(mem, old.itt_addr, *eid); }
                }
                if !valid { let _ = mem.write(dte, &[0u8; 8]); }
                if valid {
                    self.its.as_mut().unwrap().devs.insert(dev, Dev { nevents, itt_addr: c[2] & 0x000f_ffff_ffff_ff00, ites: BTreeMap::new() });
                }
            }
            0x09 => { // MAPC
                let target = ((c[2] >> 16) & 0xf_ffff_ffff) as usize;
                if c[2] >> 63 != 0 {
                    if target >= self.nr_vcpus { return; }
                    self.its.as_mut().unwrap().colls.insert(icid, target);
                    self.its_retarget(icid, target);
                    self.kick_all();
                } else {
                    self.its.as_mut().unwrap().colls.remove(&icid);
                    self.its_retarget(icid, usize::MAX);
                }
            }
            0x0a | 0x0b => { // MAPTI / MAPI
                let intid = if c[0] & 0xff == 0x0a { (c[1] >> 32) as u32 } else { eid };
                let Some(its) = self.its.as_ref() else { return };
                let Some(&target) = its.colls.get(&icid) else { return };
                let Some(d) = its.devs.get(&dev) else { return };
                if eid >= d.nevents || !(LPI_BASE..(1 << LPI_ID_BITS)).contains(&intid) { return; }
                let old = d.ites.get(&eid).copied();
                if old.is_none() && its.nites >= MAX_ITES { return; }
                if let Some(old) = old { self.lpi_remove(old.intid); }
                let its = self.its.as_mut().unwrap();
                if its.devs.get_mut(&dev).unwrap().ites.insert(eid, Ite { intid, icid }).is_none() { its.nites += 1; }
                self.lpi_add(intid, target, mem);
            }
            0x0f => { // DISCARD
                let gone = self.its.as_mut().unwrap().devs.get_mut(&dev).and_then(|d| d.ites.remove(&eid).map(|i| (i, d.itt_addr)));
                if let Some((ite, itt)) = gone {
                    self.its.as_mut().unwrap().nites -= 1;
                    self.lpi_remove(ite.intid);
                    Self::zap_ite(mem, itt, eid);
                }
            }
            0x03 => { // INT
                if let Some(ite) = self.its_lookup(dev, eid) {
                    if let Some(l) = self.lpis.get_mut(&ite.intid) {
                        l.irq.latch = true;
                        let v = l.vcpu;
                        if v < self.nr_vcpus { self.kick_one(v); }
                    }
                }
            }
            0x04 => { // CLEAR
                if let Some(ite) = self.its_lookup(dev, eid) {
                    if let Some(l) = self.lpis.get_mut(&ite.intid) { l.irq.latch = false; }
                }
            }
            0x0c => { // INV
                if let Some(ite) = self.its_lookup(dev, eid) {
                    self.lpi_load_prop(ite.intid, mem);
                    if let Some(v) = self.lpis.get(&ite.intid).map(|l| l.vcpu) {
                        if v < self.nr_vcpus { self.kick_one(v); }
                    }
                }
            }
            0x0d => { // INVALL
                let Some(&t) = self.its.as_ref().unwrap().colls.get(&icid) else { return };
                let (base, count) = (self.prop_addr(), 1u32 << ((self.propbaser & 0x1f) as u32 + 1).min(31));
                let mut tab = TableBytes::new();
                for (&intid, l) in self.lpis.iter_mut().filter(|(_, l)| l.vcpu == t) {
                    let n = intid - LPI_BASE;
                    let b = if n < count && base != 0 { tab.get(mem, base + n as u64) } else { None };
                    l.irq.enabled = b.map_or(false, |b| b & 1 != 0);
                    l.irq.prio = b.unwrap_or(0) & 0xfc;
                }
                self.kick_one(t);
            }
            0x01 => { // MOVI
                let its = self.its.as_ref().unwrap();
                let Some(&target) = its.colls.get(&icid) else { return };
                let Some(ite) = self.its_lookup(dev, eid) else { return };
                self.its.as_mut().unwrap().devs.get_mut(&dev).unwrap().ites.get_mut(&eid).unwrap().icid = icid;
                if let Some(l) = self.lpis.get_mut(&ite.intid) { l.vcpu = target; }
                self.kick_one(target);
            }
            0x0e => { // MOVALL
                let src = ((c[2] >> 16) & 0xf_ffff_ffff) as usize;
                let dst = ((c[3] >> 16) & 0xf_ffff_ffff) as usize;
                if src >= self.nr_vcpus || dst >= self.nr_vcpus { return; }
                for l in self.lpis.values_mut() { if l.vcpu == src { l.vcpu = dst; } }
                self.kick_one(dst);
            }
            _ => {} // SYNC (0x05) and unknown commands: nothing to do (commands run synchronously)
        }
    }

    /// Point every LPI of collection `icid` at `target` (usize::MAX = unmapped).
    fn its_retarget(&mut self, icid: u32, target: usize) {
        let Some(its) = self.its.as_ref() else { return };
        for i in its.devs.values().flat_map(|d| d.ites.values()).filter(|i| i.icid == icid) {
            if let Some(l) = self.lpis.get_mut(&i.intid) { l.vcpu = target; }
        }
    }

    /// Run the command queue from CREADR towards CWRITER, about `ITS_PASS_WORK` at a time (at least one command).
    /// Whoever holds the vGIC lock drops it between passes while `its_queued` says there is more.
    fn its_process(&mut self, mem: &mut dyn GuestMem) {
        let mut work = 0;
        while work < ITS_PASS_WORK {
            let Some(its) = self.its.as_mut().filter(|i| i.queued()) else { return };
            let mut raw = [0u8; 32];
            if !mem.read((its.cbaser & 0x000f_ffff_ffff_f000) + its.creadr, &mut raw) { its.stalled = true; return; }
            let mut c = [0u64; 4];
            for (i, w) in c.iter_mut().enumerate() { *w = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap()); }
            work += 1 + self.lpis.len() + self.its.as_ref().map_or(0, |i| i.nites);
            self.its_cmd(c, mem);
            let its = self.its.as_mut().unwrap();
            its.creadr = (its.creadr + 32) % its.qsize();
        }
    }

    /// The last pass stopped before the end of the command queue.
    pub fn its_queued(&self) -> bool { self.its.as_ref().map_or(false, |i| i.queued()) }

    /// One more pass over the command queue; true when commands are still left after it.
    pub fn its_step(&mut self, mem: &mut dyn GuestMem) -> bool {
        self.its_process(mem);
        self.its_queued()
    }

    pub(crate) fn its_rd32(&self, off: u64) -> u32 {
        let Some(its) = self.its.as_ref() else { return 0 };
        let hi = off & 4 != 0;
        let part = |v: u64| if hi { (v >> 32) as u32 } else { v as u32 };
        match off & !4 {
            0x0 if !hi => (its.enabled as u32) | 1 << 31, // CTLR: Enabled, Quiescent
            0x0 => self.dist_iidr(),                       // IIDR (0x4)
            0x8 => part(1 | 7 << 4 | ((LPI_ID_BITS as u64 - 1) << 8) | ((DEV_ID_BITS as u64 - 1) << 13)), // TYPER: PLPIS, ITE 8, IDbits, Devbits
            0x80 => part(its.cbaser),
            0x88 => part(its.cwriter),
            0x90 => part(its.creadr),
            o @ 0x100..=0x138 => part(its.baser[((o - 0x100) / 8) as usize]),
            0xffe8 => if hi { 0 } else { 0x3b },
            _ => 0,
        }
    }

    /// `ua`: a device attribute write by userspace (save/restore), not a guest access.
    pub(crate) fn its_wr32(&mut self, off: u64, val: u32, ua: bool, mem: &mut dyn GuestMem) {
        let hi = off & 4 != 0;
        let Some(its) = self.its.as_mut() else { return };
        let merge = |old: u64| -> u64 {
            if hi { (old & 0xffff_ffff) | (val as u64) << 32 } else { (old & !0xffff_ffff) | val as u64 }
        };
        match off & !4 {
            0x0 if !hi => {
                let en = val & 1 != 0;
                its.enabled = en;
                its.stalled = false;
                if en { self.its_process(mem); self.kick_all(); }
            }
            0x80 if !its.enabled => {
                its.cbaser = merge(its.cbaser);
                its.creadr = 0;
                its.cwriter = 0;
            }
            0x88 => {
                its.cwriter = merge(its.cwriter) & 0xf_ffe0;
                // The upper half (a 64-bit write comes in two) has no pointer bits: not a new doorbell.
                if !hi { its.stalled = false; self.its_process(mem); }
            }
            // Read-only for the guest (Linux: only the uaccess handler writes it).
            0x90 if ua => its.creadr = merge(its.creadr) & 0xf_ffe0,
            o @ 0x100..=0x138 if !its.enabled => {
                let n = ((o - 0x100) / 8) as usize;
                if baser_reset(n) != 0 {
                    its.baser[n] = (merge(its.baser[n]) & !BASER_RO) | (baser_reset(n) & BASER_RO);
                }
            }
            _ => {}
        }
    }

    /// ITS control+translation frame MMIO.
    pub(crate) fn its_mmio(&mut self, gpa: u64, len: usize, write: bool, val: &mut u64, mem: &mut dyn GuestMem) -> bool {
        let Some(b) = self.its.as_ref().and_then(|i| i.base) else { return false };
        if gpa < b || gpa >= b + ITS_REGION { return false; }
        let off = gpa - b;
        if off >= 0x1_0000 {
            // Translation frame: a CPU write to GITS_TRANSLATER has no requester id (Linux has no
            // region there: RAZ/WI).
            if !write { *val = 0; }
            return true;
        }
        self.sized(off, len, write, val, false, |s, o| s.its_rd32(o), |s, o, v| s.its_wr32(o, v, false, mem));
        true
    }

    /// KVM_DEV_ARM_VGIC_GRP_ITS_REGS: 64-bit registers are exchanged whole.
    pub fn its_reg_access(&mut self, off: u64, val: &mut u64, write: bool, mem: &mut dyn GuestMem) {
        let is64 = matches!(off, 0x8 | 0x80 | 0x88 | 0x90 | 0x100..=0x138);
        if write {
            if is64 {
                self.its_wr32(off & !7, *val as u32, true, mem);
                self.its_wr32((off & !7) + 4, (*val >> 32) as u32, true, mem);
            } else if off & !3 == 0x4 {
                // GITS_IIDR is read-only; a restore writes the saved value back first. Accept it
                // without side effects (it must not alias GITS_CTLR).
            } else {
                self.its_wr32(off & !3, *val as u32, true, mem);
            }
        } else {
            let lo = self.its_rd32(off & !7) as u64;
            *val = if is64 { lo | (self.its_rd32((off & !7) + 4) as u64) << 32 } else { self.its_rd32(off & !3) as u64 };
        }
    }

    /// KVM_DEV_ARM_ITS_CTRL_RESET.
    pub fn its_reset(&mut self) {
        let base = self.its.as_ref().and_then(|i| i.base);
        let inited = self.its.as_ref().map_or(false, |i| i.inited);
        let mut n = Its::new();
        n.base = base;
        n.inited = inited;
        self.its = Some(n);
        self.lpis.clear();
    }

    /// The ITS device attributes (`GRP_ADDR`/`GRP_CTRL`/`GRP_ITS_REGS`).
    pub fn its_attr_has(group: u32, attr: u64) -> Result<(), i32> {
        let ok = match group {
            GRP_ADDR => attr == V3_ADDR_TYPE_ITS,
            GRP_CTRL => matches!(attr, CTRL_INIT | CTRL_ITS_SAVE_TABLES | CTRL_ITS_RESTORE_TABLES | CTRL_ITS_RESET),
            GRP_ITS_REGS => matches!(attr, 0x0 | 0x4 | 0x8 | 0x80 | 0x88 | 0x90 | 0x100..=0x138),
            _ => false,
        };
        if ok { Ok(()) } else { Err(abi_shim::ENXIO) }
    }

    pub fn its_attr_access(&mut self, group: u32, attr: u64, val: &mut u64, write: bool, mem: &mut dyn GuestMem) -> Result<(), i32> {
        Self::its_attr_has(group, attr)?;
        match group {
            GRP_ADDR => {
                if write {
                    if *val & 0xffff != 0 { return Err(abi_shim::EINVAL); } // 64K aligned
                    let its = self.its.as_mut().ok_or(abi_shim::ENXIO)?;
                    if its.base.is_some() { return Err(abi_shim::EEXIST); }
                    its.base = Some(*val);
                } else {
                    *val = self.its.as_ref().and_then(|i| i.base).ok_or(abi_shim::ENXIO)?;
                }
                Ok(())
            }
            GRP_CTRL => {
                if !write { return Err(abi_shim::ENXIO); }
                match attr {
                    CTRL_INIT => { if let Some(i) = self.its.as_mut() { i.inited = true; } }
                    CTRL_ITS_RESET => self.its_reset(),
                    CTRL_ITS_SAVE_TABLES => self.its_save_tables(mem)?,
                    CTRL_ITS_RESTORE_TABLES => self.its_restore_tables(mem)?,
                    _ => {}
                }
                Ok(())
            }
            _ => { self.its_reg_access(attr, val, write, mem); Ok(()) }
        }
    }
}

// ---- Linux ABI rev 0 table encodings (arch/arm64/kvm/vgic/vgic-its.c) -------------------------

const ESZ: u64 = 8; // DTE, ITE and CTE are all 8 bytes in ABI rev 0
const PAGE64: u64 = 0x1_0000;
const DTE_NEXT_MAX: u64 = 0x3fff; // bits 62:49
const ITE_NEXT_MAX: u64 = 0xffff; // bits 63:48

/// Device table entry: valid | next device-id offset | ITT address >> 8 | event id bits - 1.
pub fn dte_encode(next: u64, itt_addr: u64, id_bits: u32) -> u64 {
    1 << 63 | (next.min(DTE_NEXT_MAX)) << 49 | ((itt_addr >> 8) << 5 & 0x0001_ffff_ffff_ffe0) | (id_bits as u64 - 1) & 0x1f
}
/// (valid, next, itt_addr, id_bits)
pub fn dte_decode(v: u64) -> (bool, u64, u64, u32) {
    (v >> 63 != 0, (v >> 49) & DTE_NEXT_MAX, ((v & 0x0001_ffff_ffff_ffe0) >> 5) << 8, (v & 0x1f) as u32 + 1)
}
/// Interrupt translation entry: next event-id offset | physical INTID | ICID.
pub fn ite_encode(next: u64, intid: u32, icid: u32) -> u64 {
    next.min(ITE_NEXT_MAX) << 48 | (intid as u64 & 0xffff_ffff) << 16 | (icid as u64 & 0xffff)
}
/// (next, intid, icid)
pub fn ite_decode(v: u64) -> (u64, u32, u32) { (v >> 48, (v >> 16) as u32, (v & 0xffff) as u32) }
/// Collection table entry: valid | target redistributor | ICID.
pub fn cte_encode(target: u32, icid: u32) -> u64 { 1 << 63 | (target as u64) << 16 | (icid as u64 & 0xffff) }
/// (valid, target, icid)
pub fn cte_decode(v: u64) -> (bool, u32, u32) { (v >> 63 != 0, ((v >> 16) & 0xffff_ffff) as u32, (v & 0xffff) as u32) }

fn baser_addr(b: u64) -> u64 { (b & 0x0000_ffff_ffff_0000) | ((b >> 12) & 0xf) << 48 }
fn baser_size(b: u64) -> u64 { ((b & 0xff) + 1) * PAGE64 }

fn rd64(mem: &mut dyn GuestMem, gpa: u64) -> Result<u64, i32> {
    let mut b = [0u8; 8];
    if !mem.read(gpa, &mut b) { return Err(EFAULT); }
    Ok(u64::from_le_bytes(b))
}
fn wr64(mem: &mut dyn GuestMem, gpa: u64, v: u64) -> Result<(), i32> {
    if mem.write(gpa, &v.to_le_bytes()) { Ok(()) } else { Err(EFAULT) }
}

impl Vgic {
    /// Guest address of device-table entry `id` (flat or two-level), as `vgic_its_check_id`.
    fn dte_gpa(&self, id: u64, mem: &mut dyn GuestMem) -> Option<u64> {
        let b = self.its.as_ref()?.baser[0];
        let (base, size) = (baser_addr(b), baser_size(b));
        if b >> 62 & 1 == 0 {
            return if id * ESZ < size { Some(base + id * ESZ) } else { None };
        }
        let l1 = id / (PAGE64 / ESZ);
        if l1 * 8 >= size { return None; }
        let e = rd64(mem, base + l1 * 8).ok()?;
        if e >> 63 == 0 { return None; }
        Some((e & 0x000f_ffff_ffff_0000) + (id % (PAGE64 / ESZ)) * ESZ)
    }

    /// KVM_DEV_ARM_ITS_SAVE_TABLES: device table + ITTs, then the collection table.
    pub fn its_save_tables(&mut self, mem: &mut dyn GuestMem) -> Result<(), i32> {
        let its = self.its.as_ref().ok_or(abi_shim::ENXIO)?;
        let (dbaser, cbaser) = (its.baser[0], its.baser[1]);
        if dbaser >> 63 != 0 {
            let ids: alloc::vec::Vec<u32> = its.devs.keys().copied().collect();
            for (i, &id) in ids.iter().enumerate() {
                let eaddr = self.dte_gpa(id as u64, mem).ok_or(abi_shim::EINVAL)?;
                let dev = &self.its.as_ref().unwrap().devs[&id];
                let evs: alloc::vec::Vec<(u32, Ite)> = dev.ites.iter().map(|(k, v)| (*k, *v)).collect();
                for (j, (eid, ite)) in evs.iter().enumerate() {
                    let next = evs.get(j + 1).map_or(0, |n| (n.0 - eid) as u64);
                    wr64(mem, dev.itt_addr + *eid as u64 * ESZ, ite_encode(next, ite.intid, ite.icid))?;
                }
                let next = ids.get(i + 1).map_or(0, |n| (*n - id) as u64);
                wr64(mem, eaddr, dte_encode(next, dev.itt_addr, dev.nevents.trailing_zeros()))?;
            }
        }
        if cbaser >> 63 != 0 {
            let (base, size) = (baser_addr(cbaser), baser_size(cbaser));
            let colls: alloc::vec::Vec<(u32, usize)> = self.its.as_ref().unwrap().colls.iter().map(|(k, v)| (*k, *v)).collect();
            if colls.len() as u64 * ESZ > size { return Err(ENOSPC); }
            for (i, (icid, t)) in colls.iter().enumerate() {
                wr64(mem, base + i as u64 * ESZ, cte_encode(*t as u32, *icid))?;
            }
            // Zero the rest so a restore stops at the first invalid entry.
            let mut off = colls.len() as u64 * ESZ;
            while off < size { wr64(mem, base + off, 0)?; off += ESZ; }
        }
        Ok(())
    }

    /// KVM_DEV_ARM_ITS_RESTORE_TABLES: collection table first, then device table + ITTs.
    pub fn its_restore_tables(&mut self, mem: &mut dyn GuestMem) -> Result<(), i32> {
        let r = self.its_restore_tables_inner(mem);
        if r.is_err() {
            // No partial state: drop everything the restore (and the model) held, LPIs included.
            if let Some(its) = self.its.as_mut() {
                let ids: alloc::vec::Vec<u32> = its.devs.values().flat_map(|d| d.ites.values()).map(|i| i.intid).collect();
                its.devs.clear();
                its.nites = 0;
                its.colls.clear();
                for id in ids { self.lpi_remove(id); }
            }
        }
        r
    }

    fn its_restore_tables_inner(&mut self, mem: &mut dyn GuestMem) -> Result<(), i32> {
        let its = self.its.as_ref().ok_or(abi_shim::ENXIO)?;
        let (dbaser, cbaser) = (its.baser[0], its.baser[1]);
        let mut left = RESTORE_MAX_ITES_READ;
        if cbaser >> 63 != 0 {
            let (base, size) = (baser_addr(cbaser), baser_size(cbaser));
            let mut off = 0;
            while off < size {
                let (valid, t, icid) = cte_decode(rd64(mem, base + off)?);
                if !valid { break; }
                if t as usize >= self.nr_vcpus { return Err(abi_shim::EINVAL); }
                self.its.as_mut().unwrap().colls.insert(icid, t as usize);
                off += ESZ;
            }
        }
        if dbaser >> 63 != 0 {
            let (base, size) = (baser_addr(dbaser), baser_size(dbaser));
            if dbaser >> 62 & 1 == 0 {
                self.restore_dte_range(base, 0, size / ESZ, &mut left, mem)?;
            } else {
                for l1 in 0..size / 8 {
                    let e = rd64(mem, base + l1 * 8)?;
                    if e >> 63 == 0 { continue; }
                    // Stop once an L2 page reports the last device (`handle_l1_dte_table`).
                    if self.restore_dte_range(e & 0x000f_ffff_ffff_0000, l1 * (PAGE64 / ESZ), PAGE64 / ESZ, &mut left, mem)? { break; }
                }
            }
        }
        Ok(())
    }

    /// Scan `count` device-table entries at `gpa` (first device id `id0`), following the next offsets.
    /// Returns true when the last device (next == 0) was reached.
    fn restore_dte_range(&mut self, gpa: u64, id0: u64, count: u64, left: &mut u64, mem: &mut dyn GuestMem) -> Result<bool, i32> {
        let mut i = 0;
        while i < count {
            let (valid, next, itt_addr, bits) = dte_decode(rd64(mem, gpa + i * ESZ)?);
            if valid {
                let id64 = id0 + i;
                if id64 >> DEV_ID_BITS != 0 || bits > LPI_ID_BITS { return Err(abi_shim::EINVAL); }
                let id = id64 as u32;
                let nevents = 1u32 << bits;
                if let Some(old) = self.its.as_mut().unwrap().dev_remove(id) {
                    for ite in old.ites.values() { self.lpi_remove(ite.intid); }
                }
                self.its.as_mut().unwrap().devs.insert(id, Dev { nevents, itt_addr, ites: BTreeMap::new() });
                self.restore_itt(id, left, mem)?;
                if next == 0 { return Ok(true); }
                i += next;
            } else {
                i += 1;
            }
        }
        Ok(false)
    }

    fn restore_itt(&mut self, id: u32, left: &mut u64, mem: &mut dyn GuestMem) -> Result<(), i32> {
        let (base, nevents) = { let d = &self.its.as_ref().unwrap().devs[&id]; (d.itt_addr, d.nevents as u64) };
        let mut eid = 0u64;
        while eid < nevents {
            *left = left.checked_sub(1).ok_or(abi_shim::EINVAL)?;
            let (next, intid, icid) = ite_decode(rd64(mem, base + eid * ESZ)?);
            if intid == 0 { eid += 1; continue; } // unused entry
            if !(LPI_BASE..(1 << LPI_ID_BITS)).contains(&intid) { return Err(abi_shim::EINVAL); }
            let target = *self.its.as_ref().unwrap().colls.get(&icid).ok_or(abi_shim::EINVAL)?;
            let its = self.its.as_mut().unwrap();
            if its.nites >= MAX_ITES { return Err(abi_shim::EINVAL); }
            if its.devs.get_mut(&id).unwrap().ites.insert(eid as u32, Ite { intid, icid }).is_none() { its.nites += 1; }
            self.lpi_add(intid, target, mem);
            if next == 0 { break; }
            eid += next;
        }
        Ok(())
    }

    /// KVM_DEV_ARM_VGIC_SAVE_PENDING_TABLES (`vgic_v3_save_pending_tables`): the pending latch of
    /// every LPI goes to the PENDBASER table of its target redistributor.
    pub fn save_pending_tables(&mut self, mem: &mut dyn GuestMem) -> Result<(), i32> {
        for (&intid, l) in self.lpis.iter() {
            if l.vcpu >= self.nr_vcpus { continue; }
            let base = self.cpus[l.vcpu].pendbaser & 0x000f_ffff_ffff_0000;
            if base == 0 { continue; }
            let gpa = base + (intid / 8) as u64;
            let mut b = [0u8; 1];
            if !mem.read(gpa, &mut b) { return Err(EFAULT); }
            let bit = 1u8 << (intid % 8);
            if (b[0] & bit != 0) == l.irq.latch { continue; }
            b[0] = if l.irq.latch { b[0] | bit } else { b[0] & !bit };
            if !mem.write(gpa, &b) { return Err(EFAULT); }
        }
        Ok(())
    }

    /// `vgic_v3_lpi_sync_pending_status`: after GICR_CTLR.EnableLPIs goes 0 -> 1, read the pending
    /// bits of that redistributor's LPIs from PENDBASER. Deferred to the next call that has guest
    /// memory (`mmio_mem`, redistributor attribute writes).
    pub fn lpi_pending_sync(&mut self, mem: &mut dyn GuestMem) {
        if !self.lpi_sync_any { return; }
        self.lpi_sync_any = false;
        for v in 0..self.nr_vcpus {
            if !core::mem::take(&mut self.cpus[v].lpi_sync) { continue; }
            // PTZ: the table is known to be zero, nothing to read.
            if self.cpus[v].pendbaser >> 62 & 1 != 0 { continue; }
            let base = self.cpus[v].pendbaser & 0x000f_ffff_ffff_0000;
            if base == 0 { continue; }
            let mut tab = TableBytes::new();
            for (&intid, l) in self.lpis.iter_mut() {
                if l.vcpu != v { continue; }
                if let Some(b) = tab.get(mem, base + (intid / 8) as u64) { l.irq.latch = b >> (intid % 8) & 1 != 0; }
            }
            self.kick_one(v);
        }
    }
}
