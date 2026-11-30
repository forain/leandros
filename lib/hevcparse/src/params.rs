//! Parameter set storage.
use crate::nal::{nal_type, unescape, NalHeader};
use crate::pps::Pps;
use crate::sps::{Sps, Vps};
use crate::{Error, Result};

/// VPS slots.
pub const MAX_VPS: usize = 16;
/// SPS slots.
pub const MAX_SPS: usize = 16;
/// PPS slots.
pub const MAX_PPS: usize = 64;

/// Parameter set store. This is large (about 200-250 KiB, dominated by the SPS
/// short-term RPS tables and scaling lists), so keep it in static or heap
/// storage owned by the caller and use [`ParamSets::reset`] instead of
/// constructing it repeatedly.
pub struct ParamSets {
    vps: [Option<Vps>; MAX_VPS],
    sps: [Option<Sps>; MAX_SPS],
    pps: [Option<Pps>; MAX_PPS],
}

impl ParamSets {
    /// An empty store.
    pub const fn new() -> Self {
        ParamSets {
            vps: [None; MAX_VPS],
            sps: [None; MAX_SPS],
            pps: [None; MAX_PPS],
        }
    }
    /// Drop every parameter set.
    pub fn reset(&mut self) {
        self.vps = [None; MAX_VPS];
        self.sps = [None; MAX_SPS];
        self.pps = [None; MAX_PPS];
    }
    /// VPS by id.
    pub fn vps(&self, id: u8) -> Option<&Vps> {
        self.vps.get(usize::from(id)).and_then(|x| x.as_ref())
    }
    /// SPS by id.
    pub fn sps(&self, id: u8) -> Option<&Sps> {
        self.sps.get(usize::from(id)).and_then(|x| x.as_ref())
    }
    /// PPS by id.
    pub fn pps(&self, id: u8) -> Option<&Pps> {
        self.pps.get(usize::from(id)).and_then(|x| x.as_ref())
    }
    /// Parse and store a VPS/SPS/PPS NAL unit (with its 2-byte header). `scratch`
    /// must hold the unescaped NAL. On error the previous contents are untouched.
    /// Returns the NAL type stored.
    pub fn store_nal(&mut self, nal: &[u8], scratch: &mut [u8]) -> Result<u8> {
        let h = NalHeader::parse(nal)?;
        let payload = nal.get(2..).ok_or(Error::Overrun)?;
        let n = unescape(payload, scratch)?;
        let rbsp = scratch.get(..n).ok_or(Error::BufferTooSmall)?;
        match h.nal_type {
            nal_type::VPS => {
                let v = Vps::parse(rbsp)?;
                *self.vps.get_mut(usize::from(v.id)).ok_or(Error::Invalid)? = Some(v);
            }
            nal_type::SPS => {
                let s = Sps::parse(rbsp)?;
                *self.sps.get_mut(usize::from(s.id)).ok_or(Error::Invalid)? = Some(s);
            }
            nal_type::PPS => {
                let p = Pps::parse(rbsp)?;
                *self.pps.get_mut(usize::from(p.id)).ok_or(Error::Invalid)? = Some(p);
            }
            _ => return Err(Error::Unsupported),
        }
        Ok(h.nal_type)
    }
}

impl Default for ParamSets {
    fn default() -> Self {
        Self::new()
    }
}
