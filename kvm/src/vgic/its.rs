//! In-kernel GICv3 ITS model (the minimum Linux KVM provides) and the LPI state it feeds.
//!
//! The device/ITT/collection tables are kept here (the guest never reads them back; only the
//! migration SAVE/RESTORE_TABLES attributes would need them in guest memory, and those are
//! accepted as no-ops). Guest memory is reached through `GuestMem` for the command queue and the
//! LPI property table. LPIs are ordinary `Irq`s keyed by INTID (>= 8192) so the LR flush/fold
//! machinery treats them like any edge interrupt.
use super::*;
use alloc::collections::BTreeMap;

pub const LPI_BASE: u32 = 8192;
/// ITS frame: control (64K) + translation (64K).
pub const ITS_REGION: u64 = 0x2_0000;
pub const GITS_TRANSLATER: u64 = 0x1_0040;
const LPI_ID_BITS: u32 = 16;
const ENOENT: i32 = 2;

pub trait GuestMem {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool;
}
pub struct NoMem;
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

struct Dev { nevents: u32, ites: BTreeMap<u32, Ite> }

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
}

const BASER_RO: u64 = (0x1f << 48) | (7 << 56);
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
              devs: BTreeMap::new(), colls: BTreeMap::new() }
    }
    fn qsize(&self) -> u64 { ((self.cbaser & 0xff) + 1) * 4096 }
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
        self.lpis.insert(intid, Lpi { irq, vcpu });
        self.lpi_load_prop(intid, mem);
    }

    /// Translate (device, event) into the mapped LPI.
    fn its_lookup(&self, dev: u32, eid: u32) -> Option<Ite> {
        self.its.as_ref()?.devs.get(&dev)?.ites.get(&eid).copied()
    }

    /// MSI write (GITS_TRANSLATER semantics): raise the LPI mapped by (dev, eid).
    pub fn its_msi(&mut self, dev: u32, eid: u32) -> Result<KickMask, i32> {
        let its = self.its.as_ref().ok_or(abi_shim::EINVAL)?;
        if !its.enabled { return Err(abi_shim::EBUSY); }
        let ite = self.its_lookup(dev, eid).ok_or(ENOENT)?;
        let v = match self.lpis.get_mut(&ite.intid) {
            Some(l) => { l.irq.latch = true; l.vcpu }
            None => return Err(ENOENT),
        };
        if v < self.nr_vcpus { self.kick_one(v); }
        Ok(self.take_kicks())
    }

    fn its_cmd(&mut self, c: [u64; 4], mem: &mut dyn GuestMem) {
        let dev = (c[0] >> 32) as u32;
        let eid = c[1] as u32;
        let icid = (c[2] & 0xffff) as u32;
        match c[0] & 0xff {
            0x08 => { // MAPD
                let nevents = 1u32 << (((c[1] & 0x1f) + 1).min(31) as u32);
                if let Some(old) = self.its.as_mut().unwrap().devs.remove(&dev) {
                    for ite in old.ites.values() { self.lpi_remove(ite.intid); }
                }
                if c[2] >> 63 != 0 {
                    self.its.as_mut().unwrap().devs.insert(dev, Dev { nevents, ites: BTreeMap::new() });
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
                if let Some(old) = d.ites.get(&eid).copied() { self.lpi_remove(old.intid); }
                self.its.as_mut().unwrap().devs.get_mut(&dev).unwrap().ites.insert(eid, Ite { intid, icid });
                self.lpi_add(intid, target, mem);
            }
            0x0f => { // DISCARD
                if let Some(ite) = self.its.as_mut().unwrap().devs.get_mut(&dev).and_then(|d| d.ites.remove(&eid)) {
                    self.lpi_remove(ite.intid);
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
                let ids: alloc::vec::Vec<u32> = self.lpis.iter().filter(|(_, l)| l.vcpu == t).map(|(k, _)| *k).collect();
                for id in ids { self.lpi_load_prop(id, mem); }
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
        let ids: alloc::vec::Vec<u32> = self.its.as_ref().unwrap().devs.values()
            .flat_map(|d| d.ites.values()).filter(|i| i.icid == icid).map(|i| i.intid).collect();
        for id in ids { if let Some(l) = self.lpis.get_mut(&id) { l.vcpu = target; } }
    }

    /// Run the command queue from CREADR to CWRITER.
    fn its_process(&mut self, mem: &mut dyn GuestMem) {
        let Some(its) = self.its.as_ref() else { return };
        if !its.enabled || its.cbaser >> 63 == 0 { return; }
        let (qbase, qsize) = (its.cbaser & 0x000f_ffff_ffff_f000, its.qsize());
        loop {
            let its = self.its.as_ref().unwrap();
            if its.creadr == its.cwriter || its.cwriter >= qsize { break; }
            let mut raw = [0u8; 32];
            if !mem.read(qbase + its.creadr, &mut raw) { break; }
            let mut c = [0u64; 4];
            for (i, w) in c.iter_mut().enumerate() { *w = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap()); }
            self.its_cmd(c, mem);
            let its = self.its.as_mut().unwrap();
            its.creadr = (its.creadr + 32) % qsize;
        }
    }

    pub(crate) fn its_rd32(&self, off: u64) -> u32 {
        let Some(its) = self.its.as_ref() else { return 0 };
        let hi = off & 4 != 0;
        let part = |v: u64| if hi { (v >> 32) as u32 } else { v as u32 };
        match off & !4 {
            0x0 if !hi => (its.enabled as u32) | 1 << 31, // CTLR: Enabled, Quiescent
            0x0 => self.dist_iidr(),                       // IIDR (0x4)
            0x8 => part(1 | 7 << 4 | ((LPI_ID_BITS as u64 - 1) << 8) | (15 << 13)), // TYPER: PLPIS, ITE 8, IDbits, Devbits
            0x80 => part(its.cbaser),
            0x88 => part(its.cwriter),
            0x90 => part(its.creadr),
            o @ 0x100..=0x138 => part(its.baser[((o - 0x100) / 8) as usize]),
            0xffe8 => if hi { 0 } else { 0x3b },
            _ => 0,
        }
    }

    pub(crate) fn its_wr32(&mut self, off: u64, val: u32, mem: &mut dyn GuestMem) {
        let hi = off & 4 != 0;
        let Some(its) = self.its.as_mut() else { return };
        let merge = |old: u64| -> u64 {
            if hi { (old & 0xffff_ffff) | (val as u64) << 32 } else { (old & !0xffff_ffff) | val as u64 }
        };
        match off & !4 {
            0x0 if !hi => {
                let en = val & 1 != 0;
                its.enabled = en;
                if en { self.its_process(mem); self.kick_all(); }
            }
            0x80 if !its.enabled => {
                its.cbaser = merge(its.cbaser);
                its.creadr = 0;
                its.cwriter = 0;
            }
            0x88 => {
                its.cwriter = merge(its.cwriter) & 0xf_ffe0;
                if !hi { self.its_process(mem); }
            }
            0x90 => its.creadr = merge(its.creadr) & 0xf_ffe0,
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
            // Translation frame: a CPU write to GITS_TRANSLATER has no requester id here.
            return true;
        }
        self.sized(off, len, write, val, false, |s, o| s.its_rd32(o), |s, o, v| s.its_wr32(o, v, mem));
        true
    }

    /// KVM_DEV_ARM_VGIC_GRP_ITS_REGS: 64-bit registers are exchanged whole.
    pub fn its_reg_access(&mut self, off: u64, val: &mut u64, write: bool, mem: &mut dyn GuestMem) {
        let is64 = matches!(off, 0x8 | 0x80 | 0x88 | 0x90 | 0x100..=0x138);
        if write {
            self.its_wr32(off & !4, *val as u32, mem);
            if is64 { self.its_wr32((off & !7) + 4, (*val >> 32) as u32, mem); }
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
                    _ => {} // SAVE/RESTORE_TABLES: tables live in this model, nothing to move
                }
                Ok(())
            }
            _ => { self.its_reg_access(attr, val, write, mem); Ok(()) }
        }
    }
}
