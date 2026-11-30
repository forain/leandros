//! H.265/HEVC bitstream parsing and decoder-state logic.
//!
//! Pure safe Rust, `no_std` without `alloc`, and panic-free by construction:
//! every parsed length is validated before use and every access is checked.
//!
//! * [`nal`]: Annex-B splitter, NAL header, emulation prevention removal.
//! * [`bits`]: bounded bit reader (u/ue/se, `more_rbsp_data`).
//! * [`sps`], [`pps`], [`rps`], [`scaling`]: parameter sets and derived values.
//! * [`params::ParamSets`]: VPS/SPS/PPS store.
//! * [`slice`]: slice segment header parser ([`slice::parse_slice`]).
//! * [`dpb`]: POC, RPS, DPB marking, RefPicList construction, output bumping.
//! * [`sequencer::Sequencer`]: convenience driver tying everything together.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]
#![deny(clippy::unreachable, clippy::todo, clippy::unimplemented)]

pub mod bits;
pub mod dpb;
pub mod error;
pub mod nal;
pub mod params;
pub mod pps;
pub mod rps;
pub mod scaling;
pub mod sequencer;
pub mod slice;
pub mod sps;
mod util;

pub use bits::BitReader;
pub use dpb::{Dpb, Frame, OutFrame, PictureStart, RefEntry, RefLists, RefMark};
pub use error::{Error, Result};
pub use nal::{split_annexb, NalHeader};
pub use params::ParamSets;
pub use pps::Pps;
pub use sequencer::{NalEvent, Sequencer};
pub use slice::{parse_slice, SliceHeader, SliceType};
pub use sps::{Sps, Vps};
