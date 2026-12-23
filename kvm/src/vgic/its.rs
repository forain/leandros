//! In-kernel GICv3 ITS model (the minimum Linux KVM provides) and the LPI state it feeds.
//!
//! The device/ITT/collection tables are kept here; SAVE/RESTORE_TABLES move them to and from guest
//! memory in Linux's ABI rev 0 layout (`vgic_its_save_tables_v0`), and the LPI pending bits go to
//! and from each redistributor's PENDBASER table. Guest memory is reached through `GuestMem`. Such an access can fault and
//! sleep, so it never happens inside a critical section of the vGIC state: the operations here take a `VgicCell` and
//! touch memory only between two `with` calls. The caller serializes them with a sleeping lock (Linux `its_lock` and
//! `cmd_lock`), so the tables stay as they are in between; only LPI state (an MSI, a guest entry) changes. LPIs are ordinary `Irq`s keyed by INTID (>= 8192) so the LR flush/fold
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
/// Work one pass over the command queue may do before the caller looks for signals, in LPIs looked at. Every command can
/// walk all mapped LPIs; the rest of the queue waits for the next pass.
pub const ITS_PASS_WORK: usize = 1 << 17;
/// Interrupt translation entries one RESTORE_TABLES reads at most.
const RESTORE_MAX_ITES_READ: u64 = 1 << 22;

pub trait GuestMem {
    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool;
    /// Write guest memory (SAVE_TABLES / SAVE_PENDING_TABLES). Default: not writable.
    fn write(&mut self, _gpa: u64, _buf: &[u8]) -> bool { false }
}
pub struct NoMem;

/// The vGIC state behind its lock. One `with` is one critical section; guest memory is never touched inside.
pub trait VgicCell {
    fn with<R>(&mut self, f: impl FnOnce(&mut Vgic) -> R) -> R;
}
/// For a caller that owns the state (host tests).
impl VgicCell for Vgic {
    fn with<R>(&mut self, f: impl FnOnce(&mut Vgic) -> R) -> R { f(self) }
}

/// LPIs or events handled per critical section.
const BATCH: usize = 64;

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

#[derive(Clone, Copy, Default)]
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
    pub(crate) fn pend_addr(&self, vcpu: usize) -> u64 { self.cpus[vcpu].pendbaser & 0x000f_ffff_ffff_0000 }

    /// Where the property byte of LPI `intid` is.
    fn prop_gpa(&self, intid: u32) -> Option<u64> {
        let idbits = (self.propbaser & 0x1f) as u32 + 1;
        ((intid - LPI_BASE) < (1u32 << idbits.min(31)) && self.prop_addr() != 0).then(|| self.prop_addr() + (intid - LPI_BASE) as u64)
    }

    /// The LPIs of vCPU `vcpu` among the next `BATCH` mapped ones from INTID `from`: how many went to `ids`, and where to go on.
    fn lpi_batch(&self, from: u32, vcpu: usize, ids: &mut [u32; BATCH]) -> (usize, Option<u32>) {
        let (mut n, mut seen, mut last) = (0, 0, from);
        for (&id, l) in self.lpis.range(from..).take(BATCH) {
            seen += 1;
            last = id;
            if l.vcpu == vcpu { ids[n] = id; n += 1; }
        }
        (n, (seen == BATCH).then(|| last + 1))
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
        // Linux `vgic_its_resolve_lpi`: an unmapped collection returns 0 without pending the LPI
        // (a later MAPC must not deliver it; reported as 0 like an unmapped event); a redistributor with LPIs off gives -EBUSY.
        let v = self.lpis.get(&ite.intid).ok_or(ENOENT)?.vcpu;
        if v >= self.nr_vcpus { return Err(ENOENT); }
        if !self.cpus[v].lpi_en { return Err(abi_shim::EBUSY); }
        if let Some(l) = self.lpis.get_mut(&ite.intid) { l.irq.latch = true; }
        self.kick_one(v);
        Ok(self.take_kicks())
    }

    /// Point every LPI of collection `icid` at `target` (usize::MAX = unmapped).
    fn its_retarget(&mut self, icid: u32, target: usize) {
        let Some(its) = self.its.as_ref() else { return };
        for i in its.devs.values().flat_map(|d| d.ites.values()).filter(|i| i.icid == icid) {
            if let Some(l) = self.lpis.get_mut(&i.intid) { l.vcpu = target; }
        }
    }

    /// Commands wait in the queue and can be run.
    pub fn its_queued(&self) -> bool { self.its.as_ref().map_or(false, |i| i.queued()) }

    /// Something is left for `its_step`: queued commands, or a pending table to read.
    pub fn its_work(&self) -> bool { self.lpi_sync_any || self.its_queued() }

    /// `gpa` is in the ITS frames.
    pub fn its_frame(&self, gpa: u64) -> bool {
        self.its.as_ref().and_then(|i| i.base).map_or(false, |b| gpa >= b && gpa < b + ITS_REGION)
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

    /// The state change of a register write; true when the command queue is to be looked at.
    /// `ua`: a device attribute write by userspace (save/restore), not a guest access.
    fn its_wr32_state(&mut self, off: u64, val: u32, ua: bool) -> bool {
        let hi = off & 4 != 0;
        let Some(its) = self.its.as_mut() else { return false };
        let merge = |old: u64| -> u64 {
            if hi { (old & 0xffff_ffff) | (val as u64) << 32 } else { (old & !0xffff_ffff) | val as u64 }
        };
        match off & !4 {
            0x0 if !hi => {
                its.enabled = val & 1 != 0;
                its.stalled = false;
                return its.enabled;
            }
            0x80 if !its.enabled => {
                its.cbaser = merge(its.cbaser);
                its.creadr = 0;
                its.cwriter = 0;
            }
            0x88 => {
                its.cwriter = merge(its.cwriter) & 0xf_ffe0;
                // The upper half (a 64-bit write comes in two) has no pointer bits: not a new doorbell.
                if !hi { its.stalled = false; return true; }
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
        false
    }

    /// Guest read of the ITS control+translation frames.
    pub(crate) fn its_mmio_read(&mut self, gpa: u64, len: usize, val: &mut u64) {
        let off = gpa - self.its.as_ref().and_then(|i| i.base).unwrap_or(gpa);
        if off >= 0x1_0000 { *val = 0; return; } // translation frame: RAZ
        self.sized(off, len, false, val, false, |s, o| s.its_rd32(o), |_, _, _| {});
    }

    /// KVM_DEV_ARM_ITS_CTRL_RESET. Returns the old tables: they can be large, drop them outside the lock.
    fn its_reset(&mut self) -> (Option<Its>, BTreeMap<u32, Lpi>) {
        let mut n = Its::new();
        if let Some(i) = self.its.as_ref() { n.base = i.base; n.inited = i.inited; }
        (self.its.replace(n), core::mem::take(&mut self.lpis))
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

/// Guest address of the table entry of device `id` (flat or two-level, GITS_BASER0 = `b`), as `vgic_its_check_id`.
fn dte_gpa(b: u64, id: u64, mem: &mut dyn GuestMem) -> Option<u64> {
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

/// Zero the guest-visible ITE of `eid` in ITT `itt` (best effort, as Linux clears it on unmap).
fn zap_ite(mem: &mut dyn GuestMem, itt: u64, eid: u32) { let _ = mem.write(itt + eid as u64 * ESZ, &[0u8; 8]); }

/// (enabled, priority) of LPI `intid` from the property table; an unreadable entry is a disabled LPI.
fn read_prop<C: VgicCell>(g: &mut C, intid: u32, mem: &mut dyn GuestMem) -> (bool, u8) {
    let mut b = [0u8; 1];
    let gpa = g.with(|g| g.prop_gpa(intid));
    if !gpa.map_or(false, |a| mem.read(a, &mut b)) { return (false, 0); }
    (b[0] & 1 != 0, b[0] & 0xfc)
}

/// Map event `eid` of device `dev` to a fresh LPI on `vcpu`. What the event was mapped to before goes away with it.
fn map_event<C: VgicCell>(g: &mut C, dev: u32, eid: u32, ite: Ite, vcpu: usize, mem: &mut dyn GuestMem) {
    let (enabled, prio) = read_prop(g, ite.intid, mem);
    // `vgic_add_lpi` -> `vgic_v3_lpi_sync_pending_status`: a new LPI picks up its pending bit
    // from a redistributor that already has LPIs enabled (QEMU restores the GIC before the ITS).
    // PTZ only gates the EnableLPIs sync, not this path.
    let table = g.with(|g| if vcpu < g.nr_vcpus && g.cpus[vcpu].lpi_en { g.pend_addr(vcpu) } else { 0 });
    let mut b = [0u8; 1];
    let pend = table != 0 && mem.read(table + (ite.intid / 8) as u64, &mut b) && b[0] >> (ite.intid % 8) & 1 != 0;
    g.with(|g| {
        let Some(its) = g.its.as_mut() else { return };
        let Some(d) = its.devs.get_mut(&dev) else { return };
        match d.ites.insert(eid, ite) {
            Some(old) => { g.lpis.remove(&old.intid); }
            None => its.nites += 1,
        }
        let mut irq = Irq::new();
        irq.group1 = true;
        irq.edge = true;
        irq.enabled = enabled;
        irq.prio = prio;
        irq.latch = pend;
        g.lpis.insert(ite.intid, Lpi { irq, vcpu });
        if pend { g.kick_one(vcpu); }
    });
}

/// Take device `dev` with its events and their LPIs out of the state.
fn unmap_dev<C: VgicCell>(g: &mut C, dev: u32) -> Option<Dev> {
    g.with(|g| {
        let old = g.its.as_mut()?.dev_remove(dev)?;
        for ite in old.ites.values() { g.lpis.remove(&ite.intid); }
        Some(old)
    })
}

fn its_cmd<C: VgicCell>(g: &mut C, c: [u64; 4], mem: &mut dyn GuestMem) {
    let dev = (c[0] >> 32) as u32;
    let eid = c[1] as u32;
    let icid = (c[2] & 0xffff) as u32;
    match c[0] & 0xff {
        0x08 => { // MAPD
            let valid = c[2] >> 63 != 0;
            let bits = (c[1] & 0x1f) as u32 + 1;
            // E_ITS_MAPD_DEVICE_OOR / E_ITS_MAPD_ITTSIZE_OOR: the command is dropped.
            if dev as u64 >> DEV_ID_BITS != 0 { return; }
            let Some(baser) = g.with(|g| g.its.as_ref().map(|i| i.baser[0])) else { return };
            let Some(dte) = dte_gpa(baser, dev as u64, mem) else { return };
            if valid && bits > LPI_ID_BITS { return; }
            let nevents = 1u32 << bits.min(LPI_ID_BITS);
            if let Some(old) = unmap_dev(g, dev) {
                for eid in old.ites.keys() { zap_ite(mem, old.itt_addr, *eid); }
            }
            if !valid { let _ = mem.write(dte, &[0u8; 8]); return; }
            let new = Dev { nevents, itt_addr: c[2] & 0x000f_ffff_ffff_ff00, ites: BTreeMap::new() };
            g.with(|g| if let Some(its) = g.its.as_mut() { its.devs.insert(dev, new); });
        }
        0x09 => { // MAPC
            let target = ((c[2] >> 16) & 0xf_ffff_ffff) as usize;
            let valid = c[2] >> 63 != 0;
            let done = g.with(|g| {
                if valid && target >= g.nr_vcpus { return false; }
                let Some(its) = g.its.as_mut() else { return false };
                if valid { its.colls.insert(icid, target); } else { its.colls.remove(&icid); }
                g.its_retarget(icid, if valid { target } else { usize::MAX });
                valid
            });
            if done { kick_all(g); }
        }
        0x0a | 0x0b => { // MAPTI / MAPI
            let intid = if c[0] & 0xff == 0x0a { (c[1] >> 32) as u32 } else { eid };
            let target = g.with(|g| {
                let its = g.its.as_ref()?;
                let target = *its.colls.get(&icid)?;
                let d = its.devs.get(&dev)?;
                if eid >= d.nevents || !(LPI_BASE..(1 << LPI_ID_BITS)).contains(&intid) { return None; }
                if !d.ites.contains_key(&eid) && its.nites >= MAX_ITES { return None; }
                Some(target)
            });
            if let Some(t) = target { map_event(g, dev, eid, Ite { intid, icid }, t, mem); }
        }
        0x0f => { // DISCARD
            let itt = g.with(|g| {
                let its = g.its.as_mut()?;
                let d = its.devs.get_mut(&dev)?;
                let ite = d.ites.remove(&eid)?;
                let itt = d.itt_addr;
                its.nites -= 1;
                g.lpis.remove(&ite.intid);
                Some(itt)
            });
            if let Some(itt) = itt { zap_ite(mem, itt, eid); }
        }
        0x03 => g.with(|g| { // INT
            let Some(ite) = g.its_lookup(dev, eid) else { return };
            let Some(l) = g.lpis.get_mut(&ite.intid) else { return };
            l.irq.latch = true;
            let v = l.vcpu;
            if v < g.nr_vcpus { g.kick_one(v); }
        }),
        0x04 => g.with(|g| { // CLEAR
            let Some(ite) = g.its_lookup(dev, eid) else { return };
            if let Some(l) = g.lpis.get_mut(&ite.intid) { l.irq.latch = false; }
        }),
        0x0c => { // INV
            let Some(ite) = g.with(|g| g.its_lookup(dev, eid)) else { return };
            let (enabled, prio) = read_prop(g, ite.intid, mem);
            g.with(|g| {
                let Some(l) = g.lpis.get_mut(&ite.intid) else { return };
                l.irq.enabled = enabled;
                l.irq.prio = prio;
                let v = l.vcpu;
                if v < g.nr_vcpus { g.kick_one(v); }
            });
        }
        0x0d => { // INVALL
            let Some((t, base, count)) = g.with(|g| {
                let t = *g.its.as_ref()?.colls.get(&icid)?;
                Some((t, g.prop_addr(), 1u32 << ((g.propbaser & 0x1f) as u32 + 1).min(31)))
            }) else { return };
            let mut tab = TableBytes::new();
            let mut from = Some(LPI_BASE);
            while let Some(f) = from {
                let mut ids = [0u32; BATCH];
                let mut cfg = [0u8; BATCH]; // unreadable or outside the table: disabled
                let (n, next) = g.with(|g| g.lpi_batch(f, t, &mut ids));
                for (id, c) in ids[..n].iter().zip(&mut cfg) {
                    let k = id - LPI_BASE;
                    if k < count && base != 0 { *c = tab.get(mem, base + k as u64).unwrap_or(0); }
                }
                g.with(|g| for (id, c) in ids[..n].iter().zip(&cfg) {
                    if let Some(l) = g.lpis.get_mut(id) { l.irq.enabled = c & 1 != 0; l.irq.prio = c & 0xfc; }
                });
                from = next;
            }
            g.with(|g| g.kick_one(t));
        }
        0x01 => g.with(|g| { // MOVI
            let Some(its) = g.its.as_mut() else { return };
            let Some(&target) = its.colls.get(&icid) else { return };
            let Some(ite) = its.devs.get_mut(&dev).and_then(|d| d.ites.get_mut(&eid)) else { return };
            ite.icid = icid;
            if let Some(l) = g.lpis.get_mut(&ite.intid) { l.vcpu = target; }
            g.kick_one(target);
        }),
        0x0e => g.with(|g| { // MOVALL
            let src = ((c[2] >> 16) & 0xf_ffff_ffff) as usize;
            let dst = ((c[3] >> 16) & 0xf_ffff_ffff) as usize;
            if src >= g.nr_vcpus || dst >= g.nr_vcpus { return; }
            for l in g.lpis.values_mut() { if l.vcpu == src { l.vcpu = dst; } }
            g.kick_one(dst);
        }),
        _ => {} // SYNC (0x05) and unknown commands: nothing to do (commands run synchronously)
    }
}

/// Look at every vCPU, one critical section each (`pending` walks all LPIs).
fn kick_all<C: VgicCell>(g: &mut C) {
    for v in 0..g.with(|g| g.nr_vcpus) { g.with(|g| g.kick_one(v)); }
}

/// Run the command queue from CREADR towards CWRITER, about `ITS_PASS_WORK` at a time (at least one command).
/// The caller goes on while `its_work` says there is more, and looks for signals in between.
fn its_process<C: VgicCell>(g: &mut C, mem: &mut dyn GuestMem) {
    let mut work = 0;
    while work < ITS_PASS_WORK {
        let Some((gpa, cost)) = g.with(|g| {
            let i = g.its.as_ref().filter(|i| i.queued())?;
            Some(((i.cbaser & 0x000f_ffff_ffff_f000) + i.creadr, 1 + g.lpis.len() + i.nites))
        }) else { return };
        let mut raw = [0u8; 32];
        if !mem.read(gpa, &mut raw) {
            g.with(|g| if let Some(i) = g.its.as_mut() { i.stalled = true; });
            return;
        }
        let mut c = [0u64; 4];
        for (i, w) in c.iter_mut().enumerate() { *w = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap()); }
        work += cost;
        its_cmd(g, c, mem);
        g.with(|g| if let Some(i) = g.its.as_mut() { i.creadr = (i.creadr + 32) % i.qsize(); });
    }
}

fn its_wr32<C: VgicCell>(g: &mut C, off: u64, val: u32, ua: bool, mem: &mut dyn GuestMem) {
    if !g.with(|g| g.its_wr32_state(off, val, ua)) { return; }
    its_process(g, mem);
    if off == 0 { kick_all(g); } // GITS_CTLR.Enabled
}

/// KVM_DEV_ARM_VGIC_GRP_ITS_REGS: 64-bit registers are exchanged whole.
fn its_reg_access<C: VgicCell>(g: &mut C, off: u64, val: &mut u64, write: bool, mem: &mut dyn GuestMem) {
    let is64 = matches!(off, 0x8 | 0x80 | 0x88 | 0x90 | 0x100..=0x138);
    if !write {
        *val = g.with(|g| {
            let lo = g.its_rd32(off & !7) as u64;
            if is64 { lo | (g.its_rd32((off & !7) + 4) as u64) << 32 } else { g.its_rd32(off & !3) as u64 }
        });
    } else if is64 {
        its_wr32(g, off & !7, *val as u32, true, mem);
        its_wr32(g, (off & !7) + 4, (*val >> 32) as u32, true, mem);
    } else if off & !3 != 0x4 {
        // Not GITS_IIDR: it is read-only, but a restore writes the saved value back first. That is accepted
        // without side effects (it must not alias GITS_CTLR).
        its_wr32(g, off & !3, *val as u32, true, mem);
    }
}

/// The first mapped device from id `from`: (id, ITT address, events).
fn next_dev<C: VgicCell>(g: &mut C, from: u32) -> Option<(u32, u64, u32)> {
    g.with(|g| g.its.as_ref()?.devs.range(from..).next().map(|(id, d)| (*id, d.itt_addr, d.nevents)))
}

/// KVM_DEV_ARM_ITS_SAVE_TABLES: device table + ITTs, then the collection table.
fn save_tables<C: VgicCell>(g: &mut C, mem: &mut dyn GuestMem) -> Result<(), i32> {
    let (dbaser, cbaser, ncolls) = g.with(|g| g.its.as_ref().map(|i| (i.baser[0], i.baser[1], i.colls.len() as u64))).ok_or(abi_shim::ENXIO)?;
    if dbaser >> 63 != 0 {
        let mut dev = next_dev(g, 0);
        while let Some((id, itt, nevents)) = dev {
            let eaddr = dte_gpa(dbaser, id as u64, mem).ok_or(abi_shim::EINVAL)?;
            let mut from = Some(0u32);
            while let Some(f) = from {
                // One more than is written: an entry holds the distance to the next one.
                let mut evs = [(0u32, Ite::default()); BATCH + 1];
                let n = g.with(|g| {
                    let Some(d) = g.its.as_ref().and_then(|i| i.devs.get(&id)) else { return 0 };
                    evs.iter_mut().zip(d.ites.range(f..)).map(|(o, (k, v))| *o = (*k, *v)).count()
                });
                for j in 0..n.min(BATCH) {
                    let (eid, ite) = evs[j];
                    let next = if j + 1 < n { (evs[j + 1].0 - eid) as u64 } else { 0 };
                    wr64(mem, itt + eid as u64 * ESZ, ite_encode(next, ite.intid, ite.icid))?;
                }
                from = (n > BATCH).then(|| evs[BATCH].0);
            }
            dev = next_dev(g, id + 1);
            wr64(mem, eaddr, dte_encode(dev.map_or(0, |n| (n.0 - id) as u64), itt, nevents.trailing_zeros()))?;
        }
    }
    if cbaser >> 63 != 0 {
        let (base, size) = (baser_addr(cbaser), baser_size(cbaser));
        if ncolls * ESZ > size { return Err(ENOSPC); }
        let (mut off, mut from) = (0, Some(0u32));
        while let Some(f) = from {
            let mut colls = [(0u32, 0usize); BATCH];
            let n = g.with(|g| {
                let Some(i) = g.its.as_ref() else { return 0 };
                colls.iter_mut().zip(i.colls.range(f..)).map(|(o, (k, v))| *o = (*k, *v)).count()
            });
            for (icid, t) in &colls[..n] {
                wr64(mem, base + off, cte_encode(*t as u32, *icid))?;
                off += ESZ;
            }
            from = (n == BATCH).then(|| colls[BATCH - 1].0 + 1);
        }
        // Zero the rest so a restore stops at the first invalid entry.
        while off < size {
            let n = 512 - off % 512; // never across a page
            if !mem.write(base + off, &[0u8; 512][..n as usize]) { return Err(EFAULT); }
            off += n;
        }
    }
    Ok(())
}

/// KVM_DEV_ARM_ITS_RESTORE_TABLES: collection table first, then device table + ITTs.
fn restore_tables<C: VgicCell>(g: &mut C, mem: &mut dyn GuestMem) -> Result<(), i32> {
    let r = restore_tables_inner(g, mem);
    if r.is_err() {
        // No partial state: drop everything the restore (and the model) held, LPIs included.
        while let Some((id, _, _)) = next_dev(g, 0) { drop(unmap_dev(g, id)); }
        g.with(|g| if let Some(its) = g.its.as_mut() { its.colls.clear(); });
    }
    r
}

fn restore_tables_inner<C: VgicCell>(g: &mut C, mem: &mut dyn GuestMem) -> Result<(), i32> {
    let (dbaser, cbaser) = g.with(|g| g.its.as_ref().map(|i| (i.baser[0], i.baser[1]))).ok_or(abi_shim::ENXIO)?;
    let mut left = RESTORE_MAX_ITES_READ;
    if cbaser >> 63 != 0 {
        let (base, size) = (baser_addr(cbaser), baser_size(cbaser));
        let mut off = 0;
        while off < size {
            let (valid, t, icid) = cte_decode(rd64(mem, base + off)?);
            if !valid { break; }
            g.with(|g| {
                if t as usize >= g.nr_vcpus { return Err(abi_shim::EINVAL); }
                g.its.as_mut().ok_or(abi_shim::ENXIO)?.colls.insert(icid, t as usize);
                Ok(())
            })?;
            off += ESZ;
        }
    }
    if dbaser >> 63 != 0 {
        let (base, size) = (baser_addr(dbaser), baser_size(dbaser));
        if dbaser >> 62 & 1 == 0 {
            restore_dte_range(g, base, 0, size / ESZ, &mut left, mem)?;
        } else {
            for l1 in 0..size / 8 {
                let e = rd64(mem, base + l1 * 8)?;
                if e >> 63 == 0 { continue; }
                // Stop once an L2 page reports the last device (`handle_l1_dte_table`).
                if restore_dte_range(g, e & 0x000f_ffff_ffff_0000, l1 * (PAGE64 / ESZ), PAGE64 / ESZ, &mut left, mem)? { break; }
            }
        }
    }
    Ok(())
}

/// Scan `count` device-table entries at `gpa` (first device id `id0`), following the next offsets.
/// Returns true when the last device (next == 0) was reached.
fn restore_dte_range<C: VgicCell>(g: &mut C, gpa: u64, id0: u64, count: u64, left: &mut u64, mem: &mut dyn GuestMem) -> Result<bool, i32> {
    let mut i = 0;
    while i < count {
        let (valid, next, itt_addr, bits) = dte_decode(rd64(mem, gpa + i * ESZ)?);
        if valid {
            let id64 = id0 + i;
            if id64 >> DEV_ID_BITS != 0 || bits > LPI_ID_BITS { return Err(abi_shim::EINVAL); }
            let id = id64 as u32;
            let nevents = 1u32 << bits;
            drop(unmap_dev(g, id));
            g.with(|g| g.its.as_mut().map(|i| i.devs.insert(id, Dev { nevents, itt_addr, ites: BTreeMap::new() }))).ok_or(abi_shim::ENXIO)?;
            restore_itt(g, id, itt_addr, nevents as u64, left, mem)?;
            if next == 0 { return Ok(true); }
            i += next;
        } else {
            i += 1;
        }
    }
    Ok(false)
}

fn restore_itt<C: VgicCell>(g: &mut C, id: u32, base: u64, nevents: u64, left: &mut u64, mem: &mut dyn GuestMem) -> Result<(), i32> {
    let mut eid = 0u64;
    while eid < nevents {
        *left = left.checked_sub(1).ok_or(abi_shim::EINVAL)?;
        let (next, intid, icid) = ite_decode(rd64(mem, base + eid * ESZ)?);
        if intid == 0 { eid += 1; continue; } // unused entry
        if !(LPI_BASE..(1 << LPI_ID_BITS)).contains(&intid) { return Err(abi_shim::EINVAL); }
        let target = g.with(|g| {
            let its = g.its.as_ref()?;
            if its.nites >= MAX_ITES { return None; }
            its.colls.get(&icid).copied()
        }).ok_or(abi_shim::EINVAL)?;
        map_event(g, id, eid as u32, Ite { intid, icid }, target, mem);
        if next == 0 { break; }
        eid += next;
    }
    Ok(())
}

/// The vGIC operations that reach guest memory. Everything that writes needs the caller's sleeping ITS lock (module
/// comment); reads of registers do not.
pub trait ItsOps: VgicCell + Sized {
    /// One more pass over the command queue; true when commands are still left after it.
    fn its_step(&mut self, mem: &mut dyn GuestMem) -> bool {
        its_process(self, mem);
        self.with(|g| g.its_queued())
    }

    /// Guest write to the ITS control or translation frame (`Vgic::its_frame`).
    fn its_mmio_write(&mut self, gpa: u64, len: usize, val: u64, mem: &mut dyn GuestMem) {
        let Some(off) = self.with(|g| g.its.as_ref().and_then(|i| i.base)).and_then(|b| gpa.checked_sub(b)) else { return };
        // Translation frame: a CPU write to GITS_TRANSLATER has no requester id (Linux has no region there: RAZ/WI).
        if off >= 0x1_0000 { return; }
        match len {
            8 => {
                its_wr32(self, off & !7, val as u32, false, mem);
                its_wr32(self, (off & !7) + 4, (val >> 32) as u32, false, mem);
            }
            4 => its_wr32(self, off & !3, val as u32, false, mem),
            _ => {
                let (sh, mask) = ((off & 3) * 8, if len == 1 { 0xffu32 } else { 0xffff });
                let old = self.with(|g| g.its_rd32(off & !3));
                its_wr32(self, off & !3, old & !(mask << sh) | (val as u32 & mask) << sh, false, mem);
            }
        }
    }

    /// Guest MMIO with everything that follows from it (`Vgic::mmio_state` is the part without guest memory).
    fn mmio_mem(&mut self, vcpu: usize, gpa: u64, len: usize, write: bool, val: &mut u64, mem: &mut dyn GuestMem) -> bool {
        let its = write && matches!(len, 1 | 2 | 4 | 8) && self.with(|g| vcpu < g.nr_vcpus && g.its_frame(gpa));
        let r = if its { self.its_mmio_write(gpa, len, *val, mem); true } else { self.with(|g| g.mmio_state(vcpu, gpa, len, write, val)) };
        self.lpi_pending_sync(mem);
        r
    }

    fn its_attr_access(&mut self, group: u32, attr: u64, val: &mut u64, write: bool, mem: &mut dyn GuestMem) -> Result<(), i32> {
        Vgic::its_attr_has(group, attr)?;
        match group {
            GRP_ADDR => self.with(|g| {
                let its = g.its.as_mut().ok_or(abi_shim::ENXIO)?;
                if write {
                    if *val & 0xffff != 0 { return Err(abi_shim::EINVAL); } // 64K aligned
                    if its.base.is_some() { return Err(abi_shim::EEXIST); }
                    its.base = Some(*val);
                } else {
                    *val = its.base.ok_or(abi_shim::ENXIO)?;
                }
                Ok(())
            }),
            GRP_CTRL => {
                if !write { return Err(abi_shim::ENXIO); }
                match attr {
                    CTRL_INIT => self.with(|g| if let Some(i) = g.its.as_mut() { i.inited = true; }),
                    CTRL_ITS_RESET => drop(self.with(|g| g.its_reset())),
                    CTRL_ITS_SAVE_TABLES => save_tables(self, mem)?,
                    CTRL_ITS_RESTORE_TABLES => restore_tables(self, mem)?,
                    _ => {}
                }
                Ok(())
            }
            _ => { its_reg_access(self, attr, val, write, mem); Ok(()) }
        }
    }

    /// KVM_DEV_ARM_VGIC_SAVE_PENDING_TABLES (`vgic_v3_save_pending_tables`): the pending latch of
    /// every LPI goes to the PENDBASER table of its target redistributor.
    fn save_pending_tables(&mut self, mem: &mut dyn GuestMem) -> Result<(), i32> {
        let mut from = Some(LPI_BASE);
        while let Some(f) = from {
            let mut lpis = [(0u32, 0u64, false); BATCH]; // INTID, pending table, latch
            let n = self.with(|g| {
                let g = &*g;
                lpis.iter_mut().zip(g.lpis.range(f..)).map(|(o, (id, l))| {
                    *o = (*id, if l.vcpu < g.nr_vcpus { g.pend_addr(l.vcpu) } else { 0 }, l.irq.latch);
                }).count()
            });
            for &(intid, base, latch) in &lpis[..n] {
                if base == 0 { continue; }
                let gpa = base + (intid / 8) as u64;
                let mut b = [0u8; 1];
                if !mem.read(gpa, &mut b) { return Err(EFAULT); }
                let bit = 1u8 << (intid % 8);
                if (b[0] & bit != 0) == latch { continue; }
                b[0] ^= bit;
                if !mem.write(gpa, &b) { return Err(EFAULT); }
            }
            from = (n == BATCH).then(|| lpis[BATCH - 1].0 + 1);
        }
        Ok(())
    }

    /// `vgic_v3_lpi_sync_pending_status`: after GICR_CTLR.EnableLPIs goes 0 -> 1, read the pending
    /// bits of that redistributor's LPIs from PENDBASER. The register write only leaves a note (`its_work`) and clears
    /// the old latches; here bits are only added, since an MSI may have come in the meantime.
    fn lpi_pending_sync(&mut self, mem: &mut dyn GuestMem) {
        if !self.with(|g| core::mem::take(&mut g.lpi_sync_any)) { return; }
        for v in 0..self.with(|g| g.nr_vcpus) {
            let base = self.with(|g| {
                let Some(c) = g.cpus.get_mut(v) else { return 0 };
                // PTZ: the table is known to be zero, nothing to read.
                if core::mem::take(&mut c.lpi_sync) && c.pendbaser >> 62 & 1 == 0 { g.pend_addr(v) } else { 0 }
            });
            if base == 0 { continue; }
            let mut tab = TableBytes::new();
            let mut from = Some(LPI_BASE);
            while let Some(f) = from {
                let mut ids = [0u32; BATCH];
                let mut pend = [false; BATCH];
                let (n, next) = self.with(|g| g.lpi_batch(f, v, &mut ids));
                for (id, p) in ids[..n].iter().zip(&mut pend) {
                    *p = tab.get(mem, base + (id / 8) as u64).map_or(false, |b| b >> (id % 8) & 1 != 0);
                }
                self.with(|g| for (id, p) in ids[..n].iter().zip(&pend) {
                    if let Some(l) = g.lpis.get_mut(id).filter(|_| *p) { l.irq.latch = true; }
                });
                from = next;
            }
            self.with(|g| g.kick_one(v));
        }
    }
}
impl<C: VgicCell> ItsOps for C {}
