//! The seam between the V4L2 glue (`hevc.rs`, `hevc_stateful.rs`) and the Pi 5 HEVC hardware core.
//!
//! `RPI_HEVC=y`: direct calls into `drivers::rpi_hevc` (inlined forwards, the same code as before).
//! `RPI_HEVC=m`: the calls go through the `KHevcOps` table the `rpi_hevc` module registers with
//! `kapi_hevc_register`; until it is loaded `stateless_init` / `bring_up` answer "no hardware".
pub use drivers::rpi_hevc::api::{upload_cmds, CapBuf, Core, DmaBuf, FrameIn, Out, PicBufs, RunError};
pub use drivers::rpi_hevc::api::{DECODE_SIZE, PPS_SIZE, SCALING_SIZE, SLICE_SIZE, SPS_SIZE};
pub use drivers::rpi_hevc::job::Plan;
pub use imp::*;

#[cfg(feature = "drv-rpi-hevc")]
mod imp {
    use super::*;
    pub use drivers::rpi_hevc::stateless::Session;
    use arch_aarch64::exception::serror_checkpoint;

    #[inline(always)]
    pub fn stateless_init() -> bool { drivers::rpi_hevc::stateless::init(serror_checkpoint) }
    #[inline(always)]
    pub fn decode(s: &mut Session, f: &FrameIn, out: Out) -> Result<(), &'static str> { drivers::rpi_hevc::stateless::decode(s, f, out) }
    #[inline(always)]
    pub fn bring_up() -> Option<Core> { drivers::rpi_hevc::hw::bring_up(serror_checkpoint) }
    #[inline(always)]
    pub fn run(core: &Core, plan: &Plan, b: &PicBufs) -> Result<(), RunError> { core.run(plan, b, serror_checkpoint) }
}

#[cfg(all(feature = "mod-rpi-hevc", not(feature = "drv-rpi-hevc")))]
mod imp {
    use super::*;
    use core::mem::MaybeUninit;
    use core::sync::atomic::{AtomicPtr, Ordering};
    use drivers::hevc_ops_abi::KHevcOps;

    static OPS: AtomicPtr<KHevcOps> = AtomicPtr::new(core::ptr::null_mut());

    /// `kapi_hevc_register`: 0 ok, -17 already registered.
    pub fn register(t: &'static KHevcOps) -> i32 {
        match OPS.compare_exchange(core::ptr::null_mut(), t as *const _ as *mut _, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => 0,
            Err(_) => -17,
        }
    }
    fn ops() -> Option<&'static KHevcOps> { unsafe { OPS.load(Ordering::Acquire).as_ref() } }

    /// Handle of a module-side session (0 = none).
    pub struct Session(u64);
    impl Session {
        pub fn new() -> Session { Session(ops().map_or(0, |o| (o.sess_new)())) }
    }
    impl Drop for Session {
        fn drop(&mut self) { if self.0 != 0 { if let Some(o) = ops() { (o.sess_drop)(self.0) } } }
    }

    pub fn stateless_init() -> bool { ops().is_some_and(|o| (o.stateless_init)()) }
    pub fn decode(s: &mut Session, f: &FrameIn, mut out: Out) -> Result<(), &'static str> {
        let Some(o) = ops() else { return Err("hevc module not loaded") };
        if s.0 == 0 { return Err("no session") }
        if (o.sess_decode)(s.0, f, &mut out) == 0 { Ok(()) } else { Err("decode failed in the hevc module") }
    }
    pub fn bring_up() -> Option<Core> {
        let o = ops()?;
        let mut c = MaybeUninit::<Core>::uninit();
        if (o.hw_bring_up)(c.as_mut_ptr()) { Some(unsafe { c.assume_init() }) } else { None }
    }
    pub fn run(core: &Core, plan: &Plan, b: &PicBufs) -> Result<(), RunError> {
        let Some(o) = ops() else { return Err(RunError::Disabled) };
        let mut e = MaybeUninit::<RunError>::uninit();
        if (o.hw_run)(core, plan, b, e.as_mut_ptr()) { Ok(()) } else { Err(unsafe { e.assume_init() }) }
    }
}
