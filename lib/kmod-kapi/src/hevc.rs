//! Pi 5 HEVC core: hand the `KHevcOps` table to the V4L2 glue in the kernel (`kapi_hevc_register`).
use kmod_abi::plat::sys_hevc as sys;

pub fn register(ops: *const u8, size: usize) -> i32 { unsafe { sys::kapi_hevc_register(crate::owner(), ops, size) } }
