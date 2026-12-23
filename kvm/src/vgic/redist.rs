//! GICv3 redistributor: per-vCPU RD frame (64K) followed by the SGI frame (64K).
use super::dist::{decode, Cls};
use super::*;

pub const RD_STRIDE: u64 = 0x2_0000;

impl Vgic {
    pub(crate) fn redist_typer(&self, vcpu: usize) -> u64 {
        let last = (vcpu + 1 == self.nr_vcpus) as u64;
        ((vcpu as u64) << 32) | ((vcpu as u64) << 8) | (last << 4) | self.its.is_some() as u64 // PLPIS
    }

    pub(crate) fn redist_rd32(&self, vcpu: usize, rel: u64, ua: bool) -> u32 {
        if rel < 0x1_0000 {
            return match rel {
                0x0 => self.cpus[vcpu].lpi_en as u32, // CTLR.EnableLPIs
                0x4 => self.dist_iidr(),
                0x70 => self.propbaser as u32,
                0x74 => (self.propbaser >> 32) as u32,
                0x78 => self.cpus[vcpu].pendbaser as u32,
                0x7c => (self.cpus[vcpu].pendbaser >> 32) as u32,
                0x8 => self.redist_typer(vcpu) as u32,
                0xc => (self.redist_typer(vcpu) >> 32) as u32,
                0xffe8 => 0x3b,
                _ => 0, // CTLR, STATUSR, WAKER: RAZ (awake, LPIs off)
            };
        }
        let off = rel - 0x1_0000;
        match off {
            0x80..=0xcff => {
                let Some((cls, first)) = decode(off) else { return 0 };
                if first >= NR_PRIV {
                    return 0;
                }
                self.class_rd(cls, vcpu, first, ua)
            }
            _ => 0,
        }
    }

    pub(crate) fn redist_wr32(&mut self, vcpu: usize, rel: u64, val: u32, ua: bool) {
        if rel < 0x1_0000 {
            if self.its.is_some() {
                let c = &mut self.cpus[vcpu];
                match rel {
                    0x0 => {
                        let en = val & 1 != 0;
                        let on = en && !c.lpi_en;
                        c.lpi_en = en;
                        if on {
                            c.lpi_sync = true;
                            let table = c.pendbaser >> 62 & 1 == 0; // not PTZ
                            self.lpi_sync_any = true;
                            // The pending table replaces the old latches. They go now: an MSI from here on must stay.
                            if table && self.pend_addr(vcpu) != 0 {
                                for l in self.lpis.values_mut().filter(|l| l.vcpu == vcpu) { l.irq.latch = false; }
                            }
                        }
                        self.kick_one(vcpu);
                    }
                    0x70 => self.propbaser = (self.propbaser & !0xffff_ffff) | val as u64,
                    0x74 => self.propbaser = (self.propbaser & 0xffff_ffff) | (val as u64) << 32,
                    0x78 => c.pendbaser = (c.pendbaser & !0xffff_ffff) | val as u64,
                    0x7c => c.pendbaser = (c.pendbaser & 0xffff_ffff) | (val as u64) << 32,
                    _ => {}
                }
            }
            return;
        }
        let off = rel - 0x1_0000;
        if let Some((cls, first)) = decode(off) {
            if first < NR_PRIV && off >= 0x80 {
                self.class_wr(cls, vcpu, first, val, ua);
                self.kick_one(vcpu);
            }
        }
        let _ = Cls::Group;
    }

    pub(crate) fn redist_mmio(&mut self, _vcpu: usize, gpa: u64, len: usize, write: bool, val: &mut u64) -> bool {
        let Some(b) = self.redist_base else { return false };
        if gpa < b || gpa >= b + self.nr_vcpus as u64 * RD_STRIDE {
            return false;
        }
        let idx = ((gpa - b) / RD_STRIDE) as usize;
        let rel = (gpa - b) % RD_STRIDE;
        self.sized(rel, len, write, val, false, |s, o| s.redist_rd32(idx, o, false),
            |s, o, v| s.redist_wr32(idx, o, v, false));
        true
    }
}
