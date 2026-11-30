//! DDC (E-DDC) EDID reads over the BCM2712 `brcm,brcmstb-i2c` core (ddc0 at 0x7d508200, ddc1 at
//! 0x7d508280, 0x58 bytes), a polled port of Linux `i2c-brcmstb.c` (`brcmstb_i2c_xfer`). Generic
//! over the register window so the host tests drive it with a fake core.
//!
//! Layout (`struct bsc_regs`, 4-byte data registers): chip_address 0x00, data_in[8] 0x04, cnt_reg
//! 0x24, ctl_reg 0x28, iic_enable 0x2c, data_out[8] 0x30, ctlhi_reg 0x50, scl_param 0x54.

pub const REG_CHIP_ADDRESS: usize = 0x00;
pub const REG_DATA_IN: usize = 0x04;
pub const REG_CNT: usize = 0x24;
pub const REG_CTL: usize = 0x28;
pub const REG_IIC_ENABLE: usize = 0x2c;
pub const REG_DATA_OUT: usize = 0x30;
pub const REG_CTLHI: usize = 0x50;
pub const BLOCK_LEN: usize = 0x58;
/// CPU physical bases of ddc0 / ddc1.
pub const PHYS: [u64; 2] = [0x10_7d50_8200, 0x10_7d50_8280];

const CTL_DTF_MASK: u32 = 3;
const CTL_SCL_SEL_MASK: u32 = 0x30;
const CTL_DIV_CLK: u32 = 0x80;
const CTL_INT_EN: u32 = 0x40;
const EN_RESTART: u32 = 0x40;
const EN_NOSTART: u32 = 0x20;
const EN_NOSTOP: u32 = 0x10;
const EN_NOACK: u32 = 0x04;
const EN_INTRP: u32 = 0x02;
const EN_ENABLE: u32 = 0x01;
const COND_ALL: u32 = EN_RESTART | EN_NOSTART | EN_NOSTOP;
const CTLHI_DATAREG_SIZE: u32 = 0x40;
const CTLHI_IGNORE_ACK: u32 = 0x02;
/// Bytes per transfer: 8 data registers of 4 bytes.
const XFER_MAX: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DdcError { Busy, Timeout, Nack }

/// The register window plus a clock for timeouts (`now_ns`).
pub trait Bsc {
    fn rd(&mut self, off: usize) -> u32;
    fn wr(&mut self, off: usize, v: u32);
    fn now_ns(&mut self) -> u64;
}

pub struct Msg<'a> { pub addr: u8, pub read: bool, pub ignore_nak: bool, pub buf: &'a mut [u8] }

const TIMEOUT_NS: u64 = 100_000_000;

struct Ctx<'a, B: Bsc> { b: &'a mut B, iic: u32, ctlhi: u32, ctl: u32 }

impl<B: Bsc> Ctx<'_, B> {
    fn wait_idle(&mut self) -> Result<(), DdcError> {
        let t0 = self.b.now_ns();
        while self.b.rd(REG_IIC_ENABLE) & EN_INTRP != 0 {
            if self.b.now_ns().wrapping_sub(t0) > TIMEOUT_NS { return Err(DdcError::Busy); }
        }
        Ok(())
    }
    fn cond(&mut self, c: u32) { self.iic = (self.iic & !COND_ALL) | c; }
    fn send(&mut self, rd: bool, ack: bool) -> Result<(), DdcError> {
        self.wait_idle()?;
        self.ctl &= !CTL_INT_EN; // polled
        self.b.wr(REG_CTL, self.ctl);
        self.iic |= EN_ENABLE;
        self.b.wr(REG_IIC_ENABLE, self.iic);
        let t0 = self.b.now_ns();
        let res = loop {
            if self.b.rd(REG_IIC_ENABLE) & EN_INTRP != 0 { break Ok(()); }
            if self.b.now_ns().wrapping_sub(t0) > TIMEOUT_NS { break Err(DdcError::Timeout); }
        };
        let nack = res.is_ok() && ack && self.b.rd(REG_IIC_ENABLE) & EN_NOACK != 0;
        self.b.wr(REG_CNT, 0);
        self.b.wr(REG_IIC_ENABLE, 0);
        self.iic &= !EN_ENABLE;
        let _ = rd;
        res?;
        if nack { Err(DdcError::Nack) } else { Ok(()) }
    }
    fn data(&mut self, buf: &mut [u8], read: bool, ignore_nak: bool) -> Result<(), DdcError> {
        if ignore_nak { self.ctlhi |= CTLHI_IGNORE_ACK; } else { self.ctlhi &= !CTLHI_IGNORE_ACK; }
        self.b.wr(REG_CTLHI, self.ctlhi);
        self.ctl = (self.ctl & !CTL_DTF_MASK) | if read { 1 } else { 0 };
        self.b.wr(REG_CNT, buf.len() as u32 & 0x3f);
        if !read {
            for (i, ch) in buf.chunks(4).enumerate() {
                let mut w = 0u32;
                for (k, v) in ch.iter().enumerate() { w |= (*v as u32) << (8 * k); }
                self.b.wr(REG_DATA_IN + i * 4, w);
            }
        }
        self.send(read, !ignore_nak)?;
        if read {
            for (i, ch) in buf.chunks_mut(4).enumerate() {
                let w = self.b.rd(REG_DATA_OUT + i * 4);
                for (k, v) in ch.iter_mut().enumerate() { *v = (w >> (8 * k)) as u8; }
            }
        }
        Ok(())
    }
}

/// Prepare the core for 4-byte data registers at about 100 kHz (clock-frequency 97500 in the DT:
/// SCL_SEL = 390 kHz class with DIV_CLK).
pub fn init<B: Bsc>(b: &mut B) {
    b.wr(REG_CTLHI, CTLHI_DATAREG_SIZE);
    let ctl = (b.rd(REG_CTL) & !(CTL_SCL_SEL_MASK | CTL_DIV_CLK)) | (1 << 4) | CTL_DIV_CLK;
    b.wr(REG_CTL, ctl);
}

/// `brcmstb_i2c_xfer` for 7-bit targets (no 10-bit addressing, no NOSTART messages).
pub fn xfer<B: Bsc>(b: &mut B, msgs: &mut [Msg]) -> Result<(), DdcError> {
    let ctl = b.rd(REG_CTL);
    let mut c = Ctx { b, iic: 0, ctlhi: CTLHI_DATAREG_SIZE, ctl };
    let num = msgs.len();
    for (i, m) in msgs.iter_mut().enumerate() {
        let cond = EN_RESTART | EN_NOSTOP;
        c.cond(cond);
        c.b.wr(REG_CHIP_ADDRESS, ((m.addr as u32) << 1) | m.read as u32);
        let total = m.buf.len();
        let mut done = 0;
        let mut cond_per = cond;
        while done < total {
            let n = (total - done).min(XFER_MAX);
            if total - done <= XFER_MAX {
                cond_per = if i == num - 1 { cond_per & !(EN_RESTART | EN_NOSTOP) } else { cond };
            } else {
                cond_per = (cond_per & !EN_RESTART) | EN_NOSTOP;
            }
            c.cond(cond_per);
            let (read, ig) = (m.read, m.ignore_nak);
            c.data(&mut m.buf[done..done + n], read, ig)?;
            done += n;
            cond_per = EN_NOSTART | EN_NOSTOP;
        }
    }
    Ok(())
}

/// Read EDID block `block` (128 bytes) through E-DDC: segment pointer (0x30) for blocks >= 2,
/// word offset in the segment, then the data.
pub fn read_block<B: Bsc>(b: &mut B, block: u32, out: &mut [u8; 128]) -> Result<(), DdcError> {
    let seg = [(block / 2) as u8];
    let off = [((block % 2) * 128) as u8];
    let mut seg_b = seg;
    let mut off_b = off;
    if block >= 2 {
        let mut m = [
            Msg { addr: 0x30, read: false, ignore_nak: true, buf: &mut seg_b },
            Msg { addr: 0x50, read: false, ignore_nak: false, buf: &mut off_b },
            Msg { addr: 0x50, read: true, ignore_nak: false, buf: &mut out[..] },
        ];
        xfer(b, &mut m)
    } else {
        let mut m = [
            Msg { addr: 0x50, read: false, ignore_nak: false, buf: &mut off_b },
            Msg { addr: 0x50, read: true, ignore_nak: false, buf: &mut out[..] },
        ];
        xfer(b, &mut m)
    }
}
