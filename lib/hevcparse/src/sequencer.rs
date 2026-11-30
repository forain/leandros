//! A thin driver that feeds NAL units through parameter set storage, slice header
//! parsing and the DPB. Intended as the reference front-end; kernel code can
//! drive [`ParamSets`] and [`Dpb`] directly instead.
use crate::dpb::{Dpb, PictureStart, RefLists};
use crate::nal::{nal_type, NalHeader};
use crate::params::ParamSets;
use crate::slice::{parse_slice_rbsp, SliceHeader};
use crate::{Error, Result};

/// A parsed slice segment with its picture context.
#[derive(Clone, Copy, Debug)]
pub struct SliceEvent {
    /// The slice segment header.
    pub hdr: SliceHeader,
    /// Set for the first slice segment of a picture.
    pub start: Option<PictureStart>,
    /// RefPicList0/1 (empty for I slices).
    pub lists: RefLists,
}

/// What a NAL unit produced.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug)]
pub enum NalEvent {
    /// Nothing to do (AUD, SEI, other layers, reserved types, ...).
    Ignored,
    /// A VPS/SPS/PPS was stored.
    ParamSet,
    /// A slice of a skipped RASL picture.
    Skipped,
    /// End of sequence / bitstream: output flushed.
    EndOfSequence,
    /// A decodable slice segment.
    Slice(SliceEvent),
}

/// Drives parameter sets, slice parsing and the DPB. Large (see
/// [`ParamSets`]); keep it boxed or static.
pub struct Sequencer {
    /// Parameter sets.
    pub ps: ParamSets,
    /// The DPB.
    pub dpb: Dpb,
    prev_indep: Option<SliceHeader>,
    skipping: bool,
    /// Next `user_id` handed to a new picture.
    pub next_user_id: u32,
}

impl Default for Sequencer {
    fn default() -> Self {
        Self::new()
    }
}

impl Sequencer {
    /// A fresh sequencer.
    pub const fn new() -> Self {
        Sequencer {
            ps: ParamSets::new(),
            dpb: Dpb::new(),
            prev_indep: None,
            skipping: false,
            next_user_id: 0,
        }
    }

    /// Process one NAL unit (with its 2-byte header). `scratch` is used for
    /// unescaping: it must hold an entire parameter set NAL and the slice header
    /// part of a slice NAL (64 KiB is always sufficient).
    pub fn feed(&mut self, nal: &[u8], scratch: &mut [u8]) -> Result<NalEvent> {
        let h = NalHeader::parse(nal)?;
        if h.layer_id != 0 {
            return Ok(NalEvent::Ignored);
        }
        match h.nal_type {
            nal_type::VPS | nal_type::SPS | nal_type::PPS => {
                self.ps.store_nal(nal, scratch)?;
                Ok(NalEvent::ParamSet)
            }
            nal_type::EOS | nal_type::EOB => {
                self.dpb.end_of_sequence()?;
                self.prev_indep = None;
                self.skipping = false;
                Ok(NalEvent::EndOfSequence)
            }
            t if t < 32 && !(10..=15).contains(&t) && t <= 21 => self.feed_slice(h, nal, scratch),
            _ => Ok(NalEvent::Ignored),
        }
    }

    fn feed_slice(&mut self, h: NalHeader, nal: &[u8], scratch: &mut [u8]) -> Result<NalEvent> {
        let payload = nal.get(2..).ok_or(Error::Overrun)?;
        let n = crate::nal::unescape_prefix(payload, scratch);
        let rbsp = scratch.get(..n).ok_or(Error::BufferTooSmall)?;
        let hdr = parse_slice_rbsp(&self.ps, h, rbsp, self.prev_indep.as_ref(), None)?;
        if !hdr.dependent_slice_segment {
            self.prev_indep = Some(hdr);
        }
        let mut start = None;
        if hdr.first_slice_segment_in_pic {
            let pps = self.ps.pps(hdr.pps_id).ok_or(Error::MissingParamSet)?;
            let sps = self.ps.sps(pps.sps_id).ok_or(Error::MissingParamSet)?;
            let id = self.next_user_id;
            let s = self.dpb.start_picture(sps, &hdr, id)?;
            self.skipping = s.skipped;
            if !s.skipped {
                self.next_user_id = id.wrapping_add(1);
            }
            start = Some(s);
        }
        if self.skipping {
            return Ok(NalEvent::Skipped);
        }
        let lists = self.dpb.ref_pic_lists(&hdr)?;
        Ok(NalEvent::Slice(SliceEvent { hdr, start, lists }))
    }

    /// Drop all parameter sets and decoder state.
    pub fn reset(&mut self) {
        self.ps.reset();
        self.dpb.reset();
        self.prev_indep = None;
        self.skipping = false;
        self.next_user_id = 0;
    }

    /// Finish the last picture and output everything (end of stream).
    pub fn finish(&mut self) -> Result<()> {
        self.dpb.flush()
    }
}
