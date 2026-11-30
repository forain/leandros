//! Picture order count, reference picture set, DPB marking, RefPicList
//! construction and output bumping (8.3.1, 8.3.2, 8.3.4, C.5.2).
//!
//! The DPB tracks *metadata only*. Every frame carries a caller-chosen
//! `user_id` (a buffer index, decode counter, ...). A frame slot is reusable once
//! [`Dpb::slot_in_use`] reports false for it *and* it was returned by
//! [`Dpb::pop_output`] (or was never needed for output).
use crate::slice::{SliceHeader, SliceType, MAX_LT};
use crate::sps::Sps;
use crate::util::{rd, to_i32, wr};
use crate::{Error, Result};

/// DPB capacity in frames (MaxDpbSize 16 plus the current picture).
pub const DPB_CAPACITY: usize = 17;
/// Capacity of the pending output queue.
pub const OUTPUT_QUEUE: usize = 32;
/// `RefEntry::slot` value for a missing reference picture.
pub const NO_SLOT: u8 = 255;

/// Reference marking of a DPB frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefMark {
    /// Not used for reference.
    #[default]
    Unused,
    /// Used for short-term reference.
    ShortTerm,
    /// Used for long-term reference.
    LongTerm,
}

/// One DPB frame record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// Slot is occupied.
    pub in_use: bool,
    /// Caller-supplied identifier.
    pub user_id: u32,
    /// PicOrderCntVal.
    pub poc: i32,
    /// Reference marking.
    pub mark: RefMark,
    /// "needed for output".
    pub needed_for_output: bool,
    /// PicLatencyCount.
    pub latency_count: u32,
    /// This is the picture currently being decoded.
    pub is_current: bool,
}

/// A frame released for output by bumping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutFrame {
    /// The frame's `user_id`.
    pub user_id: u32,
    /// Its POC.
    pub poc: i32,
    /// DPB slot index it occupied.
    pub slot: u8,
}

/// An entry of a reference picture set / list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefEntry {
    /// DPB slot, or [`NO_SLOT`] when the picture is missing.
    pub slot: u8,
    /// POC of the reference (the expected POC when missing).
    pub poc: i32,
    /// Long-term reference.
    pub long_term: bool,
    /// The `user_id` of the referenced frame (0 when missing).
    pub user_id: u32,
}

/// RefPicSetStCurrBefore / StCurrAfter / LtCurr of the current picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpsLists {
    /// RefPicSetStCurrBefore.
    pub before: [RefEntry; 16],
    /// Valid entries of `before`.
    pub n_before: u8,
    /// RefPicSetStCurrAfter.
    pub after: [RefEntry; 16],
    /// Valid entries of `after`.
    pub n_after: u8,
    /// RefPicSetLtCurr.
    pub lt: [RefEntry; MAX_LT],
    /// Valid entries of `lt`.
    pub n_lt: u8,
}

impl RpsLists {
    const EMPTY: RpsLists = RpsLists {
        before: [RefEntry {
            slot: NO_SLOT,
            poc: 0,
            long_term: false,
            user_id: 0,
        }; 16],
        n_before: 0,
        after: [RefEntry {
            slot: NO_SLOT,
            poc: 0,
            long_term: false,
            user_id: 0,
        }; 16],
        n_after: 0,
        lt: [RefEntry {
            slot: NO_SLOT,
            poc: 0,
            long_term: true,
            user_id: 0,
        }; MAX_LT],
        n_lt: 0,
    };
    /// NumPicTotalCurr derived from the lists.
    pub fn total(&self) -> usize {
        usize::from(self.n_before) + usize::from(self.n_after) + usize::from(self.n_lt)
    }
}

/// RefPicList0 / RefPicList1 for one slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefLists {
    /// Entries of RefPicList0 / RefPicList1.
    pub list: [[RefEntry; 16]; 2],
    /// Number of entries in each list.
    pub len: [u8; 2],
}

/// Result of [`Dpb::start_picture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureStart {
    /// The picture is a RASL picture associated with an IRAP with
    /// NoRaslOutputFlag=1 and must be skipped (nothing was allocated).
    pub skipped: bool,
    /// PicOrderCntVal.
    pub poc: i32,
    /// DPB slot allocated for the current picture ([`NO_SLOT`] if skipped).
    pub slot: u8,
    /// Number of missing reference pictures in StCurr/LtCurr.
    pub missing_refs: u32,
    /// IRAP with NoRaslOutputFlag=1.
    pub no_rasl_output: bool,
    /// PicOutputFlag.
    pub pic_output: bool,
}

/// Picture order count state (8.3.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PocState {
    /// PicOrderCntVal of the previous TemporalId=0 non-RASL/RADL/SLNR picture.
    pub prev_tid0_poc: i32,
}

impl PocState {
    /// Derive PicOrderCntVal for a slice header (does not update the state).
    pub fn derive(&self, hdr: &SliceHeader, log2_max_lsb: u8, irap_no_rasl: bool) -> Result<i32> {
        let max = 1i64 << log2_max_lsb;
        let lsb = i64::from(hdr.poc_lsb);
        let msb = if irap_no_rasl {
            0
        } else {
            let prev = i64::from(self.prev_tid0_poc);
            let prev_lsb = prev & (max - 1);
            let prev_msb = prev - prev_lsb;
            if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
                prev_msb + max
            } else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
                prev_msb - max
            } else {
                prev_msb
            }
        };
        to_i32(msb + lsb)
    }
}

#[derive(Clone, Copy, Debug)]
struct CurPic {
    slot: u8,
    pic_output: bool,
    num_reorder: u8,
    max_latency_plus1: u32,
    rps: RpsLists,
}

/// The decoded picture buffer plus POC / IRAP state.
pub struct Dpb {
    frames: [Frame; DPB_CAPACITY],
    queue: [OutFrame; OUTPUT_QUEUE],
    q_head: usize,
    q_len: usize,
    poc: PocState,
    first_picture: bool,
    assoc_irap_no_rasl: bool,
    cur: Option<CurPic>,
}

impl Default for Dpb {
    fn default() -> Self {
        Self::new()
    }
}

impl Dpb {
    /// An empty DPB expecting an IRAP picture first.
    pub const fn new() -> Self {
        Dpb {
            frames: [Frame {
                in_use: false,
                user_id: 0,
                poc: 0,
                mark: RefMark::Unused,
                needed_for_output: false,
                latency_count: 0,
                is_current: false,
            }; DPB_CAPACITY],
            queue: [OutFrame {
                user_id: 0,
                poc: 0,
                slot: 0,
            }; OUTPUT_QUEUE],
            q_head: 0,
            q_len: 0,
            poc: PocState { prev_tid0_poc: 0 },
            first_picture: true,
            assoc_irap_no_rasl: false,
            cur: None,
        }
    }
    /// Return to the initial state (drops frames without output).
    pub fn reset(&mut self) {
        *self = Self::new();
    }
    /// All frame records.
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }
    /// True while a frame with this `user_id` still occupies the DPB.
    pub fn slot_in_use(&self, user_id: u32) -> bool {
        self.frames.iter().any(|f| f.in_use && f.user_id == user_id)
    }
    /// Number of occupied frames.
    pub fn len(&self) -> usize {
        self.frames.iter().filter(|f| f.in_use).count()
    }
    /// True when no frame is occupied.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Pending output frames.
    pub fn output_pending(&self) -> usize {
        self.q_len
    }
    /// Pop the next frame released for output (increasing POC within a CVS).
    pub fn pop_output(&mut self) -> Option<OutFrame> {
        if self.q_len == 0 {
            return None;
        }
        let f = self.queue.get(self.q_head).copied();
        self.q_head = (self.q_head + 1) % OUTPUT_QUEUE;
        self.q_len -= 1;
        f
    }
    fn push_output(&mut self, f: OutFrame) -> Result<()> {
        if self.q_len >= OUTPUT_QUEUE {
            return Err(Error::QueueFull);
        }
        let i = (self.q_head + self.q_len) % OUTPUT_QUEUE;
        wr(&mut self.queue, i, f);
        self.q_len += 1;
        Ok(())
    }
    fn prune(&mut self) {
        for f in self.frames.iter_mut() {
            if f.in_use && !f.needed_for_output && f.mark == RefMark::Unused && !f.is_current {
                f.in_use = false;
            }
        }
    }
    /// One "bumping" step: output the smallest-POC frame needed for output.
    fn bump(&mut self) -> Result<bool> {
        let mut best: Option<usize> = None;
        for (i, f) in self.frames.iter().enumerate() {
            if f.in_use && f.needed_for_output {
                let better = match best.and_then(|b| self.frames.get(b)) {
                    Some(b) => f.poc < b.poc,
                    None => true,
                };
                if better {
                    best = Some(i);
                }
            }
        }
        let Some(i) = best else { return Ok(false) };
        let f = self.frames.get(i).copied().unwrap_or_default();
        self.push_output(OutFrame {
            user_id: f.user_id,
            poc: f.poc,
            slot: i as u8,
        })?;
        if let Some(fr) = self.frames.get_mut(i) {
            fr.needed_for_output = false;
        }
        self.prune();
        Ok(true)
    }
    /// Output every remaining frame (end of stream) and drop the references.
    pub fn flush(&mut self) -> Result<()> {
        if self.cur.is_some() {
            self.finish_picture()?;
        }
        while self.bump()? {}
        for f in self.frames.iter_mut() {
            f.mark = RefMark::Unused;
        }
        self.prune();
        Ok(())
    }
    /// End of sequence NAL: flush all output; the next picture must be an IRAP
    /// and gets NoRaslOutputFlag=1.
    pub fn end_of_sequence(&mut self) -> Result<()> {
        self.flush()?;
        self.first_picture = true;
        Ok(())
    }

    fn bumping_needed(
        &self,
        num_reorder: u8,
        max_latency_plus1: u32,
        max_dec_minus1: u8,
        count_dpb: bool,
    ) -> bool {
        let n_out = self
            .frames
            .iter()
            .filter(|f| f.in_use && f.needed_for_output)
            .count();
        if n_out > usize::from(num_reorder) {
            return true;
        }
        if max_latency_plus1 != 0 {
            let max_lat = u64::from(num_reorder) + u64::from(max_latency_plus1) - 1;
            if self
                .frames
                .iter()
                .any(|f| f.in_use && f.needed_for_output && u64::from(f.latency_count) >= max_lat)
            {
                return true;
            }
        }
        count_dpb && self.len() > usize::from(max_dec_minus1)
    }

    /// Begin a new picture (first slice segment of a picture): POC, RPS marking,
    /// RASL skipping, bumping before decoding (C.5.2.2) and slot allocation.
    /// Finishes the previous picture implicitly. `hdr` must have
    /// `first_slice_segment_in_pic` set.
    pub fn start_picture(
        &mut self,
        sps: &Sps,
        hdr: &SliceHeader,
        user_id: u32,
    ) -> Result<PictureStart> {
        if self.cur.is_some() {
            self.finish_picture()?;
        }
        if !hdr.first_slice_segment_in_pic {
            return Err(Error::Invalid);
        }
        let nt = hdr.nal_type;
        let irap = (16..=23).contains(&nt);
        let idr = nt == 19 || nt == 20;
        let bla = (16..=18).contains(&nt);
        let rasl = nt == 8 || nt == 9;
        let radl = nt == 6 || nt == 7;
        let mut no_rasl = false;
        if irap {
            no_rasl = idr || bla || self.first_picture;
            self.assoc_irap_no_rasl = no_rasl;
        } else if self.first_picture {
            return Err(Error::NotDecodable);
        }
        let skipped = PictureStart {
            skipped: true,
            poc: 0,
            slot: NO_SLOT,
            missing_refs: 0,
            no_rasl_output: false,
            pic_output: false,
        };
        if rasl && self.assoc_irap_no_rasl {
            return Ok(skipped);
        }
        let poc = self
            .poc
            .derive(hdr, sps.log2_max_poc_lsb, irap && no_rasl)?;
        if irap && no_rasl {
            for f in self.frames.iter_mut() {
                f.mark = RefMark::Unused;
            }
        }
        let mut missing = 0u32;
        let rps = if idr {
            RpsLists::EMPTY
        } else {
            self.derive_rps(sps, hdr, poc, &mut missing)?
        };
        let top = usize::from(sps.max_sub_layers_minus1);
        let num_reorder = rd(&sps.max_num_reorder_pics, top);
        let max_lat = rd(&sps.max_latency_increase_plus1, top);
        let max_dec = rd(&sps.max_dec_pic_buffering_minus1, top);
        if irap && no_rasl {
            let no_output_prior = if hdr.nal_type == 21 {
                true
            } else {
                hdr.no_output_of_prior_pics
            };
            if !no_output_prior {
                while self.bump()? {}
            }
            for f in self.frames.iter_mut() {
                f.in_use = false;
                f.needed_for_output = false;
            }
        } else {
            self.prune();
            let mut guard = 0;
            while self.bumping_needed(num_reorder, max_lat, max_dec, true) && guard < 64 {
                guard += 1;
                if !self.bump()? {
                    break;
                }
            }
        }
        let slot = self
            .frames
            .iter()
            .position(|f| !f.in_use)
            .ok_or(Error::DpbFull)?;
        wr(
            &mut self.frames,
            slot,
            Frame {
                in_use: true,
                user_id,
                poc,
                mark: RefMark::ShortTerm,
                needed_for_output: false,
                latency_count: 0,
                is_current: true,
            },
        );
        let pic_output = hdr.pic_output_flag;
        self.cur = Some(CurPic {
            slot: slot as u8,
            pic_output,
            num_reorder,
            max_latency_plus1: max_lat,
            rps,
        });
        #[allow(clippy::nonminimal_bool)]
        if hdr.temporal_id == 0 && !rasl && !radl && !(nt < 16 && nt & 1 == 0) {
            self.poc.prev_tid0_poc = poc;
        }
        self.first_picture = false;
        Ok(PictureStart {
            skipped: false,
            poc,
            slot: slot as u8,
            missing_refs: missing,
            no_rasl_output: irap && no_rasl,
            pic_output,
        })
    }

    /// Finish the current picture (C.5.2.3): mark it needed for output, update
    /// latency counts and run the "additional bumping" process.
    pub fn finish_picture(&mut self) -> Result<()> {
        let Some(cur) = self.cur.take() else {
            return Ok(());
        };
        let slot = usize::from(cur.slot);
        let cur_poc = self.frames.get(slot).map(|f| f.poc).unwrap_or(0);
        if cur.pic_output {
            for (i, f) in self.frames.iter_mut().enumerate() {
                if i != slot && f.in_use && f.needed_for_output && f.poc > cur_poc {
                    f.latency_count = f.latency_count.saturating_add(1);
                }
            }
        }
        if let Some(f) = self.frames.get_mut(slot) {
            f.is_current = false;
            f.needed_for_output = cur.pic_output;
            f.latency_count = 0;
        }
        let mut guard = 0;
        while self.bumping_needed(cur.num_reorder, cur.max_latency_plus1, 0, false) && guard < 64 {
            guard += 1;
            if !self.bump()? {
                break;
            }
        }
        Ok(())
    }

    fn derive_rps(
        &mut self,
        sps: &Sps,
        hdr: &SliceHeader,
        poc: i32,
        missing: &mut u32,
    ) -> Result<RpsLists> {
        let max_lsb = 1i64 << sps.log2_max_poc_lsb;
        let poc64 = i64::from(poc);
        let mut out = RpsLists::EMPTY;
        let mut keep = [false; DPB_CAPACITY];
        let mut to_long = [false; DPB_CAPACITY];
        // Long-term entries first.
        let mut n_lt = 0usize;
        for i in 0..usize::from(hdr.num_lt).min(MAX_LT) {
            let e = rd(&hdr.lt, i);
            let mut p = i64::from(e.poc_lsb);
            if e.msb_present {
                p += poc64 - i64::from(e.delta_msb_cycle) * max_lsb - (poc64 & (max_lsb - 1));
            }
            let found = self.frames.iter().position(|f| {
                f.in_use
                    && !f.is_current
                    && f.mark != RefMark::Unused
                    && if e.msb_present {
                        i64::from(f.poc) == p
                    } else {
                        (i64::from(f.poc) & (max_lsb - 1)) == p
                    }
            });
            match found {
                Some(s) => {
                    wr(&mut keep, s, true);
                    wr(&mut to_long, s, true);
                    if e.used_by_curr {
                        let f = rd(&self.frames, s);
                        wr(
                            &mut out.lt,
                            n_lt,
                            RefEntry {
                                slot: s as u8,
                                poc: f.poc,
                                long_term: true,
                                user_id: f.user_id,
                            },
                        );
                        n_lt += 1;
                    }
                }
                None => {
                    if e.used_by_curr {
                        *missing += 1;
                        wr(
                            &mut out.lt,
                            n_lt,
                            RefEntry {
                                slot: NO_SLOT,
                                poc: to_i32(p)?,
                                long_term: true,
                                user_id: 0,
                            },
                        );
                        n_lt += 1;
                    }
                }
            }
        }
        out.n_lt = n_lt as u8;
        // Short-term entries.
        let rps = &hdr.st_rps;
        let find_st = |this: &Self, p: i32| {
            this.frames.iter().enumerate().position(|(i, f)| {
                f.in_use
                    && !f.is_current
                    && f.mark == RefMark::ShortTerm
                    && !rd(&to_long, i)
                    && f.poc == p
            })
        };
        let mut n_before = 0usize;
        for i in 0..usize::from(rps.num_negative) {
            let p = to_i32(poc64 + i64::from(rd(&rps.delta_poc_s0, i)))?;
            let s = find_st(self, p);
            if let Some(s) = s {
                wr(&mut keep, s, true);
            }
            if rps.used0(i) {
                let e = match s {
                    Some(s) => RefEntry {
                        slot: s as u8,
                        poc: p,
                        long_term: false,
                        user_id: rd(&self.frames, s).user_id,
                    },
                    None => {
                        *missing += 1;
                        RefEntry {
                            slot: NO_SLOT,
                            poc: p,
                            long_term: false,
                            user_id: 0,
                        }
                    }
                };
                wr(&mut out.before, n_before, e);
                n_before += 1;
            }
        }
        out.n_before = n_before as u8;
        let mut n_after = 0usize;
        for i in 0..usize::from(rps.num_positive) {
            let p = to_i32(poc64 + i64::from(rd(&rps.delta_poc_s1, i)))?;
            let s = find_st(self, p);
            if let Some(s) = s {
                wr(&mut keep, s, true);
            }
            if rps.used1(i) {
                let e = match s {
                    Some(s) => RefEntry {
                        slot: s as u8,
                        poc: p,
                        long_term: false,
                        user_id: rd(&self.frames, s).user_id,
                    },
                    None => {
                        *missing += 1;
                        RefEntry {
                            slot: NO_SLOT,
                            poc: p,
                            long_term: false,
                            user_id: 0,
                        }
                    }
                };
                wr(&mut out.after, n_after, e);
                n_after += 1;
            }
        }
        out.n_after = n_after as u8;
        for (i, f) in self.frames.iter_mut().enumerate() {
            if !f.in_use || f.is_current {
                continue;
            }
            if rd(&to_long, i) {
                f.mark = RefMark::LongTerm;
            } else if !rd(&keep, i) {
                f.mark = RefMark::Unused;
            }
        }
        Ok(out)
    }

    /// The RPS lists of the picture being decoded.
    pub fn current_rps(&self) -> Option<&RpsLists> {
        self.cur.as_ref().map(|c| &c.rps)
    }

    /// Build RefPicList0/1 for a slice of the current picture (8.3.4).
    pub fn ref_pic_lists(&self, hdr: &SliceHeader) -> Result<RefLists> {
        let cur = self.cur.as_ref().ok_or(Error::NotDecodable)?;
        let mut out = RefLists {
            list: [[RefEntry::default(); 16]; 2],
            len: [0, 0],
        };
        if hdr.slice_type == SliceType::I {
            return Ok(out);
        }
        let rps = &cur.rps;
        let total = rps.total();
        if total == 0 || total > 16 || total != usize::from(hdr.num_pic_total_curr) {
            return Err(Error::Invalid);
        }
        for l in 0..hdr.num_lists() {
            let nact = usize::from(rd(&hdr.num_ref_idx_active, l));
            if nact == 0 || nact > 15 {
                return Err(Error::Invalid);
            }
            let ntemp = nact.max(total);
            let mut temp = [RefEntry::default(); 16];
            let mut r = 0usize;
            while r < ntemp {
                let (first, second) = if l == 0 {
                    (&rps.before, &rps.after)
                } else {
                    (&rps.after, &rps.before)
                };
                let (n1, n2) = if l == 0 {
                    (rps.n_before, rps.n_after)
                } else {
                    (rps.n_after, rps.n_before)
                };
                for i in 0..usize::from(n1) {
                    if r < ntemp {
                        wr(&mut temp, r, rd(first, i));
                        r += 1;
                    }
                }
                for i in 0..usize::from(n2) {
                    if r < ntemp {
                        wr(&mut temp, r, rd(second, i));
                        r += 1;
                    }
                }
                for i in 0..usize::from(rps.n_lt) {
                    if r < ntemp {
                        wr(&mut temp, r, rd(&rps.lt, i));
                        r += 1;
                    }
                }
            }
            for i in 0..nact {
                let idx = if rd(&hdr.rpl_modification_flag, l) {
                    usize::from(hdr.list_entry.get(l).map(|a| rd(a, i)).unwrap_or(0))
                } else {
                    i
                };
                if idx >= ntemp {
                    return Err(Error::Invalid);
                }
                let e = rd(&temp, idx);
                if let Some(a) = out.list.get_mut(l) {
                    wr(a, i, e);
                }
            }
            wr(&mut out.len, l, nact as u8);
        }
        Ok(out)
    }
}
