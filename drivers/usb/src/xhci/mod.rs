//! xHCI host controller driver (xHCI 1.2), polled.
//!
//! # Memory-safety model
//!
//! The 2026-07 bring-up attempt corrupted kernel memory because the old
//! `Xhci` struct was 573,568 bytes (256 inline slots, each with an inline
//! 1 KiB device context and 32 rings) and was built and returned **by value**
//! on a 128 KiB kernel stack with no guard page. This driver keeps the
//! controller object small (a compile-time assertion below holds it under
//! 1 KiB), lives behind `Arc<Mutex<_>>` on the heap, and puts per-slot state
//! in `Box`es.
//!
//! Every address the controller can DMA to is a [`DmaBuf`]. A `DmaBuf` that
//! the controller may still reference is never freed:
//! * slot memory is dropped only after a successful Disable Slot (or with
//!   the controller halted);
//! * a transfer that times out is cancelled (Stop Endpoint → Set TR Dequeue)
//!   before returning, and bounce buffers belong to the endpoint, never to
//!   the caller;
//! * if a cancel or a command abort fails, the controller is declared dead
//!   and halted (Run/Stop = 0, then reset);
//! * dropping an `Xhci` halts and resets the controller first, and leaks its
//!   rings rather than freeing them if it will not halt.
//!
//! # Concurrency model
//!
//! One `spin::Mutex` per controller, never held across a wait: a transfer
//! takes the lock to enqueue its TD and ring the doorbell, then repeatedly
//! takes it to drain the event ring (whoever drains files every event under
//! its slot/endpoint or command-TRB pointer) and check for its own
//! completion, releasing it and calling `platform::relax()` (a yield in task
//! context) between polls. Every wait has a deadline on the monotonic clock.

pub mod context;
pub mod regs;
pub mod ring;
pub mod intr;
pub mod ep;
pub mod isoch;
pub mod btusb;
pub mod pm;
pub mod reset;

pub use intr::{HidPipe, IntrPipe, Poll as IntrPoll, Reports as IntrReports, REPORT_MAX};

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::mem::ManuallyDrop;
use spin::Mutex;

use crate::dma::DmaBuf;
use crate::platform::{self, sleep_ms, wait_until, Deadline};
use crate::transport::{BulkTransport, UsbErr};
use crate::{usb_dbg, usb_log};
use context::*;
use regs::*;
use ring::*;

// Completion codes (Table 6-90).
pub const CC_SUCCESS: u8 = 1;
pub const CC_DATA_BUFFER: u8 = 2;
pub const CC_BABBLE: u8 = 3;
pub const CC_TRANSACTION: u8 = 4;
pub const CC_TRB: u8 = 5;
pub const CC_STALL: u8 = 6;
pub const CC_SHORT: u8 = 13;
pub const CC_RING_UNDERRUN: u8 = 14;
pub const CC_RING_OVERRUN: u8 = 15;
pub const CC_BANDWIDTH: u8 = 8;
pub const CC_SLOT_NOT_ENABLED: u8 = 11;
pub const CC_ISOCH_BUFFER_OVERRUN: u8 = 22;
pub const CC_MISSED_SERVICE: u8 = 23;
pub const CC_CONTEXT_STATE: u8 = 19;
pub const CC_EVENT_RING_FULL: u8 = 21;
pub const CC_CMD_RING_STOPPED: u8 = 24;
pub const CC_CMD_ABORTED: u8 = 25;
pub const CC_STOPPED: u8 = 26;

const CMD_TIMEOUT_MS: u32 = 2000;
const ENUM_CTRL_TIMEOUT_MS: u32 = 2000;
const CLASS_CTRL_TIMEOUT_MS: u32 = 5000;
/// Largest data buffer one TRB may describe (and never crossing 64 KiB).
const TRB_MAX_BYTES: usize = 64 * 1024;
/// Largest bulk TD: 16 chained 64 KiB TRBs out of one 1 MiB bounce buffer.
const TD_MAX_BYTES: usize = 16 * TRB_MAX_BYTES;
const TD_MAX_TRBS: usize = TD_MAX_BYTES / TRB_MAX_BYTES + 2;
/// EP0 data-stage buffer: one page. Control transfers above this fail, but for the configuration descriptor (`read_config`).
const CTRL_BUF_BYTES: usize = 4096;
/// We never enable more slots than this (the DCBAA is one page either way).
const MAX_SLOTS_LIMIT: u8 = 64;

/// One transfer event filed under its endpoint.
#[derive(Clone, Copy)]
struct Ev { ptr: u64, cc: u8, residual: u32 }

struct Endpoint {
    ring: ProducerRing,
    events: Vec<Ev>,
    ep_type: u32,
    mps: u16,
    burst: u8,
    interval: u32,
    avg_trb: u16,
    /// Bounce buffer for bulk data (grown on demand, ≤ TD_MAX_BYTES), or
    /// an interrupt pipe's report buffers.
    bounce: Option<DmaBuf>,
    /// Bytes per report buffer when `bounce` is cut into equal ones, each
    /// with its own TD ([`with_bufs`](Self::with_bufs)); 0 otherwise.
    chunk: usize,
    /// Max ESIT Payload (periodic endpoints; 0 for bulk/control).
    esit: u32,
}

/// Transfer events filed per endpoint before further ones are dropped. The
/// vector is allocated at this capacity up front, so filing an event (which
/// the HID tick does from IRQ context) never allocates.
const EP_EVENTS_MAX: usize = 64;

impl Endpoint {
    fn new(ring: ProducerRing, ep_type: u32, mps: u16, burst: u8, interval: u32, avg_trb: u16) -> Self {
        Endpoint { ring, events: Vec::with_capacity(EP_EVENTS_MAX), ep_type, mps, burst, interval, avg_trb,
                   bounce: None, chunk: 0, esit: 0 }
    }

    /// Allocate `n` report buffers of `chunk` bytes each.
    fn with_bufs(mut self, n: usize, chunk: usize, dma32: bool) -> Option<Self> {
        self.bounce = Some(DmaBuf::new((n * chunk).next_power_of_two().max(4096), dma32)?);
        self.chunk = chunk;
        Some(self)
    }

    /// Offset and size of report buffer `idx`, if the buffer this endpoint
    /// has now contains it.
    fn buf_at(&self, idx: usize) -> Option<(usize, usize)> {
        let (off, len) = (idx * self.chunk, self.bounce.as_ref()?.len());
        (self.chunk != 0 && off + self.chunk <= len).then_some((off, self.chunk))
    }
}

struct Slot {
    port: u8,
    /// Which device this is. The controller gives a slot id to the next
    /// device after a release, this number never comes back: a handle that
    /// outlived its device is told apart by it.
    serial: u32,
    /// A Disable Slot command is under way (`disable_slot`).
    disabling: bool,
    /// `InputCtx`: who fills in `in_ctx` (0 = nobody), and the last ticket.
    ctx_owner: u32,
    ctx_ticket: u32,
    /// The device left (hot-plug scan): transfers fail with `Disconnected`
    /// at once, even when the root port still reports a connection (a
    /// device behind a hub, or a re-plug between two scans).
    gone: bool,
    out_ctx: DmaBuf,
    in_ctx: DmaBuf,
    ctrl_buf: DmaBuf,
    /// Indexed by DCI (0 unused, 1 = EP0).
    eps: Vec<Option<Endpoint>>,
    /// What system resume needs to bring this device back (lane s3xhci).
    persist: pm::Persist,
}

pub struct Xhci {
    regs: Regs,
    bus: u8,
    csz: usize,
    dma32: bool,
    hci_version: u16,
    max_ports: u8,
    /// Major USB revision of each root port (index port-1): 2, 3, or 0.
    port_rev: Vec<u8>,
    port_slot_type: Vec<u8>,
    dcbaa: ManuallyDrop<DmaBuf>,
    scratch_array: ManuallyDrop<Option<DmaBuf>>,
    scratch: ManuallyDrop<Vec<DmaBuf>>,
    cmd: ManuallyDrop<ProducerRing>,
    evt: ManuallyDrop<EventRing>,
    /// Command completions not yet claimed: (command TRB pointer, cc, slot).
    cmd_done: Vec<(u64, u8, u8)>,
    slots: ManuallyDrop<Vec<Option<Box<Slot>>>>,
    /// `Slot::serial` of the next device.
    next_serial: u32,
    /// Slot ids that were disabled while the device list still has their
    /// device (`quarantine_slot`), one bit each: not given to another device
    /// before `release_slot`.
    held: crate::binding::HeldSlots,
    dead: bool,
    /// Register image saved at S3 suspend (lane s3xhci).
    pm: Option<Box<pm::Saved>>,
}

// H1 regression guard: controller and slot objects must stay small, so no
// code path can put a large one on a 128 KiB kernel stack again.
const _: () = assert!(core::mem::size_of::<Xhci>() < 1024);
const _: () = assert!(core::mem::size_of::<Slot>() < 512);

fn map_cc(cc: u8) -> UsbErr {
    match cc {
        CC_STALL => UsbErr::Stall,
        CC_BABBLE => UsbErr::Babble,
        c => UsbErr::Other(c),
    }
}

impl Xhci {
    /// Take ownership of the controller at `base` (mapped, `len` bytes):
    /// BIOS handoff, halt, reset, data structures, run, port power.
    ///
    /// # Safety
    /// `base..base+len` must be the controller's BAR mapped as device memory,
    /// with PCI memory decoding and bus mastering enabled.
    pub unsafe fn init(base: usize, len: usize, bus: u8) -> Result<Xhci, &'static str> {
        let regs = Regs::new(base, len).ok_or("bad capability registers")?;
        let hcs1 = regs.cap(CAP_HCSPARAMS1);
        let hcs2 = regs.cap(CAP_HCSPARAMS2);
        let hcc1 = regs.cap(CAP_HCCPARAMS1);
        let hci_version = (regs.cap(CAP_CAPLENGTH) >> 16) as u16;
        let max_slots_hw = (hcs1 & 0xFF) as u8;
        let max_ports = (hcs1 >> 24) as u8;
        let csz = if hcc1 & HCCPARAMS1_CSZ != 0 { 64 } else { 32 };
        let dma32 = hcc1 & HCCPARAMS1_AC64 == 0;
        if max_slots_hw == 0 || max_ports == 0 {
            return Err("controller reports no slots/ports");
        }
        if regs.op - regs.base + OP_PORTSC + max_ports as usize * 0x10 > len
            || regs.db - regs.base + 4 * (max_slots_hw as usize + 1) > len
        {
            return Err("register space larger than BAR");
        }

        // Extended capabilities: BIOS handoff and the port → protocol map.
        let mut port_rev = vec![0u8; max_ports as usize];
        let mut port_slot_type = vec![0u8; max_ports as usize];
        let mut off = ((hcc1 >> 16) as usize) * 4;
        let mut guard = 0;
        while off != 0 && guard < 64 {
            let Some(dw0) = regs.raw(off) else { break };
            match dw0 as u8 {
                XECP_LEGACY => bios_handoff(&regs, off),
                XECP_PROTOCOL => {
                    let major = (dw0 >> 24) as u8;
                    let dw2 = regs.raw(off + 8).unwrap_or(0);
                    let dw3 = regs.raw(off + 12).unwrap_or(0);
                    let first = (dw2 & 0xFF) as usize;
                    let count = ((dw2 >> 8) & 0xFF) as usize;
                    for p in first..first + count {
                        if (1..=max_ports as usize).contains(&p) {
                            port_rev[p - 1] = major;
                            port_slot_type[p - 1] = (dw3 & 0x1F) as u8;
                        }
                    }
                }
                _ => {}
            }
            let next = ((dw0 >> 8) & 0xFF) as usize;
            if next == 0 { break; }
            off += next * 4;
            guard += 1;
        }

        // Stop a controller firmware left running, then reset it. Nothing
        // below is handed to the controller before HCRST completes.
        if regs.op(OP_USBSTS) & STS_HCH == 0 {
            usb_log!("[XHCI] bus {}: controller was left running by firmware, stopping it\n", bus);
            regs.set_op(OP_USBCMD, regs.op(OP_USBCMD) & !(CMD_RUN | CMD_INTE | CMD_HSEE));
            if !wait_until(100, || regs.op(OP_USBSTS) & STS_HCH != 0) {
                return Err("controller did not halt");
            }
        }
        if !wait_until(1000, || regs.op(OP_USBSTS) & STS_CNR == 0) {
            return Err("controller not ready before reset");
        }
        regs.set_op(OP_USBCMD, CMD_HCRST);
        // Some Intel controllers hang if the register is read too soon.
        sleep_ms(1);
        if !wait_until(1000, || regs.op(OP_USBCMD) & CMD_HCRST == 0 && regs.op(OP_USBSTS) & STS_CNR == 0) {
            return Err("controller reset timed out");
        }

        let pagesize_bits = regs.op(OP_PAGESIZE) & 0xFFFF;
        if pagesize_bits == 0 { return Err("PAGESIZE register is zero"); }
        let page = 4096usize << pagesize_bits.trailing_zeros();

        let max_slots = max_slots_hw.min(MAX_SLOTS_LIMIT);
        regs.set_op(OP_CONFIG, (regs.op(OP_CONFIG) & !0xFF) | max_slots as u32);

        let dcbaa = DmaBuf::new(256 * 8, dma32).ok_or("oom: DCBAA")?;

        // Scratchpad buffers (HCSPARAMS2): the controller's private memory,
        // pointed to by DCBAA[0].
        let nscratch = ((((hcs2 >> 21) & 0x1F) << 5) | ((hcs2 >> 27) & 0x1F)) as usize;
        let mut scratch = Vec::new();
        let scratch_array = if nscratch > 0 {
            let arr = DmaBuf::new(nscratch * 8, dma32).ok_or("oom: scratchpad array")?;
            for i in 0..nscratch {
                let p = DmaBuf::new(page, dma32).ok_or("oom: scratchpad page")?;
                arr.write64(i * 8, p.phys());
                scratch.push(p);
            }
            dcbaa.write64(0, arr.phys());
            Some(arr)
        } else {
            None
        };

        let cmd = ProducerRing::new(dma32).ok_or("oom: command ring")?;
        let evt = EventRing::new(dma32).ok_or("oom: event ring")?;
        crate::dma::dma_wmb();
        usb_dbg!("[XHCI] bus {}: DCBAA {:#x}, command ring {:#x}, event ring {:#x}, ERST {:#x}{}\n",
                 bus, dcbaa.phys(), cmd.phys(), evt.seg_phys(), evt.erst_phys(),
                 if crate::platform::force_dma32() { " (forced below 4 GiB)" } else { "" });

        regs.set_op64(OP_DCBAAP, dcbaa.phys());
        regs.set_op64(OP_CRCR, cmd.dequeue_ptr());
        // Interrupter 0: no interrupts (polled), one-segment event ring.
        regs.set_ir(IR_IMAN, IMAN_IP);
        regs.set_ir(IR_IMOD, 0);
        regs.set_ir(IR_ERSTSZ, 1);
        regs.set_ir64(IR_ERDP, evt.erdp());
        regs.set_ir64(IR_ERSTBA, evt.erst_phys());
        regs.set_op(OP_DNCTRL, 0);
        regs.set_op(OP_USBSTS, STS_HSE | STS_EINT | STS_PCD);

        let mut slots = Vec::with_capacity(max_slots as usize + 1);
        slots.resize_with(max_slots as usize + 1, || None);

        let mut x = Xhci {
            regs, bus, csz, dma32, hci_version, max_ports,
            port_rev, port_slot_type,
            dcbaa: ManuallyDrop::new(dcbaa),
            scratch_array: ManuallyDrop::new(scratch_array),
            scratch: ManuallyDrop::new(scratch),
            cmd: ManuallyDrop::new(cmd),
            evt: ManuallyDrop::new(evt),
            // Capacity for the 32 kept + the one being pushed: never
            // reallocated (the HID tick drains events from IRQ context).
            cmd_done: Vec::with_capacity(33),
            slots: ManuallyDrop::new(slots),
            dead: false,
            next_serial: 1,
            held: crate::binding::HeldSlots::new(),
            pm: None,
        };

        // Run (INTE stays 0: this driver never takes the controller's IRQ).
        x.regs.set_op(OP_USBCMD, CMD_RUN);
        if !wait_until(100, || regs.op(OP_USBSTS) & STS_HCH == 0) {
            x.die("controller did not start");
            return Err("controller did not start");
        }

        if hcc1 & HCCPARAMS1_PPC != 0 {
            let mut powered = false;
            for p in 1..=max_ports {
                let sc = x.regs.portsc(p);
                if sc & PORTSC_PP == 0 {
                    x.regs.set_portsc(p, (sc & PORTSC_PRESERVE) | PORTSC_PP);
                    powered = true;
                }
            }
            if powered { sleep_ms(20); }
        }

        usb_log!("[XHCI] bus {}: xHCI {:x}.{:02x}, {} ports, {} of {} slots, {}-byte contexts, {}, {} scratchpad pages\n",
                 bus, x.hci_version >> 8, x.hci_version & 0xFF, max_ports, max_slots, max_slots_hw,
                 csz, if dma32 { "32-bit DMA" } else { "64-bit DMA" }, nscratch);
        x.log_root_hub();
        Ok(x)
    }

    /// One boot-log line per bus: root-hub port split by protocol revision and
    /// the raw PORTSC of every port (proof the root hub is alive).
    fn log_root_hub(&self) {
        use alloc::string::String;
        use core::fmt::Write;
        let mut groups = String::new();
        let n = self.max_ports as usize;
        let mut i = 0;
        while i < n {
            let rev = self.port_rev[i];
            let mut j = i;
            while j + 1 < n && self.port_rev[j + 1] == rev { j += 1; }
            if !groups.is_empty() { groups.push_str(", "); }
            let name = match rev { 2 => "USB2", 3 => "USB3", _ => "USB?" };
            if i == j { let _ = write!(groups, "{} port {}", name, i + 1); }
            else { let _ = write!(groups, "{} ports {}-{}", name, i + 1, j + 1); }
            i = j + 1;
        }
        let mut sc = String::new();
        for p in 1..=self.max_ports {
            let _ = write!(sc, " p{} {:#x}", p, self.regs.portsc(p));
        }
        usb_log!("[XHCI] bus {} root hub: {}; PORTSC{}\n", self.bus, groups, sc);
    }

    /// Halt the controller (Run/Stop = 0, wait HCH, reset). Returns whether
    /// it is guaranteed to have stopped all DMA.
    fn halt(&mut self) -> bool {
        self.regs.set_op(OP_USBCMD, self.regs.op(OP_USBCMD) & !CMD_RUN);
        let regs = self.regs;
        let halted = wait_until(100, || regs.op(OP_USBSTS) & STS_HCH != 0);
        if halted {
            regs.set_op(OP_USBCMD, CMD_HCRST);
            sleep_ms(1);
            let _ = wait_until(1000, || regs.op(OP_USBCMD) & CMD_HCRST == 0);
        }
        self.dead = true;
        halted
    }

    fn die(&mut self, why: &str) {
        if !self.dead {
            usb_log!("[XHCI] bus {}: controller failure ({}), halting it\n", self.bus, why);
            if !self.halt() {
                usb_log!("[XHCI] bus {}: controller will not halt; its DMA memory is leaked\n", self.bus);
            }
        }
    }

    pub fn max_ports(&self) -> u8 { self.max_ports }

    // ── events ──────────────────────────────────────────────────────────────

    /// Drain the event ring, filing every event, and advance ERDP.
    fn poll_events(&mut self) {
        if self.drain_events() {
            let sts = self.regs.op(OP_USBSTS);
            self.die(if sts & STS_HCE != 0 { "host controller error" } else { "host system error" });
        }
    }

    /// [`poll_events`] without the error handling that waits: returns true
    /// when the controller reports HSE/HCE, for a task-context caller to
    /// halt it. Safe from IRQ context (no waits, no allocation).
    fn drain_events(&mut self) -> bool {
        if self.dead { return false; }
        let mut n = 0usize;
        while let Some(ev) = self.evt.pop() {
            n += 1;
            match ev.ty() {
                TRB_EV_CMD_COMPLETION => {
                    if self.cmd_done.len() >= 32 { self.cmd_done.remove(0); }
                    self.cmd_done.push((ev.param & !0xF, ev.cc(), ev.slot()));
                }
                TRB_EV_TRANSFER => {
                    let dci = ((ev.control >> 16) & 0x1F) as usize;
                    let rec = Ev { ptr: ev.param, cc: ev.cc(), residual: ev.status & 0xFF_FFFF };
                    match self.ep_mut(ev.slot(), dci) {
                        Some(ep) if ep.events.len() < ep.events.capacity().max(EP_EVENTS_MAX) => ep.events.push(rec),
                        Some(_) => {}
                        None => usb_dbg!("[XHCI] stray transfer event slot {} dci {} cc {}\n", ev.slot(), dci, ev.cc()),
                    }
                }
                TRB_EV_PORT_STATUS => {
                    usb_dbg!("[XHCI] bus {}: port {} status change\n", self.bus, ev.param >> 24);
                }
                TRB_EV_HOST_CONTROLLER => {
                    usb_log!("[XHCI] bus {}: host controller event cc={}\n", self.bus, ev.cc());
                }
                _ => {}
            }
            if n >= 1024 { break; }
        }
        if n > 0 {
            self.regs.set_ir64(IR_ERDP, self.evt.erdp() | ERDP_EHB as u64);
        }
        self.regs.op(OP_USBSTS) & (STS_HSE | STS_HCE) != 0
    }

    fn submit_cmd(&mut self, t: Trb) -> u64 {
        let mut p = [0u64; 1];
        self.cmd.enqueue_td(&[t], &mut p);
        self.regs.doorbell(0, 0);
        p[0]
    }

    fn take_cmd(&mut self, ptr: u64) -> Option<(u8, u8)> {
        let i = self.cmd_done.iter().position(|c| c.0 == ptr)?;
        let (_, cc, slot) = self.cmd_done.remove(i);
        Some((cc, slot))
    }

    fn slot(&self, id: u8) -> Option<&Slot> {
        self.slots.get(id as usize).and_then(|s| s.as_deref())
    }
    fn slot_mut(&mut self, id: u8) -> Option<&mut Slot> {
        self.slots.get_mut(id as usize).and_then(|s| s.as_deref_mut())
    }
    fn ep_mut(&mut self, slot: u8, dci: usize) -> Option<&mut Endpoint> {
        self.slot_mut(slot)?.eps.get_mut(dci)?.as_mut()
    }

    /// Put new endpoints into the slot: the only way one gets there. EP0
    /// (DCI 1) and an endpoint that is in use are never replaced, because
    /// the controller and the owner of that endpoint still use its ring and
    /// its buffers. All or none.
    fn add_eps(&mut self, slot: u8, eps: Vec<(usize, Endpoint)>) -> Result<u32, &'static str> {
        let s = self.slot_mut(slot).ok_or("slot vanished")?;
        if s.gone { return Err("device gone"); }
        let mut mask = 0u32;
        for (dci, _) in &eps {
            match s.eps.get(*dci) {
                Some(None) if *dci >= 2 && mask & (1 << dci) == 0 => mask |= 1 << dci,
                Some(Some(_)) if *dci >= 2 => return Err("endpoint already configured"),
                _ => return Err("bad endpoint address"),
            }
        }
        for (dci, e) in eps { s.eps[dci] = Some(e); }
        Ok(mask)
    }

    /// Endpoint `dci` of device `serial`, never that of a later device on the same slot id.
    fn ep_of(&mut self, slot: u8, serial: u32, dci: usize) -> Option<&mut Endpoint> {
        if self.serial(slot) != serial { return None; }
        self.ep_mut(slot, dci)
    }

    fn ep_state(&self, slot: u8, serial: u32, dci: usize) -> Option<u32> {
        let s = self.slot(slot).filter(|s| s.serial == serial)?;
        s.out_ctx.sync_for_cpu();
        Some(Ctx::output(&s.out_ctx, self.csz).ep_state(dci))
    }

    fn serial(&self, slot: u8) -> u32 { self.slot(slot).map_or(0, |s| s.serial) }

    /// Whether `slot` still belongs to the device a handle was made for, and
    /// that device is connected.
    fn alive(&self, slot: u8, serial: u32) -> bool {
        self.serial(slot) == serial && self.port_connected(slot)
    }

    fn port_connected(&self, slot: u8) -> bool {
        match self.slot(slot) {
            Some(s) => !s.gone && self.regs.portsc(s.port) & PORTSC_CCS != 0,
            None => false,
        }
    }

    // ── transfers (lock held) ───────────────────────────────────────────────

    fn start_td(&mut self, slot: u8, dci: usize, trbs: &[Trb], control: bool) -> Result<Td, UsbErr> {
        if self.dead { return Err(UsbErr::Other(0xFF)); }
        let regs = self.regs;
        let serial = self.serial(slot);
        let ep = self.ep_mut(slot, dci).ok_or(UsbErr::Disconnected)?;
        let mut td = Td { ptrs: [0; TD_MAX_TRBS], lens: [0; TD_MAX_TRBS], n: trbs.len(), control, serial };
        for (i, t) in trbs.iter().enumerate() {
            if matches!(t.ty(), TRB_NORMAL | TRB_DATA) {
                td.lens[i] = t.status & 0x1_FFFF;
            }
        }
        ep.events.clear();
        ep.ring.enqueue_td(trbs, &mut td.ptrs);
        regs.doorbell(slot, dci as u32);
        Ok(td)
    }

    /// Has `td` finished? `Some(Ok(bytes))`, `Some(Err)`, or `None` (pending).
    fn check_td(&mut self, slot: u8, dci: usize, td: &Td) -> Option<Result<usize, UsbErr>> {
        if self.serial(slot) != td.serial { return Some(Err(UsbErr::Disconnected)); }
        let Some(ep) = self.ep_mut(slot, dci) else { return Some(Err(UsbErr::Disconnected)) };
        let last = td.n - 1;
        let mut short: Option<(usize, u32)> = None;
        for ev in ep.events.iter() {
            // Events for TRBs outside this TD are stale (a cancelled TD, or
            // the second event some controllers post after a short packet).
            let Some(k) = td.ptrs[..td.n].iter().position(|&p| p == ev.ptr) else { continue };
            match ev.cc {
                CC_SUCCESS => {
                    if k == last {
                        let s = short.or(if ev.residual != 0 { Some((k, ev.residual)) } else { None });
                        return Some(Ok(td.bytes(s)));
                    }
                }
                CC_SHORT => {
                    short = Some((k, ev.residual));
                    // A short packet ends a bulk TD; a control transfer
                    // still runs its status stage.
                    if !td.control || k == last {
                        return Some(Ok(td.bytes(short)));
                    }
                }
                cc => return Some(Err(map_cc(cc))),
            }
        }
        None
    }

    /// Build the input context for a Configure Endpoint that drops `drop`
    /// and (re-)adds `add` (DCI bitmasks), from each endpoint's stored
    /// parameters and current ring position. Returns its physical address.
    /// Input context for a Configure Endpoint that only rewrites the slot
    /// context of a hub: Hub = 1, Number of Ports, TT Think Time (§6.2.2).
    fn build_hub_input(&mut self, slot: u8, nports: u8, ttt: u32) -> Option<u64> {
        let csz = self.csz;
        let s = self.slot(slot)?;
        let inp = Ctx::input(&s.in_ctx, csz);
        let out = Ctx::output(&s.out_ctx, csz);
        s.out_ctx.sync_for_cpu();
        inp.clear();
        inp.set_add(1);
        inp.set_slot(0, out.slot(0) | (1 << 26));
        inp.set_slot(1, (out.slot(1) & 0x00FF_FFFF) | ((nports as u32) << 24));
        inp.set_slot(2, (out.slot(2) & !(3 << 16)) | (ttt << 16));
        inp.set_slot(3, 0);
        s.in_ctx.sync_for_device();
        Some(s.in_ctx.phys())
    }

    fn build_configure_input(&mut self, slot: u8, drop: u32, add: u32) -> Option<u64> {
        let csz = self.csz;
        let s = self.slot(slot)?;
        let inp = Ctx::input(&s.in_ctx, csz);
        let out = Ctx::output(&s.out_ctx, csz);
        s.out_ctx.sync_for_cpu();
        inp.clear();
        inp.set_drop(drop);
        inp.set_add(add | 1);
        let mut entries = 1u32;
        for (dci, e) in s.eps.iter().enumerate() {
            let stays = drop & !add & (1 << dci) == 0;
            if e.is_some() && stays && dci > entries as usize { entries = dci as u32; }
        }
        let dw0 = out.slot(0);
        inp.set_slot(0, (dw0 & !(0x1F << 27)) | (entries << 27));
        inp.set_slot(1, out.slot(1));
        inp.set_slot(2, out.slot(2));
        inp.set_slot(3, 0);
        for dci in 2..32usize {
            if add & (1 << dci) == 0 { continue; }
            let e = s.eps[dci].as_ref()?;
            inp.write_ep(dci, e.ep_type, e.mps, e.burst, e.interval, e.avg_trb, e.esit, e.ring.dequeue_ptr());
        }
        s.in_ctx.sync_for_device();
        Some(s.in_ctx.phys())
    }
}

impl Drop for Xhci {
    fn drop(&mut self) {
        let stopped = (self.dead && self.regs.op(OP_USBSTS) & STS_HCH != 0) || self.halt();
        if stopped {
            unsafe {
                ManuallyDrop::drop(&mut self.slots);
                ManuallyDrop::drop(&mut self.evt);
                ManuallyDrop::drop(&mut self.cmd);
                ManuallyDrop::drop(&mut self.scratch);
                ManuallyDrop::drop(&mut self.scratch_array);
                ManuallyDrop::drop(&mut self.dcbaa);
            }
        }
        // else: the controller may still DMA into these — leak them.
    }
}

/// USB Legacy Support capability: take ownership from the BIOS and disable
/// its SMIs.
fn bios_handoff(regs: &Regs, off: usize) {
    let Some(v) = regs.raw(off) else { return };
    if v & USBLEGSUP_BIOS_OWNED != 0 {
        regs.set_raw(off, v | USBLEGSUP_OS_OWNED);
        let released = wait_until(1000, || regs.raw(off).unwrap_or(0) & USBLEGSUP_BIOS_OWNED == 0);
        if released {
            usb_dbg!("[XHCI] BIOS handoff complete\n");
        } else {
            usb_log!("[XHCI] BIOS did not release the controller in 1 s, taking it\n");
            let v = regs.raw(off).unwrap_or(0);
            regs.set_raw(off, (v & !USBLEGSUP_BIOS_OWNED) | USBLEGSUP_OS_OWNED);
        }
    }
    if let Some(c) = regs.raw(off + 4) {
        regs.set_raw(off + 4, (c & USBLEGCTLSTS_KEEP) | USBLEGCTLSTS_SMI_EVENTS);
    }
}

/// A submitted TD: the physical address and data length of each TRB.
struct Td {
    ptrs: [u64; TD_MAX_TRBS],
    lens: [u32; TD_MAX_TRBS],
    n: usize,
    control: bool,
    /// `Slot::serial` of the device it was queued for.
    serial: u32,
}

impl Td {
    fn bytes(&self, short: Option<(usize, u32)>) -> usize {
        match short {
            None => self.lens[..self.n].iter().map(|&l| l as usize).sum(),
            Some((k, residual)) => {
                let before: usize = self.lens[..k].iter().map(|&l| l as usize).sum();
                before + (self.lens[k].saturating_sub(residual)) as usize
            }
        }
    }
}

// ── waiting (lock taken and released per poll) ──────────────────────────────

pub type Hc = Mutex<Xhci>;

/// Run one command; returns (completion code, slot id).
fn run_cmd(hc: &Hc, t: Trb) -> Result<(u8, u8), UsbErr> {
    let ptr = {
        let mut x = hc.lock();
        if x.dead { return Err(UsbErr::Other(0xFF)); }
        x.submit_cmd(t)
    };
    wait_cmd(hc, t.ty(), ptr)
}

/// A command about device `serial` on `slot`: not sent when that device is not there any more.
fn run_cmd_on(hc: &Hc, slot: u8, serial: u32, t: Trb) -> Result<(u8, u8), UsbErr> {
    let ptr = {
        let mut x = hc.lock();
        if x.dead { return Err(UsbErr::Other(0xFF)); }
        if serial == 0 || x.serial(slot) != serial { return Err(UsbErr::Disconnected); }
        x.submit_cmd(t)
    };
    wait_cmd(hc, t.ty(), ptr)
}

fn wait_cmd(hc: &Hc, ty: u32, ptr: u64) -> Result<(u8, u8), UsbErr> {
    let d = Deadline::after_ms(CMD_TIMEOUT_MS);
    loop {
        {
            let mut x = hc.lock();
            x.poll_events();
            if let Some(r) = x.take_cmd(ptr) {
                usb_dbg!("[XHCI] cmd {} -> cc {} slot {}\n", ty, r.0, r.1);
                return Ok(r);
            }
            if x.dead { return Err(UsbErr::Other(0xFF)); }
            if d.expired() {
                usb_log!("[XHCI] bus {}: command type {} timed out, aborting the command ring\n", x.bus, ty);
                abort_command(&mut x, ptr);
                return Err(UsbErr::Timeout);
            }
        }
        platform::relax();
    }
}

/// Abort the command ring after a command timed out, and turn the stuck
/// command into a no-op so it is not executed when the ring restarts.
fn abort_command(x: &mut Xhci, ptr: u64) {
    x.regs.set_op(OP_CRCR, CRCR_CA);
    x.regs.set_op(OP_CRCR + 4, 0);
    let regs = x.regs;
    if !wait_until(5000, || regs.op(OP_CRCR) & CRCR_CRR == 0) {
        x.die("command ring abort failed");
        return;
    }
    x.poll_events();
    if x.take_cmd(ptr).is_none() {
        x.cmd.neutralise(ptr, TRB_NOOP_CMD);
    }
}

/// Wait for `td` on (slot, dci). On timeout or disconnect the TD is
/// cancelled before returning.
fn wait_td(hc: &Hc, slot: u8, dci: usize, td: &Td, timeout_ms: u32) -> Result<usize, UsbErr> {
    wait_td_or(hc, slot, dci, td, timeout_ms, &|| false)
}

/// [`wait_td`] that also takes `stop` for the end of the time: the TD is cancelled the same way, and the
/// result is `Timeout`.
fn wait_td_or(hc: &Hc, slot: u8, dci: usize, td: &Td, timeout_ms: u32, stop: &dyn Fn() -> bool) -> Result<usize, UsbErr> {
    let d = Deadline::after_ms(timeout_ms);
    loop {
        let gone = {
            let mut x = hc.lock();
            x.poll_events();
            if let Some(r) = x.check_td(slot, dci, td) {
                let connected = x.port_connected(slot);
                return r.map_err(|e| match e {
                    UsbErr::Other(_) if !connected => UsbErr::Disconnected,
                    e => e,
                });
            }
            if x.dead { return Err(UsbErr::Other(0xFF)); }
            !x.port_connected(slot)
        };
        if gone || d.expired() || stop() {
            // A TD that completed while the endpoint was being stopped is a result, not a timeout: its
            // data was already DMAed and the device saw it acknowledged, so dropping it would lose it.
            if !gone {
                if let Ok(Some(r)) = recover_ep_for(hc, slot, td.serial, dci, Some(td)) { return r; }
            } else {
                let _ = recover_ep(hc, slot, td.serial, dci);
            }
            return Err(if gone { UsbErr::Disconnected } else { UsbErr::Timeout });
        }
        platform::relax();
    }
}

/// The right to fill in a slot's input context and run the command that
/// reads it: there is one context for each slot, and two tasks may configure
/// different endpoints of a device. An owner that never comes back (its
/// thread was killed while it waited) loses the right after the longest time
/// a command can take.
struct InputCtx<'a> { hc: &'a Hc, slot: u8, serial: u32, ticket: u32 }

impl<'a> InputCtx<'a> {
    fn claim(hc: &'a Hc, slot: u8, serial: u32) -> Result<Self, &'static str> {
        let d = Deadline::after_ms(CMD_TIMEOUT_MS + 6000);
        loop {
            {
                let mut x = hc.lock();
                let s = x.slot_mut(slot).filter(|s| s.serial == serial).ok_or("slot vanished")?;
                if s.ctx_owner == 0 || d.expired() {
                    s.ctx_ticket = s.ctx_ticket.wrapping_add(1).max(1);
                    s.ctx_owner = s.ctx_ticket;
                    return Ok(InputCtx { hc, slot, serial, ticket: s.ctx_ticket });
                }
            }
            platform::relax();
        }
    }
}

impl Drop for InputCtx<'_> {
    fn drop(&mut self) {
        let mut x = self.hc.lock();
        let Some(s) = x.slot_mut(self.slot).filter(|s| s.serial == self.serial) else { return };
        if s.ctx_owner == self.ticket { s.ctx_owner = 0; }
    }
}

/// Drop the endpoints of `mask`. They leave the slot, and their memory is
/// freed, only after the controller confirmed that it let go of them. In
/// every other case they stay: with a device that left, or a controller that
/// failed, until the slot is released.
fn drop_eps(hc: &Hc, slot: u8, serial: u32, mask: u32) -> Result<(), &'static str> {
    let _ctx = InputCtx::claim(hc, slot, serial)?;
    let in_phys = {
        let mut x = hc.lock();
        if x.dead || !x.alive(slot, serial) { return Ok(()); }
        x.build_configure_input(slot, mask, 0).ok_or("slot vanished")?
    };
    let r = run_cmd_on(hc, slot, serial, Trb::new(TRB_CONFIGURE_EP, in_phys, 0, (slot as u32) << 24));
    if !matches!(r, Ok((CC_SUCCESS, _))) {
        usb_log!("[XHCI] slot {}: endpoints {:#x} not dropped ({:?})\n", slot, mask, r);
        return Err("Configure Endpoint failed");
    }
    let _old = take_eps(&mut hc.lock(), slot, serial, mask);
    Ok(())
}

/// Add endpoints to a slot and tell the controller (Configure Endpoint). A
/// refusal takes them out again; after a timeout they stay, because the
/// controller may still have accepted them.
fn configure_eps(hc: &Hc, slot: u8, serial: u32, eps: Vec<(usize, Endpoint)>) -> Result<(), &'static str> {
    let _ctx = InputCtx::claim(hc, slot, serial)?;
    let (mask, in_phys) = {
        let mut x = hc.lock();
        if x.serial(slot) != serial { return Err("slot vanished"); }
        let mask = x.add_eps(slot, eps)?;
        (mask, x.build_configure_input(slot, 0, mask).ok_or("slot vanished")?)
    };
    if mask == 0 { return Ok(()); }
    let (cc, _) = run_cmd_on(hc, slot, serial, Trb::new(TRB_CONFIGURE_EP, in_phys, 0, (slot as u32) << 24))
        .map_err(|_| "Configure Endpoint timed out")?;
    if cc == CC_SUCCESS { return Ok(()); }
    usb_log!("[XHCI] slot {}: Configure Endpoint cc={}{}\n", slot, cc,
             if cc == CC_BANDWIDTH { " (not enough bandwidth)" } else { "" });
    let _old = take_eps(&mut hc.lock(), slot, serial, mask);
    Err("Configure Endpoint failed")
}

/// Take the endpoints of `mask` out of the slot, for the caller to free. Nothing when the slot id has another device by now.
fn take_eps(x: &mut Xhci, slot: u8, serial: u32, mask: u32) -> Vec<Endpoint> {
    let Some(s) = x.slot_mut(slot).filter(|s| s.serial == serial) else { return Vec::new() };
    (2..32usize).filter(|d| mask & (1 << d) != 0).filter_map(|d| s.eps.get_mut(d)?.take()).collect()
}

/// A class driver let go of the function: stop and drop every endpoint it
/// left configured, and select the configuration again so that the device
/// starts over too (alternate settings and data toggles), for the driver
/// that gets the function next. Nothing happens when the device left, even
/// if another one has its slot id by now. Task context.
pub fn release_eps(f: &isoch::UsbFunction) { release_eps_of(&f.hc, f.slot, f.serial, f.config_value) }

fn release_eps_of(hc: &Hc, slot: u8, serial: u32, config_value: u8) {
    let mask = {
        let x = hc.lock();
        if x.dead || !x.alive(slot, serial) { return; } // freed with the slot
        let Some(s) = x.slot(slot) else { return };
        (2..32usize).filter(|&d| s.eps.get(d).is_some_and(|e| e.is_some())).fold(0u32, |m, d| m | 1 << d)
    };
    if mask == 0 { return; }
    for dci in (2..32usize).filter(|d| mask & (1 << d) != 0) {
        let _ = run_cmd_on(hc, slot, serial, ep_cmd(TRB_STOP_EP, slot, dci)); // an error means it does not run
    }
    if drop_eps(hc, slot, serial, mask).is_err() { return; }
    let _ = control_on(hc, slot, serial, 0x00, 9, config_value as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS);
}

fn ep_cmd(ty: u32, slot: u8, dci: usize) -> Trb {
    Trb::new(ty, 0, 0, (slot as u32) << 24 | (dci as u32) << 16)
}

/// Bring a halted, stopped or running endpoint back to an idle Stopped
/// state with its dequeue pointer at our enqueue pointer, discarding any
/// TD still on the ring. If this fails the controller is halted, so the
/// endpoint's buffers can never be written behind our back.
fn recover_ep(hc: &Hc, slot: u8, serial: u32, dci: usize) -> Result<(), UsbErr> {
    recover_ep_for(hc, slot, serial, dci, None).map(|_| ())
}

/// `recover_ep`, and if `td` finished before the endpoint stopped, its result.
fn recover_ep_for(hc: &Hc, slot: u8, serial: u32, dci: usize, td: Option<&Td>) -> Result<Option<Result<usize, UsbErr>>, UsbErr> {
    let r = recover_ep_inner(hc, slot, serial, dci, td);
    if r.is_err() {
        quarantine_slot(hc, slot, serial, "endpoint recovery failed");
    }
    r
}

/// A slot whose endpoint cannot be recovered is disabled (the controller
/// then stops all DMA for it) instead of halting the whole controller the
/// root disk may sit on. Only if Disable Slot itself fails does the
/// controller die, so the endpoint's buffers can never be written behind
/// our back.
pub(crate) fn quarantine_slot(hc: &Hc, slot: u8, serial: u32, why: &str) {
    {
        let mut x = hc.lock();
        if x.dead || serial == 0 || x.serial(slot) != serial { return; }
        // Drivers and the device list still know this device by the slot id.
        x.held.set(slot, true);
        usb_log!("[XHCI] bus {}: slot {}: {}, disabling the slot\n", x.bus, slot, why);
    }
    disable_slot(hc, slot, serial);
    let mut x = hc.lock();
    if !x.dead && x.serial(slot) == serial {
        x.die("slot would not disable after endpoint failure");
    }
}

fn recover_ep_inner(hc: &Hc, slot: u8, serial: u32, dci: usize, td: Option<&Td>) -> Result<Option<Result<usize, UsbErr>>, UsbErr> {
    let state = hc.lock().ep_state(slot, serial, dci).ok_or(UsbErr::Disconnected)?;
    if state != EP_STATE_HALTED {
        let (cc, _) = run_cmd_on(hc, slot, serial, ep_cmd(TRB_STOP_EP, slot, dci))?;
        if cc != CC_SUCCESS && cc != CC_CONTEXT_STATE {
            return Err(UsbErr::Other(cc));
        }
    }
    if hc.lock().ep_state(slot, serial, dci) == Some(EP_STATE_HALTED) {
        // TSP = 0: also resets the host-side data toggle / sequence number.
        let (cc, _) = run_cmd_on(hc, slot, serial, ep_cmd(TRB_RESET_EP, slot, dci))?;
        if cc != CC_SUCCESS { return Err(UsbErr::Other(cc)); }
    }
    let done = td.and_then(|t| { let mut x = hc.lock(); x.poll_events(); x.check_td(slot, dci, t).filter(|r| r.is_ok()) });
    set_tr_deq(hc, slot, serial, dci)?;
    Ok(done)
}

fn set_tr_deq(hc: &Hc, slot: u8, serial: u32, dci: usize) -> Result<(), UsbErr> {
    let deq = {
        let mut x = hc.lock();
        x.ep_of(slot, serial, dci).ok_or(UsbErr::Disconnected)?.ring.dequeue_ptr()
    };
    let t = Trb::new(TRB_SET_TR_DEQ, deq, 0, (slot as u32) << 24 | (dci as u32) << 16);
    let (cc, _) = run_cmd_on(hc, slot, serial, t)?;
    let mut x = hc.lock();
    if let Some(ep) = x.ep_of(slot, serial, dci) { ep.events.clear(); }
    if cc != CC_SUCCESS { return Err(UsbErr::Other(cc)); }
    Ok(())
}

/// Reset the host-side sequence state of a bulk endpoint so it matches a
/// device that is about to receive CLEAR_FEATURE(ENDPOINT_HALT).
fn reset_ep_toggle(hc: &Hc, slot: u8, serial: u32, dci: usize) -> Result<(), UsbErr> {
    let state = hc.lock().ep_state(slot, serial, dci).ok_or(UsbErr::Disconnected)?;
    if state == EP_STATE_HALTED {
        let (cc, _) = run_cmd_on(hc, slot, serial, ep_cmd(TRB_RESET_EP, slot, dci))?;
        if cc != CC_SUCCESS { return Err(UsbErr::Other(cc)); }
        return set_tr_deq(hc, slot, serial, dci);
    }
    // Not halted: Reset Endpoint would be a context-state error, so drop
    // and re-add the endpoint, which reinitialises its sequence state.
    if state == EP_STATE_RUNNING {
        let (cc, _) = run_cmd_on(hc, slot, serial, ep_cmd(TRB_STOP_EP, slot, dci))?;
        if cc != CC_SUCCESS && cc != CC_CONTEXT_STATE { return Err(UsbErr::Other(cc)); }
    }
    let bit = 1u32 << dci;
    let _ctx = InputCtx::claim(hc, slot, serial).map_err(|_| UsbErr::Disconnected)?;
    let inp = {
        let mut x = hc.lock();
        if x.serial(slot) != serial { return Err(UsbErr::Disconnected); }
        x.build_configure_input(slot, bit, bit).ok_or(UsbErr::Disconnected)?
    };
    let (cc, _) = run_cmd_on(hc, slot, serial, Trb::new(TRB_CONFIGURE_EP, inp, 0, (slot as u32) << 24))?;
    let mut x = hc.lock();
    if let Some(ep) = x.ep_of(slot, serial, dci) { ep.events.clear(); }
    if cc != CC_SUCCESS { return Err(UsbErr::Other(cc)); }
    Ok(())
}

pub(crate) enum CtrlData<'a> {
    None,
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

/// A control transfer on EP0. A STALL (or any other error) is recovered
/// (Reset Endpoint + Set TR Dequeue) before returning, so EP0 is always
/// usable for the next request.
#[allow(clippy::too_many_arguments)]
fn control(hc: &Hc, slot: u8, req_type: u8, req: u8, value: u16, index: u16,
           data: CtrlData<'_>, timeout_ms: u32) -> Result<usize, UsbErr> {
    let serial = hc.lock().serial(slot);
    control_on(hc, slot, serial, req_type, req, value, index, data, timeout_ms)
}

/// [`control`] for device `serial`: a request made for it never goes to the next device on the slot id.
#[allow(clippy::too_many_arguments)]
fn control_on(hc: &Hc, slot: u8, serial: u32, req_type: u8, req: u8, value: u16, index: u16,
              data: CtrlData<'_>, timeout_ms: u32) -> Result<usize, UsbErr> {
    let (len, dir_in) = match &data {
        CtrlData::None => (0usize, false),
        CtrlData::In(b) => (b.len(), true),
        CtrlData::Out(b) => (b.len(), false),
    };
    let td = {
        let mut x = hc.lock();
        let s = x.slot(slot).filter(|s| s.serial == serial).ok_or(UsbErr::Disconnected)?;
        if len > s.ctrl_buf.len() { return Err(UsbErr::Other(0xFF)); }
        let buf_phys = s.ctrl_buf.phys();
        if let CtrlData::Out(b) = &data {
            s.ctrl_buf.copy_in(0, b);
            s.ctrl_buf.sync_for_device();
        }
        let setup = req_type as u64 | (req as u64) << 8 | (value as u64) << 16
            | (index as u64) << 32 | (len as u64) << 48;
        let trt = if len == 0 { 0 } else if dir_in { 3 } else { 2 };
        let mut trbs = [Trb::default(); 3];
        let mut n = 0;
        trbs[n] = Trb::new(TRB_SETUP, setup, 8, TRB_IDT | trt << 16);
        n += 1;
        if len > 0 {
            trbs[n] = Trb::new(TRB_DATA, buf_phys, len as u32, TRB_ISP | if dir_in { TRB_DIR_IN } else { 0 });
            n += 1;
        }
        let status_in = len == 0 || !dir_in;
        trbs[n] = Trb::new(TRB_STATUS, 0, 0, TRB_IOC | if status_in { TRB_DIR_IN } else { 0 });
        n += 1;
        x.start_td(slot, 1, &trbs[..n], true)?
    };
    match wait_td(hc, slot, 1, &td, timeout_ms) {
        Ok(got) => {
            let got = got.min(len);
            if let CtrlData::In(b) = data {
                let x = hc.lock();
                let s = x.slot(slot).filter(|s| s.serial == td.serial).ok_or(UsbErr::Disconnected)?;
                s.ctrl_buf.sync_for_cpu();
                s.ctrl_buf.copy_out(0, &mut b[..got]);
            }
            Ok(got)
        }
        Err(e) => {
            if !matches!(e, UsbErr::Timeout | UsbErr::Disconnected) {
                let _ = recover_ep(hc, slot, serial, 1);
            }
            usb_dbg!("[XHCI] control {:02x}/{:02x} v={:04x} i={:04x} len={} failed: {:?}\n",
                     req_type, req, value, index, len, e);
            Err(e)
        }
    }
}

/// A bulk transfer through the endpoint's bounce buffer: chunks of up to
/// 1 MiB, each one TD of chained ≤ 64 KiB TRBs. A short IN chunk ends the
/// transfer. On STALL the endpoint is left halted (the class driver
/// recovers with clear_halt_*); on any other error it is recovered.
fn bulk(hc: &Hc, slot: u8, serial: u32, dci: usize, out: Option<&[u8]>, inb: Option<&mut [u8]>,
        timeout_ms: u32) -> Result<usize, UsbErr> {
    bulk_or(hc, slot, serial, dci, out, inb, timeout_ms, &|| false)
}

/// [`bulk`] that ends early, as with a timeout, once `stop` says so.
fn bulk_or(hc: &Hc, slot: u8, serial: u32, dci: usize, out: Option<&[u8]>, mut inb: Option<&mut [u8]>,
           timeout_ms: u32, stop: &dyn Fn() -> bool) -> Result<usize, UsbErr> {
    let total = match (&out, &inb) {
        (Some(b), _) => b.len(),
        (_, Some(b)) => b.len(),
        _ => 0,
    };
    let mut done = 0usize;
    loop {
        let chunk = (total - done).min(TD_MAX_BYTES);
        let td = {
            let mut x = hc.lock();
            if x.dead { return Err(UsbErr::Other(0xFF)); }
            if x.serial(slot) != serial { return Err(UsbErr::Disconnected); }
            let dma32 = x.dma32;
            let ep = x.ep_mut(slot, dci).ok_or(UsbErr::Disconnected)?;
            let want = chunk.max(1).next_power_of_two().max(TRB_MAX_BYTES);
            if ep.bounce.as_ref().map_or(true, |b| b.len() < want) {
                // Safe to free the old buffer: no TD is outstanding on this
                // endpoint (transfers are synchronous and a failed TD is
                // always cancelled before its call returns).
                ep.bounce = None;
                let b = DmaBuf::new_streaming(want, dma32).ok_or(UsbErr::Other(0xFF))?;
                usb_dbg!("[XHCI] slot {} dci {}: bounce buffer {} KiB at {:#x}\n", slot, dci, want / 1024, b.phys());
                ep.bounce = Some(b);
            }
            let bounce = ep.bounce.as_ref().unwrap();
            if let Some(src) = out {
                bounce.copy_in(0, &src[done..done + chunk]);
            }
            bounce.sync_for_device();
            let base = bounce.phys();
            let mps = ep.mps.max(1) as usize;
            let ntrbs = chunk.div_ceil(TRB_MAX_BYTES).max(1);
            let mut trbs = [Trb::default(); TD_MAX_TRBS];
            for (i, t) in trbs.iter_mut().enumerate().take(ntrbs) {
                let off = i * TRB_MAX_BYTES;
                let l = (chunk - off).min(TRB_MAX_BYTES);
                let last = i + 1 == ntrbs;
                // TD Size: packets still to come after this TRB (max 31).
                let td_size = if last { 0 } else { (chunk - off - l).div_ceil(mps).min(31) as u32 };
                let flags = TRB_ISP | if last { TRB_IOC } else { TRB_CH };
                *t = Trb::new(TRB_NORMAL, base + off as u64, l as u32 | td_size << 17, flags);
            }
            x.start_td(slot, dci, &trbs[..ntrbs], false)?
        };
        let got = match wait_td_or(hc, slot, dci, &td, timeout_ms, stop) {
            Ok(g) => g.min(chunk),
            Err(e) => {
                if !matches!(e, UsbErr::Timeout | UsbErr::Disconnected | UsbErr::Stall) {
                    let _ = recover_ep(hc, slot, serial, dci);
                }
                usb_dbg!("[XHCI] bulk slot {} dci {} len {} failed: {:?}\n", slot, dci, chunk, e);
                return Err(e);
            }
        };
        if let Some(dst) = inb.as_mut() {
            let mut x = hc.lock();
            if x.serial(slot) != serial { return Err(UsbErr::Disconnected); }
            let ep = x.ep_mut(slot, dci).ok_or(UsbErr::Disconnected)?;
            let bounce = ep.bounce.as_ref().filter(|b| b.len() >= got).ok_or(UsbErr::Other(0xFF))?;
            bounce.sync_for_cpu();
            bounce.copy_out(0, &mut dst[done..done + got]);
        }
        done += got;
        if got < chunk || done >= total { return Ok(done); }
    }
}

// ── enumeration ─────────────────────────────────────────────────────────────

/// Reset/enable a root port; returns the port speed ID.
fn reset_port(regs: &Regs, port: u8, rev: u8) -> Result<u8, &'static str> {
    let sc = regs.portsc(port);
    if sc & PORTSC_CCS == 0 { return Err("no device"); }
    let ss_speed = ((sc >> PORTSC_SPEED_SHIFT) & 0xF) as u8 >= SPEED_SS;
    if rev == 3 || (rev == 0 && ss_speed) {
        // USB3: the link trains by itself and the port enables in U0.
        if !wait_until(300, || regs.portsc(port) & PORTSC_PED != 0) {
            let sc = regs.portsc(port);
            regs.set_portsc(port, (sc & PORTSC_PRESERVE) | PORTSC_WPR);
            if !wait_until(500, || {
                let s = regs.portsc(port);
                s & (PORTSC_PRC | PORTSC_WRC) != 0 && s & PORTSC_PR == 0
            }) {
                return Err("USB3 warm reset timed out");
            }
        }
    } else {
        regs.set_portsc(port, (sc & PORTSC_PRESERVE) | PORTSC_PR);
        if !wait_until(500, || {
            let s = regs.portsc(port);
            s & PORTSC_PRC != 0 && s & PORTSC_PR == 0
        }) {
            return Err("port reset timed out");
        }
        sleep_ms(10); // TRSTRCY
    }
    let s = regs.portsc(port);
    regs.set_portsc(port, (s & PORTSC_PRESERVE) | (s & PORTSC_CHANGE));
    let s = regs.portsc(port);
    if s & PORTSC_CCS == 0 { return Err("device disconnected during reset"); }
    if s & PORTSC_PED == 0 { return Err("port not enabled after reset"); }
    Ok(((s >> PORTSC_SPEED_SHIFT) & 0xF) as u8)
}

/// What enumeration learned about a device.
pub struct Enumerated {
    pub info: crate::UsbDeviceInfo,
    pub bulk: Option<XhciBulk>,
    /// Configured boot HID interfaces (keyboard / mouse).
    pub hid: Vec<HidPipe>,
    /// A hub: its downstream ports, for the hot-plug scan.
    pub hub: Option<HubPorts>,
    /// A configured function with audio streaming (isochronous) interfaces,
    /// for a class driver to open [`isoch::IsochPipe`]s on.
    pub audio: Option<isoch::UsbFunction>,
}

#[derive(Clone, Copy, Default)]
struct EpDesc { addr: u8, mps: u16, burst: u8 }

#[derive(Clone, Copy, Default)]
struct BotIface { iface: u8, alt: u8, subclass: u8, ep_in: EpDesc, ep_out: EpDesc }

struct ConfigInfo {
    value: u8,
    first_class: u8,
    bot: Option<BotIface>,
    uas_seen: bool,
}

fn finish_iface(cur: &Option<BotIface>, is_bot: bool, ci: &mut ConfigInfo) {
    if let (Some(c), true) = (cur, is_bot) {
        if c.ep_in.addr != 0 && c.ep_out.addr != 0 {
            let better = match &ci.bot {
                None => true,
                Some(b) => b.subclass != 0x06 && c.subclass == 0x06,
            };
            if better { ci.bot = Some(*c); }
        }
    }
}

/// Walk a full configuration descriptor looking for a bulk-only
/// mass-storage interface (class 08, protocol 0x50), in any alternate
/// setting — UAS devices (protocol 0x62) expose BOT as another alt.
fn parse_config(d: &[u8]) -> ConfigInfo {
    let mut ci = ConfigInfo { value: d.get(5).copied().unwrap_or(1), first_class: 0, bot: None, uas_seen: false };
    let mut cur: Option<BotIface> = None;
    let mut cur_is_bot = false;
    // Direction of the bulk endpoint just before, which a companion belongs to.
    let mut last_bulk: Option<bool> = None;
    let mut seen_iface = false;
    let mut off = 0usize;
    while off + 2 <= d.len() {
        let len = d[off] as usize;
        let ty = d[off + 1];
        if len < 2 || off + len > d.len() { break; }
        let b = &d[off..off + len];
        match ty {
            crate::descriptor::DT_INTERFACE if len >= 9 => {
                finish_iface(&cur, cur_is_bot, &mut ci);
                let (class, sub, proto) = (b[5], b[6], b[7]);
                if !seen_iface { ci.first_class = class; seen_iface = true; }
                if class == 0x08 && proto == 0x62 { ci.uas_seen = true; }
                cur_is_bot = class == 0x08 && proto == 0x50;
                cur = Some(BotIface { iface: b[2], alt: b[3], subclass: sub, ..Default::default() });
            }
            crate::descriptor::DT_ENDPOINT if len >= 7 => {
                last_bulk = None;
                if let Some(c) = cur.as_mut() {
                    let addr = b[2];
                    let mps = u16::from_le_bytes([b[4], b[5]]) & 0x7FF;
                    if b[3] & 0x3 == 2 {
                        let e = EpDesc { addr, mps, burst: 0 };
                        let dir_in = addr & 0x80 != 0;
                        let slot = if dir_in { &mut c.ep_in } else { &mut c.ep_out };
                        if slot.addr == 0 { *slot = e; last_bulk = Some(dir_in); }
                    }
                }
            }
            crate::descriptor::DT_SS_ENDPOINT if len >= 6 => {
                if let (Some(c), Some(dir_in)) = (cur.as_mut(), last_bulk.take()) {
                    let e = if dir_in { &mut c.ep_in } else { &mut c.ep_out };
                    e.burst = b[2].min(15);
                }
            }
            _ => {}
        }
        off += len;
    }
    finish_iface(&cur, cur_is_bot, &mut ci);
    ci
}

fn get_string(hc: &Hc, slot: u8, serial: u32, idx: u8, langid: u16) -> String {
    let mut s = String::new();
    if idx == 0 { return s; }
    let mut buf = [0u8; 255];
    let Ok(n) = control_on(hc, slot, serial, 0x80, 6, 0x0300 | idx as u16, langid, CtrlData::In(&mut buf), ENUM_CTRL_TIMEOUT_MS)
    else { return s };
    let n = n.min(buf[0] as usize);
    let mut i = 2;
    while i + 1 < n {
        let c = u16::from_le_bytes([buf[i], buf[i + 1]]);
        s.push(if (0x20..0x7F).contains(&c) { c as u8 as char } else { '?' });
        i += 2;
    }
    String::from(s.trim())
}

/// Get a device slot whose id nobody uses any more, and the `Slot::serial` for its device.
fn enable_slot(hc: &Hc, slot_type: u8) -> Result<(u8, u32), &'static str> {
    let mut parked: Vec<u8> = Vec::new();
    let r = loop {
        match run_cmd(hc, Trb::new(TRB_ENABLE_SLOT, 0, 0, (slot_type as u32) << 16)) {
            Err(_) => break Err("Enable Slot timed out"),
            Ok((CC_SUCCESS, id)) if id != 0 => {
                let mut x = hc.lock();
                if !x.held.has(id) {
                    // The controller gives out free ids only: what is left here belongs to a device whose slot was
                    // disabled by a thread that never came back.
                    let _old = x.slots.get_mut(id as usize).and_then(|s| s.take());
                    let serial = x.next_serial;
                    x.next_serial = serial.wrapping_add(1).max(1); // 0 = no device
                    break Ok((id, serial));
                }
                drop(x);
                parked.push(id); // keep it while asking for the next one
            }
            Ok(_) => break Err("Enable Slot failed"),
        }
    };
    for id in parked {
        let _ = run_cmd(hc, Trb::new(TRB_DISABLE_SLOT, 0, 0, (id as u32) << 24));
    }
    r
}

/// Tear down the slot of a device that never got into the device list.
fn abandon_slot(hc: &Hc, slot: u8, serial: u32) {
    disable_slot(hc, slot, serial);
    let mut x = hc.lock();
    if x.slot(slot).is_none() { x.held.set(slot, false); }
}

/// Tear the slot of device `serial` down. Memory is released only if the
/// controller confirms the slot is disabled (or is halted). The controller
/// may give the id to another device as soon as the command is done, so one
/// thread at a time sends it, and nothing of another device is touched.
fn disable_slot(hc: &Hc, slot: u8, serial: u32) {
    if serial == 0 { return; }
    let d = Deadline::after_ms(CMD_TIMEOUT_MS + 6000);
    loop {
        {
            let mut x = hc.lock();
            let Some(s) = x.slot_mut(slot).filter(|s| s.serial == serial) else { return };
            // A thread that was killed while it waited never clears the mark.
            if !s.disabling || d.expired() { s.disabling = true; break; }
        }
        platform::relax();
    }
    let ok = matches!(run_cmd_on(hc, slot, serial, Trb::new(TRB_DISABLE_SLOT, 0, 0, (slot as u32) << 24)),
                      Ok((CC_SUCCESS | CC_SLOT_NOT_ENABLED, _)));
    let mut x = hc.lock();
    if x.serial(slot) != serial { return; }
    let halted = x.dead && x.regs.op(OP_USBSTS) & STS_HCH != 0;
    let _old = if ok || halted {
        x.dcbaa.write64(slot as usize * 8, 0);
        x.slots.get_mut(slot as usize).and_then(|s| s.take())
    } else {
        usb_log!("[XHCI] bus {}: slot {} would not disable; keeping its memory\n", x.bus, slot);
        if let Some(s) = x.slot_mut(slot) { s.disabling = false; }
        None
    };
    drop(x);
}

/// Enumerate the device on root `port`.
fn enumerate_port(hc: &Arc<Hc>, port: u8) -> Result<Enumerated, &'static str> {
    let (regs, rev, slot_type, bus) = {
        let x = hc.lock();
        (x.regs, x.port_rev[port as usize - 1], x.port_slot_type[port as usize - 1], x.bus)
    };
    let speed = reset_port(&regs, port, rev)?;
    usb_dbg!("[XHCI] bus {} port {}: USB{} port, {} device\n", bus, port, if rev == 0 { 2 } else { rev }, speed_name(speed));

    let (slot, serial) = enable_slot(hc, slot_type)?;

    match enumerate_slot(hc, port, slot, serial, speed, 0, 0) {
        Ok(e) => Ok(e),
        Err(e) => {
            abandon_slot(hc, slot, serial);
            Err(e)
        }
    }
}

fn desc_speed(speed: u8) -> crate::cfgdesc::Speed {
    use crate::cfgdesc::Speed;
    match speed {
        SPEED_LS => Speed::Low,
        SPEED_FS => Speed::Full,
        SPEED_HS => Speed::High,
        _ => Speed::Super,
    }
}

/// Exchange the EP0 buffer of a device nothing else talks to yet. The old one is returned, to be freed without the lock.
fn swap_ctrl_buf(hc: &Hc, slot: u8, serial: u32, b: DmaBuf) -> Option<DmaBuf> {
    let mut x = hc.lock();
    let s = x.slot_mut(slot).filter(|s| s.serial == serial)?;
    Some(core::mem::replace(&mut s.ctrl_buf, b))
}

/// The configuration descriptor with everything behind it, `total` bytes as its header says (at most 64 KiB - 1): cameras have more than fits
/// into the EP0 buffer, so a larger one takes its place for this one transfer. Without the memory for that the descriptor is cut.
fn read_config(hc: &Hc, slot: u8, serial: u32, total: usize) -> Result<Vec<u8>, &'static str> {
    let mut total = total.max(9);
    let mut small = None;
    if total > CTRL_BUF_BYTES {
        let dma32 = hc.lock().dma32;
        match DmaBuf::new(total.next_power_of_two(), dma32) {
            Some(b) => small = Some(swap_ctrl_buf(hc, slot, serial, b).ok_or("slot vanished")?),
            None => {
                usb_log!("[XHCI] slot {}: no memory for a configuration descriptor of {} bytes, cut to {}\n", slot, total, CTRL_BUF_BYTES);
                total = CTRL_BUF_BYTES;
            }
        }
    }
    let mut cfg = Vec::new();
    let r = match cfg.try_reserve_exact(total) {
        Ok(()) => {
            cfg.resize(total, 0u8);
            control_on(hc, slot, serial, 0x80, 6, 0x0200, 0, CtrlData::In(&mut cfg), ENUM_CTRL_TIMEOUT_MS)
                .map_err(|_| "GET_DESCRIPTOR(config) failed")
        }
        Err(_) => Err("oom: configuration descriptor"),
    };
    // After an error the slot is given up, and the large buffer with it: a transfer that could not be stopped may still write to it.
    let got = r?;
    if let Some(b) = small { let _large = swap_ctrl_buf(hc, slot, serial, b); }
    cfg.truncate(got);
    Ok(cfg)
}

/// `port` is the root port; `route` the route string below it and `tt` the
/// slot context DW2 (transaction translator) for a device behind a hub.
fn enumerate_slot(hc: &Arc<Hc>, port: u8, slot: u8, serial: u32, speed: u8, route: u32, tt: u32)
    -> Result<Enumerated, &'static str>
{
    let (csz, dma32, bus) = {
        let x = hc.lock();
        (x.csz, x.dma32, x.bus)
    };
    let mps0 = default_mps0(speed);
    // Slot state: contexts, EP0 ring, and the DCBAA entry.
    let made = (|| {
        let mut x = hc.lock();
        if slot as usize >= x.slots.len() { return Err("slot id out of range"); }
        let out_ctx = DmaBuf::new(4096, dma32).ok_or("oom: output context")?;
        let in_ctx = DmaBuf::new(4096, dma32).ok_or("oom: input context")?;
        let ctrl_buf = DmaBuf::new(CTRL_BUF_BYTES, dma32).ok_or("oom: control buffer")?;
        let ring = ProducerRing::new(dma32).ok_or("oom: EP0 ring")?;
        let mut eps = Vec::with_capacity(32);
        eps.resize_with(32, || None);
        let deq = ring.dequeue_ptr();
        eps[1] = Some(Endpoint::new(ring, EP_TYPE_CTRL, mps0, 0, 0, 8));

        let inp = Ctx::input(&in_ctx, csz);
        inp.clear();
        inp.set_add(0b11);
        inp.set_slot(0, slot_dw0(route, speed, 1));
        inp.set_slot(1, slot_dw1(port));
        inp.set_slot(2, tt);
        inp.write_ep(1, EP_TYPE_CTRL, mps0, 0, 0, 8, 0, deq);
        in_ctx.sync_for_device();
        let in_phys = in_ctx.phys();
        x.dcbaa.write64(slot as usize * 8, out_ctx.phys());
        x.slots[slot as usize] = Some(Box::new(Slot { port, serial, disabling: false, ctx_owner: 0, ctx_ticket: 0, gone: false, out_ctx, in_ctx, ctrl_buf, eps, persist: pm::Persist::default() }));
        Ok(in_phys)
    })();
    let in_phys = match made {
        Ok(p) => p,
        Err(e) => {
            // `disable_slot` knows only slots that have their memory.
            let _ = run_cmd(hc, Trb::new(TRB_DISABLE_SLOT, 0, 0, (slot as u32) << 24));
            return Err(e);
        }
    };

    let (cc, _) = run_cmd_on(hc, slot, serial, Trb::new(TRB_ADDRESS_DEVICE, in_phys, 0, (slot as u32) << 24))
        .map_err(|_| "Address Device timed out")?;
    if cc != CC_SUCCESS {
        usb_dbg!("[XHCI] Address Device cc={}\n", cc);
        return Err("Address Device failed");
    }
    sleep_ms(2); // SET_ADDRESS recovery interval

    // First 8 bytes of the device descriptor → the real bMaxPacketSize0.
    let mut dd = [0u8; 18];
    control_on(hc, slot, serial, 0x80, 6, 0x0100, 0, CtrlData::In(&mut dd[..8]), ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "GET_DESCRIPTOR(device, 8) failed")?;
    let real_mps0 = crate::cfgdesc::ep0_packet(desc_speed(speed), dd[7]).ok_or("invalid endpoint 0 packet size")?;
    if real_mps0 != mps0 {
        let in_phys = {
            let mut x = hc.lock();
            let s = x.slot_mut(slot).filter(|s| s.serial == serial).ok_or("slot vanished")?;
            let ep0 = s.eps[1].as_mut().ok_or("no EP0")?;
            ep0.mps = real_mps0;
            let deq = ep0.ring.dequeue_ptr();
            let inp = Ctx::input(&s.in_ctx, csz);
            inp.clear();
            inp.set_add(0b10);
            inp.write_ep(1, EP_TYPE_CTRL, real_mps0, 0, 0, 8, 0, deq);
            s.in_ctx.sync_for_device();
            s.in_ctx.phys()
        };
        let (cc, _) = run_cmd_on(hc, slot, serial, Trb::new(TRB_EVALUATE_CTX, in_phys, 0, (slot as u32) << 24))
            .map_err(|_| "Evaluate Context timed out")?;
        if cc != CC_SUCCESS { return Err("Evaluate Context failed"); }
        usb_dbg!("[XHCI] slot {}: EP0 max packet {} -> {}\n", slot, mps0, real_mps0);
    }

    let n = control_on(hc, slot, serial, 0x80, 6, 0x0100, 0, CtrlData::In(&mut dd), ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "GET_DESCRIPTOR(device) failed")?;
    if n < 18 || dd[1] != crate::descriptor::DT_DEVICE { return Err("bad device descriptor"); }
    let vendor = u16::from_le_bytes([dd[8], dd[9]]);
    let product = u16::from_le_bytes([dd[10], dd[11]]);
    let dev_class = dd[4];
    let persist_dd = dd;

    let mut hdr = [0u8; 9];
    control_on(hc, slot, serial, 0x80, 6, 0x0200, 0, CtrlData::In(&mut hdr), ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "GET_DESCRIPTOR(config, 9) failed")?;
    // Every driver works on the checked copy, never on what the device sent.
    let sent = read_config(hc, slot, serial, u16::from_le_bytes([hdr[2], hdr[3]]) as usize)?;
    let cfg = crate::cfgdesc::clean(&sent, desc_speed(speed)).ok_or("bad configuration descriptor")?;
    if cfg != sent {
        usb_log!("[XHCI] slot {}: {:04x}:{:04x}: configuration descriptor corrected ({} -> {} bytes)\n",
                 slot, vendor, product, sent.len(), cfg.len());
    }
    drop(sent);
    let ci = parse_config(&cfg);

    // Strings are best-effort (many devices have none).
    let mut langs = [0u8; 4];
    let lang = match control_on(hc, slot, serial, 0x80, 6, 0x0300, 0, CtrlData::In(&mut langs), ENUM_CTRL_TIMEOUT_MS) {
        Ok(n) if n >= 4 => u16::from_le_bytes([langs[2], langs[3]]),
        _ => 0x0409,
    };
    let manufacturer = get_string(hc, slot, serial, dd[14], lang);
    let product_name = get_string(hc, slot, serial, dd[15], lang);
    let persist_serial = get_string(hc, slot, serial, dd[16], lang);

    let address = {
        let x = hc.lock();
        let s = x.slot(slot).filter(|s| s.serial == serial).ok_or("slot vanished")?;
        s.out_ctx.sync_for_cpu();
        // Counted from 2: number 1 of every bus is the root hub, for which the controller has no address.
        match Ctx::output(&s.out_ctx, csz).usb_address() { 0 => 0, a => (a + 1).min(127) }
    };

    let copy = |c: &[u8]| -> Result<Vec<u8>, &'static str> {
        let mut v = Vec::new();
        v.try_reserve_exact(c.len()).map_err(|_| "oom: configuration descriptor")?;
        v.extend_from_slice(c);
        Ok(v)
    };
    let mut descriptors = Vec::new();
    descriptors.try_reserve_exact(dd.len() + cfg.len()).map_err(|_| "oom: configuration descriptor")?;
    descriptors.extend_from_slice(&dd);
    descriptors.extend_from_slice(&cfg);
    let mut info = crate::UsbDeviceInfo {
        bus, port, route, slot, address, vendor, product, speed,
        class: if dev_class != 0 { dev_class } else { ci.first_class },
        manufacturer, product_name, mass_storage: false, interface: 0, storage_iface: ci.bot.filter(|_| dev_class != 0x09).map(|b| b.iface), hid: 0,
        descriptors: Arc::new(descriptors),
    };

    if dev_class == 0x09 {
        let hub = setup_hub(hc, slot, serial, speed, ci.value, port, route, tt)?;
        return Ok(Enumerated { info, bulk: None, hid: Vec::new(), hub: Some(hub), audio: None });
    }

    // CONFIG_USB_STORAGE=m: the module's class driver takes the interface through the class registry.
    let bot_here = if cfg!(feature = "msc-module") { None } else { ci.bot };
    let Some(bot) = bot_here else {
        if ci.uas_seen {
            usb_log!("[XHCI] slot {}: UAS-only storage without a bulk-only alt setting, unsupported\n", slot);
        }
        // No mass storage: a boot keyboard / mouse?
        let scan = crate::hid::parse_config(&cfg);
        if scan.unsupported { info.hid |= crate::hid::ROLE_HID_UNSUPPORTED; }
        let mut hid = Vec::new();
        if !scan.boot.is_empty() && !cfg!(feature = "hid-module") {
            match intr::setup_hid(hc, slot, serial, speed, ci.value, &scan.boot, crate::hid::initial_leds()) {
                Ok(p) => hid = p,
                Err(e) => usb_log!("[XHCI] slot {}: HID setup failed: {}\n", slot, e),
            }
            // Nothing for the HID driver: another driver may get the device.
            if hid.is_empty() { release_eps_of(hc, slot, serial, ci.value); }
        }
        for p in &hid {
            info.hid |= if p.desc.protocol == crate::hid::HID_PROTO_KEYBOARD {
                crate::hid::ROLE_KEYBOARD
            } else {
                crate::hid::ROLE_MOUSE
            };
            info.interface = p.desc.iface;
        }
        // No boot HID either: an audio function (isochronous streaming
        // interfaces)? Select its configuration; a class driver opens the
        // streams later with `isoch::IsochPipe::open`.
        // Bluetooth HCI (E0/01/01): configured here, endpoints opened by
        // the bt driver (btusb.rs); handed over as a function like audio.
        if hid.is_empty() && btusb::scan_bt(&cfg).is_some() {
            match control_on(hc, slot, serial, 0x00, 9, ci.value as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS) {
                Ok(_) => {
                    // CONFIG_BT=m: nobody wants the controller yet, so let the autoloader
                    // match the `usb * * e0 01 01` alias now (the generic hook below is never
                    // reached on this early return). The module registers its class driver
                    // from init and `adopt` then offers it the function.
                    if cfg!(feature = "bt-module") { let _ = crate::class::wants_or_load(&cfg, vendor, product, (&**hc as *const _ as usize, slot)); }
                    info.class = 0xE0;
                    let f = isoch::UsbFunction { hc: hc.clone(), slot, serial, speed, config_value: ci.value, cfg: copy(&cfg)? };
                    return Ok(Enumerated { info, bulk: None, hid, hub: None, audio: Some(f) });
                }
                Err(e) => usb_log!("[XHCI] slot {}: Bluetooth SET_CONFIGURATION failed ({:?})\n", slot, e),
            }
        }
        let mut audio = None;
        // `asked`: a module is being loaded for it; the function is made now and kept until that is done.
        let (video, asked) = crate::class::wants_or_load(&cfg, vendor, product, (&**hc as *const _ as usize, slot));
        let streams = isoch::has_audio_streaming(&cfg);
        if hid.is_empty() && (video.is_some() || asked || streams) {
            match control_on(hc, slot, serial, 0x00, 9, ci.value as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS) {
                Ok(_) => {
                    if let Some(c) = video { info.class = c; } else if streams { info.class = 0x01; }
                    audio = Some(isoch::UsbFunction {
                        hc: hc.clone(), slot, serial, speed, config_value: ci.value, cfg: copy(&cfg)?,
                    });
                }
                Err(e) => usb_log!("[XHCI] slot {}: audio SET_CONFIGURATION failed ({:?})\n", slot, e),
            }
        }
        return Ok(Enumerated { info, bulk: None, hid, hub: None, audio });
    };

    // Configure the two bulk endpoints, then select the configuration (and
    // alt setting) on the device — Linux's order (bandwidth first).
    let dci_in = dci_of(bot.ep_in.addr);
    let dci_out = dci_of(bot.ep_out.addr);
    configure_eps(hc, slot, serial, bulk_pair(&bot, dma32)?)?;
    control_on(hc, slot, serial, 0x00, 9, ci.value as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "SET_CONFIGURATION failed")?;
    if bot.alt != 0 {
        control_on(hc, slot, serial, 0x01, 11, bot.alt as u16, bot.iface as u16, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
            .map_err(|_| "SET_INTERFACE failed")?;
    }
    info.mass_storage = true;
    info.interface = bot.iface;
    // System resume can re-address this device in place (lane s3xhci).
    if route == 0 {
        if let Some(s) = hc.lock().slot_mut(slot).filter(|s| s.serial == serial) {
            s.persist = pm::Persist {
                ok: true, speed, config: ci.value, alt: bot.alt, iface: bot.iface,
                dd: persist_dd, serial: persist_serial, lang,
            };
        }
    }
    usb_dbg!("[XHCI] slot {}: BOT interface {} alt {} subclass {:02x}, IN {:02x} (mps {}, burst {}), OUT {:02x} (mps {}, burst {})\n",
             slot, bot.iface, bot.alt, bot.subclass, bot.ep_in.addr, bot.ep_in.mps, bot.ep_in.burst,
             bot.ep_out.addr, bot.ep_out.mps, bot.ep_out.burst);

    Ok(Enumerated {
        info,
        hid: Vec::new(),
        hub: None,
        audio: None,
        bulk: Some(XhciBulk {
            hc: hc.clone(), slot, serial, iface: bot.iface,
            ep_in: bot.ep_in.addr, ep_out: bot.ep_out.addr, dci_in, dci_out,
            vid_pid: (vendor, product),
        }),
    })
}

/// The two bulk endpoints of a bulk-only interface.
fn bulk_pair(bot: &BotIface, dma32: bool) -> Result<Vec<(usize, Endpoint)>, &'static str> {
    let mut v = Vec::with_capacity(2);
    for (e, ty) in [(bot.ep_in, EP_TYPE_BULK_IN), (bot.ep_out, EP_TYPE_BULK_OUT)] {
        let ring = ProducerRing::new(dma32).ok_or("oom: bulk ring")?;
        // Bulk: Interval 0, average TRB length 3 KiB (xHCI §4.14.1.1).
        v.push((dci_of(e.addr), Endpoint::new(ring, ty, e.mps, e.burst, 0, 3072)));
    }
    Ok(v)
}

/// Module path (CONFIG_USB_STORAGE=m): configure the bulk-only interface of a class-claimed
/// function's configuration (the enumerator did SET_CONFIGURATION) and hand back its transport.
/// `iface` selects the interface number.
pub fn open_bulk_on(f: &isoch::UsbFunction, iface: u8) -> Result<XhciBulk, &'static str> {
    let hc = &f.hc;
    let (slot, serial, speed) = (f.slot, f.serial, f.speed);
    let ci = parse_config(&f.cfg);
    let bot = match ci.bot { Some(b) if b.iface == iface => b, _ => return Err("no bulk-only interface") };
    let dma32 = hc.lock().dma32;
    let dci_in = dci_of(bot.ep_in.addr);
    let dci_out = dci_of(bot.ep_out.addr);
    let _ = speed;
    f.check()?;
    configure_eps(hc, slot, serial, bulk_pair(&bot, dma32)?)?;
    if bot.alt != 0 {
        control_on(hc, slot, serial, 0x01, 11, bot.alt as u16, bot.iface as u16, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
            .map_err(|_| "SET_INTERFACE failed")?;
    }
    let mut dd = [0u8; 18];
    let vid_pid = match control_on(hc, slot, serial, 0x80, 6, 0x0100, 0, CtrlData::In(&mut dd), ENUM_CTRL_TIMEOUT_MS) {
        Ok(n) if n >= 12 => (u16::from_le_bytes([dd[8], dd[9]]), u16::from_le_bytes([dd[10], dd[11]])),
        _ => (0, 0),
    };
    Ok(XhciBulk { hc: hc.clone(), slot, serial: f.serial, iface: bot.iface, ep_in: bot.ep_in.addr, ep_out: bot.ep_out.addr, dci_in, dci_out, vid_pid })
}

/// Bring up one controller and enumerate its root ports (hubs are not
/// supported). Returns the controller handle (keep it alive for as long as
/// its devices are in use) and what was found.
///
/// # Safety
/// As [`Xhci::init`].
pub unsafe fn probe(base: usize, len: usize, bus: u8) -> Result<(Arc<Hc>, Vec<Enumerated>), &'static str> {
    let x = Xhci::init(base, len, bus)?;
    let max_ports = x.max_ports;
    let regs = x.regs;
    let hc = Arc::new(Mutex::new(x));
    let mut found = Vec::new();
    let mut seen = vec![false; max_ports as usize + 1];
    // Debounce (USB 2.0 §7.1.7.3: 100 ms from connect to reset), then a
    // second pass for devices whose link came up late.
    for pass in 0..2 {
        sleep_ms(if pass == 0 { 100 } else { 200 });
        for port in 1..=max_ports {
            if seen[port as usize] || regs.portsc(port) & PORTSC_CCS == 0 { continue; }
            seen[port as usize] = true;
            match enumerate_port(&hc, port) {
                Ok(e) => found.push(e),
                Err(why) => usb_log!("[XHCI] bus {} port {}: enumeration failed: {}\n", bus, port, why),
            }
            if hc.lock().dead { return Ok((hc, found)); }
        }
    }
    Ok((hc, found))
}

// ── Root-port hot plug (lane usbunplug) ────────────────────────────────────

/// Whether root `port` reports a connected device (PORTSC.CCS) right now.
pub fn root_port_connected(hc: &Hc, port: u8) -> bool {
    let x = hc.lock();
    !x.dead && port >= 1 && port <= x.max_ports && x.regs.portsc(port) & PORTSC_CCS != 0
}

/// True when the controller stopped answering MMIO (USBSTS reads all-ones:
/// surprise removal / link drop).
pub fn controller_gone(hc: &Hc) -> bool {
    let x = hc.lock();
    !x.dead && x.regs.op(OP_USBSTS) == 0xFFFF_FFFF
}

/// Root-hub shape for lsusb: (port count, any USB 3 port).
pub fn root_hub_shape(hc: &Hc) -> (u8, bool) {
    let x = hc.lock();
    (x.max_ports, x.port_rev.iter().any(|&r| r >= 3))
}

/// True once the driver gave the controller up (`Xhci::die`).
pub fn controller_dead(hc: &Hc) -> bool { hc.lock().dead }

/// Number of root ports, or 0 for a controller that died.
pub fn root_ports(hc: &Hc) -> u8 {
    let x = hc.lock();
    if x.dead { 0 } else { x.max_ports }
}

/// Free every device slot on root `port` after its device went away: Disable
/// Slot, then the slot's contexts and rings are dropped (`disable_slot`).
/// The caller makes sure no class driver still issues transfers on them.
pub fn release_root_port(hc: &Hc, port: u8) -> usize {
    let ids: Vec<(u8, u32)> = {
        let x = hc.lock();
        x.slots.iter().enumerate()
            .filter_map(|(i, s)| s.as_deref().filter(|s| s.port == port).map(|s| (i as u8, s.serial)))
            .collect()
    };
    for &(id, serial) in &ids { disable_slot(hc, id, serial); }
    ids.len()
}

/// Enumerate a device that appeared on root `port` after boot (debounce
/// first, USB 2.0 §7.1.7.3).
pub fn enumerate_hotplug(hc: &Arc<Hc>, port: u8) -> Result<Enumerated, &'static str> {
    sleep_ms(100);
    if !root_port_connected(hc, port) { return Err("device left during debounce"); }
    enumerate_port(hc, port)
}

/// Take root `port`'s Connect Status Change latch (PORTSC.CSC, RW1C). True
/// when the connection changed since the last take: a disconnect and
/// re-connect between two scans leaves CCS at 1, but CSC stays set (the
/// reset at enumeration clears it).
pub fn root_port_take_csc(hc: &Hc, port: u8) -> bool {
    let x = hc.lock();
    if x.dead || port < 1 || port > x.max_ports { return false; }
    let sc = x.regs.portsc(port);
    if sc & PORTSC_CSC == 0 { return false; }
    x.regs.set_portsc(port, (sc & PORTSC_PRESERVE) | PORTSC_CSC);
    true
}

/// The device on `slot` left: every transfer on it fails with
/// `Disconnected` from now on.
pub fn mark_slot_gone(hc: &Hc, slot: u8) {
    if let Some(s) = hc.lock().slot_mut(slot) { s.gone = true; }
}

/// Whether the device `serial` still has `slot` and is connected.
pub(crate) fn device_there(hc: &Hc, slot: u8, serial: u32) -> bool { hc.lock().alive(slot, serial) }

/// Disable and free one device slot (after [`mark_slot_gone`] and once no
/// class driver issues transfers on it). False when it was not allocated.
pub fn release_slot(hc: &Hc, slot: u8) -> bool {
    let serial = hc.lock().serial(slot);
    let present = serial != 0;
    if present { disable_slot(hc, slot, serial); }
    hc.lock().held.set(slot, false);
    present
}

// ── Hubs (lane usbhot2) ────────────────────────────────────────────────────

/// A configured USB 2.0 hub. The hot-plug scan polls its downstream ports
/// with GET_STATUS (the status-change interrupt endpoint is not used).
#[derive(Clone, Copy, Debug)]
pub struct HubPorts {
    pub slot: u8,
    /// Which device this is (`Slot::serial`): every request names it, so one for a hub that was unplugged never goes to the next device on
    /// the slot id.
    pub serial: u32,
    pub root_port: u8,
    /// Route string of the hub itself (0 = on a root port).
    pub route: u32,
    /// Tier of the hub below its root port (0 = on the root port).
    pub depth: u8,
    pub nports: u8,
    pub speed: u8,
    /// The hub's own slot context DW2 (TT), inherited by the full/low-speed
    /// devices below a full-speed hub.
    tt: u32,
}

impl HubPorts {
    /// Route string of the device on downstream `port`.
    pub fn child_route(&self, port: u8) -> u32 {
        crate::hubproto::child_route(self.route, self.depth, port).unwrap_or(self.route)
    }
}

const HUB_REQ_GET_STATUS: u8 = 0;
const HUB_REQ_CLEAR_FEATURE: u8 = 1;
const HUB_REQ_SET_FEATURE: u8 = 3;
const HUB_FEAT_PORT_RESET: u16 = 4;
const HUB_FEAT_PORT_POWER: u16 = 8;
pub const HUB_FEAT_C_CONNECTION: u16 = 16;
const HUB_FEAT_C_RESET: u16 = 20;
pub const HUB_PS_CONNECTION: u16 = hubproto::PS_CONNECTION;
const HUB_PS_ENABLE: u16 = hubproto::PS_ENABLE;
pub const HUB_PC_CONNECTION: u16 = hubproto::PC_CONNECTION;
use crate::hubproto::{self, ChildSpeed};

/// Configure the hub on `slot`: SET_CONFIGURATION, hub descriptor, slot
/// context Hub bit and port count, then power every downstream port.
/// A SuperSpeed hub reads the 0x2A descriptor and is told its tier with
/// SET_HUB_DEPTH; it has no transaction translator.
fn setup_hub(hc: &Arc<Hc>, slot: u8, serial: u32, speed: u8, config: u8, root_port: u8, route: u32, tt: u32)
    -> Result<HubPorts, &'static str>
{
    let ss = speed >= SPEED_SS;
    let depth = hubproto::route_depth(route);
    if depth >= hubproto::MAX_DEPTH { return Err("hub nested too deep"); }
    control_on(hc, slot, serial, 0x00, 9, config as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "SET_CONFIGURATION failed")?;
    let (wvalue, len) = hubproto::descriptor_request(ss);
    let mut hd = [0u8; 12];
    let n = control_on(hc, slot, serial, 0xA0, 6, wvalue, 0, CtrlData::In(&mut hd[..len]), ENUM_CTRL_TIMEOUT_MS)
        .map_err(|_| "GET_DESCRIPTOR(hub) failed")?;
    let desc = hubproto::parse_descriptor(ss, &hd[..n.min(len)])?;
    if desc.reported_ports > desc.nports {
        usb_log!("[XHCI] slot {}: hub has {} ports, only {} reachable by route string\n",
                 slot, desc.reported_ports, desc.nports);
    }
    if ss {
        control_on(hc, slot, serial, 0x20, hubproto::REQ_SET_HUB_DEPTH, depth as u16, 0, CtrlData::None, ENUM_CTRL_TIMEOUT_MS)
            .map_err(|_| "SET_HUB_DEPTH failed")?;
    }
    let (nports, power_ms) = (desc.nports, desc.power_ms);
    let ttt = if speed == SPEED_HS { ((desc.characteristics >> 5) & 3) as u32 } else { 0 };
    let in_phys = {
        let mut x = hc.lock();
        if x.serial(slot) != serial { return Err("slot vanished"); }
        x.build_hub_input(slot, nports, ttt).ok_or("slot vanished")?
    };
    match run_cmd_on(hc, slot, serial, Trb::new(TRB_CONFIGURE_EP, in_phys, 0, (slot as u32) << 24)) {
        Ok((CC_SUCCESS, _)) => {}
        Ok((cc, _)) => usb_log!("[XHCI] slot {}: hub slot context not accepted (cc {}), continuing\n", slot, cc),
        Err(_) => usb_log!("[XHCI] slot {}: hub Configure Endpoint timed out, continuing\n", slot),
    }
    for p in 1..=nports {
        let _ = control_on(hc, slot, serial, 0x23, HUB_REQ_SET_FEATURE, HUB_FEAT_PORT_POWER, p as u16,
                        CtrlData::None, ENUM_CTRL_TIMEOUT_MS);
    }
    sleep_ms(power_ms);
    Ok(HubPorts { slot, serial, root_port, route, depth, nports, speed, tt })
}

/// GET_STATUS of hub downstream `port`: (wPortStatus, wPortChange).
pub fn hub_port_status(hc: &Arc<Hc>, hub: &HubPorts, port: u8) -> Option<(u16, u16)> {
    let mut b = [0u8; 4];
    match control_on(hc, hub.slot, hub.serial, 0xA3, HUB_REQ_GET_STATUS, 0, port as u16, CtrlData::In(&mut b), ENUM_CTRL_TIMEOUT_MS) {
        Ok(4) => Some((u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]]))),
        _ => None,
    }
}

pub fn hub_clear_port_feature(hc: &Arc<Hc>, hub: &HubPorts, port: u8, feature: u16) {
    let _ = control_on(hc, hub.slot, hub.serial, 0x23, HUB_REQ_CLEAR_FEATURE, feature, port as u16,
                    CtrlData::None, ENUM_CTRL_TIMEOUT_MS);
}

/// Enumerate the device on hub downstream `port`: debounce, port reset
/// through the hub, then Enable Slot + Address Device with the route string
/// (and the hub's TT for a full/low-speed device behind a high-speed hub).
pub fn enumerate_hub_port(hc: &Arc<Hc>, hub: &HubPorts, port: u8) -> Result<Enumerated, &'static str> {
    let ss = hub.speed >= SPEED_SS;
    sleep_ms(100);
    let (st, _) = hub_port_status(hc, hub, port).ok_or("hub GET_STATUS failed")?;
    if st & HUB_PS_CONNECTION == 0 { return Err("device left during debounce"); }
    let speed = reset_hub_port(hc, hub, port)?;
    let tt = if ss { 0 } else if hub.speed == SPEED_HS {
        if speed != SPEED_HS { hub.slot as u32 | (port as u32) << 8 } else { 0 }
    } else { hub.tt };
    let slot_type = hc.lock().port_slot_type[hub.root_port as usize - 1];
    let (slot, serial) = enable_slot(hc, slot_type)?;
    match enumerate_slot(hc, hub.root_port, slot, serial, speed, hub.child_route(port), tt) {
        Ok(e) => Ok(e),
        Err(e) => {
            abandon_slot(hc, slot, serial);
            Err(e)
        }
    }
}

/// Reset hub downstream `port` and wait until it is enabled: the speed ID of the device on it.
fn reset_hub_port(hc: &Arc<Hc>, hub: &HubPorts, port: u8) -> Result<u8, &'static str> {
    let ss = hub.speed >= SPEED_SS;
    control_on(hc, hub.slot, hub.serial, 0x23, HUB_REQ_SET_FEATURE, HUB_FEAT_PORT_RESET, port as u16,
            CtrlData::None, ENUM_CTRL_TIMEOUT_MS).map_err(|_| "hub port reset failed")?;
    let d = Deadline::after_ms(500);
    let st = loop {
        if let Some((s, c)) = hub_port_status(hc, hub, port) {
            if hubproto::reset_done(ss, c) { break s; }
        }
        if d.expired() { return Err("hub port reset timed out"); }
        sleep_ms(10);
    };
    hub_clear_port_feature(hc, hub, port, HUB_FEAT_C_RESET);
    if ss {
        hub_clear_port_feature(hc, hub, port, hubproto::FEAT_C_BH_PORT_RESET);
        hub_clear_port_feature(hc, hub, port, hubproto::FEAT_C_PORT_LINK_STATE);
    }
    if st & HUB_PS_CONNECTION == 0 { return Err("device disconnected during reset"); }
    if st & HUB_PS_ENABLE == 0 { return Err("hub port not enabled after reset"); }
    sleep_ms(10); // reset recovery (USB 2.0 §7.1.7.5)
    Ok(match hubproto::child_speed(ss, st) {
        ChildSpeed::Low => SPEED_LS, ChildSpeed::Full => SPEED_FS,
        ChildSpeed::High => SPEED_HS, ChildSpeed::Super => SPEED_SS,
    })
}

// ── BulkTransport ───────────────────────────────────────────────────────────

/// A bulk-only mass-storage interface on an xHCI-attached device.
pub struct XhciBulk {
    hc: Arc<Hc>,
    slot: u8,
    /// The device this was opened on (`Slot::serial`).
    serial: u32,
    iface: u8,
    ep_in: u8,
    ep_out: u8,
    dci_in: usize,
    dci_out: usize,
    vid_pid: (u16, u16),
}

impl XhciBulk {
    pub fn vid_pid(&self) -> (u16, u16) { self.vid_pid }
    pub fn slot(&self) -> u8 { self.slot }
    /// (controller bus number, slot id) of this interface's device: unique
    /// per device, also behind hubs.
    pub fn location(&self) -> (u8, u8) {
        (self.hc.lock().bus, self.slot)
    }
    /// (bulk IN, bulk OUT) endpoint addresses.
    pub fn endpoints(&self) -> (u8, u8) { (self.ep_in, self.ep_out) }

    fn check(&self) -> Result<(), UsbErr> {
        if self.hc.lock().serial(self.slot) == self.serial { Ok(()) } else { Err(UsbErr::Disconnected) }
    }

    fn clear_halt(&mut self, dci: usize, ep_addr: u8) -> Result<(), UsbErr> {
        self.check()?;
        reset_ep_toggle(&self.hc, self.slot, self.serial, dci)?;
        // CLEAR_FEATURE(ENDPOINT_HALT) to the endpoint.
        control_on(&self.hc, self.slot, self.serial, 0x02, 1, 0, ep_addr as u16, CtrlData::None, CLASS_CTRL_TIMEOUT_MS)?;
        Ok(())
    }
}

/// Fault injection (test knob, off at 0): while `now_ns()` is below this,
/// every bulk transfer queues nothing, waits out its deadline (or the end of
/// the window) with `platform::relax()` exactly as `wait_td` waits for a
/// TD that never completes, and returns `Timeout`. Models a stick that stops
/// answering without stalling the host controller, so the BOT/SCSI error
/// ladder runs for real in the guest. Armed by the block layer.
pub static FAULT_STALL_UNTIL_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn fault_stall(timeout_ms: u32) -> Option<UsbErr> {
    let until = FAULT_STALL_UNTIL_NS.load(core::sync::atomic::Ordering::Relaxed);
    let t0 = platform::now_ns();
    if t0 >= until { return None; }
    let end = until.min(t0.saturating_add(timeout_ms as u64 * 1_000_000));
    while platform::now_ns() < end { platform::relax(); }
    Some(UsbErr::Timeout)
}

impl BulkTransport for XhciBulk {
    fn bulk_out(&mut self, data: &[u8], timeout_ms: u32) -> Result<usize, UsbErr> {
        if let Some(e) = fault_stall(timeout_ms) { return Err(e); }
        self.check()?;
        bulk(&self.hc, self.slot, self.serial, self.dci_out, Some(data), None, timeout_ms)
    }
    fn bulk_in(&mut self, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbErr> {
        if let Some(e) = fault_stall(timeout_ms) { return Err(e); }
        self.check()?;
        bulk(&self.hc, self.slot, self.serial, self.dci_in, None, Some(buf), timeout_ms)
    }
    fn class_control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<(), UsbErr> {
        self.check()?;
        let d = if data.is_empty() { CtrlData::None } else { CtrlData::Out(data) };
        control_on(&self.hc, self.slot, self.serial, 0x21, request, value, index, d, CLASS_CTRL_TIMEOUT_MS).map(|_| ())
    }
    fn class_control_in(&mut self, request: u8, value: u16, index: u16, buf: &mut [u8]) -> Result<usize, UsbErr> {
        self.check()?;
        control_on(&self.hc, self.slot, self.serial, 0xA1, request, value, index, CtrlData::In(buf), CLASS_CTRL_TIMEOUT_MS)
    }
    fn clear_halt_in(&mut self) -> Result<(), UsbErr> { self.clear_halt(self.dci_in, self.ep_in) }
    fn clear_halt_out(&mut self) -> Result<(), UsbErr> { self.clear_halt(self.dci_out, self.ep_out) }
    fn interface_number(&self) -> u8 { self.iface }
}
