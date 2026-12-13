//! `KHevcOps`: the table the Pi 5 HEVC core module (`modules/rpi-hevc`, which `#[path]`-includes this file)
//! hands to the V4L2 glue in the kernel (`kernel/src/v4l2/hevc_core.rs`). The glue, the m2m framework and the
//! /dev/video19-20 nodes stay in the kernel; only the hardware core is behind these calls. Pointers point
//! at types of `rpi_hevc::api` / `rpi_hevc::job`, compiled from the same source and by the same compiler
//! on both sides (a module is only loaded into the kernel it was linked against).
#![allow(improper_ctypes_definitions)]
use crate::rpi_hevc::api::{Core, FrameIn, Out, PicBufs, RunError};
use crate::rpi_hevc::job::Plan;

#[repr(C)]
pub struct KHevcOps {
    /// `size_of::<KHevcOps>()` as the registrant built it; core refuses a smaller table.
    pub size: usize,
    /// Bring the stateless front-end up once; false = no usable hardware.
    pub stateless_init: extern "C" fn() -> bool,
    /// New per-open stateless session; an opaque non-zero handle (0 = no memory).
    pub sess_new: extern "C" fn() -> u64,
    pub sess_drop: extern "C" fn(sess: u64),
    /// Decode one request into `out`; 0 ok, else failure (the module logs the reason).
    pub sess_decode: extern "C" fn(sess: u64, f: *const FrameIn, out: *mut Out) -> i32,
    /// Bring the block up for the stateful front-end; writes `*out` and returns true on success.
    pub hw_bring_up: extern "C" fn(out: *mut Core) -> bool,
    /// Run both phases of one picture. On failure writes `*err` and returns false.
    pub hw_run: extern "C" fn(core: *const Core, plan: *const Plan, bufs: *const PicBufs, err: *mut RunError) -> bool,
}
