//! DRM device interface for userspace applications
//!
//! This module provides the kernel-side interface that userspace applications
//! like DOOM can use to communicate with the DRM subsystem.

use sched::slotid::SlotId;
use crate::fx16::Fx16;
use ::core::slice;
use ::core::ptr;
use super::drm::*;
use super::drm_driver::*;
use super::{Driver, DriverError};
use crate::syncobj_core::{Fence, FenceId, Lookup, Payload, SeqFences, WaitState};

// ── Standard Linux DRM IOCTL Constants ───────────────────────────────────────

const DRM_IOCTL_MODE_GETRESOURCES: u32 = 0xC04064A0;
const DRM_IOCTL_MODE_GETCONNECTOR: u32 = 0xC05064A7;
const DRM_IOCTL_MODE_GETENCODER: u32 = 0xC01464A6;
const DRM_IOCTL_MODE_GETCRTC: u32 = 0xC06864A1;
const DRM_IOCTL_MODE_CREATE_DUMB: u32 = 0xC02064B2;
const DRM_IOCTL_MODE_MAP_DUMB: u32 = 0xC01064B3;
const DRM_IOCTL_MODE_ADDFB: u32 = 0xC01C64AE;
const DRM_IOCTL_MODE_SETCRTC: u32 = 0xC06864A2;
const DRM_IOCTL_MODE_PAGE_FLIP: u32 = 0xC01864B0;
const DRM_IOCTL_WAIT_VBLANK: u32 = 0xC018643A;
const DRM_IOCTL_CRTC_GET_SEQUENCE: u32 = 0xC018643B;
const DRM_IOCTL_CRTC_QUEUE_SEQUENCE: u32 = 0xC018643C;
const DRM_IOCTL_VERSION: u32 = 0xC0406400;

// ── K4: Mesa/GBM buffer + Smithay/libdrm KMS surface ─────────────────────────
const DRM_IOCTL_GET_CAP: u32 = 0xC010640C;
const DRM_IOCTL_SET_CLIENT_CAP: u32 = 0x4010640D;
const DRM_IOCTL_SET_MASTER: u32 = 0x0000641E;
const DRM_IOCTL_DROP_MASTER: u32 = 0x0000641F;
const DRM_IOCTL_GET_MAGIC: u32 = 0x80046402;
const DRM_IOCTL_AUTH_MAGIC: u32 = 0x40046411;
const DRM_IOCTL_GEM_CLOSE: u32 = 0x40086409;
const DRM_IOCTL_MODE_DESTROY_DUMB: u32 = 0xC00464B4;
const DRM_IOCTL_MODE_ADDFB2: u32 = 0xC06864B8;
const DRM_IOCTL_MODE_RMFB: u32 = 0xC00464AF;
const DRM_IOCTL_MODE_DIRTYFB: u32 = 0xC01864B1;
// _IOWR('d', 0xB9, drm_mode_obj_get_properties) — struct is 28 data bytes,
// padded to 32 by its u64 members, hence size 0x20 in the request code.
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u32 = 0xC02064B9;
// _IOWR('d', 0xBA, drm_mode_obj_set_property {u64 value; u32 prop_id; u32 obj_id; u32 obj_type}).
const DRM_IOCTL_MODE_OBJ_SETPROPERTY: u32 = 0xC01864BA;
const DRM_IOCTL_MODE_GETPLANERESOURCES: u32 = 0xC01064B5; // _IOWR('d',0xB5, drm_mode_get_plane_res=16)
const DRM_IOCTL_MODE_GETPLANE: u32 = 0xC02064B6;          // _IOWR('d',0xB6, drm_mode_get_plane=32)
const DRM_IOCTL_MODE_GETPROPERTY: u32 = 0xC04064AA;       // _IOWR('d',0xAA, drm_mode_get_property=64)
// Synthetic KMS object ids for the single primary plane exposed to compositors.
// crtc/connector/encoder are all id 1; the plane + its "type" property take
// distinct ids. crtc index 0 => possible_crtcs bit 0.
const DRM_PLANE_ID: u32 = 30;
const DRM_PLANE_TYPE_PRIMARY: u32 = 1; // drm PlaneType: Overlay=0, Primary=1, Cursor=2
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u32 = 0xC00C642D;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u32 = 0xC00C642E;

// DRM capability ids (drm_get_cap.capability)
const DRM_CAP_DUMB_BUFFER: u64 = 0x1;
const DRM_CAP_PRIME: u64 = 0x5;
// PRIME capability flags returned in drm_get_cap.value for DRM_CAP_PRIME.
const DRM_PRIME_CAP_IMPORT: u64 = 0x1;
const DRM_PRIME_CAP_EXPORT: u64 = 0x2;
const DRM_CAP_TIMESTAMP_MONOTONIC: u64 = 0x6;
const DRM_CAP_ASYNC_PAGE_FLIP: u64 = 0x7;
const DRM_CAP_ADDFB2_MODIFIERS: u64 = 0x10;
const DRM_CAP_CRTC_IN_VBLANK_EVENT: u64 = 0x12;

// drm_set_client_cap.capability
const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;

// ── Atomic KMS ───────────────────────────────────────────────────────────────
const DRM_IOCTL_MODE_ATOMIC: u32 = 0xC03864BC;
const DRM_IOCTL_MODE_CREATEPROPBLOB: u32 = 0xC01064BD;
const DRM_IOCTL_MODE_DESTROYPROPBLOB: u32 = 0xC00464BE;
const DRM_IOCTL_MODE_GETPROPBLOB: u32 = 0xC01064AC;

const DRM_CAP_CURSOR_WIDTH: u64 = 0x8;
const DRM_CAP_CURSOR_HEIGHT: u64 = 0x9;

// ── Sync objects (DRM_IOCTL_SYNCOBJ_*) ───────────────────────────────────────
//
// WHY THESE EXIST AT ALL. former work-tracker line 3251 recorded that syncobj was "not on the
// critical path — Mesa compiles the SIMULATE path unconditionally". That is
// true of the **virtgpu** gallium/Venus driver and false of **v3d**:
// `drm_v3d_submit_cl` carries `in_sync_bcl`, `in_sync_rcl` and `out_sync` as
// syncobj handles unconditionally and the v3d gallium/vulkan drivers have no
// simulate path. So this is a hard prerequisite for the Pi 5 GPU, and it is
// fully testable under QEMU with no hardware.
//
// REQUEST CODES ARE DERIVED, NOT GUESSED — this file's convention, and the two
// codes that were once guessed here cost real sessions. `_IOC(dir, type, nr,
// size) = dir<<30 | size<<16 | type<<8 | nr`, with `_IOWR` => dir 3 =>
// 0xC000_0000, DRM's type 'd' => 0x64 => 0x6400. Every syncobj ioctl is _IOWR.
// The `nr`s are drm.h's 0xBF..0xCF block. Sizes are the C struct sizes, all of
// which are 8-byte aligned so `sizeof` is just the sum of the fields:
//
//   nr    struct                        fields                          size
//   ────  ────────────────────────────  ──────────────────────────────  ────
//   0xBF  drm_syncobj_create            u32 handle, u32 flags            8  0x08
//   0xC0  drm_syncobj_destroy           u32 handle, u32 pad              8  0x08
//   0xC1  drm_syncobj_handle            u32 handle, u32 flags,
//         (HANDLE_TO_FD)                s32 fd,     u32 pad             16  0x10
//   0xC2  drm_syncobj_handle            (same struct)                   16  0x10
//   0xC3  drm_syncobj_wait              u64 handles, s64 timeout_nsec,
//                                       u32 count_handles, u32 flags,
//                                       u32 first_signaled, u32 pad     32  0x20
//   0xC4  drm_syncobj_array             u64 handles, u32 count, u32 pad 16  0x10
//   0xC5  drm_syncobj_array             (same struct)                   16  0x10
//   0xCA  drm_syncobj_timeline_wait     u64 handles, u64 points,
//                                       s64 timeout_nsec, u32 count,
//                                       u32 flags, u32 first, u32 pad   40  0x28
//   0xCB  drm_syncobj_timeline_array    u64 handles, u64 points,
//                                       u32 count_handles, u32 flags    24  0x18
//   0xCC  drm_syncobj_transfer          u32 src_handle, u32 dst_handle,
//                                       u64 src_point, u64 dst_point,
//                                       u32 flags, u32 pad              32  0x20
//   0xCD  drm_syncobj_timeline_array    (same struct)                   24  0x18
//   0xCF  drm_syncobj_eventfd           u32 handle, u32 flags, u64 point,
//                                       s32 fd, u32 pad                 24  0x18
//
// Cross-check against a code already proven in this file: ATOMIC is nr 0xBC on
// a 56-byte struct and reads 0xC038_64BC — 0xC0000000 | 0x38<<16 | 0x6400 |
// 0xBC. The arithmetic below is identical.
const DRM_IOCTL_SYNCOBJ_CREATE: u32 = 0xC00864BF;
const DRM_IOCTL_SYNCOBJ_DESTROY: u32 = 0xC00864C0;
const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: u32 = 0xC01064C1;
const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: u32 = 0xC01064C2;
const DRM_IOCTL_SYNCOBJ_WAIT: u32 = 0xC02064C3;
/// The same request with Linux 6.4's trailing `u64 deadline_nsec` (40
/// bytes) — what the libdrm in this image sends.
const DRM_IOCTL_SYNCOBJ_WAIT_DL: u32 = 0xC02864C3;
const DRM_IOCTL_SYNCOBJ_RESET: u32 = 0xC01064C4;
const DRM_IOCTL_SYNCOBJ_SIGNAL: u32 = 0xC01064C5;
const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: u32 = 0xC02864CA;
/// TIMELINE_WAIT with the trailing `u64 deadline_nsec` (48 bytes).
const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT_DL: u32 = 0xC03064CA;
const DRM_IOCTL_SYNCOBJ_QUERY: u32 = 0xC01864CB;
const DRM_IOCTL_SYNCOBJ_TRANSFER: u32 = 0xC02064CC;
const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: u32 = 0xC01864CD;
const DRM_IOCTL_SYNCOBJ_EVENTFD: u32 = 0xC01864CF;

/// True for every `DRM_IOCTL_SYNCOBJ_*` request code, implemented or not.
///
/// The DRM server uses this to pick the syncobj errno table: this seam has
/// historically collapsed every failure to -1, and syncobj is the first family
/// whose *errno values* are part of the contract Mesa reads (ETIME vs ENOENT vs
/// EINVAL decide whether a wait retries, a handle is re-created, or the driver
/// aborts). Derived from the encoded `nr` rather than a hand-kept list so a
/// code added above cannot be forgotten here.
/// DRM_IOCTL_VIRTGPU_WAIT. Its errno is a contract too: Mesa's virgl winsys
/// (`virgl_drm_resource_is_busy`) asks with NOWAIT and treats the BO as busy
/// ONLY when the ioctl fails with EBUSY. Any other errno reads as "idle".
pub fn is_virtgpu_wait_ioctl(cmd: u32) -> bool {
    cmd == DRM_IOCTL_VIRTGPU_WAIT
}

pub fn is_syncobj_ioctl(cmd: u32) -> bool {
    if (cmd >> 8) & 0xFF != 0x64 { return false; }
    matches!(cmd & 0xFF, 0xBF | 0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC4 | 0xC5
                       | 0xCA | 0xCB | 0xCC | 0xCD | 0xCF)
}

// drm_syncobj_create.flags
const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1 << 0;
// drm_syncobj_wait.flags
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1 << 0;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 1 << 1;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE: u32 = 1 << 2;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE: u32 = 1 << 3;

// drm_get_cap.capability
const DRM_CAP_SYNCOBJ: u64 = 0x13;
const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 0x14;

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_create { handle: u32, flags: u32 }

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_destroy { handle: u32, pad: u32 }

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_array { handles: u64, count_handles: u32, pad: u32 }

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_timeline_wait {
    handles: u64,
    points: u64,
    /// Absolute CLOCK_MONOTONIC nanoseconds, as for `drm_syncobj_wait`.
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
}

/// QUERY and TIMELINE_SIGNAL.
#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_timeline_array { handles: u64, points: u64, count_handles: u32, flags: u32 }

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_transfer { src_handle: u32, dst_handle: u32, src_point: u64, dst_point: u64, flags: u32, pad: u32 }

const _: () = assert!(::core::mem::size_of::<drm_syncobj_timeline_wait>() == 40);
const _: () = assert!(::core::mem::size_of::<drm_syncobj_timeline_array>() == 24);
const _: () = assert!(::core::mem::size_of::<drm_syncobj_transfer>() == 32);

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_syncobj_wait {
    handles: u64,
    /// **Absolute** CLOCK_MONOTONIC nanoseconds, not a duration — upstream's
    /// `drm_timeout_abs_to_jiffies`. <= 0, or already past, means "poll".
    timeout_nsec: i64,
    count_handles: u32,
    flags: u32,
    first_signaled: u32,
    pad: u32,
}

/// Synthetic plane ids. 30 is the pre-existing primary; 31 is the new cursor
/// plane. crtc/connector/encoder all keep id 1 (see the note above) — object
/// *types* are disambiguated in the atomic path by the property id, since our
/// property-id ranges are disjoint per object class.
const DRM_CURSOR_PLANE_ID: u32 = 31;
const DRM_PLANE_TYPE_CURSOR: u32 = 2;
pub(crate) const DRM_CRTC_ID: u32 = 1;
/// Lane lapdisp C1: pipe B. Exposed only while a second pipe is registered
/// (`gpu_kms::extra_crtcs() > 0`).
const DRM_CRTC2_ID: u32 = 2;
const DRM_PLANE2_ID: u32 = 32;
const DRM_CURSOR2_PLANE_ID: u32 = 33;
/// Pipe C (CRTC 3): planes 34 (primary) and 35 (cursor, only with a pipe cursor).
const DRM_CRTC3_ID: u32 = 3;
const DRM_PLANE3_ID: u32 = 34;
const DRM_CURSOR3_PLANE_ID: u32 = 35;
/// Overlay planes: id `OVERLAY_BASE + crtc_index * OVERLAY_MAX + k`.
const OVERLAY_BASE: u32 = 0x40;
const OV_TOTAL: usize = 3 * crate::gpu_kms::OVERLAY_MAX;
const DRM_PLANE_TYPE_OVERLAY: u32 = 0;

/// CRTC object id -> extra pipe index (1 = B, 2 = C) when that pipe is registered.
fn crtc_xi(id: u32) -> Option<usize> {
    let xi = match id { DRM_CRTC2_ID => 1, DRM_CRTC3_ID => 2, _ => return None };
    crate::gpu_kms::pipe_x(xi).map(|_| xi)
}

/// Plane id -> (extra pipe index, is_cursor) for a registered pipe's planes.
fn plane_xi(id: u32) -> Option<(usize, bool)> {
    let (xi, cur) = match id {
        DRM_PLANE2_ID => (1, false), DRM_CURSOR2_PLANE_ID => (1, true),
        DRM_PLANE3_ID => (2, false), DRM_CURSOR3_PLANE_ID => (2, true),
        _ => return None,
    };
    let p = crate::gpu_kms::pipe_x(xi)?;
    if cur && p.cursor.is_none() { return None; }
    Some((xi, cur))
}

fn is_cursor_plane(id: u32) -> bool { matches!(id, DRM_CURSOR_PLANE_ID | DRM_CURSOR2_PLANE_ID | DRM_CURSOR3_PLANE_ID) }

/// Overlay plane id -> index (0..OV_TOTAL) when the backend exposes it.
fn ov_index(id: u32) -> Option<usize> {
    let i = id.checked_sub(OVERLAY_BASE)? as usize;
    if i >= OV_TOTAL { return None; }
    let (crtc, k) = (i / crate::gpu_kms::OVERLAY_MAX, i % crate::gpu_kms::OVERLAY_MAX);
    if crtc > 0 && crate::gpu_kms::pipe_x(crtc).is_none() { return None; }
    if k < crate::gpu_kms::overlay_count(crtc) { Some(i) } else { None }
}
fn ov_crtc_index(oi: usize) -> usize { oi / crate::gpu_kms::OVERLAY_MAX }
fn crtc_id_of_index(ci: usize) -> u32 { ci as u32 + 1 }
const DRM_CONNECTOR_ID: u32 = 1;

// Property ids. Ranges are deliberately disjoint per object class:
//   40..=51 plane, 60..=61 crtc, 70 connector.
const PROP_TYPE: u32 = 40; // the plane "type" property
const PROP_PLANE_CRTC_ID: u32 = 41;
const PROP_FB_ID: u32 = 42;
const PROP_SRC_X: u32 = 43;
const PROP_SRC_Y: u32 = 44;
const PROP_SRC_W: u32 = 45;
const PROP_SRC_H: u32 = 46;
const PROP_CRTC_X: u32 = 47;
const PROP_CRTC_Y: u32 = 48;
const PROP_CRTC_W: u32 = 49;
const PROP_CRTC_H: u32 = 50;
const PROP_FB_DAMAGE_CLIPS: u32 = 51;
/// Primary plane, only while a KMS backend is registered (`gpu_kms`): the
/// format/modifier pairs it scans out. Immutable blob.
const PROP_IN_FORMATS: u32 = 52;
/// Primary plane of a KMS backend: sync_file fd to wait for before the flip
/// (-1 = none). The fd lives in the caller's table, so the syscall layer
/// resolves and waits it before the commit (`drm_atomic_in_fence_fds`).
const PROP_IN_FENCE_FD: u32 = 53;
/// Overlay plane `zpos` (immutable here: fixed stacking), `alpha` (0..0xffff) and
/// `pixel blend mode` (0 pre-multiplied, 1 none, 2 coverage).
const PROP_ZPOS: u32 = 54;
const PROP_ALPHA: u32 = 55;
const PROP_BLEND: u32 = 56;
/// Overlay planes of a backend that offers them (`gpu_kms::overlay_props`).
const PROP_ROTATION: u32 = 57;
const PROP_COLOR_ENCODING: u32 = 58;
const PROP_COLOR_RANGE: u32 = 59;
const PROP_ACTIVE: u32 = 60;
const PROP_MODE_ID: u32 = 61;
/// CRTC `VRR_ENABLED` (range 0..1, mutable). Stored and read back as Linux's
/// core does (the core never rejects a 1 on a non-capable sink; drivers just
/// leave adaptive sync off), but no backend programs variable refresh yet.
const PROP_VRR_ENABLED: u32 = 62;
/// CRTC `OUT_FENCE_PTR` (atomic range 0..u64::MAX): a user pointer to an s32
/// the commit fills with a sync_file fd that signals when the flip completes
/// (the point its PAGE_FLIP event is delivered). The fd lives in the caller's
/// table, so the syscall layer mints it and stages its eventfd slot
/// (`stage_out_fence`); the driver signals it with the event.
const PROP_OUT_FENCE_PTR: u32 = 63;
/// Connector `vrr_capable` (immutable range 0..1). Always 0: virtio-gpu has no
/// variable-refresh scanout, and i915 does not yet parse the EDID range
/// descriptor / DP MSA_TIMING_PAR_IGNORED (the former work tracker's "VRR").
const PROP_VRR_CAPABLE: u32 = 71;
const PROP_CONN_CRTC_ID: u32 = 70;
/// Connector `EDID` (immutable blob): the primary connector's host EDID.
const PROP_CONN_EDID: u32 = 72;
/// Extra connectors: `link-status` (enum GOOD 0 / BAD 1; userspace may write GOOD
/// only, which asks for a retrain by modeset) and `non-desktop` (immutable 0).
const PROP_LINK_STATUS: u32 = 73;
const PROP_NON_DESKTOP: u32 = 74;

// drm_mode_object types (used as OBJECT-property value types).
const DRM_MODE_OBJECT_CRTC: u64 = 0xcccc_cccc;
const DRM_MODE_OBJECT_FB: u64 = 0xfbfb_fbfb;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_OBJECT_CRTC_T: u32 = 0xcccc_cccc;
const DRM_MODE_OBJECT_CONNECTOR_T: u32 = 0xc0c0_c0c0;

// drm_mode_property flags.
const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
const DRM_MODE_PROP_BLOB: u32 = 1 << 4;
const DRM_MODE_PROP_BITMASK: u32 = 1 << 5;
const DRM_MODE_PROP_OBJECT: u32 = 1 << 6; // DRM_MODE_PROP_TYPE(1)
const DRM_MODE_PROP_SIGNED_RANGE: u32 = 2 << 6; // DRM_MODE_PROP_TYPE(2)

// drm_mode_atomic.flags
const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
const EBUSY: i32 = 16;
const EACCES: i32 = 13;
const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;

/// How a property's value array must be reported. The compositor's drm-rs
/// indexes `values[0]`/`values[1]` **unchecked** for RANGE, SIGNED_RANGE and
/// OBJECT properties, so returning `count_values = 0` for any of them panics
/// cosmic-comp. Every entry below therefore carries a concrete value array.
#[derive(Clone, Copy, PartialEq)]
enum PropKind {
    /// count_values = 2, values = [min, max]
    Range(u64, u64),
    /// count_values = 2, values = [min as u64, max as u64]
    SignedRange(i64, i64),
    /// count_values = 1, values = [object type]
    Object(u64),
    /// count_values = 0 — no array access in drm-rs for blobs.
    Blob,
    /// count_values = 0, count_enum_blobs = 0. This is exactly what the legacy
    /// path already shipped for "type" and what smithay's plane_type() needs
    /// (it reads the raw property value, never the enum names).
    Enum,
    /// As an enum; an entry's value is the number of its bit.
    Bitmask,
}

struct PropDef {
    id: u32,
    name: &'static [u8], // NUL-terminated, <= 32 bytes
    kind: PropKind,
}

const fn prop(id: u32, name: &'static [u8], kind: PropKind) -> PropDef {
    PropDef { id, name, kind }
}

/// The complete property table. `flags` is derived from `kind`.
static PROPS: &[PropDef] = &[
    prop(PROP_TYPE, b"type\0", PropKind::Enum),
    prop(PROP_PLANE_CRTC_ID, b"CRTC_ID\0", PropKind::Object(DRM_MODE_OBJECT_CRTC)),
    prop(PROP_FB_ID, b"FB_ID\0", PropKind::Object(DRM_MODE_OBJECT_FB)),
    prop(PROP_SRC_X, b"SRC_X\0", PropKind::Range(0, u32::MAX as u64)),
    prop(PROP_SRC_Y, b"SRC_Y\0", PropKind::Range(0, u32::MAX as u64)),
    prop(PROP_SRC_W, b"SRC_W\0", PropKind::Range(0, u32::MAX as u64)),
    prop(PROP_SRC_H, b"SRC_H\0", PropKind::Range(0, u32::MAX as u64)),
    prop(PROP_CRTC_X, b"CRTC_X\0", PropKind::SignedRange(i32::MIN as i64, i32::MAX as i64)),
    prop(PROP_CRTC_Y, b"CRTC_Y\0", PropKind::SignedRange(i32::MIN as i64, i32::MAX as i64)),
    prop(PROP_CRTC_W, b"CRTC_W\0", PropKind::Range(0, u32::MAX as u64)),
    prop(PROP_CRTC_H, b"CRTC_H\0", PropKind::Range(0, u32::MAX as u64)),
    prop(PROP_FB_DAMAGE_CLIPS, b"FB_DAMAGE_CLIPS\0", PropKind::Blob),
    prop(PROP_IN_FORMATS, b"IN_FORMATS\0", PropKind::Blob),
    prop(PROP_IN_FENCE_FD, b"IN_FENCE_FD\0", PropKind::SignedRange(-1, i32::MAX as i64)),
    prop(PROP_ACTIVE, b"ACTIVE\0", PropKind::Range(0, 1)),
    prop(PROP_MODE_ID, b"MODE_ID\0", PropKind::Blob),
    prop(PROP_CONN_CRTC_ID, b"CRTC_ID\0", PropKind::Object(DRM_MODE_OBJECT_CRTC)),
    prop(PROP_VRR_ENABLED, b"VRR_ENABLED\0", PropKind::Range(0, 1)),
    prop(PROP_OUT_FENCE_PTR, b"OUT_FENCE_PTR\0", PropKind::Range(0, u64::MAX)),
    prop(PROP_VRR_CAPABLE, b"vrr_capable\0", PropKind::Range(0, 1)),
    prop(PROP_CONN_EDID, b"EDID\0", PropKind::Blob),
    prop(PROP_ZPOS, b"zpos\0", PropKind::Range(0, 255)),
    prop(PROP_ALPHA, b"alpha\0", PropKind::Range(0, 0xffff)),
    prop(PROP_BLEND, b"pixel blend mode\0", PropKind::Enum),
    prop(PROP_ROTATION, b"rotation\0", PropKind::Bitmask),
    prop(PROP_COLOR_ENCODING, b"COLOR_ENCODING\0", PropKind::Enum),
    prop(PROP_COLOR_RANGE, b"COLOR_RANGE\0", PropKind::Enum),
    prop(PROP_LINK_STATUS, b"link-status\0", PropKind::Enum),
    prop(PROP_NON_DESKTOP, b"non-desktop\0", PropKind::Range(0, 1)),
];

/// Enum entries (value, NUL-terminated name) reported with GETPROPERTY.
fn prop_enums(id: u32) -> &'static [(u64, &'static [u8])] {
    match id {
        PROP_LINK_STATUS => &[(0, b"Good\0"), (1, b"Bad\0")],
        PROP_BLEND => &[(0, b"Pre-multiplied\0"), (1, b"Coverage\0"), (2, b"None\0")],
        PROP_ROTATION => &[(0, b"rotate-0\0"), (2, b"rotate-180\0"), (4, b"reflect-x\0"), (5, b"reflect-y\0")],
        PROP_COLOR_ENCODING => &[(0, b"ITU-R BT.601 YCbCr\0"), (1, b"ITU-R BT.709 YCbCr\0"), (2, b"ITU-R BT.2020 YCbCr\0")],
        PROP_COLOR_RANGE => &[(0, b"YCbCr limited range\0"), (1, b"YCbCr full range\0")],
        _ => &[],
    }
}

fn prop_def(id: u32) -> Option<&'static PropDef> {
    PROPS.iter().find(|p| p.id == id)
}

fn prop_flags(kind: PropKind) -> u32 {
    match kind {
        PropKind::Range(..) => DRM_MODE_PROP_RANGE,
        PropKind::SignedRange(..) => DRM_MODE_PROP_SIGNED_RANGE,
        PropKind::Object(..) => DRM_MODE_PROP_OBJECT,
        PropKind::Blob => DRM_MODE_PROP_BLOB,
        PropKind::Enum => DRM_MODE_PROP_ENUM,
        PropKind::Bitmask => DRM_MODE_PROP_BITMASK,
    }
}

/// The exact value array a property reports. Both GETPROPERTY passes call this,
/// which is what keeps the two-pass counts identical (drm-ffi does
/// `Vec::set_len` from the *second* call's count).
fn prop_values(kind: PropKind) -> [u64; 2] {
    match kind {
        PropKind::Range(min, max) => [min, max],
        PropKind::SignedRange(min, max) => [min as u64, max as u64],
        PropKind::Object(ty) => [ty, 0],
        PropKind::Blob | PropKind::Enum | PropKind::Bitmask => [0, 0],
    }
}

fn prop_value_count(kind: PropKind) -> u32 {
    match kind {
        PropKind::Range(..) | PropKind::SignedRange(..) => 2,
        PropKind::Object(..) => 1,
        PropKind::Blob | PropKind::Enum | PropKind::Bitmask => 0,
    }
}

/// Property ids exposed by each object, in report order, with their current
/// values. `obj_type` disambiguates crtc (1) from connector (1).
fn object_props(obj_id: u32, obj_type: u32) -> &'static [u32] {
    const PLANE_COMMON: &[u32] = &[
        PROP_TYPE,
        PROP_PLANE_CRTC_ID,
        PROP_FB_ID,
        PROP_SRC_X,
        PROP_SRC_Y,
        PROP_SRC_W,
        PROP_SRC_H,
        PROP_CRTC_X,
        PROP_CRTC_Y,
        PROP_CRTC_W,
        PROP_CRTC_H,
        PROP_FB_DAMAGE_CLIPS,
    ];
    // drm.testfmts=1 (no backend): the primary plane also lists IN_FORMATS (its test table).
    const PLANE_COMMON_FMTS: &[u32] = &[
        PROP_TYPE, PROP_PLANE_CRTC_ID, PROP_FB_ID, PROP_SRC_X, PROP_SRC_Y, PROP_SRC_W, PROP_SRC_H,
        PROP_CRTC_X, PROP_CRTC_Y, PROP_CRTC_W, PROP_CRTC_H, PROP_FB_DAMAGE_CLIPS, PROP_IN_FORMATS,
    ];
    let plane_common: &[u32] = if crate::nvidia_probe::cmdline_opt("drm.testfmts") == Some(1) { PLANE_COMMON_FMTS } else { PLANE_COMMON };
    // The cursor plane omits FB_DAMAGE_CLIPS: it is always uploaded whole.
    const CURSOR_PLANE: &[u32] = &[
        PROP_TYPE,
        PROP_PLANE_CRTC_ID,
        PROP_FB_ID,
        PROP_SRC_X,
        PROP_SRC_Y,
        PROP_SRC_W,
        PROP_SRC_H,
        PROP_CRTC_X,
        PROP_CRTC_Y,
        PROP_CRTC_W,
        PROP_CRTC_H,
    ];
    const CRTC: &[u32] = &[PROP_ACTIVE, PROP_MODE_ID, PROP_VRR_ENABLED, PROP_OUT_FENCE_PTR];
    const CONNECTOR: &[u32] = &[PROP_CONN_CRTC_ID, PROP_VRR_CAPABLE];
    const CONNECTOR_EDID: &[u32] = &[PROP_CONN_CRTC_ID, PROP_VRR_CAPABLE, PROP_CONN_EDID];
    const CONNECTOR_X: &[u32] = &[PROP_CONN_CRTC_ID, PROP_VRR_CAPABLE, PROP_LINK_STATUS, PROP_NON_DESKTOP];
    const CONNECTOR_X_EDID: &[u32] = &[PROP_CONN_CRTC_ID, PROP_VRR_CAPABLE, PROP_CONN_EDID, PROP_LINK_STATUS, PROP_NON_DESKTOP];
    // Overlays: the common part, then rotation, then the colour space of YUV buffers; what the backend offers.
    const OVERLAY_ALL: &[u32] = &[
        PROP_TYPE, PROP_PLANE_CRTC_ID, PROP_FB_ID, PROP_SRC_X, PROP_SRC_Y, PROP_SRC_W, PROP_SRC_H,
        PROP_CRTC_X, PROP_CRTC_Y, PROP_CRTC_W, PROP_CRTC_H, PROP_FB_DAMAGE_CLIPS, PROP_IN_FORMATS,
        PROP_IN_FENCE_FD, PROP_ZPOS, PROP_ALPHA, PROP_BLEND, PROP_ROTATION, PROP_COLOR_ENCODING, PROP_COLOR_RANGE,
    ];
    const OVERLAY_COMMON: &[u32] = OVERLAY_ALL.split_at(17).0;
    const OVERLAY_ROT: &[u32] = OVERLAY_ALL.split_at(18).0;
    const OVERLAY_YUV: &[u32] = &[
        PROP_TYPE, PROP_PLANE_CRTC_ID, PROP_FB_ID, PROP_SRC_X, PROP_SRC_Y, PROP_SRC_W, PROP_SRC_H,
        PROP_CRTC_X, PROP_CRTC_Y, PROP_CRTC_W, PROP_CRTC_H, PROP_FB_DAMAGE_CLIPS, PROP_IN_FORMATS,
        PROP_IN_FENCE_FD, PROP_ZPOS, PROP_ALPHA, PROP_BLEND, PROP_COLOR_ENCODING, PROP_COLOR_RANGE,
    ];
    let overlay_plane = || -> &'static [u32] {
        use crate::gpu_kms::{overlay_props, OVERLAY_COLOR, OVERLAY_ROTATION};
        match (overlay_props() & OVERLAY_ROTATION != 0, overlay_props() & OVERLAY_COLOR != 0) {
            (false, false) => OVERLAY_COMMON,
            (true, false) => OVERLAY_ROT,
            (false, true) => OVERLAY_YUV,
            (true, true) => OVERLAY_ALL,
        }
    };
    // With a KMS backend (gpu_kms): IN_FORMATS on the primary (so smithay
    // allocates with the modifiers the backend can scan out), and a cursor
    // plane only when the backend has a hardware cursor (`gpu_kms::cursor`).
    const PLANE_KMS: &[u32] = &[
        PROP_TYPE,
        PROP_PLANE_CRTC_ID,
        PROP_FB_ID,
        PROP_SRC_X,
        PROP_SRC_Y,
        PROP_SRC_W,
        PROP_SRC_H,
        PROP_CRTC_X,
        PROP_CRTC_Y,
        PROP_CRTC_W,
        PROP_CRTC_H,
        PROP_FB_DAMAGE_CLIPS,
        PROP_IN_FORMATS,
        PROP_IN_FENCE_FD,
    ];
    if crate::gpu_kms::active() && (obj_type == DRM_MODE_OBJECT_PLANE || obj_type == 0) {
        return match obj_id {
            DRM_PLANE_ID => PLANE_KMS,
            DRM_CURSOR_PLANE_ID if crate::gpu_kms::cursor().is_some() => CURSOR_PLANE,
            _ if plane_xi(obj_id).map_or(false, |(_, c)| !c) => PLANE_KMS,
            _ if plane_xi(obj_id).is_some() => CURSOR_PLANE,
            _ if ov_index(obj_id).is_some() => overlay_plane(),
            _ => &[],
        };
    }

    match obj_type {
        DRM_MODE_OBJECT_PLANE => match obj_id {
            DRM_PLANE_ID => plane_common,
            DRM_CURSOR_PLANE_ID => CURSOR_PLANE,
            _ => &[],
        },
        DRM_MODE_OBJECT_CRTC_T if obj_id == DRM_CRTC_ID => CRTC,
        DRM_MODE_OBJECT_CRTC_T if crtc_xi(obj_id).is_some() => CRTC,
        DRM_MODE_OBJECT_CONNECTOR_T if obj_id == DRM_CONNECTOR_ID => {
            if primary_edid_bytes().is_some() { CONNECTOR_EDID } else { CONNECTOR }
        }
        DRM_MODE_OBJECT_CONNECTOR_T if crate::gpu_kms::ext_index(obj_id, crate::gpu_kms::EXT_CONN_BASE).is_some_and(|i| ext_edid(i).is_some()) => CONNECTOR_X_EDID,
        DRM_MODE_OBJECT_CONNECTOR_T if crate::gpu_kms::ext_index(obj_id, crate::gpu_kms::EXT_CONN_BASE).is_some() => CONNECTOR_X,
        // obj_type 0 (DRM_MODE_OBJECT_ANY) or an unrecognised type: fall back
        // to the plane ids, which are the only unambiguous ones.
        _ => match obj_id {
            DRM_PLANE_ID => plane_common,
            DRM_CURSOR_PLANE_ID => CURSOR_PLANE,
            _ => &[],
        },
    }
}

// PAGE_FLIP flags / event types
const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
/// PAGE_FLIP and ATOMIC flag: flip at once, tearing allowed.
const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 0x02;
pub(crate) const DRM_EVENT_VBLANK: u32 = 0x01;
/// `struct drm_event_crtc_sequence`: user_data, time_ns, 64-bit sequence.
pub(crate) const DRM_EVENT_CRTC_SEQUENCE: u32 = 0x03;
const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

// ── Virtio-GPU (virtgpu_drm.h) IOCTLs ────────────────────────────────────────
//
// Every driver-private DRM ioctl number is
//   DRM_IOWR(DRM_COMMAND_BASE + nr, struct) =
//   (3 << 30) | (size_of::<struct>() << 16) | ('d' << 8) | (0x40 + nr)
//
// The previous constants here were wrong twice over: they omitted the
// DRM_COMMAND_BASE (0x40) offset entirely — so EXECBUFFER was 0x…6402 where
// Linux says 0x…6442 — and several encoded stale struct sizes (GET_CAPS carried
// 0x08 for a 24-byte struct).  A userspace caller using the real
// virtgpu_drm.h numbers therefore matched no dispatch arm at all and fell
// through to Unsupported.  These are recomputed field-for-field against
// /usr/include/drm/virtgpu_drm.h.
/// `struct drm_virtgpu_3d_transfer_to_host` (and `_from_host`, identical):
/// bo_handle, box {x, y, z, w, h, d}, level, offset, stride, layer_stride.
#[repr(C)]
#[derive(Clone, Copy)]
struct drm_virtgpu_3d_transfer {
    bo_handle: u32,
    box_x: u32, box_y: u32, box_z: u32, box_w: u32, box_h: u32, box_d: u32,
    level: u32,
    offset: u32,
    stride: u32,
    layer_stride: u32,
}

const DRM_IOCTL_VIRTGPU_MAP: u32 = 0xC0106441;                  // drm_virtgpu_map, 16
const DRM_IOCTL_VIRTGPU_EXECBUFFER: u32 = 0xC0406442;           // drm_virtgpu_execbuffer, 64
const DRM_IOCTL_VIRTGPU_GETPARAM: u32 = 0xC0106443;             // drm_virtgpu_getparam, 16
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE: u32 = 0xC0386444;      // 14 * u32 = 56
const DRM_IOCTL_VIRTGPU_RESOURCE_INFO: u32 = 0xC0106445;        // 4 * u32 = 16
const DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST: u32 = 0xC02C6446;   // 11 * u32 = 44
const DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST: u32 = 0xC02C6447;     // 11 * u32 = 44
const DRM_IOCTL_VIRTGPU_WAIT: u32 = 0xC0086448;                 // drm_virtgpu_3d_wait, 8
const DRM_IOCTL_VIRTGPU_GET_CAPS: u32 = 0xC0186449;             // drm_virtgpu_get_caps, 24
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB: u32 = 0xC030644A; // 48
const DRM_IOCTL_VIRTGPU_CONTEXT_INIT: u32 = 0xC010644B;         // 16

// virtgpu_drm.h GETPARAM ids.
const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
const VIRTGPU_PARAM_HOST_VISIBLE: u64 = 4;
const VIRTGPU_PARAM_CROSS_DEVICE: u64 = 5;
const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;
const VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME: u64 = 8;

/// LeandrOS-PRIVATE debug param — NOT upstream ABI, and deliberately not in the
/// upstream numbering. Reads back the virtgpu 3D context id bound to the
/// *calling open* (0 = that open has no context yet).
///
/// Upstream virtgpu params are 1..=8 and Mesa only ever queries those, so a
/// value this far above the range cannot collide with a param upstream might
/// add later; a Mesa that has never heard of it simply never asks.
///
/// It exists because per-open context ownership is otherwise unobservable from
/// userspace: with one global context slot, a submission on fd A still returns
/// 0 while executing in fd B's context, so `ioctl(...) == 0` cannot tell a
/// correct kernel from a broken one. `userland/venustest` phase 2 asserts on
/// this value instead of on liveness.
const VIRTGPU_PARAM_LEANDROS_CTX_ID: u64 = 0x1000_0001;

/// LeandrOS-private GETPARAM (see the note above for why the numbering is safe):
/// how many host-visible window reservations are live right now.
///
/// Same justification as CTX_ID — it makes an otherwise invisible kernel
/// invariant assertable. Whether `RESOURCE_UNMAP_BLOB` + `hostvis_free` actually
/// return the window space a HOST3D blob took cannot be seen through any
/// upstream interface: a leaking kernel keeps returning success on every
/// create/map/close cycle and only fails once the window is exhausted, which is
/// tens of thousands of cycles away. `userland/venustest` reads this before and
/// after a burst of cycles and requires it to come back to where it started.
const VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS: u64 = 0x1000_0002;

/// LeandrOS-private GETPARAM: the host-visible window's length in MiB, 0 if the
/// device exposed no such window. MiB rather than bytes because GETPARAM writes
/// a 32-bit int through the user pointer (upstream's `copy_to_user(..., &value,
/// sizeof(int))`) and the window is routinely 4 GiB.
const VIRTGPU_PARAM_LEANDROS_HOSTVIS_MIB: u64 = 0x1000_0003;

/// LeandrOS-private GETPARAM: the low 32 bits of the fence id produced by the
/// most recent EXECBUFFER **on the calling open**, 0 if that open has never
/// submitted.
///
/// Same justification as CTX_ID, for the sibling process-global. While the
/// submitting fence lived in one `LAST_EXEC_FENCE` atomic, an open that had
/// never submitted anything still observed whichever open submitted last — and
/// that was invisible from userspace, because every WAIT returned 0 either way
/// (submission is synchronous, so every fence is already retired). Reading this
/// on two opens is what makes "the fence is per-open" assertable rather than
/// merely believed. Truncated to 32 bits because GETPARAM writes an `int`.
const VIRTGPU_PARAM_LEANDROS_LAST_FENCE: u64 = 0x1000_0004;

/// LeandrOS-private GETPARAM: how many blob **objects** are live right now —
/// not handles, not fds. Same justification as CTX_ID and HOSTVIS_SPANS: it
/// makes an otherwise invisible kernel invariant assertable.
///
/// Specifically, it is the only way userspace can tell "the exported fd kept
/// the buffer alive" from "the buffer was freed and the read happened to find
/// plausible bytes". A count of handles would answer neither question, because
/// the whole point of `BO LIFETIME` is that a handle and an object stop being
/// the same thing. `userland/venustest` phase 6 asserts on it across a
/// GEM_CLOSE-then-close(fd) sequence.
const VIRTGPU_PARAM_LEANDROS_BLOB_OBJS: u64 = 0x1000_0005;

/// LeandrOS-private GETPARAM: live dumb / virgl-3D BO objects (primaries).
/// What makes "the framebuffer holds a reference on its BO" assertable: a
/// DESTROY_DUMB while an ADDFB'd framebuffer still names the buffer must leave
/// this unchanged, and the RMFB (or the creator's close) must then drop it.
/// `userland/drmsmoke` FB_* cases assert on it.
const VIRTGPU_PARAM_LEANDROS_DUMB_OBJS: u64 = 0x1000_0006;

/// LeandrOS-private GETPARAM: framebuffer lifetime counters, packed
/// `(swept_on_close << 16) | removed_while_scanned_out`, each saturating at
/// 0xFFFF. See "Framebuffer lifetime".
const VIRTGPU_PARAM_LEANDROS_FB_STATS: u64 = 0x1000_0007;

/// LeandrOS-private GETPARAMs that answer about ONE dumb / virgl-3D object
/// instead of the whole device. `value` points at a u32 that is read as the
/// input and overwritten with the answer:
///   DUMB_OBJ_OF:   in = gem handle, out = its object id (0 = no live handle);
///   DUMB_OBJ_REFS: in = object id,  out = its reference count (0 = destroyed).
/// Object ids come from `NEXT_BO_OBJ` and are never reused, so a test can
/// follow its own buffer's lifetime exactly. The device-wide DUMB_OBJS count
/// cannot do that while another client (the greeter's compositor starting up)
/// allocates or frees BOs between two reads: drmsmoke's FB_SWEPT_ON_CLOSE
/// failed that way (before/mid/after 79/81/80 with exactly one sweep).
const VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_OF: u64 = 0x1000_0008;
const VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_REFS: u64 = 0x1000_0009;
/// Control-queue census for gpuqtest (lane gpuq); in/out like DUMB_OBJ_OF:
/// the input selects 0 parked chains, 1 reclaimed, 2 abandoned fences,
/// 3 in flight, 4 abandoned entries still in flight, 5 room waits,
/// 6 EXECBUFFER in-fence waits.
const VIRTGPU_PARAM_LEANDROS_CTRLQ_STAT: u64 = 0x1000_000A;

/// LeandrOS-private GETPARAM for the virgl scatter backing (L1.10). `value`
/// points at a u32 selector that is overwritten with the answer:
///   0 = scattered RESOURCE_CREATEs since boot (`SCATTER_CREATES`),
///   1 = live scattered buffers, 2 = the force knob (0/1),
///   3 = turn the force knob on, 4 = turn it off (answer: the old value).
/// The knob boots from `virtgpu.force_scatter=1` on the kernel command line;
/// selectors 3/4 are its runtime switch, so a test can cover the scatter path
/// without a fragmented allocator or a custom boot. Forcing only changes the
/// SHAPE of new guest backings, never who can reach them.
const VIRTGPU_PARAM_LEANDROS_SCATTER: u64 = 0x1000_000B;
/// LeandrOS extension: how many per-open 3D context slots are free right now
/// (`MAX_GPU_CTXS` minus the bound ones). venustest's slot-exhaustion phase
/// sizes itself from this instead of hard-coding the cap.
const VIRTGPU_PARAM_LEANDROS_FREE_CTXS: u64 = 0x1000_000C;
/// LeandrOS extension: window offset (in 4 KiB pages) of the most recent
/// successful host-visible blob MAP. The DRM mmap token is a fake offset
/// handed out next-fit (deliberately not reused, like Linux), so it cannot
/// show whether the window allocator hands a released span straight back;
/// venustest 4c reads this instead to catch a bump allocator.
const VIRTGPU_PARAM_LEANDROS_HOSTVIS_LAST_OFF: u64 = 0x1000_000D;
static HOSTVIS_LAST_WIN_OFF: AtomicU64 = AtomicU64::new(0);
/// EXECBUFFER submissions that waited on an in-fence (syncobj or FENCE_FD_IN).
pub static EXEC_IN_FENCE_WAITS: AtomicU64 = AtomicU64::new(0);
/// GETRESOURCES / GETCONNECTOR calls served (`conn_stats:` in /proc/drm/fence_stats): a compositor re-reading
/// its connectors after a hotplug uevent shows as a burst (hpdudevtest).
pub static GETRES_CALLS: AtomicU64 = AtomicU64::new(0);
pub static GETCONN_CALLS: AtomicU64 = AtomicU64::new(0);
pub fn conn_stats_text(s: &mut alloc::string::String) {
    use ::core::fmt::Write;
    let _ = writeln!(s, "conn_stats: getres {} getconn {}", GETRES_CALLS.load(Ordering::Relaxed), GETCONN_CALLS.load(Ordering::Relaxed));
}

/// Buffer-sharing churn counters (lane epattr), backend-generic: counted on
/// the way out of the DRM ioctl dispatch whichever handler served the call.
/// Read through `/proc/i915` (`prime ...`).
pub static PRIME_EXPORTS: AtomicU64 = AtomicU64::new(0);
pub static PRIME_EXPORT_ERRS: AtomicU64 = AtomicU64::new(0);
pub static PRIME_IMPORTS: AtomicU64 = AtomicU64::new(0);
pub static PRIME_IMPORT_ERRS: AtomicU64 = AtomicU64::new(0);
pub static GEM_CLOSES: AtomicU64 = AtomicU64::new(0);

/// Append the PRIME / GEM close counters; false (nothing written) while all are 0.
pub fn proc_prime(s: &mut alloc::string::String) -> bool {
    use ::core::fmt::Write;
    let v = [PRIME_EXPORTS.load(Ordering::Relaxed), PRIME_EXPORT_ERRS.load(Ordering::Relaxed),
             PRIME_IMPORTS.load(Ordering::Relaxed), PRIME_IMPORT_ERRS.load(Ordering::Relaxed),
             GEM_CLOSES.load(Ordering::Relaxed)];
    if v.iter().all(|&x| x == 0) { return false; }
    let _ = writeln!(s, "prime handle_to_fd {} handle_to_fd_err {} fd_to_handle {} fd_to_handle_err {} gem_close {}",
        v[0], v[1], v[2], v[3], v[4]);
    true
}

/// `drm_virtgpu_context_set_param.param` values.
const VIRTGPU_CONTEXT_PARAM_CAPSET_ID: u64 = 0x0001;
const VIRTGPU_CONTEXT_PARAM_NUM_RINGS: u64 = 0x0002;
const VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK: u64 = 0x0003;
const VIRTGPU_CONTEXT_PARAM_DEBUG_NAME: u64 = 0x0004;

/// `drm_virtgpu_execbuffer.flags` (virtgpu_drm.h).
const VIRTGPU_EXECBUF_FENCE_FD_IN: u32 = 0x01;
const VIRTGPU_EXECBUF_FENCE_FD_OUT: u32 = 0x02;
const VIRTGPU_EXECBUF_RING_IDX: u32 = 0x04;
/// Every flag upstream defines. Anything outside this is a flag from a kernel
/// newer than the one this driver was written against.
const VIRTGPU_EXECBUF_FLAGS_KNOWN: u32 =
    VIRTGPU_EXECBUF_FENCE_FD_IN | VIRTGPU_EXECBUF_FENCE_FD_OUT | VIRTGPU_EXECBUF_RING_IDX;

// ── 3D-path tracing ──────────────────────────────────────────────────────────
//
// Same pattern, and the same reason, as `pci::RENDER_DEBUG`: these sites sit on
// the per-frame EXECBUFFER/ioctl path, where a per-byte serial write per call is
// measurable. Flip to `true` locally to get the full per-call trace back — it is
// what made the M2 execbuffer work tractable, so it is kept rather than deleted.
//
// Note this covers only the HOT traces. Rare, genuinely-unexpected events
// (an unknown ioctl, a field we were asked to honour and did not) log
// unconditionally through `serial_debug`, deduplicated so they cannot flood.
pub const GPU3D_DEBUG: bool = false;

#[inline(always)]
fn gdbg(msg: &str) {
    if GPU3D_DEBUG { crate::pci::serial_debug(msg); }
}
#[inline(always)]
fn gdbg_hex(v: u32) {
    if GPU3D_DEBUG { crate::pci::serial_debug_hex(v); }
}
#[inline(always)]
fn gdbg_hex_64(v: u64) {
    if GPU3D_DEBUG { crate::pci::serial_debug_hex_64(v); }
}

// ── One-shot diagnostics ─────────────────────────────────────────────────────
//
// Both blind spots these close sit on paths a client can drive thousands of
// times a second (an unknown ioctl in a retry loop; EXECBUFFER once per frame),
// so an unconditional log would drown the serial console and change the timing
// of the very thing being diagnosed. Each distinct *shape* is therefore reported
// exactly once per boot: the first occurrence is never lost, and the millionth
// costs one compare.
//
// LOCK ORDER: both are leaf `spin::Mutex`es holding plain integers. Neither is
// ever taken while another lock is held, and no user memory is touched under
// them (the 82d0cc3 freeze class).
const MAX_NOTED: usize = 32;

struct NoteSet {
    seen: [u32; MAX_NOTED],
    n: usize,
}

impl NoteSet {
    const fn new() -> Self { Self { seen: [0; MAX_NOTED], n: 0 } }
    /// True the first time `key` is offered (and then never again). Returns
    /// true once the table is full, too — better a repeated line than a
    /// silently dropped one.
    fn first(&mut self, key: u32) -> bool {
        if self.seen[..self.n].contains(&key) { return false; }
        if self.n < MAX_NOTED { self.seen[self.n] = key; self.n += 1; }
        true
    }
}

/// ioctl numbers that reached the dispatch default arm.
static UNKNOWN_IOCTLS: Mutex<NoteSet> = Mutex::new(NoteSet::new());
/// EXECBUFFER requests carrying fields we do not act on, keyed by the shape of
/// the divergence rather than by the call.
static EXEC_DIVERGENCE: Mutex<NoteSet> = Mutex::new(NoteSet::new());
/// VIRTGPU_GET_CAPS requests, keyed by `(cap_set_id, cap_set_ver)`. Mesa's
/// venus driver asks once per context, so every new GL/Vulkan client printed
/// the same line and a desktop of terminals flooded serial with it.
static GET_CAPS_NOTED: Mutex<NoteSet> = Mutex::new(NoteSet::new());


// ── Standard Linux DRM Structs ───────────────────────────────────────────────

#[repr(C)]
#[derive(Default)]
struct drm_mode_card_res {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_modeinfo {
    clock: u32,
    hdisplay: u16, hsync_start: u16, hsync_end: u16, htotal: u16, hskew: u16,
    vdisplay: u16, vsync_start: u16, vsync_end: u16, vtotal: u16, vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

/// Mode sizes of the primary connector: the native mode first, then the common
/// sizes that fit inside it. Shared by GETCONNECTOR and `/sys/class/drm`.
fn primary_modes() -> ([(u32, u32); 17], usize) {
        // The native mode is the boot console's size, i.e. the host's preferred
        // scanout from GET_DISPLAY_INFO. It never changes after boot, so the
        // list below is stable across a mode switch.
        extern "C" { fn vfs_get_framebuffer_info(info: &mut FramebufferInfo); }
        let mut info = FramebufferInfo { width: 0, height: 0, pitch: 0 };
        unsafe { vfs_get_framebuffer_info(&mut info); }
        let (nw, nh) = if let Some((w, h, _)) = crate::gpu_kms::fixed_mode() {
            (w, h)
        } else if info.width > 0 && info.height > 0 {
            (info.width, info.height)
        } else {
            (1280, 800)
        };

        // Mode list: the native mode first (PREFERRED, and index 0 for callers
        // that read only one), then the common VESA/CEA sizes that fit inside
        // it, like Linux virtio-gpu (drm_add_modes_noedid up to the preferred
        // size). Only one mode used to be listed, so Settings > Displays had
        // no resolution to switch to. Every mode is 60 Hz; a virtio-gpu
        // scanout takes its size from the framebuffer bound to it, so a mode
        // switch is the compositor allocating buffers of the new size.
        let mut sizes: [(u32, u32); 17] = [(0, 0); 17];
        let mut n = 0usize;
        sizes[n] = (nw, nh);
        n += 1;
        // A KMS backend's scanout has exactly its own mode (no modeset).
        let extra = !crate::gpu_kms::active();
        for &(w, h) in STANDARD_MODES.iter() {
            if extra && w <= nw && h <= nh && (w, h) != (nw, nh) && n < sizes.len() {
                sizes[n] = (w, h);
                n += 1;
            }
        }

    (sizes, n)
}


/// One connector as `/sys/class/drm/card0-<TYPE>-<n>` shows it (the VFS
/// `sysdrm` overlay). Built from the same state GETCONNECTOR answers.
#[derive(Clone, Copy)]
pub struct SysConn {
    pub conn_type: u32,
    pub type_id: u32,
    pub connected: bool,
    pub nmodes: usize,
    /// width, height, refresh Hz
    pub modes: [(u32, u32, u32); 32],
    /// Raw EDID (up to 1024 bytes, 8 blocks); `edid_len` 0 = none.
    pub edid: [u8; 1024],
    pub edid_len: usize,
}

/// The primary connector's EDID: the internal panel's (read over eDP AUX) when
/// the KMS backend has one, else the virtio-gpu host's.
fn primary_edid_bytes() -> Option<Vec<u8>> {
    crate::gpu_kms::panel_edid().or_else(crate::vgpu::primary_edid)
}

/// Is there a DRM device whose GETCONNECTOR works?
fn sysfs_drm_present() -> bool {
    extern "C" { fn vfs_get_framebuffer_info(info: &mut FramebufferInfo); }
    let mut info = FramebufferInfo { width: 0, height: 0, pitch: 0 };
    unsafe { vfs_get_framebuffer_info(&mut info); }
    crate::gpu_uapi::active() || crate::gpu_kms::active() || (info.width > 0 && info.height > 0)
}

/// Connector `i` (0 = the primary, 1.. = the backend's extras), `None` past the end.
pub fn sysfs_connector(i: usize) -> Option<SysConn> {
    if !sysfs_drm_present() { return None; }
    let mut c = SysConn { conn_type: 0, type_id: 0, connected: false, nmodes: 0, modes: [(0, 0, 0); 32], edid: [0; 1024], edid_len: 0 };
    if i == 0 {
        c.conn_type = if crate::gpu_kms::internal_panel() { 14 } else { 11 };
        c.type_id = 1;
        c.connected = crate::gpu_kms::conn_a_connected();
        if !c.connected { return Some(c); }
        let (sizes, n) = primary_modes();
        for k in 0..n { c.modes[k] = (sizes[k].0, sizes[k].1, 60); }
        if let Some(t) = crate::gpu_kms::panel_timing() {
            let tot = t.h[3] as u64 * t.v[3] as u64;
            if n > 0 && tot > 0 && (t.h[0] as u32, t.v[0] as u32) == (sizes[0].0, sizes[0].1) {
                c.modes[0].2 = ((t.clock_khz as u64 * 1000 + tot / 2) / tot) as u32;
            }
        }
        c.nmodes = n;
        let (ta, na) = crate::gpu_kms::modes_a();
        if na > 0 {
            for (k, t) in ta[..na].iter().enumerate() {
                let tot = t.h[3] as u64 * t.v[3] as u64;
                let hz = if tot > 0 { ((t.clock_khz as u64 * 1000 + tot / 2) / tot) as u32 } else { 60 };
                c.modes[k] = (t.h[0] as u32, t.v[0] as u32, hz);
            }
            c.nmodes = na;
        }
        if let Some(e) = primary_edid_bytes() {
            let l = e.len().min(1024);
            c.edid[..l].copy_from_slice(&e[..l]);
            c.edid_len = l;
        }
        return Some(c);
    }
    let e = i - 1;
    if e >= crate::gpu_kms::ext_count() { return None; }
    let inf = crate::gpu_kms::outputs().and_then(|o| (o.cached)(e))?;
    let hidden = crate::gpu_kms::ext_crtc_mask(e) == 0 && crate::nvidia_probe::cmdline_opt("i915.extout_show") != Some(1);
    c.conn_type = inf.conn_type;
    c.type_id = inf.type_id;
    c.connected = inf.connected && !hidden;
    if c.connected {
        for (k, t) in inf.modes[..inf.nmodes.min(32)].iter().enumerate() {
            let tot = t.h[3] as u64 * t.v[3] as u64;
            let hz = if tot > 0 { ((t.clock_khz as u64 * 1000 + tot / 2) / tot) as u32 } else { 60 };
            c.modes[k] = (t.h[0] as u32, t.v[0] as u32, hz);
            c.nmodes = k + 1;
        }
        let e = inf.edid_vec();
        c.edid[..e.len()].copy_from_slice(&e);
        c.edid_len = e.len();
    }
    Some(c)
}

/// Common sizes offered below the native mode (largest first), see
/// `std_handle_get_connector`.
const STANDARD_MODES: [(u32, u32); 16] = [
    (3840, 2160), (2560, 1600), (2560, 1440), (1920, 1200), (1920, 1080),
    (1680, 1050), (1600, 1200), (1600, 900), (1440, 900), (1366, 768),
    (1280, 1024), (1280, 800), (1280, 720), (1024, 768), (800, 600), (640, 480),
];

const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_TYPE_DRIVER: u32 = 1 << 6;

/// A `w`x`h` mode at exactly 60 Hz.
///
/// virtio-gpu scanout only uses hdisplay/vdisplay, but consumers derive the
/// refresh from the raw timings (smithay: clock*1e6/(htotal*vtotal) mHz), so
/// blanking must be non-zero and consistent. Approximate CVT blanking, with
/// htotal rounded up to a multiple of 50 so `clock` (kHz) = htotal*vtotal*60
/// /1000 divides exactly and the derived rate is 60.000 Hz, not 59.99x.
/// A backend's own timing as a `drm_mode_modeinfo`.
fn timing_modeinfo(t: &crate::gpu_kms::KmsTiming, preferred: bool) -> drm_mode_modeinfo {
    let mut mode = mode_60hz(t.h[0] as u32, t.v[0] as u32, preferred);
    mode.clock = t.clock_khz;
    mode.hsync_start = t.h[1]; mode.hsync_end = t.h[2]; mode.htotal = t.h[3];
    mode.vsync_start = t.v[1]; mode.vsync_end = t.v[2]; mode.vtotal = t.v[3];
    mode.flags = t.flags;
    let tot = t.h[3] as u64 * t.v[3] as u64;
    mode.vrefresh = if tot > 0 { ((t.clock_khz as u64 * 1000 + tot / 2) / tot) as u32 } else { 60 };
    mode
}

fn mode_60hz(w: u32, h: u32, preferred: bool) -> drm_mode_modeinfo {
    let htotal = (w + 160 + 49) / 50 * 50;
    let vtotal = h + 40;
    let mut mode = drm_mode_modeinfo::default();
    mode.hdisplay = w as u16;
    mode.vdisplay = h as u16;
    mode.hsync_start = (w + 48) as u16;
    mode.hsync_end = (w + 80) as u16;
    mode.htotal = htotal as u16;
    mode.vsync_start = (h + 3) as u16;
    mode.vsync_end = (h + 9) as u16;
    mode.vtotal = vtotal as u16;
    mode.clock = htotal * vtotal * 60 / 1000;
    mode.vrefresh = 60;
    mode.type_ = DRM_MODE_TYPE_DRIVER | if preferred { DRM_MODE_TYPE_PREFERRED } else { 0 };
    // Same naming as Linux drm_mode_set_name: "<w>x<h>".
    let mut buf = [0u8; 32];
    let mut len = 0usize;
    for (k, v) in [w, h].iter().enumerate() {
        if k == 1 { buf[len] = b'x'; len += 1; }
        let mut digits = [0u8; 10];
        let mut d = 0usize;
        let mut x = *v;
        loop { digits[d] = b'0' + (x % 10) as u8; d += 1; x /= 10; if x == 0 { break; } }
        while d > 0 { d -= 1; buf[len] = digits[d]; len += 1; }
    }
    mode.name = buf;
    mode
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_get_connector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_get_encoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: drm_mode_modeinfo,
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_create_dumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_map_dumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_fb_cmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

/// drm_wait_vblank: request {type, sequence, signal} / reply {type, sequence,
/// tval_sec, tval_usec} share the 24 bytes (`signal`'s 8 + padding = tval_sec).
#[repr(C)]
#[derive(Clone, Copy)]
struct drm_wait_vblank { typ: u32, seq: u32, tv_sec: i64, tv_usec: i64 }
#[repr(C)]
#[derive(Clone, Copy)]
struct drm_crtc_get_sequence { crtc_id: u32, active: u32, sequence: u64, sequence_ns: i64 }
#[repr(C)]
#[derive(Clone, Copy)]
struct drm_crtc_queue_sequence { crtc_id: u32, flags: u32, sequence: u64, user_data: u64 }

static WAIT_VBLANKS: AtomicU64 = AtomicU64::new(0);
/// Software vblank period of a backend with no hardware counter.
pub(crate) const SYNTH_VBLANK_NS: u64 = 16_666_667;

/// (counter, monotonic ns of its vblank): the backend's hardware counter,
/// else the 60 Hz software one.
/// An extra CRTC (1 = B, 2 = C) can answer WAIT_VBLANK: its pipe has a `frame` hook.
pub(crate) fn vbl_extra_ok(ci: usize) -> bool {
    // A registered but OFF pipe has no vblank (Linux: EINVAL).
    crate::gpu_kms::pipe_x(ci).map_or(false, |p| p.frame.is_some() && (p.mode)().is_some())
}

pub(crate) fn vblank_now() -> (u32, u64) {
    if let Some(fr) = crate::gpu_kms::flip().and_then(|f| f.frame) { return fr(); }
    let n = unsafe { arch_monotonic_ns() } / SYNTH_VBLANK_NS;
    (n as u32, n * SYNTH_VBLANK_NS)
}

#[repr(C)]
#[derive(Default)]
struct drm_mode_crtc_page_flip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
    user_data: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_get_cap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_set_client_cap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_gem_close {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_mode_destroy_dumb {
    handle: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_auth {
    magic: u32,
}

// 104 bytes: repr(C) inserts 4 bytes of pad before `modifier` (u64 alignment).
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_mode_fb_cmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_mode_fb_dirty_cmd {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}

// DRM event blobs delivered by read() on the card fd.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct drm_event_vblank {
    ev_type: u32,
    length: u32,
    user_data: u64,
    tv_sec: u32,
    tv_usec: u32,
    sequence: u32,
    crtc_id: u32,
}

#[repr(C)]
#[derive(Default)]
struct drm_version {
    version_major: i32,
    version_minor: i32,
    version_patchlevel: i32,
    name_len: usize,
    name: u64,
    date_len: usize,
    date: u64,
    desc_len: usize,
    desc: u64,
}

/// Copy a `T` in from the user address `uaddr`; false on fault.
fn user_struct_in<T>(dst: &mut T, uaddr: usize) -> bool {
    unsafe { sched::uaccess::copy_raw(dst as *mut T as *mut u8, uaddr as *const u8, ::core::mem::size_of::<T>()) == 0 }
}

/// Copy a `T` out to the user address `uaddr`; false on fault.
fn user_struct_out<T>(uaddr: usize, src: &T) -> bool {
    unsafe { sched::uaccess::copy_raw(uaddr as *mut u8, src as *const T as *const u8, ::core::mem::size_of::<T>()) == 0 }
}

// Nested user pointers — addresses read OUT of an ioctl struct (handle arrays,
// GETPARAM `value`, set_param arrays) — are not the bounced `arg` and must be
// range-checked: `copy_raw` alone lets a client name a kernel address. These
// fail with EFAULT on a non-user range or an unresolvable fault.
fn uread_user<T>(uaddr: usize) -> Result<T, DriverError> {
    let mut v: T = unsafe { ::core::mem::zeroed() };
    let n = ::core::mem::size_of::<T>();
    if unsafe { sched::uaccess::copy_from_user(&mut v as *mut T as *mut u8, uaddr, n) } != 0 {
        return Err(DriverError::Errno(14));
    }
    Ok(v)
}

fn uwrite_user<T>(uaddr: usize, v: &T) -> Result<(), DriverError> {
    let n = ::core::mem::size_of::<T>();
    if unsafe { sched::uaccess::copy_to_user(uaddr, v as *const T as *const u8, n) } != 0 {
        return Err(DriverError::Errno(14));
    }
    Ok(())
}

/// Run `f` on a kernel copy of the caller's `T` at `arg`, then copy it back
/// (PAN-safe; a fault on either copy is EINVAL like the other DRM paths).
fn with_user_struct<T, R>(arg: usize, f: impl FnOnce(&mut T) -> Result<R, DriverError>) -> Result<R, DriverError> {
    let mut v: T = unsafe { ::core::mem::zeroed() };
    if !user_struct_in(&mut v, arg) { return Err(DriverError::InvalidParameter); }
    let r = f(&mut v);
    if !user_struct_out(arg, &v) { return Err(DriverError::InvalidParameter); }
    r
}

/// Copy `n` bytes in from user address `src` into kernel `dst` (a fault leaves
/// the rest of `dst` as it was — callers pass zeroed buffers).
fn ucp_in(dst: *mut u8, src: u64, n: usize) {
    if n == 0 { return; }
    // Range-checked: `src` is a pointer nested in the ioctl struct, so it is
    // user-controlled and must never name kernel memory.
    unsafe { sched::uaccess::copy_from_user(dst, src as usize, n); }
}

/// Copy `n` kernel bytes out to user address `dst` (a fault drops the tail).
fn ucp_out(dst: u64, src: *const u8, n: usize) {
    if n == 0 { return; }
    // Range-checked, as ucp_in.
    unsafe { sched::uaccess::copy_to_user(dst as usize, src, n); }
}

/// Read a `T` from the user address `arg`.
fn uread<T>(arg: usize) -> Result<T, DriverError> {
    let mut v: T = unsafe { ::core::mem::zeroed() };
    if !user_struct_in(&mut v, arg) { return Err(DriverError::InvalidParameter); }
    Ok(v)
}

/// Write a `T` to the user address `arg`.
fn uwrite<T>(arg: usize, v: &T) -> Result<(), DriverError> {
    if user_struct_out(arg, v) { Ok(()) } else { Err(DriverError::InvalidParameter) }
}

/// Fill a `drm_version` with an identity, libdrm's two-pass way: lengths are
/// always reported (`strlen`, no NUL — libdrm terminates the copy itself and
/// hands the reported length back in its second pass), and a buffer is only
/// written when it is there and big enough.
fn fill_drm_version(v: &mut drm_version, ver: (i32, i32, i32), name: &str, date: &str, desc: &str) {
    v.version_major = ver.0;
    v.version_minor = ver.1;
    v.version_patchlevel = ver.2;
    // upstream drm_copy_field: report strlen, copy min(user_len, strlen).
    fn field(ptr_: u64, len: &mut usize, s: &str) {
        let n = ::core::cmp::min(*len, s.len());
        if ptr_ != 0 && n != 0 {
            unsafe { sched::uaccess::copy_to_user(ptr_ as usize, s.as_ptr(), n); }
        }
        *len = s.len();
    }
    field(v.name as u64, &mut v.name_len, name);
    field(v.date as u64, &mut v.date_len, date);
    field(v.desc as u64, &mut v.desc_len, desc);
}

/// DRM_IOCTL_VERSION for the render node while a GPU backend is registered
/// (`servers/drm` answers the render node's VERSION itself). True if it was
/// answered; false leaves the caller's own identity logic in charge.
pub fn backend_version(arg: usize) -> bool {
    match crate::gpu_uapi::backend() {
        Some(b) if arg != 0 => {
            let mut v: drm_version = unsafe { ::core::mem::zeroed() };
            if !user_struct_in(&mut v, arg) { return true; }
            fill_drm_version(&mut v, b.version, b.name, b.date, b.desc);
            user_struct_out(arg, &v);
            true
        }
        _ => false,
    }
}

// ── virtgpu_drm.h structs, field-for-field ───────────────────────────────────
// Mesa's venus backend (`vn_renderer_virtgpu.c`) issues these via raw ioctl()
// with its own vendored copy of the header, so any field that is out of order
// or missing here is read as a different field's bytes and never diagnosed.

#[repr(C)]
struct drm_virtgpu_resource_create {
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    bo_handle: u32,
    res_handle: u32,
    // These two were missing entirely, which is why the ioctl number encoded a
    // 48-byte struct where Linux says 56.
    size: u32,
    stride: u32,
}

#[repr(C)]
struct drm_virtgpu_execbuffer {
    // Upstream order is flags-then-size-then-command. The previous definition
    // led with `command`, so a caller filling the real struct had its `flags`
    // and `size` words read as the low and high halves of the command pointer.
    flags: u32,
    size: u32,
    command: u64,
    bo_handles: u64,
    num_bo_handles: u32,
    fence_fd: i32,
    ring_idx: u32,
    syncobj_stride: u32,
    num_in_syncobjs: u32,
    num_out_syncobjs: u32,
    in_syncobjs: u64,
    out_syncobjs: u64,
}

#[repr(C)]
struct drm_virtgpu_get_caps {
    cap_set_id: u32,
    cap_set_ver: u32,
    addr: u64,
    size: u32,
    pad: u32,
}

#[repr(C)]
struct drm_virtgpu_getparam {
    param: u64,
    value: u64,
}

#[repr(C)]
struct drm_virtgpu_3d_wait {
    handle: u32,
    flags: u32,
}

/// `struct drm_virtgpu_resource_info` — four u32s, 16 bytes.
///
/// `bo_handle` is in; `res_handle`, `size` and `blob_mem` are out. Verbatim from
/// Mesa's vendored copy of the kernel uAPI
/// (`mesa/include/drm-uapi/virtgpu_drm.h`), which is the header the Venus ICD is
/// compiled against, and byte-identical to libdrm's and the kernel's own.
///
/// NOTE the ioctl number: DRM_IOWR over a 16-byte struct is 0xC010_6445. A
/// 0xC01C_6445 (0x1C = 28-byte) encoding is sometimes quoted for this ioctl and
/// is wrong — no revision of this struct has ever been 28 bytes. (0x1C is
/// DRM_IOCTL_MODE_ADDFB's payload size, a few lines above.)
#[repr(C)]
struct drm_virtgpu_resource_info {
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    blob_mem: u32,
}

/// The ioctl number embeds the struct's size, so a field added to the struct
/// without updating the constant (or vice versa) is a silent ABI break that
/// only shows up as "Mesa's ioctl matched no dispatch arm". Tie the two
/// together at compile time instead — see the DRM_IOWR formula above.
const _: () = assert!(
    DRM_IOCTL_VIRTGPU_RESOURCE_INFO
        == (3u32 << 30)
            | ((::core::mem::size_of::<drm_virtgpu_resource_info>() as u32) << 16)
            | (0x64u32 << 8)
            | (DRM_COMMAND_BASE + 0x05)
);
/// `DRM_COMMAND_BASE` from drm.h: driver-private ioctl nrs start at 0x40.
const DRM_COMMAND_BASE: u32 = 0x40;

#[repr(C)]
struct drm_virtgpu_resource_create_blob {
    blob_mem: u32,
    blob_flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u64,
    pad: u32,
    cmd_size: u32,
    cmd: u64,
    blob_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct drm_virtgpu_context_set_param {
    param: u64,
    value: u64,
}

#[repr(C)]
struct drm_virtgpu_context_init {
    num_params: u32,
    pad: u32,
    ctx_set_params: u64,
}

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use alloc::vec;
use alloc::collections::VecDeque;
use ::core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;

/// A dumb buffer's physical base and buddy allocation order, so DESTROY_DUMB /
/// GEM_CLOSE can return the exact pages to the allocator (freeing the wrong
/// order corrupts the buddy allocator).
#[derive(Clone, Copy)]
struct DumbBuf {
    phys: usize,
    order: usize,
    /// True when no contiguous block was free and the backing is a list of
    /// frames kept in `DUMB_SG` under `obj` (`phys` is 0 then, so every
    /// contiguous consumer -- mmap token, ADDFB, PRIME export -- refuses it).
    /// Only virgl RESOURCE_CREATE sets it.
    sg: bool,
    /// Fence of the most recent EXECBUFFER that named this BO in `bo_handles`
    /// (0 = never named). See "THE FENCE MODEL" on `BlobObj`.
    ///
    /// A dumb buffer is a 2D scanout target and no 3D client has any reason to
    /// name one in a submission — but `bo_handles` is a plain handle array and
    /// nothing stops it, so the field exists rather than leaving one BO kind
    /// silently unfenceable. That would make VIRTGPU_WAIT answer "nothing
    /// outstanding" for a buffer a submission had genuinely touched, which is
    /// exactly the class of wrong answer the per-BO fence exists to remove.
    last_fence: u64,
    /// Lifetime identity, from the same `NEXT_BO_OBJ` space blob objects use.
    /// It is what an exported dmabuf fd remembers, because a *gem handle* must
    /// not be what keeps a buffer alive: handles are retired by DESTROY_DUMB /
    /// GEM_CLOSE while the fd is still open, and (for blobs) they are per-open.
    /// See `BO LIFETIME` below.
    obj: u32,
    /// Live references. One for the gem handle itself while `handle_live`, plus
    /// one for **each exporting `TmpVmo` slot** (per slot, not per fd — dup,
    /// fork and SCM_RIGHTS copies of one dmabuf fd already share one slot).
    refs: u32,
    /// False once DESTROY_DUMB / GEM_CLOSE has retired the gem handle. The
    /// record then survives only to keep exporting fds valid, and every handle
    /// resolution path treats it as absent, so the handle number is as dead as
    /// it was before this refcount existed.
    handle_live: bool,
    /// Host virtio-gpu resource id for a BO created by
    /// `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE` (a virgl 3D resource), or 0 for a
    /// plain dumb buffer whose host resource is derived elsewhere.
    ///
    /// virgl BOs live in this registry rather than one of their own precisely
    /// so that every existing consumer resolves them unchanged — PRIME export,
    /// MAP_DUMB, ADDFB2 and the refcounted BO lifetime all key off a gem handle
    /// here. What they could not derive is the *host* resource id, which
    /// TRANSFER_TO/FROM_HOST_3D need, so it is carried alongside.
    res_id: u32,
    /// The `open_id` whose gem handle this is, or 0 for a buffer minted with
    /// no open identity (the legacy `Driver::handle` path). Upstream keeps a
    /// handle table per `drm_file` and `drm_gem_release` retires every entry
    /// when the file goes; here the handle space is global, so the owner is
    /// carried on the record and `drm_release_open` sweeps by it. Without
    /// this a compositor that died holding its swapchain — `kill -9`, a
    /// panic, greetd's SIGKILL alarm — leaked every scanout buffer it had:
    /// three 8 MiB dumb buffers per 1920x1080 cosmic-comp death, forever.
    owner: u32,
    /// 0 for the record CREATE_DUMB / VIRTGPU_RESOURCE_CREATE made (the
    /// *primary*, which owns the pages, `refs` and the host resource). Nonzero
    /// for an **import alias**: the gem handle PRIME_FD_TO_HANDLE minted for
    /// another open (`prime_import_dumb`), holding the primary's handle key.
    /// An alias carries one reference on the primary and nothing else; see
    /// `prime_import_dumb` for why the importer may not share the exporter's
    /// handle number.
    alias_of: u32,
}

static DUMB_BUFFERS: Mutex<BTreeMap<u32, DumbBuf>> = Mutex::new(BTreeMap::new());

/// Scatter backing (phys, buddy order) of the `sg` buffers, keyed by `DumbBuf::obj`.
static DUMB_SG: Mutex<BTreeMap<u32, alloc::vec::Vec<(usize, usize)>>> = Mutex::new(BTreeMap::new());

/// RESOURCE_CREATEs whose backing came out scattered (forced or not).
static SCATTER_CREATES: AtomicU64 = AtomicU64::new(0);
/// Force knob: 0 = off, 1 = on, 2 = not yet read from the command line.
static FORCE_SCATTER: ::core::sync::atomic::AtomicU8 = ::core::sync::atomic::AtomicU8::new(2);

fn force_scatter() -> bool {
    match FORCE_SCATTER.load(Ordering::Relaxed) {
        2 => {
            let on = crate::nvidia_probe::cmdline_opt("virtgpu.force_scatter") == Some(1);
            FORCE_SCATTER.store(on as u8, Ordering::Relaxed);
            on
        }
        v => v == 1,
    }
}

/// CPU-mapping token of a scattered buffer: the physical base of its first
/// frame. The frame belongs to this buffer alone while it lives, so the token
/// is unique, and it can never equal a contiguous buffer's base (that block is
/// a different allocation). `None` for an object with no scatter backing.
fn sg_token_of_obj(obj: u32) -> Option<usize> {
    DUMB_SG.lock().get(&obj).and_then(|f| f.first().map(|&(p, _)| p))
}

/// A dumb buffer's real mmap token and byte size: its buddy base, or for a
/// scattered buffer its first frame (see `sg_mmap_runs`) and the frames' sum.
/// `drm_offset` turns the token into the opaque offset userspace sees.
fn dumb_token(b: &DumbBuf) -> Option<(u64, u64)> {
    if b.sg {
        let sg = DUMB_SG.lock();
        let f = sg.get(&b.obj)?;
        let t = f.first()?.0 as u64;
        Some((t, f.iter().map(|&(_, o)| 4096u64 << o).sum()))
    } else if b.phys != 0 {
        Some((b.phys as u64, 4096u64 << b.order))
    } else {
        None
    }
}

fn dumb_fake_offset(b: &DumbBuf) -> Option<u64> {
    let (t, size) = dumb_token(b)?;
    crate::drm_offset::offset_for(t, size)
}

/// Physically contiguous runs `(phys, bytes)` of the scattered buffer whose
/// mmap token is `token`, adjacent frames merged. `sys_mmap` maps these one
/// device VMA per run instead of one range from the token. `None` when `token`
/// names no scattered buffer (the ordinary contiguous path then applies).
///
/// LOCKING: takes DUMB_SG only; called with no other lock held.
pub fn sg_mmap_runs(token: usize) -> Option<alloc::vec::Vec<(usize, usize)>> {
    if token == 0 { return None; }
    let sg = DUMB_SG.lock();
    let frames = sg.values().find(|f| f.first().map(|&(p, _)| p) == Some(token))?;
    let mut runs: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();
    for &(p, o) in frames.iter() {
        let len = (1usize << o) * 4096;
        match runs.last_mut() {
            Some(r) if r.0 + r.1 == p => r.1 += len,
            _ => runs.push((p, len)),
        }
    }
    Some(runs)
}

/// Every 4 KiB frame of a scattered buffer, in buffer order, for a PRIME
/// export (the dma-buf VMO takes a page list, so scattered pages export as
/// they are). `None` for an object with no scatter backing.
pub fn sg_pages_of_obj(obj: u32) -> Option<alloc::vec::Vec<usize>> {
    let sg = DUMB_SG.lock();
    let frames = sg.get(&obj)?;
    let mut v = alloc::vec::Vec::new();
    for &(p, o) in frames.iter() {
        for i in 0..(1usize << o) { v.push(p + i * 4096); }
    }
    Some(v)
}

/// Return a dumb buffer's pages to the buddy allocator, contiguous or scattered.
fn dumb_free_backing(b: &DumbBuf) {
    v3d_dumb_va_release(b.obj);
    if !b.sg {
        pages_free(b.phys, b.order);
        return;
    }
    if let Some(frames) = DUMB_SG.lock().remove(&b.obj) {
        for (p, o) in frames { pages_free(p, o); }
    }
}

// ── BO MAPPING LIFETIME (L1.14) ─────────────────────────────────────────────
//
// A device mmap of a BO used to be a `map_device` VMA over the BO's frames that
// owned nothing: GEM_CLOSE (or the open's handle sweep) freed the frames while
// user space still had them mapped, and the next allocation handed them to
// someone else -- a use-after-free from user space. Linux holds the GEM object
// from the VMA (vm_ops open/close) until the last unmap.
//
// Here the reference is taken on the PAGES, through the same pageref machinery
// a tmpfs MAP_SHARED uses: `mmap_pin_frames` pins every 4 KiB frame of the
// mapped range (+1 each) under the lock of the map the BO lives in, and
// `sys_mmap` installs them with `map_shared_frames`, whose VMA owns those pins.
// munmap (also partial), mremap, fork (each child VMA takes its own +1) and
// exit already release such a VMA page by page with `unref_or_free`. The BO's
// own teardown releases its pages through `pages_free`, which frees the
// block whole when nothing else holds a page of it, and otherwise keeps it
// until the last mapping is gone.
//
// Ordering: a pin finds the BO under its map lock; teardown removes the record
// under that same lock before it frees. A pin therefore either lands before
// the removal (and teardown sees the page tracked) or finds nothing.

/// Buffer pages per user (`drm_quota`). Leaf lock.
static BO_LEDGER: Mutex<crate::drm_quota::Ledger> = Mutex::new(crate::drm_quota::Ledger::new());

/// The calling user, and the pages they may have: three quarters of the
/// memory. `None` with CAP_SYS_RESOURCE (and for the kernel itself): no limit, not counted.
fn bo_limit() -> Option<(u32, usize)> {
    const CAP_SYS_RESOURCE: u32 = 24;
    if sched::caps::host_capable(CAP_SYS_RESOURCE) { return None; }
    Some((sched::ruid_of(sched::current_pid()), mm::buddy::total_pages() / 4 * 3))
}

/// Charge the pages `[phys, phys + pages * 4096)` of a new buffer to the
/// calling user. False above the limit, and nothing is charged.
/// The charge ends when `pages_free` has given the pages back.
pub fn pages_charge(phys: usize, pages: usize) -> bool {
    let Some((uid, limit)) = bo_limit() else { return true };
    if BO_LEDGER.lock().charge(uid, phys >> 12, pages, limit) { return true; }
    // Buffers that are gone may still be charged because their last unmapping was just now.
    lingering_reap();
    BO_LEDGER.lock().charge(uid, phys >> 12, pages, limit)
}

/// The same for an object that has no pages here: it counts as one.
fn bo_charge_obj(obj: u32) -> Result<(), DriverError> {
    let Some((uid, limit)) = bo_limit() else { return Ok(()) };
    if BO_LEDGER.lock().charge_obj(uid, obj, limit) { Ok(()) } else { Err(DriverError::Errno(12)) }
}
fn bo_uncharge_obj(obj: u32) { BO_LEDGER.lock().uncharge_obj(obj); }

/// A zeroed block of `2^order` pages for a buffer, below the physical address `below`
/// (`usize::MAX` = anywhere), charged to the calling user.
/// `Err(true)`: the user is at the limit; `Err(false)`: no such block is free.
fn block_alloc(order: usize, below: usize) -> Result<usize, bool> {
    let get = || if below == usize::MAX { mm::buddy::alloc(order) } else { mm::buddy::alloc_below(order, below) };
    let phys = match get() {
        Some(p) => p,
        None => { lingering_reap(); get().ok_or(false)? }
    };
    if !pages_charge(phys, 1 << order) { mm::buddy::free(phys, order); return Err(true); }
    pages_zero(phys, 4096usize << order);
    Ok(phys)
}

/// `block_alloc` for the GPU backends. Give the block back with `pages_free`.
pub fn pages_alloc(order: usize) -> Option<usize> { block_alloc(order, usize::MAX).ok() }

/// Clear `[phys, phys + len)`, which may be large: where interrupts are masked
/// and no spin lock is held, they get a window every 2 MiB.
pub fn pages_zero(phys: usize, len: usize) {
    const STEP: usize = 2 << 20;
    let base = mm::phys_to_virt(phys) as *mut u8;
    let mut off = 0;
    while off < len {
        let n = (len - off).min(STEP);
        unsafe { ptr::write_bytes(base.add(off), 0, n); }
        off += n;
        if off < len { irq_breath(); }
    }
}

/// A window for interrupts in a long loop, where they are masked and no spin
/// lock is held. No task switch: the caller holds pages nobody else knows about.
fn irq_breath() {
    if sched::irqs_masked() && sched::current_pid() != 0
        && !sched::irqctx::in_interrupt() && sched::irqctx::atomic_depth() == 0 && sched::spinheld::held() == 0 {
        sched::preempt_disable();
        sched::irq_window();
        sched::preempt_enable_no_resched();
    }
}

/// A buffer is done with the `2^order` pages at `phys`. Pages of a charged
/// block that is still mapped stay with the kernel, and charged, until the last
/// mapping is gone, as in Linux, where a mapping holds the whole object. A
/// block without a charge goes back page by page (`free_block_pinned`).
/// True when some page was still held.
pub fn pages_free(phys: usize, order: usize) -> bool {
    let len = mm::buddy::PAGE_SIZE << order;
    if !mm::pageref::any_tracked(phys, len) { block_give_back(phys, order); return false; }
    BO_FREES_DEFERRED.fetch_add(1, Ordering::Relaxed);
    let queued = BO_LEDGER.lock().is_charged(phys >> 12) && {
        let mut l = LINGERING.lock();
        // And one for the block a reaper may have in hand.
        let ok = l.try_reserve(2).is_ok();
        if ok { mm::pageref::watch_releases(true); l.push_back(Lingering { phys, order, clear: 0 }); }
        ok
    };
    if queued {
        // The last mapping may have gone before the push.
        lingering_kick();
    } else {
        BO_LEDGER.lock().uncharge(phys >> 12, 1 << order);
        mm::pageref::free_block_pinned(phys, order);
    }
    true
}

/// End the charge, then free: once free, the pages may be charged to somebody else.
fn block_give_back(phys: usize, order: usize) {
    BO_LEDGER.lock().uncharge(phys >> 12, 1 << order);
    // Through kva's gate: a module's mapping of these pages may still be going away.
    mm::kva::free_frames(phys, order, mm::kva::buddy_free);
}

/// A block whose buffer is gone and that some process still maps.
struct Lingering {
    phys: usize,
    order: usize,
    /// Bytes from the start that nobody maps. They stay so: only a mapping of
    /// a page can give rise to another one.
    clear: usize,
}
/// Every block is in here, except the one the holder of `REAPER` looks at. Leaf lock.
static LINGERING: Mutex<VecDeque<Lingering>> = Mutex::new(VecDeque::new());
/// One reaper at a time: whoever has it knows that no block is in other hands.
static REAPER: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// Look at up to `max` of the next `left` lingering blocks and free those
/// nobody maps any more. Returns how many are left to look at.
fn lingering_pass(max: usize, left: usize) -> usize {
    let _one = REAPER.lock();
    let mut left = left.min(LINGERING.lock().len());
    let mut n = 0;
    while n < max && left > 0 {
        let Some(mut b) = LINGERING.lock().pop_front() else { return 0 };
        n += 1;
        left -= 1;
        if block_is_mapped(&mut b) {
            // Has room: `pages_free` keeps a place for the one block that is out.
            LINGERING.lock().push_back(b);
        } else {
            block_give_back(b.phys, b.order);
            mm::pageref::watch_releases(false);
        }
        if n % 64 == 0 { irq_breath(); }
    }
    left
}

fn block_is_mapped(b: &mut Lingering) -> bool {
    const STEP: usize = 16 << 20;
    let len = mm::buddy::PAGE_SIZE << b.order;
    while b.clear < len {
        let n = (len - b.clear).min(STEP);
        if let Some(off) = mm::pageref::first_tracked(b.phys + b.clear, n) { b.clear += off; return true; }
        b.clear += n;
        if b.clear < len { irq_breath(); }
    }
    false
}

/// All of them now, for an allocation that failed. Not where the caller may not sleep.
fn lingering_reap() {
    if sched::irqctx::can_sleep() { lingering_pass(usize::MAX, usize::MAX); }
}

/// Look at the lingering blocks soon. Any context: `mm::pageref` calls it after
/// an unmapping gave pages back while there are such blocks.
pub fn lingering_kick() {
    KICKED.store(true, Ordering::Release);
    sched::workqueue::queue_work(&LINGERING_WORK);
}
/// Start again with all of them.
static KICKED: AtomicBool = AtomicBool::new(false);
static LINGERING_WORK: sched::workqueue::Work = sched::workqueue::Work::new(lingering_work, 0);

/// Some at a time, then the other work of the system queue has its turn.
extern "C" fn lingering_work(_: usize) {
    const BATCH: usize = 256;
    /// Only this function uses it, and it never runs twice at once.
    static LEFT: AtomicUsize = AtomicUsize::new(0);
    let left = if KICKED.swap(false, Ordering::AcqRel) { usize::MAX } else { LEFT.load(Ordering::Relaxed) };
    let left = lingering_pass(BATCH, left);
    LEFT.store(left, Ordering::Relaxed);
    if left != 0 { sched::workqueue::queue_work(&LINGERING_WORK); }
}

/// BO teardowns that found a page still mapped (diagnostic).
static BO_FREES_DEFERRED: AtomicU64 = AtomicU64::new(0);

/// Pin the guest-RAM frames a device mmap of `[token, token + len)` covers,
/// for `sys_mmap`. `Some(frames)`: one 4 KiB frame per page, each pinned +1;
/// the caller hands them to `map_shared_frames` (which owns the pins) or
/// releases them with `pageref::unref_or_free(p, 0)`. `None`: the token names
/// no guest-RAM BO (firmware framebuffer, host-visible window, a GPU backend's
/// aperture) and the plain device mapping applies. `Some(empty)`: the token
/// names a guest-RAM BO but the range runs past its end -- refuse the mmap.
///
/// LOCKING: takes DUMB_SG, DUMB_BUFFERS, BLOB_OBJS one at a time (leaf locks),
/// never nested; called with no other lock held.
/// A GPU backend's own pin for its mmap tokens (same contract as
/// `mmap_pin_frames`), registered by a backend whose buffers are guest RAM it
/// frees with `mm::pageref::free_block_pinned` (NVIDIA sysmem, L11.9).
pub static BACKEND_MMAP_PIN: spin::Mutex<Option<fn(usize, usize, u32) -> Option<alloc::vec::Vec<usize>>>> =
    spin::Mutex::new(None);

///
/// `open_id` is the mapping open (the VFS cookie the mmap ioctl saw; 0 =
/// kernel-internal, unscoped). The buffer must still be one that open may map
/// when the frames are pinned: the ioctl's ownership check ran earlier, and
/// the buffer it vouched for may have been freed (GEM_CLOSE on another thread)
/// and its frames handed to another client's buffer since (openbugs #94).
/// Dumb buffers are checked under the same lock as the pin; scattered and
/// blob buffers are pinned first and verified after (pinned frames cannot be
/// reused), and released again if the open does not own them.
pub fn mmap_pin_frames(token: usize, len: usize, open_id: u32) -> Option<alloc::vec::Vec<usize>> {
    if token == 0 || len == 0 || token & 0xFFF != 0 { return None; }
    let ext = *BACKEND_MMAP_PIN.lock();
    if let Some(f) = ext {
        if let Some(v) = f(token, len, open_id) { return Some(v); }
    }
    let unpin = |frames: alloc::vec::Vec<usize>| -> alloc::vec::Vec<usize> {
        for &p in frames.iter() { mm::pageref::unref_or_free(p, 0); }
        alloc::vec::Vec::new()
    };
    let dumb_ok = |b: &DumbBuf| b.handle_live && open_may_reach(open_id, b.owner);
    let pages = (len + 4095) / 4096;
    let pin = |frames: alloc::vec::Vec<usize>| -> alloc::vec::Vec<usize> {
        mm::pageref::inc_many(&frames);
        frames
    };
    // Scattered: the token is the first frame, the mapping starts there.
    {
        let sg = DUMB_SG.lock();
        if let Some((&obj, runs)) = sg.iter().find(|(_, f)| f.first().map(|&(p, _)| p) == Some(token)) {
            let mut v = alloc::vec::Vec::with_capacity(pages);
            'outer: for &(p, o) in runs.iter() {
                for i in 0..(1usize << o) {
                    if v.len() == pages { break 'outer; }
                    v.push(p + i * 4096);
                }
            }
            if v.len() < pages { return Some(alloc::vec::Vec::new()); }
            let v = pin(v);
            drop(sg);
            let owned = DUMB_BUFFERS.lock().values().any(|b| b.sg && b.obj == obj && dumb_ok(b));
            return Some(if owned { v } else { unpin(v) });
        }
    }
    // 0 = not this BO, 1 = range inside it, 2 = starts inside, runs past.
    let contained = |base: usize, order: usize| -> u8 {
        let end = base + (4096usize << order);
        if base == 0 || token < base || token >= end { 0 }
        else if token + pages * 4096 <= end { 1 } else { 2 }
    };
    let range = || (0..pages).map(|i| token + i * 4096).collect::<alloc::vec::Vec<usize>>();
    {
        let m = DUMB_BUFFERS.lock();
        let mut hit = false;
        if let Some(c) = m.values().filter(|b| !b.sg).filter(|b| {
            let c = contained(b.phys, b.order);
            hit |= c != 0;
            c != 0 && dumb_ok(b)
        }).map(|b| contained(b.phys, b.order)).next() {
            return Some(if c == 1 { pin(range()) } else { alloc::vec::Vec::new() });
        }
        // A dumb buffer, but not one this open may map (another client's,
        // or a retired handle kept only for an exported fd).
        if hit { return Some(alloc::vec::Vec::new()); }
    }
    {
        let m = BLOB_OBJS.lock();
        if let Some((obj, c)) = m.iter().map(|(&k, o)| (k, contained(o.phys, o.order))).find(|&(_, c)| c != 0) {
            if c != 1 { return Some(alloc::vec::Vec::new()); }
            let v = pin(range());
            drop(m);
            let owned = BLOB_BUFFERS.lock().values()
                .any(|h| h.obj == obj && open_may_reach(open_id, h.owner));
            return Some(if owned { v } else { unpin(v) });
        }
    }
    None
}

// ── BO LIFETIME ──────────────────────────────────────────────────────────────
//
// THE BUG THIS EXISTS TO CLOSE. `release_blob`/`free_dumb` used to call
// `mm::buddy::free(phys, order)` the moment the gem handle went away, and
// `vmo_free_slot` (servers/vfs) returns early for a borrowed VMO on the stated
// grounds that the DRM layer frees the block exactly once. Nothing anywhere
// made the DRM object outlive an exported dmabuf fd, so from ONE unprivileged
// process, with no cross-open work at all:
//
//     h  = RESOURCE_CREATE_BLOB(blob_mem = GUEST, size = N)
//     fd = PRIME_HANDLE_TO_FD(h)          // borrowed VMO aliases those frames
//     GEM_CLOSE(h)                        // buddy::free(phys, order)
//     read(fd, buf, N)                    // walks the FREED frames via the HHDM
//
// The read succeeded and returned whatever the buddy allocator had since handed
// those frames to — page tables, slab pages, another process's anonymous memory
// — and `mmap(fd, MAP_SHARED)` was the same hazard with writes. Pre-existing on
// the dumb path since PRIME export existed; widened to blobs by the export.
//
// THE RULE. A BO object is destroyed when its reference count reaches zero.
// References are held by:
//   1. each gem handle naming it (a `BlobHandle` in `BLOB_BUFFERS`, or a live
//      `DUMB_BUFFERS` entry), and
//   2. each **exporting `TmpVmo` slot** in the VFS.
// Granularity 2 is per slot and not per fd on purpose: `TMP_VMOS` is keyed by
// the data-owning slot, so dup/fork/SCM_RIGHTS copies of one dmabuf fd share
// one slot and that slot is destroyed exactly once, by `vmo_free_slot`. One ref
// per slot is therefore both sufficient and impossible to double-drop.
//
// THE OPPOSITE FAILURE — double release — is the class this project hit in
// `9be954f` (the `import_fd` EMFILE double-release): two `resource_unref`s for
// one resource and a double `mm::buddy::free` of an order-N block, which is
// allocator corruption rather than a leak. Two structural guards:
//   * every decrement is a test-and-remove under ONE acquisition of the object
//     map, so two racing droppers cannot both observe zero;
//   * the teardown body lives INSIDE `blob_unref`'s / `dumb_unref_by_obj`'s
//     zero arm, on the record those functions removed. There is no
//     `release_blob(record)` entry point any more, so there is nothing a caller
//     that "knows" the count could call.
// An unref of an object that is already gone logs `[DRM] bo refcount underflow`
// and returns without freeing anything.
//
// LOCK ORDER. `BLOB_BUFFERS` (handles) and `BLOB_OBJS` (objects) are separate
// leaf locks and are taken ONE AT A TIME, never nested, exactly as
// `BLOB_BUFFERS`/`DUMB_BUFFERS` already were. Resolving a handle therefore
// reads the handle map, drops it, then reads the object map; if the object
// vanished in between the answer is None, which is the correct "this handle
// names nothing" and is indistinguishable from the handle having been closed a
// microsecond earlier. `VIRTIO_GPU` is taken with NO BO map held, ever.

/// Lifetime identity for a BO of either kind. Never reused within a boot, so a
/// stale id resolves to nothing rather than to a different buffer.
static NEXT_BO_OBJ: AtomicU32 = AtomicU32::new(1);

/// A fresh BO lifetime id from the same space dumb and blob objects use, for a
/// GPU backend's buffers (`gpu_uapi`): PRIME_FD_TO_HANDLE resolves an fd back
/// to its object by this id, so the spaces must not overlap.
pub fn alloc_bo_obj() -> u32 {
    NEXT_BO_OBJ.fetch_add(1, Ordering::Relaxed)
}

/// A virtgpu blob buffer object created through DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB.
/// `phys`/`order` are the guest pages handed to the host as the blob's backing
/// (zero for host-side blob memory, which the guest never owns pages for);
/// `res_handle` is the resource id the host knows it by.
///
/// THE FENCE MODEL. Upstream attaches a submission's fence to every GEM object
/// the submission named in `drm_virtgpu_execbuffer.bo_handles`, and
/// `virtio_gpu_wait_ioctl` then waits on the fence of the ONE object its
/// `handle` names. That is why WAIT takes a BO handle at all. This driver
/// previously had no per-BO fence state, so `bo_handles` was discarded and WAIT
/// ignored its handle and consulted a single process-global `LAST_EXEC_FENCE` —
/// meaning a WAIT on open A's buffer was answered from open B's submission.
///
/// `last_fence` is that missing state. Note what it does and does not change
/// TODAY: submission is a synchronous busy-spin, so every fence this driver
/// hands out is already retired by the time EXECBUFFER returns, and both the
/// old and new code therefore answer every WAIT with success. The value is that
/// the *contract* is now the upstream one — an unknown handle is refused, a
/// handle is answered about itself, and no open can observe another's fence —
/// so when submission becomes asynchronous (the unwired ISR) the semantics are
/// already right rather than needing to be re-derived under a live client.
#[derive(Clone, Copy)]
struct BlobObj {
    phys: usize,
    order: usize,
    res_handle: u32,
    size: u64,
    /// Fence of the most recent EXECBUFFER that named this BO in `bo_handles`;
    /// 0 = never named in any submission, i.e. nothing is outstanding for it.
    /// On the OBJECT rather than the handle: upstream attaches the fence to the
    /// `virtio_gpu_object`, and two handles naming one buffer must not disagree
    /// about whether work against it has retired.
    last_fence: u64,
    /// `blob_mem` the blob was created with (VIRTIO_GPU_BLOB_MEM_*). Non-zero
    /// for every *virtgpu* entry: RESOURCE_CREATE_BLOB rejects blob_mem == 0.
    /// RESOURCE_INFO reports it, and Mesa's Venus backend refuses an imported BO
    /// whose blob_mem is not the one it allocates with.
    ///
    /// **0 for a v3d BO**, which is not a blob at all and has no virtio-gpu
    /// blob_mem to report. The two kinds can never be seen by one client — the
    /// backends are mutually exclusive for the life of the boot — so no virtgpu
    /// consumer of this field is reachable with a v3d object in hand; `v3d_va`
    /// is the field that says which kind this is.
    blob_mem: u32,
    /// Host-visible window bookkeeping, both zero until RESOURCE_MAP_BLOB has
    /// succeeded for this blob (and zero forever for a guest-backed one). Per
    /// RESOURCE and not per open: the placement is a property of the host
    /// resource, so a second handle on the same object sees the same token.
    ///   * `win_off`  — byte offset of the reservation inside the shared-memory
    ///                  window, the value handed to RESOURCE_MAP_BLOB and the key
    ///                  `hostvis_free` releases.
    ///   * `map_phys` — the guest-physical address that offset resolves to
    ///                  (`window.phys + win_off`), which IS the mmap token
    ///                  VIRTGPU_MAP reports. Non-zero is the "is mapped" flag:
    ///                  the window base is a PCI BAR address and can never be 0.
    win_off: u64,
    map_phys: u64,
    /// `map_info` the host answered RESOURCE_MAP_BLOB with (VIRTIO_GPU_MAP_CACHE_*).
    /// Load-bearing, not diagnostic: `blob_map_cache_type` reports it to
    /// `sys_mmap`, which maps the blob non-cached when the host asked for
    /// UNCACHED or WC. See the cacheability note on `virtgpu_handle_map`.
    map_info: u32,
    /// Live references: one per `BlobHandle` naming this object, plus one per
    /// exporting `TmpVmo` slot. See `BO LIFETIME`.
    refs: u32,
    /// GPU virtual address, for a BO created by `DRM_IOCTL_V3D_CREATE_BO`;
    /// **0 for every virtgpu blob**, which is also what makes this field the
    /// marker for "this object belongs to the v3d backend".
    ///
    /// Reusing `BLOB_OBJS` for v3d BOs rather than standing up a third registry
    /// is deliberate: GEM_CLOSE, the refcounted `BO LIFETIME` rules, per-open
    /// reachability, `bo_fence`/`bo_attach_fence`, PRIME export and the
    /// `bo_census` leak audit are all generic and all key off this map, and a
    /// parallel registry would have to re-derive every one of them (and could
    /// drift from them). What is NOT generic is the host round-trip in
    /// `blob_unref` — a v3d BO has no virtio-gpu resource behind it — so that
    /// teardown is gated on `res_handle != 0`, which is a true statement about
    /// any object with no host resource and not a v3d special case.
    ///
    /// A u64 rather than the u32 the UAPI carries, so the allocator's window
    /// arithmetic (`V3D_VA_TOP` is 0x1_0000_0000) does not have to be done in a
    /// type that cannot hold its own upper bound. Every value stored here fits
    /// in a u32 by construction.
    v3d_va: u64,
}

/// One gem handle naming a `BlobObj`. **The handle IS one reference.**
#[derive(Clone, Copy)]
struct BlobHandle {
    /// Key into `BLOB_OBJS`.
    obj: u32,
    /// The `open_id` that may use this handle — the per-open GEM handle table,
    /// flattened into an owner tag on a shared map rather than a map per open.
    ///
    /// Upstream gives each `drm_file` its own handle→object table, so handle 5
    /// on two opens is two different objects and one open simply cannot name
    /// the other's. Here the handle space stays global (handles are unique
    /// process-wide, allocated from `NEXT_BLOB_HANDLE`) and the isolation is
    /// enforced by comparing this field instead. That yields the property that
    /// matters — no open can map, describe, wait on, EXPORT over PRIME, or
    /// close a BO belonging to another — without renumbering the
    /// handles.
    ///
    /// 0 means "created without an open identity" (the legacy `Driver::handle`
    /// path, which passes open_id 0). Such a BO is reachable from
    /// anywhere, and an open_id-0 caller may reach anything — there is no
    /// identity to check in either direction. See `blob_lookup`.
    owner: u32,
    /// The 3D context THIS handle's open attached the resource to (0 = none).
    /// Per HANDLE rather than per object because attachment is per-open: the
    /// handle that goes away detaches its own context binding and only its own.
    /// A blob may well outlive the CONTEXT_INIT that was current when it was
    /// made, which is why the binding is remembered here at all.
    ctx: u32,
}

/// Objects. Keyed by `NEXT_BO_OBJ` id; nothing outside this module names one.
static BLOB_OBJS: Mutex<BTreeMap<u32, BlobObj>> = Mutex::new(BTreeMap::new());
/// Handles. Unchanged key space (`NEXT_BLOB_HANDLE`), new value.
static BLOB_BUFFERS: Mutex<BTreeMap<u32, BlobHandle>> = Mutex::new(BTreeMap::new());
/// Ctrl-T (diagnostic): is gem `handle` (blob, dumb or 3D) still live? `None` if busy.
pub fn gem_handle_live(handle: u32) -> Option<bool> {
    if BLOB_BUFFERS.try_lock()?.contains_key(&handle) { return Some(true); }
    let d = DUMB_BUFFERS.try_lock()?;
    Some(d.get(&handle).map_or(false, |b| b.handle_live))
}

/// Live 3D contexts, buffer objects (blob, dumb, 3D) and GEM handles of every open, for /proc/kobjcount. Task context.
pub fn obj_counts() -> (usize, usize, usize) {
    let ctxs = VIRTGPU_CTXS.lock().iter().filter(|c| c.open_id != 0).count();
    let blobs = BLOB_OBJS.lock().len();
    let handles = BLOB_BUFFERS.lock().len();
    let (dumb, live) = { let d = DUMB_BUFFERS.lock(); (d.len(), d.values().filter(|b| b.handle_live).count()) };
    (ctxs, blobs + dumb, handles + live)
}

/// Ctrl-T census (diagnostic, `[DRMH]`): live GEM handles (blob + dumb/3D) per
/// owning open, and the object count. An importer whose handle count only grows
/// is holding imports of buffers whose exporters are gone. IRQ context, so
/// try-lock only; `None` if a table is busy. Fills `out` with (open_id,
/// handles) and returns (entries used, objects).
pub fn blob_census(out: &mut [(u32, u32); 16]) -> Option<(usize, usize)> {
    let objs = BLOB_OBJS.try_lock()?.len();
    let h = BLOB_BUFFERS.try_lock()?;
    let d = DUMB_BUFFERS.try_lock()?;
    let mut n = 0usize;
    let owners = h.values().map(|b| b.owner)
        .chain(d.values().filter(|b| b.handle_live).map(|b| b.owner));
    for owner in owners {
        match out[..n].iter_mut().find(|e| e.0 == owner) {
            Some(e) => e.1 += 1,
            None => if n < out.len() { out[n] = (owner, 1); n += 1; },
        }
    }
    Some((n, objs + d.len()))
}

/// GEM handles for blob BOs. Kept well above the dumb-buffer handle space so a
/// handle is unambiguously one or the other.
static NEXT_BLOB_HANDLE: AtomicU32 = AtomicU32::new(0x4000);

/// A handle joined to its object — what `blob_lookup` answers with, so every
/// consumer keeps reading one flat record and the split stays invisible to
/// them. A snapshot: holding one implies nothing about the BO still existing,
/// exactly as the old by-value `BlobBuf` copy did.
///
/// Carries only what a *consumer* of a handle needs. `owner` is deliberately
/// absent — `blob_lookup` has already applied `open_may_reach` and re-exposing
/// the tag would invite a second, divergent copy of that test. So is `ctx`: the
/// only thing that acts on a context binding is the teardown of the handle that
/// made it, and that reads `BlobHandle` directly.
#[derive(Clone, Copy)]
struct BlobView {
    obj: u32,
    phys: usize,
    res_handle: u32,
    size: u64,
    last_fence: u64,
    blob_mem: u32,
    map_phys: u64,
    /// See `BlobObj::v3d_va`. Non-zero means this is a v3d BO, which is what
    /// GET_BO_OFFSET answers with and what MMAP_BO refuses to confuse with a
    /// virtgpu blob's host-visible token.
    v3d_va: u64,
}

impl BlobView {
    fn join(obj: u32, o: BlobObj) -> Self {
        Self {
            obj,
            phys: o.phys,
            res_handle: o.res_handle,
            size: o.size,
            last_fence: o.last_fence,
            blob_mem: o.blob_mem,
            map_phys: o.map_phys,
            v3d_va: o.v3d_va,
        }
    }
}

// ── Host-visible blob window allocator ───────────────────────────────────────
//
// A VIRTIO_GPU_BLOB_MEM_HOST3D resource lives in HOST memory. The guest reaches
// it by asking the host, via RESOURCE_MAP_BLOB, to place it at a guest-chosen
// byte offset inside the device's shared-memory region (the
// VIRTIO_PCI_CAP_SHARED_MEMORY_CFG window, shmid = SHM_ID_HOST_VISIBLE), and
// then mapping the resulting guest-physical range. Choosing those offsets is
// entirely the guest's job — the host only refuses overlaps — so this is a real
// allocator, not a counter.
//
// POLICY: first-fit over the live spans, ascending, with 64 KiB granularity.
//   * First-fit over an ordered map (rather than a bump pointer) is what makes
//     the space actually recyclable: a Vulkan app that creates and destroys ~20
//     blobs must reuse the same low offsets, not walk the window.
//   * 64 KiB granularity keeps every reservation aligned for any host page size
//     we might meet (4 KiB on the x86-64 Linux box, 16 KiB on Apple silicon,
//     64 KiB on a large-page arm64 host) — QEMU adds the mapped resource as a
//     RAM-device subregion at this offset, and an unaligned subregion cannot be
//     handed to a hardware memory slot. It also bounds fragmentation.
// BOUNDS: total handed out is capped by the window the device advertised
//   (`window.len`, 4 GiB as configured today) and each request by
//   MAX_BLOB_BYTES (64 MiB); the number of live spans is capped by
//   MAX_HOSTVIS_SPANS so a runaway client cannot grow the map without limit.
//   (L1.14: a span is held by its blob AND by every user VMA mapping it; see
//   hostvis_core.rs.) Every span is released by `hostvis_free`, from exactly three places, which
//   between them cover every way one can stop being needed: `free_blob` (the
//   normal GEM_CLOSE / open-release teardown), and the two rollback paths in
//   `hostvis_map_blob` — a RESOURCE_MAP_BLOB the host refused, and a blob whose
//   record disappeared before the result could be stored.
//
// LOCK ORDER: HOSTVIS_SPANS is a leaf, like VIRTGPU_CTXS. It is never held
// across `VIRTIO_GPU.lock()`, across `BLOB_BUFFERS.lock()`, or across any
// access to user memory (the 82d0cc3 freeze class).
const HOSTVIS_GRAIN: u64 = 64 * 1024;
const MAX_HOSTVIS_SPANS: usize = 256;

/// Live reservations (offset → span), offsets/lengths multiples of
/// `HOSTVIS_GRAIN`. A span outlives its blob while a user VMA still maps it
/// (see drivers/src/hostvis_core.rs for the lifetime rules, L1.14).
static HOSTVIS_SPANS: Mutex<crate::hostvis_core::SpanTable> =
    Mutex::new(crate::hostvis_core::SpanTable::new(HOSTVIS_GRAIN, MAX_HOSTVIS_SPANS));

/// Held for the first MAP of a host blob. Taken before every other lock of this file.
static FIRST_MAP: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// The window's guest-physical base and length, published by the first
/// `hostvis_map_blob` (before any span exists, so before any mapping of one).
/// The VMA hooks translate a mapped physical address to a window offset with it.
static HOSTVIS_WIN_PHYS: AtomicU64 = AtomicU64::new(0);
static HOSTVIS_WIN_LEN: AtomicU64 = AtomicU64::new(0);

/// Reserve `bytes` of window space in a `window_len`-byte window. Returns the
/// byte offset, or None if the window is full (or the span table is).
fn hostvis_alloc(bytes: u64, window_len: u64) -> Option<u64> {
    HOSTVIS_SPANS.lock().alloc(bytes, window_len)
}

/// Roll back a reservation nobody can have mapped yet (its token was never
/// handed out).
fn hostvis_free(off: u64) {
    HOSTVIS_SPANS.lock().remove(off);
}

/// Window offset of guest-physical `phys`, if it lies in the window.
fn hostvis_rel(phys: usize) -> Option<u64> {
    let base = HOSTVIS_WIN_PHYS.load(Ordering::Acquire);
    let len = HOSTVIS_WIN_LEN.load(Ordering::Acquire);
    let p = phys as u64;
    if base == 0 || p < base || p - base >= len { return None; }
    Some(p - base)
}

/// sys_mmap, before installing a device mapping of `[token, token+len)`:
/// None if the token is not in the host-visible window (nothing to hold);
/// Some(true) if it lies wholly inside one live span, whose map count now
/// holds it for the VMA about to be created (the caller releases it through
/// `hostvis_vma_release` if the mapping is not installed); Some(false) if it
/// names no live span or runs past the span's end — the mmap must fail.
pub fn mmap_pin_window(token: usize, len: usize) -> Option<bool> {
    let rel = hostvis_rel(token)?;
    Some(HOSTVIS_SPANS.lock().pin_map(rel, len as u64))
}

/// mm device-VMA hook: a fork aliased a device mapping.
pub fn hostvis_vma_retain(phys: usize, _len: usize) {
    if let Some(rel) = hostvis_rel(phys) { HOSTVIS_SPANS.lock().retain_map(rel); }
}

/// mm device-VMA hook: a device mapping went away (munmap after its TLB
/// flush, or address-space teardown). Only drops the count: the host
/// round-trip for a span this frees is done by `hostvis_reap` from a driver
/// path, never under the address space's busy flag.
pub fn hostvis_vma_release(phys: usize, _len: usize) {
    if let Some(rel) = hostvis_rel(phys) { HOSTVIS_SPANS.lock().release_map(rel); }
}

/// Tear down the host side of every span whose owner died while mapped and
/// whose last mapping is now gone, then return the span. Called with no lock
/// held, before any window allocation and from the blob teardown path.
fn hostvis_reap() {
    let ready = HOSTVIS_SPANS.lock().take_ready();
    if ready.is_empty() { return; }
    {
        let mut guard = crate::vgpu::lock_sync();
        if let Some(gpu) = guard.as_mut() {
            for &(_, res) in ready.iter() {
                gpu.resource_unmap_blob(res);
                gpu.resource_unref(res);
            }
        }
    }
    let mut spans = HOSTVIS_SPANS.lock();
    for (off, _) in ready { spans.remove(off); }
}
// ── Per-open 3D contexts ─────────────────────────────────────────────────────
//
// Linux keys the virtgpu 3D context off the open file (`struct drm_file`), so
// two processes each holding card0 open get independent contexts. This table is
// that keying: `open_id` is the VFS's opaque per-open cookie, delivered in ioctl
// slot 4. It replaces a single global context id, which two Vulkan clients
// would stomp on each other.
//
// LOCK ORDER: VIRTGPU_CTXS is a leaf. Never hold it across `VIRTIO_GPU.lock()`
// and never across a user-memory access — a demand fault taken under a spinlock
// is the 82d0cc3 all-vCPU freeze class.
// One per open of the render node, i.e. per GL/Vulkan client. 16 -> 256 (lane
// procpool, 2026-09-27): every cosmic-term is a wgpu client, so 16 capped a
// desktop at about ten terminals, the rest refused a context with no message.
const MAX_GPU_CTXS: usize = 256;

#[derive(Clone, Copy)]
struct GpuCtx {
    /// VFS open cookie; 0 marks a free slot.
    open_id: u32,
    /// Host context id from `ctx_create`.
    ctx_id: u32,
    /// VIRTGPU_CONTEXT_PARAM_CAPSET_ID the context was created with.
    capset: u32,
    /// VIRTGPU_CONTEXT_PARAM_NUM_RINGS the context was created with (0 when the
    /// param was not given or the context is implicit). Upstream keeps this per
    /// `drm_file` to bounds-check `drm_virtgpu_execbuffer.ring_idx`: with no
    /// rings there is no fence context, so any RING_IDX submit is EINVAL.
    num_rings: u32,
    /// Fence id of the most recent EXECBUFFER on this open, 0 if it has never
    /// submitted. Replaces the process-global `LAST_EXEC_FENCE`.
    ///
    /// Deliberately NOT a fallback for VIRTGPU_WAIT. WAIT names a BO, and a BO
    /// that was never named in a submission has nothing outstanding — answering
    /// it from the open's last submission instead would re-create, one scope
    /// down, exactly the wrong-fence coupling that removing the global fixed.
    /// It exists so the per-open fence is observable from userspace (via
    /// `VIRTGPU_PARAM_LEANDROS_LAST_FENCE`, which is how venustest asserts the
    /// de-globalization) and so a submission naming no BOs is still accounted
    /// for somewhere rather than dropped.
    last_fence: u64,
}

impl GpuCtx {
    const fn empty() -> Self {
        Self { open_id: 0, ctx_id: 0, capset: 0, num_rings: 1, last_fence: 0 }
    }
}

static VIRTGPU_CTXS: Mutex<[GpuCtx; MAX_GPU_CTXS]> =
    Mutex::new([GpuCtx::empty(); MAX_GPU_CTXS]);

/// The whole binding for `open_id`, or None if it has no context. open_id 0
/// (an untracked caller — the legacy `Driver::handle` path) never has one.
fn ctx_lookup_entry(open_id: u32) -> Option<GpuCtx> {
    if open_id == 0 { return None; }
    let t = VIRTGPU_CTXS.lock();
    t.iter().find(|c| c.open_id == open_id).copied()
}

/// Host 3D context id bound to `open_id`, or 0 if it has none.
fn ctx_lookup(open_id: u32) -> u32 {
    ctx_lookup_entry(open_id).map(|c| c.ctx_id).unwrap_or(0)
}

/// `ctx_bind` failure. The value distinguishes the two cases:
///   * 0                — no slot left in VIRTGPU_CTXS (or `open_id` was 0,
///                        which can never own a context). Fatal for the ioctl.
///   * any other value  — a concurrent CONTEXT_INIT on the SAME open won the
///                        race; the value is the ctx_id it bound. The caller
///                        must destroy the context it just created and report
///                        success, because the open does now have a context.
const CTX_BIND_NO_SLOT: u32 = 0;

/// Return this open's context id, creating the **default** (virgl) context on
/// first use if it has none.
///
/// Upstream Linux never requires an explicit `CONTEXT_INIT`: `vfpriv` starts
/// with `context_created = false` and `virtio_gpu_create_context()` runs lazily
/// from the first ioctl that needs one, with capset 0 so the host picks its
/// default — virgl. Mesa's virgl winsys leans on that; it only issues
/// CONTEXT_INIT when it wants a *specific* capset. We required CONTEXT_INIT
/// unconditionally, which was invisible while Venus was the only consumer
/// (Venus always asks for capset 4 explicitly) and fails every classic virgl
/// client at its first EXECBUFFER.
///
/// Returns 0 only when no context could be established, which callers must
/// still treat as a refusal.
fn ctx_ensure(open_id: u32) -> u32 {
    if let Some(c) = ctx_lookup_entry(open_id) { return c.ctx_id; }
    if open_id == 0 { return 0; }

    // capset 0 = "host default". Deliberately not VIRTIO_GPU_CAPSET_VIRGL: the
    // host may prefer virgl2, and letting it choose is what upstream does.
    let ctx = {
        let mut guard = crate::vgpu::lock_sync();
        match guard.as_mut() {
            Some(gpu) => match gpu.ctx_create(0, "leandros-virgl") {
                Ok(c) => c,
                Err(_) => return 0,
            },
            None => return 0,
        }
    };
    match ctx_bind(open_id, ctx, 0, 0) {
        Ok(()) => ctx,
        // Lost a race: another thread on this open bound first. Its context is
        // as good as ours, so adopt it and drop the one we just made.
        Err(winner) if winner != CTX_BIND_NO_SLOT => {
            let mut guard = crate::vgpu::lock_sync();
            if let Some(gpu) = guard.as_mut() { gpu.ctx_destroy(ctx); }
            winner
        }
        Err(_) => {
            let mut guard = crate::vgpu::lock_sync();
            if let Some(gpu) = guard.as_mut() { gpu.ctx_destroy(ctx); }
            0
        }
    }
}

fn ctx_bind(open_id: u32, ctx_id: u32, capset: u32, num_rings: u32) -> Result<(), u32> {
    if open_id == 0 { return Err(CTX_BIND_NO_SLOT); }
    let mut t = VIRTGPU_CTXS.lock();
    if let Some(c) = t.iter().find(|c| c.open_id == open_id) {
        // Non-zero by construction: only a successful ctx_create gets bound.
        return Err(c.ctx_id);
    }
    match t.iter_mut().find(|c| c.open_id == 0) {
        Some(slot) => {
            *slot = GpuCtx {
                open_id,
                ctx_id,
                capset,
                num_rings,
                last_fence: 0,
            };
            Ok(())
        }
        None => {
            drop(t);
            static REPORTED: ::core::sync::atomic::AtomicBool = ::core::sync::atomic::AtomicBool::new(false);
            if !REPORTED.swap(true, ::core::sync::atomic::Ordering::Relaxed) {
                crate::pci::serial_debug("[DRM] VIRTGPU_CTXS FULL: 3D context refused -- MAX_GPU_CTXS, not the host\n");
            }
            Err(CTX_BIND_NO_SLOT)
        }
    }
}

/// The last fd on a card0 open closed: tear down that open's 3D context.
/// Called from the DRM server's VFS_CLOSE arm.
pub fn drm_release_open(open_id: u32) {
    if open_id == 0 { return; }
    // Master dies with the open that held it. Without this, a compositor that
    // exits — or crashes — while holding master leaves the node permanently
    // EBUSY for the next one, and nothing short of a reboot can present again.
    drm_master_clear(open_id);
    master_forget(open_id);
    // The open's GPU page-table context (zombified until its last job is reaped).
    if let Some(v) = crate::v3d_class::registered() { (v.close_open)(open_id); }
    // A GPU backend's per-open state (its RM client, channels, buffers).
    // First, before the syncobj sweep: tearing a channel down retires its
    // fences, and nothing below can depend on the backend's objects.
    if let Some(b) = crate::gpu_uapi::backend() {
        (b.release_open)(open_id);
    }
    // Its page-flip events: see `PENDING_FLIPS`.
    drm_events_release_open(open_id);
    // Take the slot and DROP the guard before touching the device — see the
    // lock-order note above.
    let ctx = {
        let mut t = VIRTGPU_CTXS.lock();
        match t.iter_mut().find(|c| c.open_id == open_id) {
            Some(c) => { let id = c.ctx_id; *c = GpuCtx::empty(); id }
            None => 0,
        }
    };

    // Framebuffers this open created and never removed (`drm_fb_release`).
    // FIRST, before the handle sweeps: each one may be the live scanout and
    // holds a BO reference, so the scanout is moved off it and its reference
    // dropped while the BO's own handle reference still keeps it alive; the
    // sweeps below then free the BO for real. See "Framebuffer lifetime".
    fb_release_open(open_id);

    // Its property blobs.
    {
        let mut own = BLOB_OWNERS.lock();
        let ids: Vec<u32> = own.map.iter().filter(|(_, o)| o.0 == open_id).map(|(&id, _)| id).collect();
        for id in ids { prop_blob_drop(&mut own, id); }
    }

    // Blobs this open created and never closed. A Vulkan client that exits (or
    // crashes) without GEM_CLOSE would otherwise hold its host resources — and,
    // for host-side blobs, its slice of the shared-memory window — until reboot.
    //
    // Keyed on `owner`, the open that created the BO. This used to be keyed on
    // the host context id instead, because that was the only per-open thing a
    // blob recorded — which meant a blob created BEFORE this open's
    // CONTEXT_INIT (ctx == 0) matched nothing and was leaked for the rest of the
    // boot, and an open that never called CONTEXT_INIT at all had its blobs
    // skipped wholesale. Owner-keying reaches both, and is the exact set
    // upstream frees when a `drm_file` is released.
    //
    // Note what this reclaims now that a BO is refcounted: the open's HANDLES,
    // and with them the references those handles held. An object one of them
    // named survives if — and only if — something else still holds a reference,
    // which today means an exported dmabuf fd. That is the point: a client that
    // sends a dmabuf over Wayland and then exits must not pull the buffer out
    // from under the compositor, and before this it did.
    //
    // Collect under the lock, free after dropping it: `free_blob` locks
    // BLOB_BUFFERS itself and then talks to the device.
    let orphans: Vec<u32> = {
        let map = BLOB_BUFFERS.lock();
        map.iter().filter(|(_, h)| h.owner == open_id).map(|(h, _)| *h).collect()
    };
    for h in orphans {
        DrmDeviceInterface::free_blob(h);
    }

    // Sync objects this open created and never destroyed. Same reason as the
    // blob sweep above and the same shape: upstream destroys a `drm_file`'s
    // whole syncobj idr in `drm_syncobj_release`, and without this a client
    // that exits mid-frame leaks one entry per fence it ever created — which,
    // for a v3d client, is one per submit.
    syncobj_release_open(open_id);

    // Dumb (and virgl 3D) gem handles this open created and never retired —
    // the swapchain of a compositor that died without DESTROY_DUMB. Same rule
    // and same shape as the blob sweep: the HANDLE's reference goes, and the
    // pages follow only when nothing else (an exported dmabuf fd, which may
    // be held by another process) still references the object.
    //
    // Collected under the map lock, retired after it: `free_dumb` takes the
    // map itself and then, for a buffer that owned a host resource, the device.
    let orphans: Vec<u32> = {
        let map = DUMB_BUFFERS.lock();
        map.iter()
            .filter(|(_, b)| b.owner == open_id && b.handle_live)
            .map(|(h, _)| *h)
            .collect()
    };
    for h in orphans {
        DrmDeviceInterface::free_dumb(h, open_id);
    }

    // Nothing further to do for an open that never created a context — but its
    // blobs, above, still had to be reclaimed.
    if ctx == 0 { return; }

    // Let the context's in-flight fenced work retire BEFORE destroying it: the
    // host answers a context-ring fence only through its context, so a fence
    // still outstanding at CTX_DESTROY becomes an orphan that
    // signals only if the host answers it later (see `ctx_orphan_fences`). A client killed mid-frame has a submit or two in
    // flight that the GPU finishes within a frame; wait for that, bounded,
    // with the device lock released between looks.
    let t0 = crate::snd::monotonic_us();
    loop {
        let left = match crate::vgpu::lock_sync() {
            Some(mut g) => g.ctx_fences_outstanding_now(ctx),
            None => 0,
        };
        let limit = CTX_DRAIN_US_OVERRIDE.load(::core::sync::atomic::Ordering::Relaxed);
        let limit = if limit == u64::MAX { CTX_DRAIN_US } else { limit };
        if left == 0 || crate::snd::monotonic_us().wrapping_sub(t0) >= limit { break; }
        sched::yield_now("gpu-ctx-drain");
    }

    let mut guard = crate::vgpu::lock_sync();
    if let Some(gpu) = guard.as_mut() {
        // Whatever did not retire in time stays pending (orphaned) until the
        // host answers it; ctx_destroy marks the orphans.
        gpu.ctx_destroy(ctx);
    }
}

/// Bound on waiting for a closing open's in-flight GPU work before its context
/// is destroyed. Normal work retires within a frame; this only caps a client
/// that left the GPU waiting on something that will never happen.
const CTX_DRAIN_US: u64 = 200_000;
/// Test knob (root ioctl 0x100A): replaces `CTX_DRAIN_US`; u64::MAX = default.
/// 0 forces the abandon path, so the parked-chain reclaim can be exercised.
pub static CTX_DRAIN_US_OVERRIDE: ::core::sync::atomic::AtomicU64 =
    ::core::sync::atomic::AtomicU64::new(u64::MAX);

/// Record `fence` as the most recent submission on `open_id`. Silently does
/// nothing for an open with no context, which cannot have submitted anything.
fn ctx_record_fence(open_id: u32, fence: u64) {
    if open_id == 0 { return; }
    let mut t = VIRTGPU_CTXS.lock();
    if let Some(c) = t.iter_mut().find(|c| c.open_id == open_id) {
        c.last_fence = fence;
    }
}

/// The fence of the most recent EXECBUFFER on `open_id`, 0 if none. This is
/// what an out-fence (`FENCE_FD_OUT`) describes: the syscall layer reads it
/// right after the ioctl returns, on the same task, and arms the caller's
/// eventfd on it (`out_fence_register`). A sibling thread submitting in
/// between can only make it a *later* fence — the fd then signals late, never
/// early.
pub fn open_last_fence(open_id: u32) -> u64 {
    ctx_lookup_entry(open_id).map(|c| c.last_fence).unwrap_or(0)
}

/// Text for /proc/pollfds: virtio-gpu fence floor, out-fence queue, waiter
/// counts and per-open DRM state. try_lock only; never blocks.
pub fn pollfds_text(s: &mut alloc::string::String) {
    use ::core::fmt::Write;
    let floor = crate::vgpu::gpu_fence_floor().load(Ordering::Acquire);
    let mut last = 0u64;
    let ctxs: Option<[(u32, u32, u64); MAX_GPU_CTXS]> = VIRTGPU_CTXS.try_lock().map(|t| {
        let mut a = [(0u32, 0u32, 0u64); MAX_GPU_CTXS];
        for (i, c) in t.iter().enumerate() { a[i] = (c.open_id, c.ctx_id, c.last_fence); }
        a
    });
    if let Some(a) = &ctxs { for e in a { if e.2 > last { last = e.2; } } }
    let _ = writeln!(s, "gpu floor={} last_submitted={} out_fences={} fence_waiters={} fence_event_pending={} syncobj_waiters={} out_fence_rearms={}",
        floor, last, OUT_FENCES_N.load(Ordering::Relaxed), FENCE_WAITERS.load(Ordering::Relaxed),
        crate::vgpu::fence_event_pending().load(Ordering::Relaxed) as u64, SYNCOBJ_WAITERS.load(Ordering::Relaxed),
        OUT_FENCE_REARMS.load(Ordering::Relaxed));
    match OUT_FENCES.try_lock() {
        Some(q) => for &(f, tok) in q.iter() {
            let _ = writeln!(s, "  out fence={} eventfd={:#x} retired={}", f, tok.to_bits(), crate::vgpu::fence_done(f) as u8);
        },
        None => { let _ = writeln!(s, "  out_fences busy"); }
    }
    match &ctxs {
        Some(a) => for &(oid, cid, lf) in a.iter() {
            if oid == 0 { continue; }
            let _ = writeln!(s, "drm open={} ctx={} last_fence={} retired={} evtag_bit={}", oid, cid, lf,
                crate::vgpu::fence_done(lf) as u8, drm_event_poll_tag(oid).trailing_zeros());
        },
        None => { let _ = writeln!(s, "drm ctxs busy"); }
    }
}

// ── Out-fences: FENCE_FD_OUT made real ───────────────────────────────────────
//
// Until submission went asynchronous the out-fence eventfd could be minted
// pre-signalled: `VirtioGpu::submit` busy-spun until the host answered, so the
// work a submission described had retired before the ioctl returned. That is
// no longer true — SUBMIT_3D returns at the kick — so the fd is now created at
// zero and signalled from here when the fence actually retires.
//
// WHO SIGNALS. The eventfd lives in the VFS, which this crate cannot reach, so
// the kernel installs `OUT_FENCE_SIGNAL` (a `fn(SlotId) -> bool` that adds one
// to that eventfd and wakes its pollers). It runs from the tick,
// so it must try-lock and may fail; a failure leaves the entry queued and the
// next tick retries. The entry also carries a reference on the eventfd slot,
// taken by the syscall layer before registering and dropped by the signaller,
// so an fd closed before its fence retires cannot have its slot reused by a
// stranger who then gets our signal.
//
// ORDER. Entries are compared with `virtio_gpu::fence_done_lockfree`, the
// lock-free "has fence N retired" test: N's own timeline floor (the legacy
// global one for unringed/2D fences, a per-(context, ring) one for ringed
// Venus fences) or the published retired-ahead set. A fence that retired out
// of order ahead of an older one on ITS timeline signals when that timeline's
// floor passes it, or at once if it is in the retired-ahead set; late by one
// older submission of the same timeline at most, never early.
static OUT_FENCES: Mutex<VecDeque<(u64, SlotId)>> = Mutex::new(VecDeque::new());
static OUT_FENCES_N: AtomicUsize = AtomicUsize::new(0);
static OUT_FENCE_SIGNAL: AtomicUsize = AtomicUsize::new(0);
/// Bound on armed-but-unretired out-fences; the ring can only hold this many
/// fenced chains anyway, so hitting it means the device stopped answering.
const MAX_OUT_FENCES: usize = 512;

/// Install the eventfd signaller. Kernel init, once.
pub fn set_out_fence_signaller(f: fn(SlotId) -> bool) {
    OUT_FENCE_SIGNAL.store(f as usize, Ordering::Release);
}

/// Arm eventfd `slot` to signal when `fence` retires. Returns false if the
/// fence had already retired (or the table is full) — the caller then signals
/// the eventfd itself, immediately. The retirement re-check happens under the
/// table lock so a retirement racing this registration is never lost: either
/// this sees it, or `out_fence_service` — which takes the same lock after
/// advancing the floor — does.
pub fn out_fence_register(fence: u64, slot: SlotId) -> bool {
    if fence == 0 { return false; }
    let mut q = OUT_FENCES.lock();
    if crate::vgpu::fence_done(fence) { return false; }
    if q.len() >= MAX_OUT_FENCES { return false; }
    q.push_back((fence, slot));
    OUT_FENCES_N.store(q.len(), Ordering::SeqCst);
    drop(q);
    // Lost-wake guard (lane blanksess2). `out_fence_service` skips the queue
    // without its lock when it reads OUT_FENCES_N == 0, so a retirement whose
    // service ran between our floor check above and the N store just made
    // saw an empty queue and consumed FENCE_EVENT_PENDING: the entry stayed
    // queued with its fence retired and nothing left to signal it (the
    // greeter's cosmic-comp sat in ppoll on this eventfd for 366 s, ~1 boot
    // in 25 on aarch64 TCG). Store-buffering pair with the service: we store
    // N then load the floor, it stores the floor then loads N, each side
    // behind a SeqCst fence, so at least one of us sees the other. If it is
    // us, re-arm the fence event so the next tick pays the entry.
    ::core::sync::atomic::fence(Ordering::SeqCst);
    if crate::vgpu::fence_done(fence) {
        OUT_FENCE_REARMS.fetch_add(1, Ordering::Relaxed);
        crate::vgpu::fence_event_pending().store(true, Ordering::Release);
    }
    true
}

/// Registrations that found their fence retired right after queueing it and
/// re-armed the fence event (diagnostics, /proc/pollfds).
pub static OUT_FENCE_REARMS: AtomicUsize = AtomicUsize::new(0);

/// Signal every armed out-fence whose fence has retired. Tick context: try_lock
/// only; false means "call again next tick".
fn out_fence_service() -> bool {
    // Pairs with the fence in `out_fence_register`: the floor this tick
    // published must be ordered before our read of N.
    ::core::sync::atomic::fence(Ordering::SeqCst);
    if OUT_FENCES_N.load(Ordering::SeqCst) == 0 { return true; }
    let p = OUT_FENCE_SIGNAL.load(Ordering::Acquire);
    if p == 0 { return true; }
    // SAFETY: only ever written by `set_out_fence_signaller` from a `fn(SlotId) -> bool`.
    let signal: fn(SlotId) -> bool = unsafe { ::core::mem::transmute::<usize, fn(SlotId) -> bool>(p) };
    let mut q = match OUT_FENCES.try_lock() { Some(g) => g, None => return false };
    let mut complete = true;
    // Entries are in submission order but fences are per-open, so a retired
    // one can sit behind an unretired one: scan the whole queue, keep what has
    // not retired. `retain` in place; the queue is short.
    let mut i = 0;
    while i < q.len() {
        let (fence, slot) = q[i];
        if crate::vgpu::fence_done(fence) {
            if signal(slot) {
                q.remove(i);
                continue;
            }
            // Contended in the VFS: leave it, try again next tick.
            complete = false;
        }
        i += 1;
    }
    OUT_FENCES_N.store(q.len(), Ordering::Relaxed);
    complete
}

/// Signal every out-fence fd whose fence the floor has already passed, now,
/// from task context. A CPU wait on a fence (FENCE_FD_IN) returns as soon as
/// the floor passes it, but the fence's own fd is only signalled by the next
/// `gpu_fence_event` tick, so without this the fd could still read "pending"
/// after the wait that proved it done (seen on Venus, where the host retires
/// instantly: FENCE_FD_IN_WAITS). Retries a few times if the VFS is contended.
pub fn out_fence_flush() {
    for _ in 0..8 {
        if out_fence_service() { return; }
        ::core::hint::spin_loop();
    }
}

// ── Fence waiters (VIRTGPU_WAIT without NOWAIT) ──────────────────────────────
//
// Parked with the poll-channel protocol on this tag; `gpu_fence_event` wakes
// them when any fence retires and they re-check their own. The tick backstop
// is `virtio_gpu::ctrlq_tick` re-arming `FENCE_EVENT_PENDING` when the try-wake
// loses the RUN_QUEUE race.
const FENCE_POLL_INDEX: u32 = 0xF00D;
static FENCE_WAITERS: AtomicUsize = AtomicUsize::new(0);
/// A task that is counted in one of the counts of sleepers. Only for waits that a signal ends: a killed one leaves by itself, or it
/// would be counted, and every completed fence would send a wake-up, for ever.
struct Sleeper(&'static AtomicUsize, #[allow(dead_code)] sched::ksync::MustFinish);
impl Sleeper {
    fn new(n: &'static AtomicUsize) -> Self {
        let stay = sched::ksync::must_finish();
        n.fetch_add(1, Ordering::Relaxed);
        Sleeper(n, stay)
    }
}
impl Drop for Sleeper { fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); } }
static FENCE_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// `virtio_gpu`'s fence-event hook: runs from `ctrlq_tick` after a reap retired
/// fences. False asks to be re-run next tick.
fn gpu_fence_event() -> bool {
    let mut ok = out_fence_service();
    // Syncobj / in-fence waiters on virtio fences (fence_is_done reads the floor).
    if SYNCOBJ_WAITERS.load(Ordering::Relaxed) != 0 { syncobj_try_wake(); }
    if !flip_fence_service() { ok = false; }
    if FENCE_WAITERS.load(Ordering::Relaxed) != 0 {
        let tag = sched::poll_tag(sched::poll_class::DRM, FENCE_POLL_INDEX);
        if !sched::try_wake_poll_tagged(tag) { ok = false; }
    }
    ok
}

// ── BO handle resolution, scoped to the calling open ─────────────────────────
//
// Every ioctl that consumes a BO handle — MAP, RESOURCE_INFO, WAIT, GEM_CLOSE,
// and EXECBUFFER's `bo_handles` — goes through these two helpers rather than
// indexing BLOB_BUFFERS / DUMB_BUFFERS directly, so the ownership rule is
// stated once and cannot drift between them.
//
// THE RULE: a caller may reach a BO if it owns the handle. open_id 0 is the
// kernel itself; no program's request arrives with it. Everything else is a
// miss, indistinguishable from a handle that was never allocated, as with
// upstream's per-`drm_file` tables.
//
// It covers every kind of handle: blobs, dumb and virgl buffers, sync objects,
// and framebuffer ids where Linux scopes those. A client gets a handle on
// another client's buffer by importing its dma-buf (`prime_import_blob`,
// `prime_import_dumb`).
fn open_may_reach(caller: u32, owner: u32) -> bool {
    caller == 0 || caller == owner
}

/// Owner of the kernel's own buffers (`kernel_buf_alloc`): no open has this id.
const KERNEL_OWNER: u32 = u32::MAX;

/// Resolve a blob BO handle for `open_id`, or None if it does not exist or
/// belongs to another open.
///
/// Two maps, taken ONE AT A TIME (see `BO LIFETIME`): the handle map answers
/// which object and whether this open may reach it, the object map answers what
/// the object is. A concurrent close between the two reads makes the object
/// lookup miss, which is reported as None — the same answer a handle closed one
/// instruction earlier gives.
fn blob_lookup(handle: u32, open_id: u32) -> Option<BlobView> {
    let h = *BLOB_BUFFERS.lock().get(&handle)?;
    if !open_may_reach(open_id, h.owner) { return None; }
    let o = *BLOB_OBJS.lock().get(&h.obj)?;
    Some(BlobView::join(h.obj, o))
}

/// Resolve a **live** dumb-buffer handle. A record whose `handle_live` is false
/// has had its gem handle retired by DESTROY_DUMB/GEM_CLOSE and survives only
/// to keep an exported dmabuf fd valid; it must resolve nowhere, so the handle
/// number is exactly as dead as it was before the refcount existed.
///
/// Only for the open that owns the handle (`open_may_reach`).
fn dumb_lookup(handle: u32, open_id: u32) -> Option<DumbBuf> {
    let map = DUMB_BUFFERS.lock();
    let b = map.get(&handle).filter(|b| b.handle_live && open_may_reach(open_id, b.owner)).copied()?;
    if b.alias_of == 0 { return Some(b); }
    // An import alias resolves to its primary's live state (host resource,
    // fence), under the alias's own identity. The primary may already have
    // had its own handle retired; the alias's reference keeps it in the map.
    let p = map.get(&b.alias_of).copied()?;
    Some(DumbBuf { handle_live: true, owner: b.owner, alias_of: b.alias_of, ..p })
}

/// The registry key that owns `handle`'s object state: the primary record's
/// handle for an import alias, `handle` itself otherwise. Taken with the map
/// already locked by the caller.
fn dumb_primary_key(map: &BTreeMap<u32, DumbBuf>, handle: u32) -> u32 {
    match map.get(&handle) {
        Some(b) if b.alias_of != 0 => b.alias_of,
        _ => handle,
    }
}

/// PRIME_FD_TO_HANDLE for a **dumb / virgl 3D** object: give the IMPORTING
/// open a gem handle of its own, or the one it already holds on the object.
///
/// WHY. Handle numbers are unique over all opens, and FD_TO_HANDLE used to
/// echo the exporter's handle number to the importer. Upstream gives every
/// `drm_file` its own handle, and a GEM_CLOSE only retires the caller's. Here
/// the importer's GEM_CLOSE (`free_dumb`) retired the EXPORTER's handle, and
/// so did an importer's `drm_release_open` sweep. Under virgl this is the
/// normal flow: Mesa's virgl winsys imports every client dmabuf with
/// PRIME_FD_TO_HANDLE + RESOURCE_INFO and closes the handle when the
/// wl_buffer goes. cosmic-comp closing a cosmic-panel buffer therefore killed
/// the panel's own handle, and every later import of that buffer, by the
/// compositor or the panel's nested applet server, hit a retired handle
/// (`RESOURCE_INFO: unknown bo_handle`). The import failed, and the panel
/// never appeared. The same happened when the exporter destroyed a buffer
/// whose dmabuf fd was still in flight: upstream the fd keeps the object
/// importable, and here the import resolved to a dead handle.
///
/// The alias is one reference on the primary, released by GEM_CLOSE like any
/// other handle and swept with the importer's open. `None` for no identity
/// (open 0) or no such object.
pub fn prime_import_dumb(obj: u32, open_id: u32) -> Option<u32> {
    if open_id == 0 || obj == 0 { return None; }
    let mut map = DUMB_BUFFERS.lock();
    // A handle this open already holds on the object: its own primary, or an
    // alias minted by an earlier import. Upstream dedups the same way.
    if let Some((h, _)) = map.iter().find(|(_, b)| {
        b.obj == obj && b.owner == open_id && b.handle_live
    }) {
        return Some(*h);
    }
    let pkey = map.iter().find(|(_, b)| b.obj == obj && b.alias_of == 0).map(|(h, _)| *h)?;
    let p = map.get_mut(&pkey)?;
    p.refs = p.refs.saturating_add(1);
    let alias = DumbBuf {
        last_fence: 0,
        refs: 1,
        handle_live: true,
        owner: open_id,
        alias_of: pkey,
        ..*p
    };
    let handle = DrmDumbBuffer::next_handle();
    map.insert(handle, alias);
    Some(handle)
}

/// The host virtio-gpu resource already bound to `handle`, if any.
///
/// ## Why this exists — a resource-id space that overlapped itself
///
/// Three framebuffer paths derived their host resource as `handle + 10`, with a
/// comment explaining it avoided the kernel console's id 1. That was true and
/// insufficient: `alloc_resource_id()` hands out 3D and blob resource ids
/// starting at **16** (`virtio_gpu.rs`), so gem handle 6 produced host resource
/// 16 — the very first id the 3D allocator returns. Two live buffers then name
/// one host resource.
///
/// It stayed invisible while the two spaces were never busy at once: dumb
/// buffers were the softpipe desktop and 3D resources were Venus, and nothing
/// ran both. Zink runs both. The symptom is a host-side refusal of a *later*
/// command on the resource — `RESOURCE_ATTACH_BACKING` answering
/// `VIRTIO_GPU_RESP_ERR_UNSPEC` — and because `VirtioGpu::submit` is a
/// synchronous busy-spin, the guest then wedges rather than reporting an error.
///
/// Both kinds now draw from the single `alloc_resource_id()` space, and a BO
/// created by `VIRTGPU_RESOURCE_CREATE` keeps the 3D resource it already owns
/// instead of having a 2D one created over the top of it.
fn fb_resource_id(handle: u32) -> Option<u32> {
    let map = DUMB_BUFFERS.lock();
    let key = dumb_primary_key(&map, handle);
    map.get(&key).map(|b| b.res_id).filter(|r| *r != 0)
}

/// Remember the host resource bound to `handle`, so a second ADDFB on the same
/// BO reuses it rather than allocating (and re-attaching) a second one.
fn fb_set_resource_id(handle: u32, res_id: u32) {
    // On the primary: it is the record whose death releases the resource.
    let mut map = DUMB_BUFFERS.lock();
    let key = dumb_primary_key(&map, handle);
    if let Some(b) = map.get_mut(&key) { b.res_id = res_id; }
}

// ── Framebuffer lifetime ─────────────────────────────────────────────────────
//
// THE BUG THIS CLOSES. A KMS framebuffer used to record only a host resource id
// and the guest pages' physical address; it held no reference on the BO behind
// them, and nothing removed it when the open that created it closed. So:
//   * GEM_CLOSE / DESTROY_DUMB (or the open's own handle sweep) unreferenced
//     the host resource and freed the pages while the framebuffer — possibly
//     the live scanout — still named them. The next present pointed the
//     scanout at a resource the host had dropped (`SET_SCANOUT ... invalid
//     resource id`, lane hostgpufault) or CPU-copied freed pages.
//   * a compositor that exited left its framebuffers in the device map forever.
//
// THE MODEL is upstream's. A framebuffer holds one reference on its BO object
// (`drm_framebuffer.obj[0]`), taken at ADDFB and dropped when the framebuffer
// is destroyed — by RMFB, or by `drm_release_open` for every framebuffer the
// closing open created (`drm_fb_release`). Removing a framebuffer that is being
// scanned out first disables the scanout (`drm_framebuffer_remove` disables the
// plane), so the scanout never names a resource whose last reference is about
// to go. The console reclaim that follows a close (or the compositor's next
// present) re-points it.

/// Framebuffers one user may have.
const FBS_PER_USER: usize = 16384;
/// How many each user has. Leaf lock.
static FB_USERS: Mutex<crate::drm_quota::Users> = Mutex::new(crate::drm_quota::Users::new());

/// Framebuffers removed while they were the live scanout (scanout disabled).
static FB_SCANOUT_DISABLES: AtomicU64 = AtomicU64::new(0);
/// Framebuffers removed by `drm_release_open` (the creator closed without RMFB).
static FB_SWEPT: AtomicU64 = AtomicU64::new(0);

/// Take the framebuffer's reference on the BO `handle` names and return its
/// object id, or None if `handle` names no BO this open may reach. Handles are
/// per-open.
/// One map at a time, never nested (see `BO LIFETIME`).
fn fb_bo_ref(handle: u32, open_id: u32) -> Option<u32> {
    let blob_obj = {
        let map = BLOB_BUFFERS.lock();
        map.get(&handle).filter(|h| open_may_reach(open_id, h.owner)).map(|h| h.obj)
    };
    if let Some(obj) = blob_obj {
        let mut m = BLOB_OBJS.lock();
        let o = m.get_mut(&obj)?;
        o.refs = o.refs.saturating_add(1);
        return Some(obj);
    }
    let mut map = DUMB_BUFFERS.lock();
    if !map.get(&handle).map_or(false, |b| b.handle_live && open_may_reach(open_id, b.owner)) { return None; }
    let key = dumb_primary_key(&map, handle);
    let p = map.get_mut(&key)?;
    p.refs = p.refs.saturating_add(1);
    Some(p.obj)
}

/// Drop a framebuffer's BO reference. Called with NO DRM device lock and no BO
/// map held: the last reference unrefs the host resource.
fn fb_bo_unref(obj: u32) {
    if obj != 0 { bo_release_exported(obj); }
}

/// Drop the references of all planes of a framebuffer that is gone (`fb_bo_unref`).
fn fb_unref_all(fb: &DrmFramebuffer) {
    fb_bo_unref(fb.bo_obj);
    for &o in &fb.bo_more { fb_bo_unref(o); }
}

/// A reference on a framebuffer's buffer while its pixels are read without the
/// device lock. Taken with that lock held, dropped without it.
struct FbHold(u32);

impl FbHold {
    fn take(fb: &DrmFramebuffer) -> Option<FbHold> {
        if fb.bo_obj != 0 && !bo_acquire_obj(fb.bo_obj) { return None; }
        Some(FbHold(fb.bo_obj))
    }
}

impl Drop for FbHold { fn drop(&mut self) { fb_bo_unref(self.0); } }

/// Unlink framebuffer `fb` (already removed from `device.framebuffers`) from
/// every place that could still present it, and if the scanout is on its
/// resource, disable the scanout. Called with the DRM device lock held;
/// `VIRTIO_GPU` nests inside it, the same order `present_blob_fb` uses.
fn fb_detach_scanout(device: &mut DrmDevice, fb: &DrmFramebuffer, why: &str) {
    let id = fb.id();
    for p in device.planes.iter_mut() {
        if p.fb_id == Some(id) { p.fb_id = None; }
    }
    let _ = LAST_PRIMARY_FB.compare_exchange(id.0, 0, Ordering::Relaxed, Ordering::Relaxed);
    for f in SHOWN_FB.lock().iter_mut() { if f.0 == id.0 { f.0 = 0; } }
    for c in LAST_CURSOR_FB.iter() { let _ = c.compare_exchange(id.0, 0, Ordering::Relaxed, Ordering::Relaxed); }
    let res = if fb.blob_res != 0 { fb.blob_res } else { fb.handles[0] };
    // Resource 1 is the console's own surface, never a client framebuffer's.
    if res == 0 || res == 1 { return; }
    if let Some(gpu) = &mut crate::vgpu::lock_sync() {
        if gpu.current_scanout() == res {
            gpu.disable_scanout();
            FB_SCANOUT_DISABLES.fetch_add(1, Ordering::Relaxed);
            crate::pci::serial_debug("[DRM] fb ");
            crate::pci::serial_debug_hex(id.0);
            crate::pci::serial_debug(" removed while scanned out (res=");
            crate::pci::serial_debug_hex(res);
            crate::pci::serial_debug(", ");
            crate::pci::serial_debug(why);
            crate::pci::serial_debug("): scanout disabled\n");
        }
    }
}

/// `drm_fb_release`: remove every framebuffer `open_id` created. Runs before
/// the open's handle sweeps, so a framebuffer's reference is dropped while the
/// scanout has already been moved off it.
fn fb_release_open(open_id: u32) {
    let mut ext: Vec<u32> = Vec::new();
    let gone: Vec<DrmFramebuffer> = {
        let d = get_drm_device();
        let mut g = d.lock();
        let ids: Vec<DrmObjectId> = g.framebuffers.iter()
            .filter(|(_, fb)| fb.owner == open_id)
            .map(|(id, _)| *id)
            .collect();
        let mut gone = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(fb) = g.framebuffers.remove(&id) {
                fb_detach_scanout(&mut g, &fb, "creator closed");
                if fb.ext_fb != 0 { ext.push(fb.ext_fb); }
                gone.push(fb);
            }
        }
        gone
    };
    FB_SWEPT.fetch_add(gone.len() as u64, Ordering::Relaxed);
    for fb in &gone { FB_USERS.lock().sub(fb.uid, 1); fb_unref_all(fb); }
    ext_fb_destroy(&ext);
}

/// Live dumb / virgl-3D BO objects (primaries, not import aliases). Backs
/// `VIRTGPU_PARAM_LEANDROS_DUMB_OBJS`, so a framebuffer's reference is
/// assertable from userspace the way `BLOB_OBJS` makes blob refcounts so.
fn dumb_obj_count() -> u32 {
    DUMB_BUFFERS.lock().values().filter(|b| b.alias_of == 0).count() as u32
}

/// Object id behind a live dumb / virgl-3D gem handle (an import alias
/// resolves to its primary), or 0. Backs `VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_OF`.
fn dumb_obj_of_handle(handle: u32, open_id: u32) -> u32 {
    let map = DUMB_BUFFERS.lock();
    if !map.get(&handle).map_or(false, |b| b.handle_live && open_may_reach(open_id, b.owner)) { return 0; }
    let key = dumb_primary_key(&map, handle);
    map.get(&key).map(|p| p.obj).unwrap_or(0)
}

/// Reference count of dumb / virgl-3D object `obj`, 0 once it is destroyed.
/// Backs `VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_REFS`.
fn dumb_obj_refs(obj: u32) -> u32 {
    if obj == 0 { return 0; }
    DUMB_BUFFERS.lock().values()
        .find(|b| b.alias_of == 0 && b.obj == obj)
        .map(|b| b.refs)
        .unwrap_or(0)
}

// ── Blob framebuffers ────────────────────────────────────────────────────────
//
// THE GAP THIS CLOSES. Both ADDFB paths resolved their handle through the
// dumb-buffer registry only, and presentation is a CPU copy of the
// framebuffer's guest pages into the console's resource 1
// (`perform_software_scaling` / `present_damaged`). A **blob** BO — the handle
// Zink's GBM path mints for every buffer it renders, via `vkGetMemoryFdKHR`
// on the render node and `PRIME_FD_TO_HANDLE` on card0 — fell through both:
// ADDFB2 built a 2D resource over it and tried to ATTACH_BACKING guest address
// 0 (the four `ctrl 0x106, error 0x1200` refusals in QEMU's stderr), and the
// present found `physical_addresses[0] == 0` and returned without touching a
// pixel. cosmic-comp under Zink/Venus therefore flipped at ~20 fps into a
// scanout that stayed black. Not a Zink problem: no path existed by which a
// buffer living in host memory could reach the display.
//
// THE MODEL, which is upstream's (`virtio_gpu_primary_plane_update`): a blob BO
// already owns a host resource, so the framebuffer records that resource and
// nothing is created or attached; a present points the scanout at the blob
// itself with SET_SCANOUT_BLOB and repaints with RESOURCE_FLUSH. QEMU exports
// the blob as a dmabuf to its display backend — zero copies, which is the
// whole point of rendering on the host GPU.
//
// A GUEST-backed blob (`phys != 0`) keeps the CPU path: it has guest pages, the
// existing copy works on them unchanged, and QEMU cannot export a guest-iov
// blob as a dmabuf anyway. `blob_res` is therefore set only when there are no
// guest pages, and `physical_addresses[0] == 0 && blob_res != 0` is the one
// test every present path makes.

/// `DRM_FORMAT_*` fourcc → `VIRTIO_GPU_FORMAT_*`, upstream's
/// `virtio_gpu_translate_format` for the formats this KMS offers. XRGB8888 is
/// the fallback because it is the only format the plane advertised before
/// blob framebuffers existed, so it is what every existing client sends.
fn virtio_format_for(fourcc: u32) -> u32 {
    use crate::vgpu as vg;
    match fourcc {
        0x34325241 /* AR24 ARGB8888 */ => vg::VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM,
        0x34324258 /* XB24 XBGR8888 */ => vg::VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM,
        0x34324241 /* AB24 ABGR8888 */ => vg::VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM,
        _ /* XR24 XRGB8888 and anything else */ => vg::VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM,
    }
}

/// Build the framebuffer for a blob BO, or None if `handle` names no blob this
/// open may reach (the caller then takes the dumb-buffer path unchanged).
///
/// `handles[0]` becomes the host resource id, as the 2D path does, so DIRTYFB
/// and every other consumer that reads it as a resource keep working. No lock
/// is held on return, and `VIRTIO_GPU` is never taken: there is nothing to
/// create.
/// Host 2D resource standing in for the scanout engine over a v3d BO, keyed by
/// blob object: one per BO however many framebuffers name it, released by
/// `blob_unref` when the object dies.
static V3D_SCANOUT_RES: Mutex<BTreeMap<u32, u32>> = Mutex::new(BTreeMap::new());

/// ADDFB2 on a v3d BO (`CREATE_BO` handle). Mesa's v3d is a single-device
/// driver (`ro == NULL`): a GBM scanout surface is a v3d BO and its handle goes
/// straight to ADDFB2 (`v3d_resource.c`, `WINSYS_HANDLE_TYPE_KMS`). Every other
/// path here refused it (`blob_framebuffer` skips v3d objects, the dumb lookup
/// misses), so kmscube on the v3d backend died at its first framebuffer with
/// ENOENT. A v3d BO is one physically contiguous block, so it scans out like
/// a dumb BO: a host 2D resource whose backing is the BO's pages.
/// Linear, tightly packed XRGB/ARGB8888 only — what v3d allocates for
/// `PIPE_BIND_SCANOUT` (`v3d_resource.c`: linear forced, stride = width * cpp).
fn v3d_framebuffer(
    handle: u32,
    open_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    offset: u32,
    modifier: u64,
) -> Option<Result<DrmFramebuffer, DriverError>> {
    // Pi 5: the `pi-scanout` KMS backend (`v3d_scanout`) owns v3d framebuffers; when it
    // registered nothing (no sink) ADDFB2 of a v3d BO must not look usable.
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    { let _ = (handle, open_id, width, height, pitch, offset, modifier); return None; }
    #[allow(unreachable_code)]
    let b = blob_lookup(handle, open_id)?;
    if b.v3d_va == 0 { return None; }
    if b.phys == 0 || offset != 0 || modifier != 0 || pitch != width * 4
        || (pitch as u64) * (height as u64) > b.size
    {
        return Some(Err(DriverError::InvalidParameter));
    }
    let mut fb = DrmFramebuffer::new(width, height, DrmFormat::Xrgb8888, handle, pitch);
    fb.physical_addresses[0] = b.phys as u64;
    // The object stays until its host resource is recorded: its last reference
    // is what takes that resource away again.
    let _finish = MustFinish::new();
    if !bo_acquire_obj(b.obj) { return Some(Err(DriverError::NotFound)); }
    if let Some(gpu) = &mut crate::vgpu::lock_sync() {
        // Under the GPU lock, so that two ADDFB2 of one buffer make one resource.
        let existing = V3D_SCANOUT_RES.lock().get(&b.obj).copied();
        let res = match existing {
            Some(r) => r,
            None => {
                let r = gpu.alloc_resource_id();
                gpu.create_resource_2d(r, width, height);
                gpu.attach_backing(r, b.phys as u64, width * height * 4);
                V3D_SCANOUT_RES.lock().insert(b.obj, r);
                r
            }
        };
        fb.handles[0] = res;
    }
    bo_release_exported(b.obj);
    Some(Ok(fb))
}

fn blob_framebuffer(
    handle: u32,
    open_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    offset: u32,
    fourcc: u32,
    modifier: u64,
) -> Option<DrmFramebuffer> {
    let b = blob_lookup(handle, open_id)?;
    // A v3d BO is not a virtio-gpu resource and cannot be scanned out here.
    if b.v3d_va != 0 || b.res_handle == 0 { return None; }
    let mut fb = DrmFramebuffer::new(width, height, DrmFormat::Xrgb8888, handle, pitch);
    fb.offsets[0] = offset;
    fb.modifier = modifier;
    fb.handles[0] = b.res_handle;
    fb.physical_addresses[0] = b.phys as u64;
    fb.virtio_format = virtio_format_for(fourcc);
    if b.phys == 0 { fb.blob_res = b.res_handle; }
    if DRM_STATS {
        crate::pci::serial_debug("[DRM] blob framebuffer: handle=");
        crate::pci::serial_debug_hex(handle);
        crate::pci::serial_debug(" res=");
        crate::pci::serial_debug_hex(b.res_handle);
        crate::pci::serial_debug(" fourcc=");
        crate::pci::serial_debug_hex(fourcc);
        crate::pci::serial_debug(" pitch=");
        crate::pci::serial_debug_hex(pitch);
        crate::pci::serial_debug(" mod_lo=");
        crate::pci::serial_debug_hex(modifier as u32);
        crate::pci::serial_debug(" guest_phys=");
        crate::pci::serial_debug_hex(b.phys as u32);
        crate::pci::serial_debug("\n");
    }
    Some(fb)
}

/// Present `fb_id` if it is a host-memory blob framebuffer: SET_SCANOUT_BLOB
/// when the scanout is not already on this resource, then RESOURCE_FLUSH over
/// the damage (the whole surface when `rects` is None).
///
/// Returns None when the framebuffer is not a blob one, and the caller falls
/// through to the CPU-copy present exactly as before. Called with the DRM
/// device lock held; `VIRTIO_GPU` nests inside it in the same order
/// `atomic_commit` already uses.
///
/// Every successful present bumps `SCANOUT_WRITES`, because that counter is
/// how `handle_ioctl` learns a DRM client has taken the surface and silences
/// the console (`drm_scanout_claim`). Without it the console's next dirty
/// rectangle would `flush(1, ..)` and yank the scanout back to resource 1.
fn present_blob_fb(
    device: &mut DrmDevice,
    fb_id: DrmObjectId,
    rects: Option<&[(i32, i32, i32, i32)]>,
) -> Option<Result<(), DriverError>> {
    // A virgl 3D BO (VIRTGPU_RESOURCE_CREATE) is presented the same way minus
    // the blob: its pixels live in the host texture and its guest pages are
    // only TRANSFER_3D staging, so the CPU-copy present below would upload
    // stale staging memory into the console resource — the noise every virgl
    // scanout showed. Upstream (`virtio_gpu_primary_plane_update`) points the
    // scanout at the 3D resource with plain SET_SCANOUT and repaints with
    // RESOURCE_FLUSH; so do we.
    let (res, w, h, format, stride, offset, virgl) = {
        let fb = device.get_framebuffer(fb_id)?;
        let virgl = fb.blob_res == 0 && crate::vgpu::is_host_rendered(fb.handles[0]);
        if !virgl && (fb.blob_res == 0 || fb.physical_addresses[0] != 0) { return None; }
        let res = if virgl { fb.handles[0] } else { fb.blob_res };
        (res, fb.width, fb.height, fb.virtio_format, fb.pitches[0], fb.offsets[0], virgl)
    };
    if w == 0 || h == 0 { return Some(Err(DriverError::InvalidParameter)); }

    // STALE PRESENT (TODO L11.7, the VT-switch flash). The master gate runs at
    // ioctl entry, so a present that was already past it when the user
    // switched to a text VT still reached SET_SCANOUT/FLUSH below, after the
    // VT had repainted: the desktop flashed back over the console. Under the
    // device lock — which `fb_vt_scanout_revoke` now fences on — a present
    // from an open whose master is on a VT no longer on screen is dropped and
    // reported as done. Only an open that HOLDS master somewhere is judged:
    // a legacy open with no grant keeps its old behaviour.
    let o = PRESENT_OPEN.load(Ordering::SeqCst);
    if o != 0 && !master_ok(o) && master_vt_of(o).is_some() {
        STALE_PRESENTS.fetch_add(1, Ordering::Relaxed);
        return Some(Ok(()));
    }

    // Damage union in framebuffer coordinates, clamped; an empty list after
    // clamping still owes the scanout switch (the buffer may be new) but no
    // flush.
    let (mut x0, mut y0, mut x1, mut y1) = (0u32, 0u32, w, h);
    if let Some(clips) = rects {
        let (mut ux0, mut uy0, mut ux1, mut uy1) = (w, h, 0u32, 0u32);
        for &(a, b, c, d) in clips {
            let sx0 = a.max(0) as u32;
            let sy0 = b.max(0) as u32;
            let sx1 = (c.max(0) as u32).min(w);
            let sy1 = (d.max(0) as u32).min(h);
            if sx0 >= sx1 || sy0 >= sy1 { continue; }
            if sx0 < ux0 { ux0 = sx0; }
            if sy0 < uy0 { uy0 = sy0; }
            if sx1 > ux1 { ux1 = sx1; }
            if sy1 > uy1 { uy1 = sy1; }
        }
        (x0, y0, x1, y1) = (ux0, uy0, ux1, uy1);
    }

    let r = {
        let mut guard = crate::vgpu::lock_held();
        let mut gpu = match guard.dev() {
            Some(g) => g,
            None => return Some(Err(DriverError::NotFound)),
        };
        let mut switched = false;
        if gpu.current_scanout() != res && virgl {
            if !gpu.set_scanout_resource(res, w, h) {
                crate::pci::serial_debug("[DRM] SET_SCANOUT (virgl) refused res=");
                crate::pci::serial_debug_hex(res);
                crate::pci::serial_debug("\n");
                return Some(Err(DriverError::Io));
            }
            switched = true;
        } else if gpu.current_scanout() != res {
            if !gpu.set_scanout_blob(res, w, h, format, stride, offset) {
                crate::pci::serial_debug("[DRM] SET_SCANOUT_BLOB refused res=");
                crate::pci::serial_debug_hex(res);
                crate::pci::serial_debug("\n");
                return Some(Err(DriverError::Io));
            }
            switched = true;
        }
        // A fresh scanout binding is displayed by the host on its own; a flush
        // is still what tells it which rectangle changed, so send one whenever
        // there is damage or the binding just moved.
        if x0 < x1 && y0 < y1 {
            if !gpu.resource_flush(res, x0, y0, x1 - x0, y1 - y0) {
                crate::pci::serial_debug("[DRM] scanout RESOURCE_FLUSH refused res=");
                crate::pci::serial_debug_hex(res);
                crate::pci::serial_debug("\n");
                return Some(Err(DriverError::Io));
            }
        } else if switched {
            let _ = gpu.resource_flush(res, 0, 0, w, h);
        }
        Ok(())
    };

    crate::drm::device::SCANOUT_WRITES.fetch_add(1, Ordering::Relaxed);
    if let Some(plane) = device.planes.first_mut() {
        plane.fb_id = Some(fb_id);
    }
    if r.is_ok() {
        let vt = tty_server::vt::active().clamp(1, tty_server::vt::VT_COUNT);
        LAST_FB_BY_VT[vt - 1].store(fb_id.0, Ordering::SeqCst);
    }
    Some(r)
}

// ── Backend framebuffers (gpu_kms) ───────────────────────────────────────────
//
// A GPU backend with a KMS half (`crate::gpu_kms`, today the NVIDIA layer's
// copy-engine scanout) owns its GEM handles: they are neither dumb buffers
// (no guest pages to CPU-copy) nor virtio blobs (no host resource). ADDFB/
// ADDFB2 of such a handle builds a framebuffer that carries only the
// backend's token (`DrmFramebuffer::ext_fb`); every present of it goes to the
// backend with NO DRM lock held (the backend sleeps on RM calls and on the
// copy's completion), and RMFB / the creator's close hands the token back.
// Everything else about the framebuffer — ids, ownership, the plane it is on,
// master gating, flip events, the console hand-off — is the shared model's.

/// ADDFB/ADDFB2 of a KMS backend's GEM handle: `None` when no backend is
/// registered or the handle is not the backend's (the dumb/blob paths take it).
fn ext_framebuffer(req: &crate::gpu_kms::KmsFbReq, open_id: u32) -> Option<Result<DrmFramebuffer, DriverError>> {
    let b = crate::gpu_kms::backend()?;
    let token = match (b.fb_create)(req, open_id)? {
        Ok(t) => t,
        Err(e) => return Some(Err(e)),
    };
    let format = match req.fourcc {
        0x34325241 => DrmFormat::Argb8888,
        _ => DrmFormat::Xrgb8888,
    };
    let mut fb = DrmFramebuffer::new(req.width, req.height, format, req.handle, req.pitch);
    fb.offsets[0] = req.offset;
    fb.modifier = req.modifier.unwrap_or(0);
    fb.ext_fb = token;
    fb.owner = open_id;
    Some(Ok(fb))
}

/// The backend token of framebuffer `fb_id`, or 0 (not a backend framebuffer,
/// or no such framebuffer). Takes the DRM device lock briefly: callers must
/// not hold it.
fn ext_fb_token(fb_id: u32) -> u32 {
    if !crate::gpu_kms::active() || fb_id == 0 { return 0; }
    let d = get_drm_device();
    let g = d.lock();
    g.get_framebuffer(DrmObjectId(fb_id)).map(|fb| fb.ext_fb).unwrap_or(0)
}

/// Hand framebuffer tokens back to the backend (after RMFB / a creator's
/// close). No DRM lock held.
fn ext_fb_destroy(tokens: &[u32]) {
    let Some(b) = crate::gpu_kms::backend() else { return };
    for &t in tokens {
        if t != 0 { (b.fb_destroy)(t); }
    }
}

static EXT_PRESENTS: AtomicU64 = AtomicU64::new(0);
static EXT_PRESENT_ERRORS: AtomicU64 = AtomicU64::new(0);
static EXT_VT_REPAINTS: AtomicU64 = AtomicU64::new(0);

/// The card0 open whose ioctl is being dispatched (0: none / legacy path).
/// Read by `present_blob_fb` to drop a present that went stale mid-flight.
/// Two opens on two vCPUs can overwrite each other here; the cost is one
/// frame dropped or one stale frame let through, and KMS master is single.
static PRESENT_OPEN: AtomicU32 = AtomicU32::new(0);
/// Presents `present_blob_fb` dropped because their VT had left the screen.
static STALE_PRESENTS: AtomicU64 = AtomicU64::new(0);
/// Last blob/virgl framebuffer successfully scanned out on each VT, so the
/// switch back to a graphics VT can put its frame up at once instead of
/// leaving the text console on screen until the compositor's next flip.
static LAST_FB_BY_VT: [AtomicU32; tty_server::vt::VT_COUNT] =
    [const { AtomicU32::new(0) }; tty_server::vt::VT_COUNT];

/// Counters for the VT-switch handoff: (stale presents dropped, frames
/// restored on return to a graphics VT).
pub fn vt_handoff_stats() -> (u64, u64) {
    (STALE_PRESENTS.load(Ordering::Relaxed), VT_RESTORES.load(Ordering::Relaxed))
}
static VT_RESTORES: AtomicU64 = AtomicU64::new(0);

/// Wait (bounded) for any present that holds the DRM device lock to finish.
/// Called by the VT switch after it revoked the scanout and moved `active`,
/// so every later present sees `!master_ok` and is dropped; this closes the
/// window for the one already inside. Bounded so a wedged holder can never
/// hang the keyboard chord: past the deadline the switch proceeds as before.
#[no_mangle]
pub extern "C" fn drm_vt_present_fence() {
    let deadline = sched::monotonic_ns().saturating_add(50_000_000);
    loop {
        if let Some(g) = get_drm_device().try_lock() { drop(g); return; }
        if sched::monotonic_ns() >= deadline { return; }
        ::core::hint::spin_loop();
    }
}

/// Switch back to graphics VT `vt` (1-based): put its last frame back on the
/// scanout now, so the outgoing text console is not left visible until the
/// compositor happens to flip. Skipped (the old behaviour) when that VT has no
/// master, no recorded frame, the frame was freed, or the lock is busy.
#[no_mangle]
pub extern "C" fn drm_vt_graphics_restore(vt: u32) {
    let vt = (vt as usize).clamp(1, tty_server::vt::VT_COUNT);
    let master = MASTER_BY_VT[vt - 1].load(Ordering::SeqCst);
    let fb = LAST_FB_BY_VT[vt - 1].load(Ordering::SeqCst);
    if master == 0 || fb == 0 { return; }
    let deadline = sched::monotonic_ns().saturating_add(50_000_000);
    let mut g = loop {
        if let Some(g) = get_drm_device().try_lock() { break g; }
        if sched::monotonic_ns() >= deadline { return; }
        ::core::hint::spin_loop();
    };
    if tty_server::vt::active() != vt { return; }
    let prev = PRESENT_OPEN.swap(master, Ordering::SeqCst);
    let r = present_blob_fb(&mut g, DrmObjectId(fb), None);
    PRESENT_OPEN.store(prev, Ordering::SeqCst);
    drop(g);
    if let Some(Ok(())) = r {
        crate::framebuffer::drm_scanout_claim(master);
        VT_RESTORES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Present framebuffer `fb_id` through the KMS backend if it is a backend
/// framebuffer; `None` otherwise (the caller's existing path runs).
///
/// No DRM lock may be held: the backend submits a copy and waits for it.
/// The console is silenced BEFORE the copy (the master-gated claim the
/// dispatcher would make on the way out anyway), so a console line cannot
/// land on top of a frame mid-copy. A VT switch that lands while the copy
/// runs is caught on the way out: the copy may have painted over the text VT
/// the user just switched to, so that VT is repainted.
fn ext_present(
    fb_id: u32,
    open_id: u32,
    src: (u32, u32),
    rects: Option<&[(i32, i32, i32, i32)]>,
) -> Option<Result<(), DriverError>> {
    let b = crate::gpu_kms::backend()?;
    let token = ext_fb_token(fb_id);
    if token == 0 { return None; }
    ext_frame_note_commit();
    if open_id == 0 || master_ok(open_id) {
        crate::framebuffer::drm_scanout_claim(open_id);
    }
    crate::drm::device::SCANOUT_WRITES.fetch_add(1, Ordering::Relaxed);
    let r = (b.present)(token, src.0, src.1, rects);
    if open_id != 0 && !master_ok(open_id) && crate::framebuffer::scanout_owner() == 0 {
        extern "C" { fn vt_console_reclaim() -> bool; }
        EXT_VT_REPAINTS.fetch_add(1, Ordering::Relaxed);
        crate::gpu_kms::console_restore();
        ext_extras_off();
        unsafe { vt_console_reclaim(); }
    }
    match &r {
        Ok(()) => {
            EXT_PRESENTS.fetch_add(1, Ordering::Relaxed);
            SHOWN_FB.lock()[0] = (fb_id, src.0, src.1);
            let d = get_drm_device();
            let mut g = d.lock();
            if let Some(plane) = g.planes.first_mut() {
                plane.fb_id = Some(DrmObjectId(fb_id));
            }
        }
        Err(_) => {
            if EXT_PRESENT_ERRORS.fetch_add(1, Ordering::Relaxed) < 8 {
                crate::pci::serial_debug("[DRM] backend present of fb ");
                crate::pci::serial_debug_hex(fb_id);
                crate::pci::serial_debug(" FAILED\n");
            }
        }
    }
    Some(r)
}

/// IN_FENCE_FD fences of the calling task's next NONBLOCK atomic commit,
/// resolved to fence ids by the syscall layer (the fd table lives there; a
/// fence id is never reused, so closing the fd afterwards is safe). Set by
/// `stage_in_fence` right before the ioctl, taken by the commit; the syscall
/// layer replaces it on every atomic ioctl, so a stale entry never leaks.
static STAGED_IN_FENCE: Mutex<Vec<(u32, Vec<u64>)>> = Mutex::new(Vec::new());

/// Whether a NONBLOCK atomic commit may carry its in-fences down (no CPU wait
/// in the syscall layer): the flip backend waits them in its worker.
pub fn in_fence_nonblock_ok() -> bool {
    crate::gpu_kms::flip().map_or(false, |f| f.queue_fenced.is_some())
        || (1..=2).any(|n| crate::gpu_kms::pipe_x(n).map_or(false, |p| p.queue_fenced.is_some()))
}

/// Stage `f` for the current task's next atomic commit (empty clears).
pub fn stage_in_fence(f: &Fence) {
    let ids = f.pending(&fence_is_done);
    let pid = sched::current_pid() as u32;
    let mut g = STAGED_IN_FENCE.lock();
    g.retain(|e| e.0 != pid);
    if !ids.is_empty() { g.push((pid, ids)); }
}

/// Clear the current task's staged fences.
pub fn clear_in_fence() {
    let pid = sched::current_pid() as u32;
    STAGED_IN_FENCE.lock().retain(|e| e.0 != pid);
}

// ── OUT_FENCE_PTR (lane outfence) ───────────────────────────────────────────
//
// The syscall layer mints each out fence's eventfd (one per CRTC named with an
// OUT_FENCE_PTR), takes one slot reference for the driver and stages a token
// per CRTC index (0 = A, 1 = B, 2 = C) for the task's commit. The token is
// the fence's id (`FLIP_FENCE | seq`, 0 = none), which is also what the eventfd is
// noted with, so the fd used later as an IN_FENCE_FD, FENCE_FD_IN or SYNC_IOC_MERGE
// operand is a PENDING fence (`fence_is_done`) until it is signalled.
// `FLIP_FENCES` has the eventfd's name.
// Whoever takes a token owns it and gives it back by signalling
// (`out_flip_signal`) exactly once: when the flip's event is delivered, or
// when the commit is cancelled / its open closes. A commit that carried no
// flip to hang it on leaves it staged; the syscall layer then signals it.
static STAGED_OUT_FENCE: Mutex<Vec<(u32, [u64; 3])>> = Mutex::new(Vec::new());
pub use crate::flip_fence::FLIP_FENCE;
static OUT_SEQ: AtomicU64 = AtomicU64::new(1);
/// The fences whose eventfd is not signalled yet.
const MAX_FLIP_FENCES: usize = 64;
static FLIP_FENCES: sched::ksync::KSpinLock<crate::flip_fence::FlipFences<SlotId, MAX_FLIP_FENCES>> = sched::ksync::KSpinLock::new(crate::flip_fence::FlipFences::new());
/// How many of them wait for another try (`out_flip_retry`).
static OUT_RETRY_N: AtomicU32 = AtomicU32::new(0);

/// Stage eventfd `slot` as the current task's next commit's out fence for CRTC
/// index `crtc` (0/1/2). Returns the fence id to note the eventfd with, None when
/// the pending table is full (ENOMEM).
pub fn stage_out_fence(crtc: usize, slot: SlotId) -> Option<u64> {
    let fid = FLIP_FENCE | OUT_SEQ.fetch_add(1, Ordering::Relaxed);
    // A full table must never read as signalled (an early flip): the
    // commit fails ENOMEM before it is committed. Ids retire when the
    // flip's event is queued (`out_flip_signal`), never on read.
    if !FLIP_FENCES.lock().add(fid, slot) { return None; }
    let pid = sched::current_pid() as u32;
    let mut g = STAGED_OUT_FENCE.lock();
    let i = match g.iter().position(|e| e.0 == pid) { Some(i) => i, None => { g.push((pid, [0; 3])); g.len() - 1 } };
    g[i].1[crtc.min(2)] = fid;
    Some(fid)
}

/// Signal whatever the commit left staged (no flip to hang it on, or it
/// failed before taking them).
pub fn signal_staged_out_fences() {
    for c in 0..3 { out_flip_signal(take_out_fence(c)); }
}

fn take_out_fence(crtc: usize) -> u64 {
    let pid = sched::current_pid() as u32;
    let mut g = STAGED_OUT_FENCE.lock();
    let Some(i) = g.iter().position(|e| e.0 == pid) else { return 0 };
    let t = ::core::mem::replace(&mut g[i].1[crtc.min(2)], 0);
    if g[i].1 == [0; 3] { g.swap_remove(i); }
    t
}

/// Signal out fence `tok`: its flip fence first (so a waiter sees it done),
/// then its eventfd, dropping the reference. Any context; the signaller
/// try-locks, so a contended one is retried by the tick.
fn out_flip_signal(tok: u64) {
    if tok == 0 { return; }
    let Some(fd) = FLIP_FENCES.lock().finish(tok) else { return };
    if let Some(v) = crate::v3d_class::ops() { (v.fence_kick)(); }
    if SYNCOBJ_WAITERS.load(Ordering::Relaxed) != 0 { syncobj_try_wake(); }
    out_flip_eventfd(tok, fd);
}

/// Signal eventfd `fd` of fence `id`, which `FLIP_FENCES` handed out for that.
fn out_flip_eventfd(id: u64, fd: SlotId) {
    let p = OUT_FENCE_SIGNAL.load(Ordering::Acquire);
    // SAFETY: only ever written by `set_out_fence_signaller` from a `fn(SlotId) -> bool`.
    let ok = p == 0 || unsafe { ::core::mem::transmute::<usize, fn(SlotId) -> bool>(p) }(fd);
    let mut g = FLIP_FENCES.lock();
    g.signalled(id, ok);
    if !ok { OUT_RETRY_N.fetch_add(1, Ordering::Release); }
}

fn out_flip_retry() {
    if OUT_RETRY_N.load(Ordering::Acquire) == 0 { return; }
    for i in 0..MAX_FLIP_FENCES {
        let again = {
            let mut g = FLIP_FENCES.lock();
            let r = g.retry(i);
            if r.is_some() { OUT_RETRY_N.fetch_sub(1, Ordering::Release); }
            r
        };
        if let Some((id, fd)) = again { out_flip_eventfd(id, fd); }
    }
}

fn take_in_fence() -> Vec<u64> {
    let pid = sched::current_pid() as u32;
    let mut g = STAGED_IN_FENCE.lock();
    match g.iter().position(|e| e.0 == pid) { Some(i) => g.swap_remove(i).1, None => Vec::new() }
}

/// `ext_present` for a backend with real-vblank flips (`gpu_kms::flip`):
/// the flip is only queued; the backend completes `ev` (if nonzero) when it
/// has latched. On `Some(Err)` the cookie was not taken (the caller cancels
/// it). A VT switch that lands meanwhile is caught as in `ext_present`; the
/// backend's `console_restore` also drops a flip still waiting to be armed.
fn ext_present_async(fb_id: u32, open_id: u32, src: (u32, u32), ev: u32, asyn: bool, in_fence: &[u64]) -> Option<Result<(), DriverError>> {
    let f = crate::gpu_kms::flip()?;
    let token = ext_fb_token(fb_id);
    if token == 0 { return None; }
    ext_frame_note_commit();
    if open_id == 0 || master_ok(open_id) {
        crate::framebuffer::drm_scanout_claim(open_id);
    }
    crate::drm::device::SCANOUT_WRITES.fetch_add(1, Ordering::Relaxed);
    let r = if !in_fence.is_empty() {
        match f.queue_fenced { Some(q) => q(token, src.0, src.1, ev, in_fence), None => Err(DriverError::Errno(22)) }
    } else if asyn {
        match f.queue_async { Some(q) => q(token, src.0, src.1, ev), None => Err(DriverError::Errno(22)) }
    } else {
        (f.queue)(token, src.0, src.1, ev)
    };
    if open_id != 0 && !master_ok(open_id) && crate::framebuffer::scanout_owner() == 0 {
        extern "C" { fn vt_console_reclaim() -> bool; }
        EXT_VT_REPAINTS.fetch_add(1, Ordering::Relaxed);
        crate::gpu_kms::console_restore();
        ext_extras_off();
        unsafe { vt_console_reclaim(); }
    }
    match &r {
        Ok(()) => {
            EXT_PRESENTS.fetch_add(1, Ordering::Relaxed);
            SHOWN_FB.lock()[0] = (fb_id, src.0, src.1);
            let d = get_drm_device();
            let mut g = d.lock();
            if let Some(plane) = g.planes.first_mut() {
                plane.fb_id = Some(DrmObjectId(fb_id));
            }
        }
        Err(_) => {
            if EXT_PRESENT_ERRORS.fetch_add(1, Ordering::Relaxed) < 8 {
                crate::pci::serial_debug("[DRM] backend flip of fb ");
                crate::pci::serial_debug_hex(fb_id);
                crate::pci::serial_debug(" REFUSED\n");
            }
        }
    }
    Some(r)
}

/// `(presents, errors, VT repaints after a stale present)` of the backend
/// scanout path, for the backend's own summary lines.
pub fn ext_present_stats() -> (u64, u64, u64) {
    (EXT_PRESENTS.load(Ordering::Relaxed), EXT_PRESENT_ERRORS.load(Ordering::Relaxed),
     EXT_VT_REPAINTS.load(Ordering::Relaxed))
}

/// Refuse a mode the backend's fixed scanout cannot show (no modeset): the
/// connector lists exactly one mode while a KMS backend is registered.
fn mode_refused(w: u32, h: u32, what: &str) -> bool {
    // A backend with a pipe-A modeset hook takes the mode through it.
    if crate::gpu_kms::mode_allowed(w, h) || crate::gpu_kms::modeset_a().is_some() { return false; }
    static NOTED: AtomicU32 = AtomicU32::new(0);
    if NOTED.fetch_add(1, Ordering::Relaxed) < 8 {
        crate::pci::serial_debug("[DRM] ");
        crate::pci::serial_debug(what);
        crate::pci::serial_debug(": mode ");
        crate::pci::serial_debug_hex(w);
        crate::pci::serial_debug("x");
        crate::pci::serial_debug_hex(h);
        crate::pci::serial_debug(" refused: the backend scanout has one fixed mode\n");
    }
    true
}

/// IN_FORMATS blob (struct drm_format_modifier_blob) for the primary plane,
/// created on first use while a KMS backend is registered; 0 otherwise.
static IN_FORMATS_BLOB: AtomicU32 = AtomicU32::new(0);
/// The same without I915_FORMAT_MOD_Y_TILED_CCS, for planes that cannot render-decompress (pipe C).
static IN_FORMATS_BLOB_NOCCS: AtomicU32 = AtomicU32::new(0);

/// Blob id of the primary connector's `EDID` property (the bytes sysfs `edid`
/// serves); created on first use, 0 when the host gave no EDID.
static EDID_BLOB: AtomicU32 = AtomicU32::new(0);

/// Cached EDID of extra connector `i` (the same bytes sysfs `edid` serves).
fn ext_edid(i: usize) -> Option<Vec<u8>> {
    let inf = crate::gpu_kms::outputs().and_then(|o| (o.cached)(i))?;
    let e = inf.edid_vec();
    if inf.connected && !e.is_empty() { Some(e) } else { None }
}

/// Per-extra-connector `EDID` blob ids; a changed EDID (hot-plug of another
/// sink) gets a fresh blob, a vanished one reads 0.
static EXT_EDID_BLOB: [AtomicU32; crate::gpu_kms::EXT_MAX] = [const { AtomicU32::new(0) }; crate::gpu_kms::EXT_MAX];

fn ext_edid_blob(i: usize) -> u32 {
    let cur = EXT_EDID_BLOB[i].load(Ordering::Acquire);
    let want = ext_edid(i);
    let mut b = BLOBS.lock();
    if cur != 0 && want.is_some() && b.get(&cur) == want.as_ref() { return cur; }
    if cur != 0 { b.remove(&cur); }
    let new = match want { Some(e) => { let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed); b.insert(id, e); id } None => 0 };
    EXT_EDID_BLOB[i].store(new, Ordering::Release);
    new
}

/// `vrr_capable` (Linux semantics: the sink supports variable refresh). Nothing
/// programs adaptive sync on the hardware yet, so a real EDID never reports
/// it; `drm.vrrsim=1` simulates a capable sink: the connector's EDID range
/// (FreeSync VSDB / HF-VSDB / range limits) decides, a sink without one gets
/// the simulated range (48-144 Hz).
fn conn_vrr_capable(obj_id: u32) -> u32 {
    if crate::nvidia_probe::cmdline_opt("drm.vrrsim") != Some(1) { return 0; }
    let edid = match crate::gpu_kms::ext_index(obj_id, crate::gpu_kms::EXT_CONN_BASE) {
        Some(i) => ext_edid(i),
        None => primary_edid_bytes(),
    };
    let r = edid.as_deref().and_then(crate::edid_vrr::vrr_range).unwrap_or(crate::edid_vrr::SIM_RANGE);
    (r.max_hz > r.min_hz) as u32
}

fn edid_blob() -> u32 {
    let id = EDID_BLOB.load(Ordering::Acquire);
    if id != 0 { return id; }
    let Some(e) = primary_edid_bytes() else { return 0 };
    let new = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    BLOBS.lock().insert(new, e);
    match EDID_BLOB.compare_exchange(0, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => new,
        Err(cur) => { BLOBS.lock().remove(&new); cur }
    }
}

/// The plane `plane_id` names, by role (what a backend's `KmsPlaneFmts` is asked about).
fn plane_sel(plane_id: u32) -> Option<crate::gpu_kms::KmsPlaneSel> {
    use crate::gpu_kms::{KmsPlaneKind as K, KmsPlaneSel as S};
    match plane_id {
        DRM_PLANE_ID => return Some(S { kind: K::Primary, crtc: 0, index: 0 }),
        DRM_CURSOR_PLANE_ID => return Some(S { kind: K::Cursor, crtc: 0, index: 0 }),
        _ => {}
    }
    if let Some((xi, cur)) = plane_xi(plane_id) {
        return Some(S { kind: if cur { K::Cursor } else { K::Primary }, crtc: xi, index: 0 });
    }
    let oi = ov_index(plane_id)?;
    Some(S { kind: K::Overlay, crtc: ov_crtc_index(oi), index: oi % crate::gpu_kms::OVERLAY_MAX })
}

/// Formats and format x modifier table of a plane whose table differs from the
/// legacy one: a registered backend's per-plane table, or the `drm.testfmts=1`
/// test table (NV12/P030 LINEAR on every non-cursor plane, so ADDFB2 of two-plane
/// framebuffers is testable without a YUV backend). `None`: the legacy list
/// (and its byte-identical blob) applies.
fn plane_table(plane_id: u32) -> Option<(Vec<u32>, Vec<(u64, u64)>)> {
    use crate::drm_fmt::{NV12, P030, XR24, AR24, MOD_LINEAR};
    let sel = plane_sel(plane_id)?;
    if let Some(h) = crate::gpu_kms::plane_fmts() {
        if let Some(t) = (h.table)(sel) { return Some((t.formats.to_vec(), t.mods.to_vec())); }
    }
    if sel.kind == crate::gpu_kms::KmsPlaneKind::Cursor || crate::nvidia_probe::cmdline_opt("drm.testfmts") != Some(1) {
        return None;
    }
    let mut mods: Vec<(u64, u64)> = match crate::gpu_kms::backend() {
        Some(b) => b.modifiers.iter().copied().take(8).map(|m| (m, 0b11)).collect(),
        None => alloc::vec![(MOD_LINEAR, 0b11)],
    };
    match mods.iter_mut().find(|e| e.0 == MOD_LINEAR) {
        Some(e) => e.1 |= 0b1100,
        None => mods.push((MOD_LINEAR, 0b1100)),
    }
    Some((alloc::vec![XR24, AR24, NV12, P030], mods))
}

/// Does plane `sel` take (fourcc, modifier)? Linux `drm_plane_check_pixel_format`
/// + `format_mod_supported`.
fn plane_supports(plane_id: u32, fourcc: u32, modifier: u64) -> bool {
    let Some(sel) = plane_sel(plane_id) else { return false };
    if let Some(f) = crate::gpu_kms::plane_fmts().and_then(|h| h.format_mod_supported) {
        return f(sel, fourcc, modifier);
    }
    match plane_table(plane_id) {
        Some((fmts, mods)) => fmts.iter().position(|&f| f == fourcc)
            .map_or(false, |i| i < 64 && mods.iter().any(|&(m, mask)| m == modifier && (mask >> i) & 1 != 0)),
        None => {
            let fmts: &[u32] = if sel.kind == crate::gpu_kms::KmsPlaneKind::Cursor { &[crate::drm_fmt::AR24] }
                               else { &[crate::drm_fmt::XR24, crate::drm_fmt::AR24] };
            fmts.contains(&fourcc) && match crate::gpu_kms::backend() {
                Some(b) => b.modifiers.contains(&modifier),
                None => modifier == crate::drm_fmt::MOD_LINEAR,
            }
        }
    }
}

/// Linux `drm_any_plane_has_format`.
fn any_plane_has_format(fourcc: u32, modifier: u64) -> bool {
    let planes = 1 + crate::gpu_kms::extra_crtcs();
    for crtc in 0..planes {
        let ids: [Option<u32>; 2] = match crtc {
            0 => [Some(DRM_PLANE_ID), None],
            1 => [Some(DRM_PLANE2_ID), None],
            _ => [Some(DRM_PLANE3_ID), None],
        };
        for id in ids.into_iter().flatten() {
            if plane_supports(id, fourcc, modifier) { return true; }
        }
        for k in 0..crate::gpu_kms::overlay_count(crtc) {
            if plane_supports(OVERLAY_BASE + (crtc * crate::gpu_kms::OVERLAY_MAX + k) as u32, fourcc, modifier) { return true; }
        }
    }
    false
}

/// IN_FORMATS blobs of per-plane tables, one per distinct encoding.
static PLANE_FMT_BLOBS: Mutex<BTreeMap<Vec<u8>, u32>> = Mutex::new(BTreeMap::new());

/// IN_FORMATS blob id for `plane_id`: the plane's own table when it has one, else
/// the legacy blob (byte-identical to before).
fn plane_in_formats_blob(plane_id: u32) -> u32 {
    let Some((fmts, mods)) = plane_table(plane_id) else {
        return in_formats_blob(plane_xi(plane_id).map_or(false, |(xi, _)| xi == 2));
    };
    let buf = crate::drm_fmt::encode_in_formats(&fmts, &mods);
    let mut m = PLANE_FMT_BLOBS.lock();
    if let Some(&id) = m.get(&buf) { return id; }
    let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    BLOBS.lock().insert(id, buf.clone());
    m.insert(buf, id);
    id
}

fn in_formats_blob(no_ccs: bool) -> u32 {
    let Some(b) = crate::gpu_kms::backend() else { return 0 };
    let cache = if no_ccs { &IN_FORMATS_BLOB_NOCCS } else { &IN_FORMATS_BLOB };
    let id = cache.load(Ordering::Acquire);
    if id != 0 { return id; }
    const FORMATS: [u32; 2] = [crate::drm_fmt::XR24, crate::drm_fmt::AR24];
    let mods: Vec<(u64, u64)> = b.modifiers.iter().copied().filter(|&m| crate::i915::hw::modifier_listed(m, no_ccs)).take(8)
        .map(|m| (m, (1u64 << FORMATS.len()) - 1)).collect();
    let buf = crate::drm_fmt::encode_in_formats(&FORMATS, &mods);
    let new = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    BLOBS.lock().insert(new, buf);
    match cache.compare_exchange(0, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => new,
        Err(cur) => {
            BLOBS.lock().remove(&new);
            cur
        }
    }
}

/// Does `handle` name a BO this open may reach, of either kind? Upstream's
/// `drm_gem_object_lookup` miss, which EXECBUFFER answers -ENOENT to.
///
/// The maps are locked one at a time, never nested: they are leaves and
/// keeping them independent is what makes that true by construction.
fn bo_exists(handle: u32, open_id: u32) -> bool {
    if blob_lookup(handle, open_id).is_some() {
        return true;
    }
    dumb_lookup(handle, open_id).is_some()
}

/// Byte size of the BO `handle` names for `open_id` (page-rounded allocation
/// for dumb buffers, the blob size for blobs), or None if it names none. 0 for
/// a BO with no guest backing.
fn bo_size(handle: u32, open_id: u32) -> Option<u64> {
    if let Some(b) = blob_lookup(handle, open_id) { return Some(b.size); }
    let b = dumb_lookup(handle, open_id)?;
    dumb_token(&b).map(|(_, sz)| sz)
}

/// Size of any BO `handle` can name for `open_id`: the registered KMS backend's
/// own GEM object first (as `ext_framebuffer` resolves it), then the DRM
/// layer's blob/dumb BOs. `None`: unknown, or a backend that cannot report a
/// size (its multi-plane framebuffers are refused, never unchecked).
fn any_bo_size(handle: u32, open_id: u32) -> Option<u64> {
    if let Some(f) = crate::gpu_kms::backend().and_then(|b| b.bo_size) {
        if let Some(sz) = f(handle, open_id) { return Some(sz); }
    }
    bo_size(handle, open_id)
}

/// Linux `drm_atomic_plane_check` -> `drm_plane_has_format`: the framebuffer
/// `fb_id` (when ADDFB2 recorded its fourcc) must be in plane `plane_id`'s table.
fn fb_fits_plane(plane_id: u32, fb_id: u32) -> bool {
    let (fourcc, modifier) = {
        let d = get_drm_device();
        let g = d.lock();
        match g.get_framebuffer(DrmObjectId(fb_id)) { Some(f) => (f.fourcc, f.modifier), None => return true }
    };
    // DRM_FORMAT_MOD_INVALID on an ADDFB2 means "implicit modifier": linear here.
    let modifier = if modifier == crate::drm_fmt::MOD_INVALID { crate::drm_fmt::MOD_LINEAR } else { modifier };
    fourcc == 0 || plane_supports(plane_id, fourcc, modifier)
}

/// The fence of the work most recently submitted against `handle`, or None if
/// the handle names no BO this open may reach. `Some(0)` is the meaningful
/// answer "this BO exists and nothing has ever been submitted against it".
fn bo_fence(handle: u32, open_id: u32) -> Option<u64> {
    if let Some(b) = blob_lookup(handle, open_id) {
        return Some(b.last_fence);
    }
    dumb_lookup(handle, open_id).map(|b| b.last_fence)
}

/// Attach `fence` to `handle`. False if the BO went away between validation and
/// submission (a concurrent GEM_CLOSE), which is benign — a closed BO is one
/// nothing can wait on.
fn bo_attach_fence(handle: u32, open_id: u32, fence: u64) -> bool { bo_update_fence(handle, open_id, |_| fence) }

/// `bo_attach_fence` with the new fence made from the attached one.
fn bo_update_fence(handle: u32, open_id: u32, new: impl Fn(u64) -> u64) -> bool {
    // Resolve handle → object under the handle map, then write the fence under
    // the object map. Never both at once (see `BO LIFETIME`). The fence lives on
    // the object because a submission fences the buffer, not the name for it.
    let obj = {
        let blobs = BLOB_BUFFERS.lock();
        match blobs.get(&handle) {
            Some(h) if open_may_reach(open_id, h.owner) => Some(h.obj),
            Some(_) => return false, // exists, but not this open's
            None => None,
        }
    };
    if let Some(obj) = obj {
        return match BLOB_OBJS.lock().get_mut(&obj) {
            Some(o) => { o.last_fence = new(o.last_fence); true }
            None => false,
        };
    }
    let mut map = DUMB_BUFFERS.lock();
    if !map.get(&handle).map_or(false, |b| b.handle_live && open_may_reach(open_id, b.owner)) { return false; }
    // The fence belongs to the object: an alias writes its primary's.
    let key = dumb_primary_key(&map, handle);
    match map.get_mut(&key) {
        Some(b) => { b.last_fence = new(b.last_fence); true }
        None => false,
    }
}

// ── Reference counting (see `BO LIFETIME`) ───────────────────────────────────

/// Drop one reference on blob object `obj`, and detach `detach_ctx` from the
/// host resource on the way out — that is the dropping HANDLE's own context
/// binding, and 0 for a dmabuf-fd reference, which has no context.
///
/// Returns false if `obj` names no blob object, which lets the shared entry
/// point (`bo_release_exported`) try the dumb registry before deciding an id is
/// bogus. The decrement and the removal happen under ONE acquisition of
/// `BLOB_OBJS`, so two droppers racing cannot both observe zero and both tear
/// the resource down — a double `resource_unref` plus a double
/// `mm::buddy::free` of an order-N block is allocator corruption, which is the
/// `9be954f` class.
fn blob_unref(obj: u32, detach_ctx: u32) -> bool {
    let mut m = BLOB_OBJS.lock();
    let (res_handle, zero) = match m.get_mut(&obj) {
        Some(o) => {
            o.refs = o.refs.saturating_sub(1);
            (o.res_handle, o.refs == 0)
        }
        None => return false,
    };
    let dead = if zero { m.remove(&obj) } else { None };
    drop(m); // never hold a BO map across the device round-trip
    if let Some(o) = dead.as_ref() {
        bo_uncharge_obj(obj);
        crate::drm_offset::release(o.phys as u64);
        crate::drm_offset::release(o.map_phys);
    }

    // L1.14: a host-visible blob still mapped by some process keeps its window
    // span AND its host resource (RESOURCE_UNMAP_BLOB would pull the memory
    // out from under the mapping; UNREF must follow UNMAP). The span turns
    // into a zombie that `hostvis_reap` tears down once the last mapping goes.
    let deferred = match dead.as_ref() {
        Some(o) if o.map_phys != 0 => {
            HOSTVIS_SPANS.lock().owner_gone(o.win_off, o.res_handle)
                == crate::hostvis_core::OwnerGone::Deferred
        }
        _ => false,
    };

    // Nothing to say to the device: an fd reference (`detach_ctx == 0`) going
    // away while other references remain is pure bookkeeping. Skipping the lock
    // matters because this is now the compositor's per-frame dmabuf-close path.
    //
    // `res_handle != 0` is the second reason to say nothing, and it is the one
    // a v3d BO takes: an object with no host virtio-gpu resource has nothing to
    // unmap, detach or unref, and issuing `resource_unref(0)` would name the
    // host's resource id 0. Written as a property of the object rather than as
    // "is this v3d", because it is true of any object with no host resource and
    // stays true if another kind ever appears. Every virtgpu blob has a
    // non-zero `res_handle` (`alloc_resource_id()` starts at 16), so this
    // changes nothing on that path.
    if res_handle != 0 && (detach_ctx != 0 || dead.is_some()) {
        let mut guard = crate::vgpu::lock_sync();
        if let Some(gpu) = guard.as_mut() {
            // UNMAP before UNREF: the host holds the window sub-region on behalf
            // of a live resource, and unreferencing it first leaves the
            // subregion attached to a resource that no longer exists. The
            // detach sits between them, exactly where it sat before the object
            // and the handle were separated.
            if let Some(o) = dead.as_ref() {
                if o.map_phys != 0 && !deferred {
                    gpu.resource_unmap_blob(o.res_handle);
                }
            }
            if detach_ctx != 0 {
                gpu.ctx_detach_resource(detach_ctx, res_handle);
            }
            if dead.is_some() && !deferred {
                gpu.resource_unref(res_handle);
            }
        }
    }

    if let Some(o) = dead {
        // The window span was settled above by `owner_gone`: returned now if
        // nothing maps it (even when UNMAP_BLOB failed or the device vanished
        // — the host refuses to map over a live sub-region, so a reused offset
        // fails closed), else kept as a zombie until the last mapping goes.
        let _ = o.win_off;
        // The GPU address space, on the same "the record is what it is
        // reachable from" principle as the window reservation above: once this
        // record is gone nothing else can return the span, so it is returned
        // here, unconditionally, from the one place the object dies.
        if o.v3d_va != 0 {
            // PTEs go before the span is reusable and before the pages go back below.
            if let Some(v) = crate::v3d_class::registered() { (v.free_obj)(obj, o.v3d_va, v3d_va_len(o.v3d_va)); }
            v3d_va_free(o.v3d_va);
            // The 2D scanout resource ADDFB2 put over this BO's pages, if any:
            // released before the pages go back, so the host never holds a
            // backing that is about to be reused.
            let res = V3D_SCANOUT_RES.lock().remove(&obj);
            if let Some(r) = res {
                if let Some(gpu) = &mut crate::vgpu::lock_sync() {
                    gpu.resource_unref(r);
                }
            }
        }
        if o.phys != 0 {
            pages_free(o.phys, o.order);
        }
        let _ = o.size;
    }
    hostvis_reap();
    true
}

/// Drop one reference on the dumb BO carrying object id `obj`. Returns false if
/// no dumb record carries it. The scan is over a map that holds a handful of
/// entries (one per live scanout buffer), and it runs only on dmabuf-fd
/// release, never on a per-frame path.
fn dumb_unref_by_obj(obj: u32) -> bool {
    let mut m = DUMB_BUFFERS.lock();
    let handle = match m.iter().find(|(_, b)| b.obj == obj && b.alias_of == 0) {
        Some((h, _)) => *h,
        None => return false,
    };
    let zero = match m.get_mut(&handle) {
        Some(b) => {
            b.refs = b.refs.saturating_sub(1);
            b.refs == 0
        }
        None => return false,
    };
    let dead = if zero { m.remove(&handle) } else { None };
    drop(m);
    if let Some(b) = dead {
        if let Some((t, _)) = dumb_token(&b) { crate::drm_offset::release(t); }
        dumb_release_host_resource(b.res_id);
        dumb_free_backing(&b);
    }
    true
}

/// The host side of a dumb BO's death: the 2D resource ADDFB bound to it (or
/// the 3D resource VIRTGPU_RESOURCE_CREATE made it with) is unreferenced so
/// the host drops its backing iov and, for a 2D resource, the host-side
/// pixel copy QEMU keeps per resource — otherwise each ADDFB'd buffer that
/// died with its process cost the host a frame's worth of memory for good.
/// Called with NO BO map held (lock order: `VIRTIO_GPU` is a leaf below the
/// BO maps), and only from the zero arm of a BO's refcount, so it runs
/// exactly once per object.
///
/// Unreferencing the resource that is currently scanned out is legal — the
/// host disables that scanout — and the DRM server's VFS_CLOSE arm hands the
/// surface back to the console right after the sweep that gets here.
fn dumb_release_host_resource(res_id: u32) {
    if res_id == 0 { return; }
    crate::vgpu::unmark_host_rendered(res_id);
    if let Some(gpu) = &mut crate::vgpu::lock_sync() {
        gpu.resource_unref(res_id);
    }
}

/// **The VFS release hook.** One exporting `TmpVmo` slot has gone away; drop the
/// reference it held on BO object `obj`.
///
/// Registered as a function pointer from `servers/drm`'s `init` rather than
/// called directly, because `vfs-server` does not depend on `drivers` and must
/// not start to. It is invoked with **no tmpfs lock held** — see the lock-order
/// note on `vfs_server::set_dmabuf_release`. A null registration (headless
/// build, no DRM device) is a no-op, which is correct: nothing can have
/// exported.
///
/// Reaching neither registry is the underflow signal: an id was released twice,
/// or an id was invented. It is logged rather than ignored because the guard
/// test asserts on the absence of this line.
pub fn bo_release_exported(obj: u32) {
    if obj == 0 {
        return;
    }
    if let Some(b) = crate::gpu_uapi::backend() {
        if (b.bo_release)(obj) {
            return;
        }
    }
    if blob_unref(obj, 0) {
        return;
    }
    if dumb_unref_by_obj(obj) {
        return;
    }
    crate::pci::serial_debug("[DRM] bo refcount underflow obj=");
    crate::pci::serial_debug_hex(obj);
    crate::pci::serial_debug("\n");
}

/// Take one more reference on BO object `obj` for an in-kernel importer (the
/// V4L2 DMABUF memory of the m2m queues): the pages then outlive the exporter's
/// handle and fd until `bo_release_exported(obj)` hands the reference back.
/// `false` = no such live dumb/blob object (a GPU-backend object is not
/// refcounted here and cannot be imported).
pub fn bo_acquire_obj(obj: u32) -> bool {
    if obj == 0 { return false; }
    if let Some(o) = BLOB_OBJS.lock().get_mut(&obj) { o.refs = o.refs.saturating_add(1); return true; }
    let mut dumb = DUMB_BUFFERS.lock();
    match dumb.values_mut().find(|b| b.obj == obj && b.alias_of == 0) {
        Some(b) => { b.refs = b.refs.saturating_add(1); true }
        None => false,
    }
}

/// How many blob objects are live right now. Backs
/// `VIRTGPU_PARAM_LEANDROS_BLOB_OBJS`, which is what makes the refcount
/// assertable from userspace at all.
fn blob_obj_count() -> u32 {
    BLOB_OBJS.lock().len() as u32
}

/// Cache type the host asked us to use for the host-visible blob whose mmap
/// token covers `phys` (VIRTIO_GPU_MAP_CACHE_*), or VIRTIO_GPU_MAP_CACHE_CACHED
/// when `phys` is not inside one.
///
/// `sys_mmap`'s DynamicDevice arm asks this AFTER `handle_ioctl_mmap` has
/// validated the token, so an address this device never handed out cannot reach
/// here; answering CACHED for one is the conservative reading anyway, and is
/// exactly right for the two token spaces that carry no `map_info` at all —
/// dumb buffers and guest-backed blobs, which are guest RAM and coherent by
/// construction.
///
/// Containment, not equality, deliberately: `handle_ioctl_mmap` accepts any
/// address inside a blob's reservation so that a partial map of a large blob
/// works, and the cache type has to follow the same rule or a partial map would
/// silently come out with the wrong attributes.
///
/// LOCKING: takes BLOB_BUFFERS and nothing else, touches no user memory, and is
/// called with no other lock held — the 82d0cc3 discipline.
/// Bit 0 of a DRM_IOCTL_MMAP (0x1007) result: the GPU backend asked for an
/// uncached (WC/UC) CPU mapping of this token. Physical results are page
/// aligned, so the bit is free; servers/drm clears it and sets the hint.
pub const MMAP_RET_UNCACHED: usize = 1;

pub fn blob_map_cache_type(phys: u64) -> u32 {
    if phys == 0 { return crate::vgpu::VIRTIO_GPU_MAP_CACHE_CACHED; }
    // A GPU backend's PCI aperture (VRAM through BAR1) is never write-back.
    if crate::gpu_uapi::in_wc_range(phys) {
        return crate::vgpu::VIRTIO_GPU_MAP_CACHE_WC;
    }
    // Over the OBJECTS, not the handles: `map_phys`/`size`/`map_info` describe
    // the host mapping, which belongs to the buffer rather than to any one gem
    // handle naming it. Iterating handles would visit a shared object once per
    // handle and, once import mints a second handle, could disagree with itself.
    let blobs = BLOB_OBJS.lock();
    for b in blobs.values() {
        if b.map_phys != 0 && phys >= b.map_phys && phys - b.map_phys < b.size {
            return b.map_info & crate::vgpu::VIRTIO_GPU_MAP_CACHE_MASK;
        }
        // A v3d BO is guest RAM, so the paragraph above would call it CACHED —
        // and that is exactly the wrong answer. On real V3D the GPU is not
        // coherent with the CPU caches: upstream maps every v3d BO write-combine
        // (`v3d_bo.c` sets `pgprot_writecombine`), and Mesa relies on it, writing
        // command lists and vertex data through the mapping with no flush of its
        // own. Answering CACHED here would work under QEMU — where the "GPU"
        // is this stub and reads nothing — and then fail on the Pi in the way
        // that is hardest to see, as sporadically wrong geometry rather than as
        // an error. The stub therefore reports what the hardware needs, so the
        // mapping attributes are settled before the hardware arrives.
        //
        // Same containment test as above, and against `phys`/`size` rather than
        // `map_phys`: a v3d BO's mmap token IS its guest-physical base.
        if b.v3d_va != 0
            && b.phys != 0
            && phys >= (b.phys as u64)
            && phys - (b.phys as u64) < b.size
        {
            return crate::vgpu::VIRTIO_GPU_MAP_CACHE_WC;
        }
    }
    crate::vgpu::VIRTIO_GPU_MAP_CACHE_CACHED
}

// ── Property blobs ───────────────────────────────────────────────────────────
// Atomic modesetting passes modes (and damage clips) by blob id rather than by
// value. Blobs are opaque byte strings the client creates once and references
// from later commits, so they must outlive the ioctl that created them.
static BLOBS: Mutex<BTreeMap<u32, Vec<u8>>> = Mutex::new(BTreeMap::new());

/// Property blobs clients created. They end with their open and only it
/// destroys them; the kernel's own blobs are not in here. Lock order: before `BLOBS`.
static BLOB_OWNERS: Mutex<PropOwners> = Mutex::new(PropOwners { map: BTreeMap::new(), kept: Vec::new(), users: crate::drm_quota::Users::new() });

struct PropOwners {
    /// id -> (open, bytes, user)
    map: BTreeMap<u32, (u32, usize, u32)>,
    /// Those without an open that are still some CRTC's mode.
    kept: Vec<u32>,
    /// Bytes per user.
    users: crate::drm_quota::Users,
}

/// Take blob `id` from its creator. One that is a CRTC's current mode stays
/// readable (owner 0) until the CRTC has another, as the mode state's own
/// reference does in Linux.
fn prop_blob_drop(own: &mut PropOwners, id: u32) {
    let PropOwners { map, kept, users } = own;
    if let Some(o) = map.get_mut(&id) {
        if o.0 != 0 { o.0 = 0; kept.push(id); }
    }
    let mut blobs = BLOBS.lock();
    kept.retain(|k| {
        if CRTC_MODE_BLOB.iter().any(|b| b.load(Ordering::Relaxed) == *k) { return true; }
        if let Some((_, bytes, uid)) = map.remove(k) { users.sub(uid, bytes); }
        blobs.remove(k);
        false
    });
}

/// Bytes of property blobs one user may hold (each counts as 256 at least).
const PROP_BLOB_BYTES_PER_USER: usize = 16 << 20;
static NEXT_BLOB_ID: AtomicU32 = AtomicU32::new(0x1000);

/// True once a client has taken DRM_CLIENT_CAP_ATOMIC. The legacy handlers stay
/// live either way; this only records which contract the client is using.
static ATOMIC_CLIENT: AtomicBool = AtomicBool::new(false);

/// Whether the compositor is driving us through the atomic path.
pub fn atomic_client() -> bool {
    ATOMIC_CLIENT.load(Ordering::Relaxed)
}

/// Framebuffer id whose pixels are currently loaded into the host cursor
/// resource. A commit naming this same id needs no upload.
static LAST_CURSOR_FB: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static CURSOR_UPDATES: AtomicU64 = AtomicU64::new(0);
static CURSOR_MOVES: AtomicU64 = AtomicU64::new(0);
/// Atomic commits actually applied (TEST_ONLY validations are not counted).
static ATOMIC_COMMITS: AtomicU64 = AtomicU64::new(0);
/// TEST_ONLY validations. smithay issues these constantly while probing which
/// plane assignments are possible.
static ATOMIC_TESTS: AtomicU64 = AtomicU64::new(0);
/// Requests (test or real) that named the cursor plane at all. If this stays
/// zero the compositor never even tried the cursor plane, which is a very
/// different problem from the plane being tried and rejected.
static CURSOR_PLANE_SEEN: AtomicU64 = AtomicU64::new(0);

/// FB_DAMAGE_CLIPS accounting, all behind `DRM_STATS`.
///
/// These exist to settle a question no counter we had could answer. smithay
/// keeps a skipped plane *in* the atomic request (`build_planes` filters on
/// `!state.skip || state.config.is_some()`, and the skip branch clones the
/// previous config verbatim), so "smithay decided the primary has no damage"
/// and "smithay re-rendered the whole screen" arrive here as the same shaped
/// ioctl. What tells them apart is the clip list:
///
/// * `dmg_full` climbing at the commit rate, `dmg_px` ~ W*H per present ⇒ the
///   compositor is damaging the entire output every frame. The blocker is in
///   its own damage tracker (buffer age / element history), not in us.
/// * `dmg_rect` climbing with a small `dmg_px` ⇒ damage tracking works and this
///   change is doing its job.
/// * `dmg_skip` climbing ⇒ smithay is already skipping the primary plane and
///   the recorded premise ("smithay still flips the primary every cursor
///   frame") was an artefact of counting one flip per atomic commit.
static DAMAGE_FULL: AtomicU64 = AtomicU64::new(0);
static DAMAGE_RECT: AtomicU64 = AtomicU64::new(0);
static DAMAGE_SKIP: AtomicU64 = AtomicU64::new(0);
static DAMAGE_PX: AtomicU64 = AtomicU64::new(0);
static BLOBS_CREATED: AtomicU64 = AtomicU64::new(0);

/// Primary-plane state of the last commit we actually presented.
///
/// When smithay's damage tracker reports nothing to draw it sets
/// `plane_state.skip` and copies the *previous* frame's plane config over the
/// new one (`compositor/mod.rs:2320-2324`). The clip list lives behind an `Arc`
/// on its side, so the copy keeps the same blob id. An incoming commit whose
/// FB_ID **and** clip-blob id both match the last one we presented is therefore
/// that exact case, and there is nothing new in the framebuffer to copy.
///
/// Blob id 0 means "no clip list", which is not a fingerprint — never skip on
/// it.
static LAST_PRIMARY_FB: AtomicU32 = AtomicU32::new(0);
/// The framebuffer the last successful flip of each CRTC showed and its source offset: (fb id, x, y), 0 = none.
/// What a modeset that fails half way puts back on screen.
static SHOWN_FB: Mutex<[(u32, u32, u32); 3]> = Mutex::new([(0, 0, 0); 3]);
static LAST_PRIMARY_DAMAGE: AtomicU32 = AtomicU32::new(0);

/// Past this many clips the per-rect bookkeeping and the widening union cost
/// more than the full-surface copy they exist to avoid, so fall back to full.
const MAX_DAMAGE_RECTS: usize = 64;

// Committed crtc/connector state. Only used to decide whether an incoming
// atomic request needs ALLOW_MODESET.
static CRTC_VRR: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static CRTC_ACTIVE: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static CRTC_MODE_BLOB: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
static CONN_CRTC: AtomicU32 = AtomicU32::new(0);
/// Extra connector i -> the CRTC id it is bound to (0 = none). Lane lapdisp C1.
static EXT_CONN_CRTC: [AtomicU32; crate::gpu_kms::EXT_MAX] = [const { AtomicU32::new(0) }; crate::gpu_kms::EXT_MAX];
/// Extra pipes' planes: [pipe B, pipe C][primary, cursor] -> CRTC id (0 = unbound).
static PLANE_X_CRTC: [[AtomicU32; 2]; 2] = [const { [const { AtomicU32::new(0) }; 2] }; 2];
/// Overlay planes: the CRTC id each is bound to, its last request, alpha and blend.
static OV_CRTC: [AtomicU32; OV_TOTAL] = [const { AtomicU32::new(0) }; OV_TOTAL];
static OV_STATE: Mutex<[crate::gpu_kms::KmsOverlayReq; OV_TOTAL]> = Mutex::new([crate::gpu_kms::KmsOverlayReq::OFF; OV_TOTAL]);

/// The console owns the scanout again (VT switch away, last close): the extra
/// pipes go dark (their backend hook) and the core forgets their bindings.
/// The open that last committed a modeset on an extra pipe: only its close (or the last
/// open's, `release(0)`) tears the extra pipes down, not a probe's.
static EXT_OWNER: AtomicU32 = AtomicU32::new(0);

fn ext_extras_off() {
    if crate::gpu_kms::extra_crtcs() == 0 { return; }
    crate::gpu_kms::console_restore_extras();
    for o in OV_CRTC.iter() { o.store(0, Ordering::Relaxed); }
    *OV_STATE.lock() = [crate::gpu_kms::KmsOverlayReq::OFF; OV_TOTAL];
    EXT_OWNER.store(0, Ordering::Relaxed);
    for f in SHOWN_FB.lock().iter_mut().skip(1) { f.0 = 0; }
    for c in LAST_CURSOR_FB.iter().skip(1) { c.store(0, Ordering::Relaxed); }
    for c in CRTC_ACTIVE.iter().skip(1) { c.store(0, Ordering::Relaxed); }
    for c in CRTC_MODE_BLOB.iter().skip(1) { c.store(0, Ordering::Relaxed); }
    for c in EXT_CONN_CRTC.iter() { c.store(0, Ordering::Relaxed); }
    for pl in PLANE_X_CRTC.iter() { for c in pl.iter() { c.store(0, Ordering::Relaxed); } }
}

/// A `drm_mode_modeinfo` blob -> timing (None when malformed).
fn blob_timing(blob: u32) -> Option<crate::gpu_kms::KmsTiming> {
    let g = BLOBS.lock();
    let b = g.get(&blob)?;
    if b.len() < 32 { return None; }
    let u16at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let t = crate::gpu_kms::KmsTiming {
        clock_khz: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        h: [u16at(4), u16at(6), u16at(8), u16at(10)],
        v: [u16at(14), u16at(16), u16at(18), u16at(20)],
        flags: u32::from_le_bytes([b[28], b[29], b[30], b[31]]),
    };
    if t.h[0] == 0 || t.v[0] == 0 { None } else { Some(t) }
}

/// Would a KMS backend's hardware cursor take what `req` shows? Asked before a commit is applied, TEST_ONLY
/// included: `KmsCursor::set` can only refuse once everything else is on its way, and the client would believe
/// that its pointer is on the screen (Linux `intel_check_cursor`, `vc4_plane_atomic_check`).
fn cursor_check(c: &crate::gpu_kms::KmsCursor, req: &AtomicPlaneReq) -> Result<(), DriverError> {
    let Some(fb) = req.fb_id.filter(|&f| f != 0 && req.crtc_id != Some(0)) else { return Ok(()) };
    let d = get_drm_device();
    let g = d.lock();
    let f = g.get_framebuffer(DrmObjectId(fb)).ok_or(DriverError::InvalidParameter)?;
    // The sizes the i915 and the Pi cursor have; the image is linear and packed in 32 bit texels.
    let ok = f.width == f.height && matches!(f.width, 64 | 128 | 256) && f.width <= c.size
        && f.modifier == 0 && f.pitch >= f.width * 4 && (f.ext_fb != 0 || f.cpu_pixels().is_some());
    if ok { Ok(()) } else { Err(DriverError::InvalidParameter) }
}

/// Per extra pipe, resolved state of one atomic commit.
#[derive(Default, Clone, Copy)]
struct XState {
    conn: Option<usize>,
    old_conn: Option<usize>,
    act: u64,
    mode: u64,
    changes: bool,
    timing: Option<crate::gpu_kms::KmsTiming>,
    token: u32,
    fb: bool,
}

/// One overlay plane's worth of an atomic request.
#[derive(Default, Clone, Copy, PartialEq)]
struct OvReq {
    touched: bool,
    req: AtomicPlaneReq,
    alpha: Option<u16>,
    blend: Option<u8>,
    zpos: Option<u32>,
    rotation: Option<u8>,
    color_enc: Option<u8>,
    color_range: Option<u8>,
}

/// One plane's worth of an atomic request. Every field is `None` when the
/// commit did not mention that property — "unchanged", not "zero".
#[derive(Default, Clone, Copy, PartialEq)]
struct AtomicPlaneReq {
    crtc_id: Option<u32>,
    fb_id: Option<u32>,
    src_x: Option<Fx16>,
    src_y: Option<Fx16>,
    src_w: Option<Fx16>,
    src_h: Option<Fx16>,
    crtc_x: Option<i32>,
    crtc_y: Option<i32>,
    crtc_w: Option<u32>,
    crtc_h: Option<u32>,
    damage_blob: Option<u32>,
}

/// Decode an FB_DAMAGE_CLIPS blob into half-open source rects.
///
/// The blob is an array of `struct drm_mode_rect { __s32 x1, y1, x2, y2; }` in
/// framebuffer coordinates. `None` means "treat the whole surface as damaged" —
/// the upstream meaning of an absent clip list and the only safe answer to a
/// blob we cannot use. It is deliberately never an error: FB_DAMAGE_CLIPS is a
/// hint, and rejecting the commit over one would stall the compositor.
///
/// Takes BLOBS and nothing else, touches no user memory, and must be called
/// with the DRM device lock NOT held — the two are never nested in either
/// direction.
fn damage_rects(blob_id: u32) -> Option<Vec<(i32, i32, i32, i32)>> {
    if blob_id == 0 { return None; }
    let bytes = {
        let blobs = BLOBS.lock();
        let b = blobs.get(&blob_id)?;
        if b.is_empty() || b.len() % 16 != 0 || b.len() > MAX_DAMAGE_RECTS * 16 {
            return None;
        }
        b.clone()
    };
    let mut out = Vec::with_capacity(bytes.len() / 16);
    for c in bytes.chunks_exact(16) {
        let rd = |o: usize| i32::from_ne_bytes([c[o], c[o + 1], c[o + 2], c[o + 3]]);
        out.push((rd(0), rd(4), rd(8), rd(12)));
    }
    Some(out)
}

/// Total area of a clip list, saturating. Only used for the `DRM_STATS` line —
/// it is what says "the compositor damaged 3 000 pixels" versus "it damaged the
/// whole 1 024 000-pixel output and the clip list is decoration".
fn damage_area(rects: &[(i32, i32, i32, i32)]) -> u64 {
    let mut total = 0u64;
    for &(x1, y1, x2, y2) in rects {
        let w = (x2 as i64 - x1 as i64).max(0) as u64;
        let h = (y2 as i64 - y1 as i64).max(0) as u64;
        total = total.saturating_add(w.saturating_mul(h));
    }
    total
}

/// What backs a GEM handle for PRIME/dmabuf export.
///
/// `phys == 0` is a real and expected state, not an error: a pure
/// `BLOB_MEM_HOST3D` blob lives in HOST memory and the guest owns no pages for
/// it at all. It reaches that memory, if it ever does, through the virtio-gpu
/// shared-memory BAR window after RESOURCE_MAP_BLOB — deliberately never
/// through the direct map. An fd exported for such a BO is therefore a
/// shareable token, not a mapping; see `dmabuf_fd_new`.
#[derive(Clone, Copy)]
pub struct PrimeExport {
    /// Physical base of the contiguous buddy block backing the BO, or 0 when
    /// there are no guest pages.
    pub phys: usize,
    /// Buddy order of that block. Meaningless when `phys == 0`.
    pub order: usize,
    /// Number of 4 KiB frames from `phys` when the backing is contiguous but
    /// not a buddy block (the GPU backend's sysmem buffers); 0 = `1 << order`.
    pub pages: usize,
    /// Bytes the exported fd reports through fstat/lseek. Mesa's kms_swrast
    /// PRIME importer takes `lseek(fd, 0, SEEK_END)` as the buffer size and
    /// gives up entirely if it fails, so for a blob this is the resource's own
    /// size rather than the buddy allocation's power-of-two rounding.
    pub len: usize,
    /// **Lifetime identity of the BO, and the reference this call took on it.**
    /// The fd must remember THIS and never a gem handle: a gem handle is
    /// retired by DESTROY_DUMB/GEM_CLOSE while the fd is still open, and for a
    /// blob it is per-open, so it cannot be what keeps a buffer alive. Hand it
    /// to `vfs::dmabuf_fd_new`; if the export fails after this point, hand
    /// it to `bo_release_exported` instead. Never 0 on a successful call.
    pub obj: u32,
}

/// `pages` pages of zeroed contiguous memory for the kernel itself (the V4L2
/// m2m queues), below the physical address `limit`, as a BO object so that it can be exported as a dma-buf:
/// `(object id, physical address, buddy order)`. There is no handle on it; the
/// caller owns its one reference and gives it back with `bo_release_exported`.
/// An exported dma-buf fd or a pinned mapping keeps the pages alive after that.
pub fn kernel_buf_alloc(pages: u32, limit: usize) -> Option<(u32, usize, usize)> {
    let handle = DrmDumbBuffer::create_below(4096, pages, 8, KERNEL_OWNER, limit).ok()?.handle;
    let mut map = DUMB_BUFFERS.lock();
    let b = map.get_mut(&handle)?;
    b.handle_live = false; // its reference is the caller's now
    Some((b.obj, b.phys, b.order))
}

/// Resolve a GEM handle for PRIME/dmabuf export, of EITHER BO kind, **and take
/// one reference on the object** for the fd that is about to be built.
///
/// The PRIME intercept used to know dumb buffers only, so it
/// answered EINVAL for every Venus blob. That one gap gated `vkGetMemoryFdKHR`,
/// which Mesa's WSI calls for EVERY swapchain image on every DRM-image path
/// (`wsi_create_native_image_mem` -> `wsi_init_image_dmabuf_fd`) and once more
/// as a feature probe (`wsi_drm_check_dma_buf_sync_file_import_export`, on a
/// 4 KiB device-local allocation) — which is why offscreen rendering works
/// today while no WSI surface can be created at all.
///
/// THE REFERENCE IS TAKEN HERE, not in the VFS, because here is the only place
/// that holds the object map and can do it atomically with the resolution. The
/// caller owns it from the moment this returns `Some` and **must** either hand
/// it to `dmabuf_fd_new` (which transfers it to the `TmpVmo` slot) or
/// release it with `bo_release_exported`. That is why the name says `acquire`:
/// the old `prime_export_backing` was a pure query and this is not.
///
/// SCOPING follows the two registries' existing rules rather than inventing a
/// third: a blob is reachable only by the open that created it (`blob_lookup` /
/// `open_may_reach`), and a dumb buffer likewise. `None` means
/// "no BO this open may reach", indistinguishable from a handle that was never
/// allocated — the same answer upstream's per-`drm_file` table gives, and it
/// also covers the object having been torn down between the handle read and the
/// object read.
///
/// Copy-out to user memory happens in the syscall layer, never here; this only
/// touches the kernel-side registries, and never holds two at once.
pub fn prime_export_acquire(handle: u32, open_id: u32) -> Option<PrimeExport> {
    if let Some(b) = crate::gpu_uapi::backend() {
        if let Some(e) = (b.prime_export)(handle, open_id) {
            if e.refused() { return None; }
            return Some(PrimeExport { phys: e.phys, order: e.order, pages: e.pages, len: e.len, obj: e.obj });
        }
    }
    let obj = {
        let map = BLOB_BUFFERS.lock();
        match map.get(&handle) {
            Some(h) if open_may_reach(open_id, h.owner) => Some(h.obj),
            // A blob handle this open may not reach is a refusal outright, not
            // a fall-through to the dumb registry: the two handle spaces are
            // disjoint, so falling through could only ever mis-resolve.
            Some(_) => return None,
            None => None,
        }
    };
    if let Some(obj) = obj {
        let mut objs = BLOB_OBJS.lock();
        let o = objs.get_mut(&obj)?;
        o.refs = o.refs.saturating_add(1);
        return Some(PrimeExport { phys: o.phys, order: o.order, pages: 0, len: o.size as usize, obj });
    }
    // Dumb exports keep reporting the buddy allocation, byte-for-byte what they
    // reported before this function existed: GBM/EGL fstat the exported fd and
    // the compositor has been running against that number since 36f62d0.
    let mut dumb = DUMB_BUFFERS.lock();
    if !dumb.get(&handle).map_or(false, |b| b.handle_live && open_may_reach(open_id, b.owner)) { return None; }
    // The fd's reference is on the object (`bo_release_exported` drops it by
    // obj, on the primary), so an alias's export charges its primary.
    let key = dumb_primary_key(&dumb, handle);
    let b = dumb.get_mut(&key)?;
    // A scattered backing exports as phys 0 + `sg_pages_of_obj(obj)`: the
    // caller builds the dma-buf VMO from the page list instead of a block.
    b.refs = b.refs.saturating_add(1);
    Some(PrimeExport {
        phys: b.phys,
        order: b.order,
        pages: 0,
        len: if b.sg {
            // Lock order DUMB_BUFFERS -> DUMB_SG (nothing takes them the other way).
            DUMB_SG.lock().get(&b.obj).map(|f| f.iter().map(|&(_, o)| (1usize << o) * 4096).sum()).unwrap_or(0)
        } else { (1usize << b.order) * 4096 },
        obj: b.obj,
    })
}

/// PRIME_FD_TO_HANDLE for a **blob** object: mint a gem handle that the
/// IMPORTING open may reach, or return the one it already holds on this object.
///
/// WHY. Handles are scoped to the open that created them (`BlobHandle::owner`,
/// `open_may_reach`). PRIME_FD_TO_HANDLE used to echo the *exporter's* handle
/// across the fd, so the very next thing an importer does with it —
/// `VIRTGPU_RESOURCE_INFO`, which Mesa's Venus backend issues in
/// `virtgpu_bo_create_from_dma_buf` — resolved to "not yours" and was refused
/// as an unknown handle. Under Zink that is the compositor importing a client's
/// `zwp_linux_dmabuf_v1` buffer: cosmic-comp answered cosmic-panel's
/// `create_immed` with a protocol error and the panel died on every start.
///
/// WHAT UPSTREAM DOES, which this mirrors:
///   * `drm_gem_prime_fd_to_handle` gives each `drm_file` its own handle on the
///     shared object, and returns the *existing* handle if that file already
///     imported (or created) the object — hence the dedup scan first, which also
///     makes a self-import (Mesa re-importing its own export) answer with the
///     original handle;
///   * `virtio_gpu_gem_object_open` then sends CTX_ATTACH_RESOURCE for the
///     importer's context, because the host renderer's per-context resource
///     table is what `vkAllocateMemory` with a resource import consults — a
///     Venus context can only import a resource it has been told about.
///
/// The new handle is one reference on the object (`BO LIFETIME`), released
/// by GEM_CLOSE like any other, and it records the importer's context so the
/// close detaches exactly what this attach attached.
///
/// Returns `None` if `obj` names no live blob object: a dumb buffer
/// (`prime_import_dumb` answers for those) or one that is gone.
pub fn prime_import_blob(obj: u32, open_id: u32) -> Option<u32> {
    if let Some(b) = crate::gpu_uapi::backend() {
        if let Some(h) = (b.prime_import)(obj, open_id) {
            return Some(h);
        }
    }
    if open_id == 0 { return None; } // no identity: every handle is reachable anyway
    {
        let map = BLOB_BUFFERS.lock();
        if let Some((h, _)) = map.iter().find(|(_, h)| h.obj == obj && h.owner == open_id) {
            return Some(*h);
        }
    }
    // Take the handle's reference under ONE acquisition of the object map.
    let res_handle = {
        let mut objs = BLOB_OBJS.lock();
        let o = objs.get_mut(&obj)?;
        o.refs = o.refs.saturating_add(1);
        o.res_handle
    };
    let ctx = ctx_lookup(open_id);
    if ctx != 0 && res_handle != 0 {
        let mut guard = crate::vgpu::lock_held();
        if let Some(mut gpu) = guard.dev() {
            // Logged, not propagated — same contract as RESOURCE_CREATE_BLOB's
            // attach: upstream issues it for effect and returns 0 regardless.
            if !gpu.ctx_attach_resource(ctx, res_handle) {
                crate::pci::serial_debug("[DRM] PRIME import: CTX_ATTACH_RESOURCE refused ctx=");
                crate::pci::serial_debug_hex(ctx);
                crate::pci::serial_debug(" res=");
                crate::pci::serial_debug_hex(res_handle);
                crate::pci::serial_debug("\n");
            }
        }
    }
    let handle = NEXT_BLOB_HANDLE.fetch_add(1, Ordering::Relaxed);
    BLOB_BUFFERS.lock().insert(handle, BlobHandle { obj, owner: open_id, ctx });
    // A v3d BO: the importer's GPU page table gets the mapping (a handle = access). On failure
    // (no memory for the importer's table) the import is undone: fail closed.
    let v3d_info = BLOB_OBJS.lock().get(&obj).filter(|o| o.v3d_va != 0).map(|o| (o.v3d_va, o.phys, v3d_va_len(o.v3d_va)));
    if let Some((va, phys, size)) = v3d_info {
        if let Some(v) = crate::v3d_class::registered() {
            if (v.map_bo)(open_id, obj, va, phys as u64, size) < 0 {
                BLOB_BUFFERS.lock().remove(&handle);
                blob_unref(obj, 0);
                return None;
            }
        }
    }
    Some(handle)
}

// ── DRM sync objects ─────────────────────────────────────────────────────────
//
// A syncobj is a *named, per-drm_file container for a fence*. That indirection
// is the whole point: a client creates the handle, hands it to a submission as
// `out_sync`, and waits on it later — the fence inside is replaced each time
// the handle is submitted against. v3d's `drm_v3d_submit_cl` takes three of
// them (`in_sync_bcl`, `in_sync_rcl`, `out_sync`) and has no simulate path.
//
// THE SHORTCUT NOT TAKEN. The virtgpu out-fence eventfd in this tree is
// signalled *at creation* (former work-tracker line 3251). That is only correct because
// `VirtioGpu::submit` is a synchronous busy-spin, so every fence it hands out
// is already retired when the ioctl returns. V3D submission is asynchronous by
// construction, so a syncobj here carries a real fence id and a real,
// separately-published retirement, and nothing in this section declares a
// syncobj signalled merely because it was created or submitted against.
//
// THE FENCE MODEL, and how it stays honest with only two words of state:
//   * `fence == 0`               — NULL fence. Upstream's "no fence yet".
//   * `signaled == true`         — an explicitly signalled stub fence
//                                  (CREATE_SIGNALED / SIGNAL), or a retirement
//                                  already folded in.
//   * `fence != 0 && !signaled`  — a real pending fence, signalled iff it has
//                                  been retired.
// Retirement is published **lock-free** (`SYNCOBJ_FENCES`), not by walking the
// table, so `syncobj_retire_fence` is callable straight from
// a GPU completion ISR: a few atomic operations plus a try-wake, no lock at
// all, and therefore it cannot be the 82d0cc3 shape (a lock ordered against
// RUN_QUEUE taken with IRQs off). A watermark alone would assume that fence ids
// retire in issue order. The V3D queue lets a job overtake one whose
// dependencies are not ready, so the ids it has issued and not finished are
// kept beside the mark (`syncobj_core::SeqFences`).
//
// LOCK ORDER. `SYNCOBJS` is a leaf, exactly like `BLOB_OBJS`/`BLOB_BUFFERS`:
// nothing else is ever locked while it is held, no user memory is touched while
// it is held, and it is never held across a `VIRTIO_GPU` round trip or across
// a `yield`. The WAIT path in particular copies the caller's handle array into
// a kernel `Vec` *before* it locks anything and blocks with the lock dropped.

/// One DRM sync object, binary or timeline. Its payload — the fence or the
/// timeline chain — is `syncobj_core::Payload`, which this file never
/// interprets itself: every "is it signalled" question goes through
/// [`fence_is_done`], the one oracle that knows both fence spaces.
#[derive(Clone)]
struct SyncObj {
    /// The `open_id` that may name this syncobj — upstream gives each
    /// `drm_file` its own syncobj idr, and this is the same owner-tag
    /// flattening `BlobHandle::owner` uses, tested through the same
    /// `open_may_reach` so there is one ownership rule in this file and not
    /// two that can drift.
    owner: u32,
    /// The user it counts for (`SyncObjs::users`).
    uid: u32,
    /// Binary: NULL / a signalled stub / one fence. Timeline: the point chain.
    payload: Payload,
    /// Live references. One per handle. The second reference a
    /// `HANDLE_TO_FD`-exported sync file would hold does not exist yet (that
    /// ioctl is ENOSYS — there is no fd-minting seam inside this crate), so the
    /// count can only be 1 today. It is here so that adding fd export is a
    /// refcount change and not a lifetime redesign, which is the lesson
    /// `BO LIFETIME` above was paid for.
    refs: u32,
}

/// Syncobj handles. A namespace of its own, disjoint from GEM handles by
/// definition (upstream keeps a separate idr per `drm_file`), so this starts at
/// 1 and does not have to dodge `NEXT_BLOB_HANDLE`.
static SYNCOBJS: Mutex<SyncObjs> = Mutex::new(SyncObjs { map: BTreeMap::new(), opens: BTreeSet::new(), users: crate::drm_quota::Users::new() });

/// The sync objects by handle, those of each open, and how many each user has:
/// neither a create nor a close looks at the objects of others.
struct SyncObjs {
    map: BTreeMap<u32, SyncObj>,
    /// (open, handle)
    opens: BTreeSet<(u32, u32)>,
    users: crate::drm_quota::Users,
}

/// Objects come and go only through `syncobj_create` and `syncobj_put`.
impl ::core::ops::Deref for SyncObjs { type Target = BTreeMap<u32, SyncObj>; fn deref(&self) -> &Self::Target { &self.map } }
impl ::core::ops::DerefMut for SyncObjs { fn deref_mut(&mut self) -> &mut Self::Target { &mut self.map } }

static NEXT_SYNCOBJ_HANDLE: AtomicU32 = AtomicU32::new(1);

/// The virtio/v3d fences that have retired. Lock-free so an ISR can publish into it. The size is twice the
/// most jobs the V3D queue holds (`v3d::queue::MAX_JOBS`).
static SYNCOBJ_FENCES: SeqFences<1024> = SeqFences::new();

/// Tasks currently parked inside a syncobj wait (or any other wait on a
/// syncobj fence: `wait_fences`, VIRTGPU_WAIT).
///
/// Load-bearing for idle CPU, not diagnostic: `SIGNAL` and fence retirement
/// wake the *global* poll wait-channel, and `idletest` guards the property that
/// an idle system issues no wakes at all. Gating every wake on this counter
/// means a syncobj that nobody is waiting on costs one relaxed load and wakes
/// nothing.
static SYNCOBJ_WAITERS: AtomicUsize = AtomicUsize::new(0);

/// `SYNCOBJ_FENCES` (its epoch) as of the last wake `drm_tick` issued for it. The
/// backstop for a retirement whose `try_wake_poll` lost the RUN_QUEUE race:
/// `try_wake_poll` is allowed to defer, and unlike the flip queue there is
/// nothing that would naturally retry, so the tick does.
static SYNCOBJ_WAKE_SEEN: AtomicU64 = AtomicU64::new(0);

/// The most a single WAIT/RESET/SIGNAL may name. Upstream has no explicit cap
/// (it fails at `kmalloc_array`); a bound is cheaper than trusting a `u32`
/// count from userspace to be sane, and real callers use single digits.
const SYNCOBJ_MAX_HANDLES: u32 = 4096;

/// A timeline that nobody waits on would otherwise grow one link per signal;
/// past this many links the signalled prefix is collected on every add.
const SYNCOBJ_GC_LINKS: usize = 32;

/// THE fence oracle. A backend fence (`gpu_uapi::EXT_FENCE` set) is asked of
/// the backend — a semaphore read, lock-free, and `true` once its producer is
/// gone; every other id is a virtio/v3d fence (`SYNCOBJ_FENCES`).
pub fn fence_is_done(f: FenceId) -> bool {
    if f == 0 { return true; }
    if f & FLIP_FENCE != 0 && f & crate::gpu_uapi::EXT_FENCE == 0 { return !FLIP_FENCES.lock().pending(f); }
    if f & crate::gpu_uapi::EXT_FENCE != 0 {
        return match crate::gpu_uapi::backend() {
            Some(b) => (b.fence_done)(f),
            // A backend fence with no backend: nothing can ever retire it,
            // and nothing can be waiting on GPU work that does not exist.
            None => true,
        };
    }
    if SYNCOBJ_FENCES.is_done(f) { return true; }
    // A virtio-gpu fence (EXECBUFFER out-syncobj, FENCE_FD_IN): retired once
    // the device's in-order floor has passed it, the same test the out-fence
    // eventfds use. The v3d stub has its own id space.
    !v3d_active() && crate::vgpu::fence_done(f)
}

/// Wake syncobj waiters, if there are any. Task context (the ioctl paths).
///
/// TARGETED, NOT A HERD. Every syncobj / GPU-fence waiter parks with
/// `sched::POLL_TAG_SYNCOBJ` (`syncobj_park`), and the wake is exclusive to
/// that tag, so this wakes those waiters (plus any poller whose narrow mask
/// shares the hash bit) — not every poller in the system. It used to be
/// `wake_poll()`: on the laptop during YouTube, i915 submits and retirements
/// at ~170/s each made ~600 parked tasks Ready per wake, and RUN_QUEUE spent
/// ~2.75 CPUs spinning (lane/gpuwake).
///
/// NON-BLOCKING. The try-wake never waits on RUN_QUEUE; when it loses the
/// race the tag is queued with `request_poll_wake_tagged` and the next
/// poll-deadline tick pays it (bounded by one tick, never lost).
#[track_caller]
fn syncobj_wake() {
    if SYNCOBJ_WAITERS.load(Ordering::Relaxed) != 0 {
        if syncobj_herd() { sched::wake_poll(); return; }
        syncobj_try_wake();
    }
}

#[track_caller]
fn syncobj_try_wake() {
    if syncobj_herd() { sched::try_wake_poll(); return; }
    // Exclusive: broadcast-mask pollers cannot be waiting on a syncobj (see
    // `sched::try_wake_poll_exclusive`), so they are not woken either.
    if !sched::try_wake_poll_exclusive_key(sched::POLL_KEY_SYNCOBJ) {
        sched::request_poll_wake_key(sched::POLL_KEY_SYNCOBJ);
    }
}

/// Phase 1 of the three-phase block for a syncobj / GPU-fence waiter: the
/// SYNCOBJ tag, so only `syncobj_wake` and its kin (and signals, and the
/// deadline) wake it.
///
/// Returns after [`MAX_NAP_NS`] at the latest: the caller looks again.
fn syncobj_park(deadline: u64) {
    let mask = if syncobj_herd() { sched::POLL_TAG_ALL } else { sched::POLL_TAG_SYNCOBJ };
    sched::block_on_poll_prepare_masked(nap_end(deadline), mask);
}

/// `drm.syncobjherd=1`: the pre-lane/gpuwake behaviour, kept for A/B
/// measurement on real hardware — broadcast parks and wakes (a blocking
/// `wake_poll` from task context) and the per-tick wake while a backend is
/// registered. 0 = not read yet, 1 = off, 2 = on. One relaxed load once read;
/// the first read parses the command line (task context: the first syncobj
/// wait or wake always comes from an ioctl).
static SYNCOBJ_HERD: ::core::sync::atomic::AtomicU8 = ::core::sync::atomic::AtomicU8::new(0);

fn syncobj_herd() -> bool {
    let mut v = SYNCOBJ_HERD.load(Ordering::Relaxed);
    if v == 0 {
        v = if crate::nvidia_probe::cmdline_opt("drm.syncobjherd") == Some(1) { 2 } else { 1 };
        SYNCOBJ_HERD.store(v, Ordering::Relaxed);
    }
    v == 2
}

/// Drop one reference on `handle`, removing it at zero. Takes the map the
/// caller already holds: this is called from teardown loops and from DESTROY,
/// and re-locking inside would be a nested acquisition of a leaf lock.
fn syncobj_put(t: &mut SyncObjs, handle: u32) {
    let Some(s) = t.map.get_mut(&handle) else { return };
    s.refs = s.refs.saturating_sub(1);
    if s.refs != 0 { return; }
    let (owner, uid) = (s.owner, s.uid);
    t.map.remove(&handle);
    t.opens.remove(&(owner, handle));
    t.users.sub(uid, 1);
}

/// Copy a user array of `count` `u32` syncobj handles into kernel memory.
///
/// **Done before any lock is taken, always.** This is the exact hazard
/// `82d0cc3` records: the array is ordinary user memory and may be paged out,
/// so touching it takes a demand-paging fault, and a demand-paging fault under
/// an IRQ-off spinlock re-enters the scheduler lock and freezes every vCPU with
/// no panic. A raw (unaligned) read rather than `read_user_buf` is deliberate
/// and matches every other arm in this file: the DRM server's ioctl path runs
/// **synchronously on the caller's thread in the caller's address space**, so a
/// fault here is a normal, serviceable fault, whereas `read_user_buf` walks the
/// page tables by hand and simply fails on a non-resident page.
fn syncobj_read_handles(ptr: u64, count: u32) -> Result<Vec<u32>, DriverError> {
    if ptr == 0 || count == 0 || count > SYNCOBJ_MAX_HANDLES {
        return Err(DriverError::InvalidParameter);
    }
    let mut v = vec![0u32; count as usize];
    for i in 0..count as usize {
        v[i] = uread_user::<u32>(ptr as usize + 4 * i)?;
    }
    Ok(v)
}

/// The `u64` twin of `syncobj_read_handles` (timeline points), same rules.
fn syncobj_read_points(ptr: u64, count: u32) -> Result<Vec<u64>, DriverError> {
    if ptr == 0 || count == 0 || count > SYNCOBJ_MAX_HANDLES {
        return Err(DriverError::InvalidParameter);
    }
    let mut v = vec![0u64; count as usize];
    for i in 0..count as usize {
        v[i] = uread_user::<u64>(ptr as usize + 8 * i)?;
    }
    Ok(v)
}

/// Absolute-nanosecond timeout to an absolute tick deadline.
///
/// `None` means "do not block at all" — upstream's `drm_timeout_abs_to_jiffies`
/// returns 0 for a zero/negative timeout *and* for one already in the past, and
/// a zero timeout is documented there as "make 0 timeout mean poll".
///
/// The clock is `arch_monotonic_ns`, which is literally the same
/// `timer::monotonic_ns` that backs `sys_clock_gettime(CLOCK_MONOTONIC)` — the
/// clock userspace computed the absolute deadline from, and the clock every
/// scheduler wait deadline is expressed in (`sched::monotonic_ns`), so the
/// absolute value is the deadline: no tick conversion, no rounding. A sub-tick
/// timeout parks until the first tick at or after the instant, which is what
/// keeps it from degenerating into a busy-poll loop that never sleeps (the
/// `nanosleep` truncation-to-zero bug, `fb398c7`, is on record in this tree).
fn syncobj_deadline_ns(timeout_nsec: i64) -> Option<u64> {
    if timeout_nsec <= 0 { return None; }
    let abs = timeout_nsec as u64;
    let now = unsafe { arch_monotonic_ns() };
    if abs <= now { return None; }
    Some(abs)
}

/// One evaluation of a whole WAIT predicate.
///
/// `points` is `None` for the binary WAIT (every handle at point 0) and the
/// caller's array for TIMELINE_WAIT.
///
/// `Ok(Some(i))` — satisfied, `i` is the index of the first signalled handle
/// (upstream sets `first_signaled` to that index regardless of `WAIT_ALL`).
/// `Ok(None)`    — not yet; the caller may block.
/// `Err(..)`     — permanent refusal, exactly as upstream orders the checks:
///                 an unreachable handle is ENOENT (`drm_syncobj_array_find`),
///                 and a NULL fence / unsubmitted point without
///                 `WAIT_FOR_SUBMIT` is EINVAL.
///
/// Holds `SYNCOBJS` for the whole pass and touches no user memory inside it.
/// The second element is whether any still-pending fence belongs to the GPU
/// backend: such a wait may have no interrupt that wakes it, so the waiter
/// re-probes on a short deadline (see `wait_poll_deadline`).
fn syncobj_probe(
    handles: &[u32],
    points: Option<&[u64]>,
    open_id: u32,
    flags: u32,
) -> (Result<Option<u32>, DriverError>, bool) {
    let wait_all = flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL != 0;
    let map = SYNCOBJS.lock();
    let mut first: Option<u32> = None;
    let mut all = true;
    let mut ext = false;
    for (i, &h) in handles.iter().enumerate() {
        let s = match map.get(&h) {
            Some(s) if open_may_reach(open_id, s.owner) => s,
            // Unknown, or another open's. Indistinguishable on purpose — see
            // the note on `open_may_reach`.
            _ => return (Err(DriverError::NotFound), false),
        };
        let point = points.map_or(0, |p| p[i]);
        match s.payload.wait_state(point, flags, &fence_is_done) {
            WaitState::Signaled => {
                if first.is_none() { first = Some(i as u32); }
            }
            WaitState::Pending => {
                all = false;
                if let Lookup::Ready(f) = s.payload.lookup(point, &fence_is_done) {
                    ext |= f.pending(&fence_is_done).iter().any(|&x| x & crate::gpu_uapi::EXT_FENCE != 0);
                } else {
                    // Waiting for a submission, which a backend submit
                    // installs without touching the watermark.
                    ext |= crate::gpu_uapi::active();
                }
            }
            // Upstream refuses the whole call rather than waiting forever
            // on a container that nothing has submitted into.
            WaitState::Invalid => return (Err(DriverError::InvalidParameter), false),
        }
    }
    let r = if wait_all {
        Ok(if all { Some(first.unwrap_or(0)) } else { None })
    } else {
        Ok(first)
    };
    (r, ext)
}

/// How long a waiter whose pending fence is a GPU backend fence may sleep
/// before re-probing. The backend's non-stall interrupt normally wakes it at
/// once (`gpu_fence_irq_hint`); this is the backstop for an interrupt that is
/// not delivered, and it bounds the latency to one scheduler tick.
const EXT_FENCE_REPROBE_NS: u64 = 1_000_000;

fn wait_poll_deadline(dl: u64, ext: bool) -> u64 {
    if ext { dl.min(sched::monotonic_ns().saturating_add(EXT_FENCE_REPROBE_NS)) } else { dl }
}

/// The last fd on a card0/renderD128 open closed: destroy that open's
/// syncobjs. Called from `drm_release_open`, same shape as the blob sweep it
/// sits next to — collect the keys, then drop the references, all under one
/// acquisition of the leaf map and with no device round trip inside it.
fn syncobj_release_open(open_id: u32) {
    // A few at a time, so that a large number does not keep the lock.
    loop {
        let mut t = SYNCOBJS.lock();
        let mut dead = [0u32; 64];
        let mut n = 0;
        for &(_, h) in t.opens.range((open_id, 0)..=(open_id, u32::MAX)).take(dead.len()) { dead[n] = h; n += 1; }
        if n == 0 { return; }
        // The handle goes, and with it the one reference that is the handle's.
        for &h in &dead[..n] { t.opens.remove(&(open_id, h)); syncobj_put(&mut t, h); }
    }
}

// ── The V3D submit seam ──────────────────────────────────────────────────────
//
// These three are the entire interface a `drm_v3d_submit_cl` implementation
// needs from this section. They are `pub` and unused inside this crate today,
// which is the point: the syncobj contract is settled and testable *before* the
// GPU driver that consumes it exists, rather than being re-derived under a live
// client.

/// Read the fence a syncobj currently holds — v3d's `in_sync_bcl`/`in_sync_rcl`
/// dependency lookup. `Some(0)` means "this syncobj exists and holds no fence",
/// which is a satisfied dependency, not an error. `None` means the handle names
/// nothing this open may reach (answer ENOENT).
pub fn syncobj_fence(handle: u32, open_id: u32) -> Option<u64> {
    let map = SYNCOBJS.lock();
    let s = map.get(&handle)?;
    if !open_may_reach(open_id, s.owner) { return None; }
    Some(match s.payload.head() {
        None => 0,
        Some(f) => f.as_single(&fence_is_done),
    })
}

/// Install `fence` as a syncobj's pending fence — v3d's `out_sync` at submit
/// time. Clears any previous signalled state: the container now tracks *this*
/// submission and must not report the previous one's completion.
///
/// False if the handle names nothing this open may reach. Never declares the
/// fence retired, however fast the submission actually is.
pub fn syncobj_attach_fence(handle: u32, open_id: u32, fence: u64) -> bool {
    let mut map = SYNCOBJS.lock();
    match map.get_mut(&handle) {
        Some(s) if open_may_reach(open_id, s.owner) => {
            s.payload.replace(if fence == 0 { Fence::Signaled } else { Fence::One(fence) });
            true
        }
        _ => false,
    }
}

/// Publish "`fence` has retired", and with it every earlier one that was not announced as unfinished
/// (`v3d_alloc_fence_id`): a producer that retires in issue order need not announce any.
///
/// **Callable from a GPU completion ISR**: atomics and one non-blocking
/// wake, no lock of any kind, so it cannot take a lock ordered against
/// RUN_QUEUE with IRQs off.
///
/// The wake is targeted (`POLL_TAG_SYNCOBJ`) and non-blocking; a try-wake
/// that loses the RUN_QUEUE race is queued for the next tick.
pub fn syncobj_retire_fence(fence: u64) {
    if fence == 0 { return; }
    SYNCOBJ_FENCES.finish(fence);
    if SYNCOBJ_WAITERS.load(Ordering::Relaxed) != 0 {
        syncobj_try_wake();
    }
}

/// Tick backstop for a deferred `syncobj_retire_fence` wake. Two relaxed loads
/// and nothing else when no task is waiting, which is why it is safe to sit
/// ahead of `drm_tick`'s throttle return without touching idle CPU.
///
/// A waiter parked on a GPU-backend fence (one that retires without touching
/// the watermark) needs no tick wake: it parks with a deadline at most
/// `EXT_FENCE_REPROBE_NS` away (`wait_poll_deadline`) and re-probes on its
/// own. This used to issue an untagged wake every tick while any syncobj wait
/// was in progress with a backend registered — 100 herds a second over every
/// parked task for as long as a GL client was rendering.
fn syncobj_tick() {
    if SYNCOBJ_WAITERS.load(Ordering::Relaxed) == 0 { return; }
    let done = SYNCOBJ_FENCES.epoch()
        ^ crate::vgpu::gpu_fence_floor().load(Ordering::Relaxed).rotate_left(32)
        ^ crate::vgpu::fence_floor_epoch().load(Ordering::Relaxed).rotate_left(48)
        ^ crate::vgpu::fences_retired_ahead().rotate_left(16);
    if SYNCOBJ_WAKE_SEEN.load(Ordering::Relaxed) != done {
        SYNCOBJ_WAKE_SEEN.store(done, Ordering::Relaxed);
        syncobj_try_wake();
    } else if syncobj_herd() && crate::gpu_uapi::active() {
        sched::try_wake_poll();
    }
}

// ── The GPU-backend fence seam (gpu_uapi) ────────────────────────────────────
//
// What a driver-private submit ioctl (nouveau EXEC / VM_BIND) needs from the
// syncobj table: resolve an in-sync to the fences it stands for, install an
// out-sync, and block on fences with the same waiter accounting and wake
// protocol the WAIT ioctls use. All of them take and drop `SYNCOBJS`
// internally and never hold it across a block or a user-memory access.

/// Resolve in-sync `handle` at `point` (0 = binary) for a submission.
/// `Ok(ids)` — the fences still pending (empty: satisfied);
/// `Err(NotFound)` — no syncobj this open may reach;
/// `Err(InvalidParameter)` — nothing submitted for that point yet (upstream's
/// `drm_syncobj_find_fence` answers EINVAL without WAIT_FOR_SUBMIT).
pub fn syncobj_in_fences(handle: u32, open_id: u32, point: u64) -> Result<Vec<u64>, DriverError> {
    let map = SYNCOBJS.lock();
    let s = match map.get(&handle) {
        Some(s) if open_may_reach(open_id, s.owner) => s,
        _ => return Err(DriverError::NotFound),
    };
    match s.payload.lookup(point, &fence_is_done) {
        Lookup::NotSubmitted => Err(DriverError::InvalidParameter),
        Lookup::Ready(f) => Ok(f.pending(&fence_is_done)),
    }
}

/// Does syncobj `handle` exist for this open?
pub fn syncobj_exists(handle: u32, open_id: u32) -> bool {
    let map = SYNCOBJS.lock();
    matches!(map.get(&handle), Some(s) if open_may_reach(open_id, s.owner))
}

/// Install `fence` (0 = already signalled) on out-sync `handle`: binary
/// (`point == 0`) replaces the payload, timeline adds point `point`.
pub fn syncobj_install(handle: u32, open_id: u32, point: u64, fence: u64) -> Result<(), DriverError> {
    {
        let mut map = SYNCOBJS.lock();
        let s = match map.get_mut(&handle) {
            Some(s) if open_may_reach(open_id, s.owner) => s,
            _ => return Err(DriverError::NotFound),
        };
        let f = if fence == 0 { Fence::Signaled } else { Fence::One(fence) };
        if point == 0 {
            s.payload.replace(f);
        } else {
            s.payload.add_point(point, f);
            if s.payload.len() > SYNCOBJ_GC_LINKS { s.payload.gc(&fence_is_done); }
        }
    }
    // A waiter may be parked on "this point has been submitted"
    // (WAIT_FOR_SUBMIT / WAIT_AVAILABLE) as well as on its completion.
    syncobj_wake();
    Ok(())
}

/// Sync objects one user may hold.
const SYNCOBJS_PER_USER: usize = 1 << 17;

/// Mint a syncobj owned by `open_id` (`drm_syncobj_create` + `drm_syncobj_get_handle`), holding
/// the signalled fence when `signaled`, else the NULL fence. `None`: the user has too many.
/// Handles count up, so a stale one names nothing; after 2^32 of them the numbers still in use are skipped.
pub fn syncobj_create(open_id: u32, signaled: bool) -> Option<u32> {
    let uid = sched::ruid_of(sched::current_pid());
    loop {
        let handle = NEXT_SYNCOBJ_HANDLE.fetch_add(1, Ordering::Relaxed);
        let mut t = SYNCOBJS.lock();
        if handle == 0 || t.map.contains_key(&handle) { continue; }
        if !t.users.add(uid, 1, SYNCOBJS_PER_USER) { return None; }
        t.opens.insert((open_id, handle));
        t.map.insert(handle, SyncObj {
            owner: open_id,
            uid,
            payload: if signaled { Payload::signaled() } else { Payload::null() },
            refs: 1,
        });
        return Some(handle);
    }
}

/// Block on a whole `syncobj_core::Fence` (an EXECBUFFER FENCE_FD_IN
/// in-fence); same contract as [`wait_fences`].
pub fn wait_fence_obj(f: &Fence, deadline_ns: u64) -> Result<(), DriverError> {
    let ids = f.pending(&fence_is_done);
    wait_fences(&ids, deadline_ns)
}

/// Reset binary/timeline syncobj `handle` to the NULL fence (an EXECBUFFER
/// in-syncobj carrying VIRTGPU_EXECBUF_SYNCOBJ_RESET, as upstream's
/// `virtio_gpu_reset_syncobjs` -> `drm_syncobj_replace_fence(NULL)`).
pub fn syncobj_reset_one(handle: u32, open_id: u32) {
    let mut map = SYNCOBJS.lock();
    if let Some(s) = map.get_mut(&handle) {
        if open_may_reach(open_id, s.owner) { s.payload.reset(); }
    }
}

/// Block until every fence in `ids` has signalled, the absolute deadline
/// `deadline_ns` passes (`Err(Busy)`, answered ETIME) or a signal arrives
/// (`Err(Io)`, EINTR). Same three-phase block as the WAIT ioctls.
pub fn wait_fences(ids: &[u64], deadline_ns: u64) -> Result<(), DriverError> {
    let pending = |ids: &[u64]| ids.iter().any(|&f| !fence_is_done(f));
    if !pending(ids) { return Ok(()); }
    let t0 = sched::monotonic_ns();
    // A short spin first: a fence that is microseconds from done is cheaper
    // to catch on-CPU than to park for. Bounded by `drm.fencespin=<us>`
    // (default FENCE_SPIN_DEFAULT_US): it used to be a fixed 200 us, which on
    // i915 (no completion interrupt, retire poll every 200 us) burned the
    // whole spin on almost every video-decode wait (lane rddsys).
    use sched::sysacct as sa;
    let spin_until = t0.saturating_add(fence_spin_ns());
    sa::FENCE_WAITS.fetch_add(1, Ordering::Relaxed);
    loop {
        let now = sched::monotonic_ns();
        if !pending(ids) {
            let spun = now.saturating_sub(t0);
            sa::FENCE_SPIN_HITS.fetch_add(1, Ordering::Relaxed);
            sa::FENCE_SPIN_NS.fetch_add(spun, Ordering::Relaxed);
            sa::FENCE_SPIN_MAX_NS.fetch_max(spun, Ordering::Relaxed);
            fence_wait_note(spun, false);
            return Ok(());
        }
        if now >= spin_until { break; }
        ::core::hint::spin_loop();
    }
    let t_park = sched::monotonic_ns();
    let spun = t_park.saturating_sub(t0);
    sa::FENCE_SPIN_NS.fetch_add(spun, Ordering::Relaxed);
    sa::FENCE_SPIN_MAX_NS.fetch_max(spun, Ordering::Relaxed);
    let ext = ids.iter().any(|&f| f & crate::gpu_uapi::EXT_FENCE != 0);
    let sleeper = Sleeper::new(&SYNCOBJ_WAITERS);
    let r = loop {
        if !pending(ids) { break Ok(()); }
        if sched::monotonic_ns() >= deadline_ns { break Err(DriverError::Busy); }
        if wait_interrupted() { break Err(DriverError::Errno(4)); }
        syncobj_park(wait_poll_deadline(deadline_ns, ext));
        if !pending(ids) || sched::monotonic_ns() >= deadline_ns || wait_interrupted() {
            sched::block_on_poll_cancel();
            continue;
        }
        sched::block_on_poll_commit();
    };
    drop(sleeper);
    let t1 = sched::monotonic_ns();
    sa::FENCE_SLEEP_NS.fetch_add(t1.saturating_sub(t_park), Ordering::Relaxed);
    fence_wait_note(t1.saturating_sub(t0), true);
    r
}

/// While it lives the calling thread is one that must finish: a group kill waits
/// for it. For a thread that may wait while it holds references, which nobody
/// would give back if the kill reaped it (`Drop` does not run then).
struct MustFinish;

impl MustFinish {
    fn new() -> MustFinish { sched::ksync::must_finish_begin(); MustFinish }
}
impl Drop for MustFinish { fn drop(&mut self) { sched::ksync::must_finish_end(); } }

/// The caller holds something it must give back itself (`ksync::must_finish_begin`)
/// and its process is ending or being stopped, which waits for it.
fn must_leave() -> bool {
    sched::ksync::current_klocks() != 0 && sched::signal::stop_or_exit_pending()
}

/// Must a wait end with EINTR? A signal, or a stop, freeze or end of the process that waits for the caller ([`must_leave`]).
pub(crate) fn wait_interrupted() -> bool { sched::has_deliverable_signal() || must_leave() }

/// Longest sleep of a counted waiter ([`Sleeper`]): nobody wakes it when its process is to be stopped or frozen, so it looks
/// by itself (as a vCPU does).
const MAX_NAP_NS: u64 = 100_000_000;
pub(crate) fn nap_end(deadline: u64) -> u64 { deadline.min(sched::monotonic_ns().saturating_add(MAX_NAP_NS)) }

/// Default busy-spin budget of a GPU fence wait, us (Linux i915 busywaits
/// ~8 us before sleeping; 200 = the old fixed spin, for A/B).
const FENCE_SPIN_DEFAULT_US: u64 = 20;

/// The spin budget in ns: `drm.fencespin=<us>` read once (clamped to 10 ms).
fn fence_spin_ns() -> u64 {
    use sched::sysacct::FENCE_SPIN_US;
    let mut us = FENCE_SPIN_US.load(Ordering::Relaxed);
    if us == u64::MAX {
        us = crate::nvidia_probe::cmdline_opt("drm.fencespin").unwrap_or(FENCE_SPIN_DEFAULT_US).min(10_000);
        FENCE_SPIN_US.store(us, Ordering::Relaxed);
    }
    us * 1000
}

// Fence-wait counters (EXEC/VM_BIND in-fences, the KMS producer wait, and
// DRM_IOCTL_SYNCOBJ_WAIT / TIMELINE_WAIT — smithay's render-fence wait goes
// there through zink and NVK), read and reset by the backend's periodic
// `[nvkms] frames` line. Only waits that found a fence pending are counted.
static FW_N: AtomicU64 = AtomicU64::new(0);
static FW_NS: AtomicU64 = AtomicU64::new(0);
static FW_MAX: AtomicU64 = AtomicU64::new(0);
static FW_SLEPT: AtomicU64 = AtomicU64::new(0);
/// `gpu_fence_irq_hint` calls (the backend's completion interrupt).
static GPU_IRQ_HINTS: AtomicU64 = AtomicU64::new(0);

fn fence_wait_note(ns: u64, slept: bool) {
    FW_N.fetch_add(1, Ordering::Relaxed);
    FW_NS.fetch_add(ns, Ordering::Relaxed);
    FW_MAX.fetch_max(ns, Ordering::Relaxed);
    if slept { FW_SLEPT.fetch_add(1, Ordering::Relaxed); }
}

/// `(waits, total ns, max ns, waits that slept, GPU interrupt hints)` since
/// the last call.
pub fn fence_wait_stats_take() -> (u64, u64, u64, u64, u64) {
    let t = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
    (t(&FW_N), t(&FW_NS), t(&FW_MAX), t(&FW_SLEPT), t(&GPU_IRQ_HINTS))
}

// ── Sync-file export/import of a syncobj (sync_file.rs) ─────────────────────
//
// DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD with EXPORT_SYNC_FILE and FD_TO_HANDLE with
// IMPORT_SYNC_FILE. The fd itself is minted by the syscall layer (it owns the
// fd table, as for PRIME); these two only move fences in and out of the
// syncobj table.

/// The fence syncobj `handle` would hand to a sync file. `Err(ENOENT)` for a
/// handle this open may not reach, `Err(EINVAL)` for the NULL fence (upstream
/// `drm_syncobj_export_sync_file` -> `drm_syncobj_find_fence`).
pub fn syncobj_export_fence(handle: u32, open_id: u32) -> Result<Fence, i32> {
    let map = SYNCOBJS.lock();
    let s = match map.get(&handle) {
        Some(s) if open_may_reach(open_id, s.owner) => s,
        _ => return Err(2),
    };
    crate::sync_file_core::syncobj_export(s.payload.links(), s.payload.base(), &fence_is_done).ok_or(22)
}

/// Replace syncobj `handle`'s payload with `fence` (upstream
/// `drm_syncobj_import_sync_file_fence`: `drm_syncobj_replace_fence`, i.e.
/// binary semantics, also on a timeline syncobj).
pub fn syncobj_import_fence(handle: u32, open_id: u32, fence: Fence) -> Result<(), i32> {
    {
        let mut map = SYNCOBJS.lock();
        let s = match map.get_mut(&handle) {
            Some(s) if open_may_reach(open_id, s.owner) => s,
            _ => return Err(2),
        };
        s.payload.replace(fence);
    }
    syncobj_wake();
    Ok(())
}

/// The backend's completion interrupt fired (or anything else that may have
/// retired a backend fence): wake syncobj waiters. ISR-safe — one relaxed
/// load and a non-blocking, SYNCOBJ-tagged try-wake (queued for the next tick
/// if RUN_QUEUE is contended), no lock.
pub fn gpu_fence_irq_hint() {
    GPU_IRQ_HINTS.fetch_add(1, Ordering::Relaxed);
    if SYNCOBJ_WAITERS.load(Ordering::Relaxed) != 0 {
        syncobj_try_wake();
    }
}

// ── V3D (Broadcom VideoCore VI/VII 3D core) ──────────────────────────────────
//
// WHY THIS EXISTS. The Raspberry Pi 5's GPU is a `v3d` DRM device, and Mesa's
// `v3d` gallium driver talks to it through the UAPI below and nothing else.
// QEMU models no V3D on any machine type, so none of this can be exercised
// against a device — but roughly half of it is pure DECODE (request codes,
// struct layouts, parameter values, handle/VA bookkeeping, the Mesa loader
// handshake), and that half is exactly the half that is expensive to debug with
// a Pi on the desk. The stub backend below closes it under QEMU.
//
// WHAT IS REAL AND WHAT IS STUBBED, stated once so nothing here is mistaken for
// a driver:
//   REAL — GET_PARAM (fixed, self-consistent V3D 7.1 identity), CREATE_BO
//          (buddy-backed guest pages + a GPU VA), MMAP_BO, GET_BO_OFFSET,
//          WAIT_BO, GEM_CLOSE, and SUBMIT_CL's *decode*: BO-list validation,
//          in-sync resolution, fence allocation, out-sync attach, deferred
//          retirement.
//   STUBBED — there is no GPU. SUBMIT_CL executes nothing; the command lists
//          are not even read. SUBMIT_TFU / SUBMIT_CSD / PERFMON_* are ENOSYS.
//
// REQUEST CODES ARE DERIVED, NOT GUESSED — this file's convention (see the
// syncobj block above; the two codes that were ever guessed cost real
// sessions). `_IOC(dir, type, nr, size) = dir<<30 | size<<16 | type<<8 | nr`,
// DRM's type is 'd' = 0x64, `nr = DRM_COMMAND_BASE (0x40) + index`, _IOWR is
// dir 3 => 0xC000_0000 and _IOW is dir 1 => 0x4000_0000. Struct sizes are from
// Mesa's vendored `include/drm-uapi/v3d_drm.h` and were checked by compiling
// that header's declarations and printing `sizeof`, not by eye:
//
//  idx  nr    ioctl                struct / fields                       size  code
//  ───  ────  ───────────────────  ────────────────────────────────────  ────  ──────────
//  0x00 0x40  SUBMIT_CL            10*u32 (bcl/rcl/sync/qma/qms/qts),
//                                  u64 bo_handles, 4*u32, u64 exts        72   0xC0486440
//  0x01 0x41  WAIT_BO              u32 handle, u32 pad, u64 timeout_ns    16   0xC0106441
//  0x02 0x42  CREATE_BO            u32 size, flags, handle, offset        16   0xC0106442
//  0x03 0x43  MMAP_BO              u32 handle, u32 flags, u64 offset      16   0xC0106443
//  0x04 0x44  GET_PARAM            u32 param, u32 pad, u64 value          16   0xC0106444
//  0x05 0x45  GET_BO_OFFSET        u32 handle, u32 offset                  8   0xC0086445
//  0x06 0x46  SUBMIT_TFU (_IOW)    7*u32, u32 coef[4], u32 bo_handles[4],
//                                  3*u32, u64 exts, {u32 ioc, u32 pad}    88   0x40586446
//  0x07 0x47  SUBMIT_CSD (_IOW)    u32 cfg[7], u32 coef[4], (pad 4),
//                                  u64 bo_handles, 4*u32, u64 exts, 2*u32 88   0x40586447
//  0x08 0x48  PERFMON_CREATE       u32 id, u32 ncounters, u8 c[32]        40   0xC0286448
//  0x09 0x49  PERFMON_DESTROY      u32 id                                  4   0xC0046449
//  0x0a 0x4a  PERFMON_GET_VALUES   u32 id, u32 pad, u64 values_ptr        16   0xC010644A
//  0x0b 0x4b  SUBMIT_CPU (_IOW)    u64 bo_handles, 2*u32, u64 exts        24   0x4018644B
//  0x0c 0x4c  PERFMON_GET_COUNTER  u8 counter + name[64] + category[32]
//                                  + description[256] + reserved[7]      360   0xC168644C
//  0x0d 0x4d  PERFMON_SET_GLOBAL   u32 flags, u32 id            (_IOW)     8   0x4008644D
//
// Two of those sizes are the ones eyeballing gets wrong, so they are called
// out: SUBMIT_CSD has **four bytes of tail padding after `coef[4]`** to align
// the `u64 bo_handles` that follows (44 -> 48), and PERFMON_GET_COUNTER is a
// byte-aligned 360, not a rounded 368.
const DRM_IOCTL_V3D_SUBMIT_CL: u32 = 0xC0486440;
const DRM_IOCTL_V3D_WAIT_BO: u32 = 0xC0106441;
const DRM_IOCTL_V3D_CREATE_BO: u32 = 0xC0106442;
const DRM_IOCTL_V3D_MMAP_BO: u32 = 0xC0106443;
const DRM_IOCTL_V3D_GET_PARAM: u32 = 0xC0106444;
const DRM_IOCTL_V3D_GET_BO_OFFSET: u32 = 0xC0086445;
const DRM_IOCTL_V3D_SUBMIT_TFU: u32 = 0x40586446;
const DRM_IOCTL_V3D_SUBMIT_CSD: u32 = 0x40586447;
const DRM_IOCTL_V3D_PERFMON_CREATE: u32 = 0xC0286448;
const DRM_IOCTL_V3D_PERFMON_DESTROY: u32 = 0xC0046449;
const DRM_IOCTL_V3D_PERFMON_GET_VALUES: u32 = 0xC010644A;
const DRM_IOCTL_V3D_SUBMIT_CPU: u32 = 0x4018644B;
const DRM_IOCTL_V3D_PERFMON_GET_COUNTER: u32 = 0xC168644C;
const DRM_IOCTL_V3D_PERFMON_SET_GLOBAL: u32 = 0x4008644D;

/// True for every `DRM_IOCTL_V3D_*` request code. Derived from the encoded `nr`
/// (0x40..0x4D on DRM's type 'd') rather than from a hand-kept list, exactly as
/// `is_syncobj_ioctl` is, so a code added above cannot be forgotten here.
///
/// Used by the DRM server to pick the v3d errno table. `nr` alone is not enough
/// to identify a driver-private ioctl in general — `DRM_COMMAND_BASE + n` means
/// something different for every driver — but this device answers exactly one
/// driver ABI at a time, and the whole 0x40+ block is v3d's while the v3d
/// backend is active and virtgpu's otherwise. `virtgpu`'s codes are 0x40..0x4C
/// too, so the backend flag is what disambiguates, not the number.
pub fn is_v3d_ioctl(cmd: u32) -> bool {
    if !v3d_active() { return false; }
    if (cmd >> 8) & 0xFF != 0x64 { return false; }
    matches!(cmd & 0xFF, 0x40..=0x4D)
}

// `enum drm_v3d_param` — the ordinal IS the wire value, so these are written as
// the ordinals they are. 0x00..0x0C are the block this driver answers; 0x0D
// (MAX_PERF_COUNTERS), 0x0E (SUPPORTS_SUPER_PAGES), 0x0F (GLOBAL_RESET_COUNTER)
// and 0x10 (CONTEXT_RESET_COUNTER) were appended by later kernels and are
// answered too, because `v3d_get_device_info` reads two of them.
const V3D_PARAM_UIFCFG: u32 = 0;
const V3D_PARAM_HUB_IDENT1: u32 = 1;
const V3D_PARAM_HUB_IDENT2: u32 = 2;
const V3D_PARAM_HUB_IDENT3: u32 = 3;
const V3D_PARAM_CORE0_IDENT0: u32 = 4;
const V3D_PARAM_CORE0_IDENT1: u32 = 5;
const V3D_PARAM_CORE0_IDENT2: u32 = 6;
const V3D_PARAM_SUPPORTS_TFU: u32 = 7;
const V3D_PARAM_SUPPORTS_CSD: u32 = 8;
const V3D_PARAM_SUPPORTS_CACHE_FLUSH: u32 = 9;
const V3D_PARAM_SUPPORTS_PERFMON: u32 = 10;
const V3D_PARAM_SUPPORTS_MULTISYNC_EXT: u32 = 11;
const V3D_PARAM_SUPPORTS_CPU_QUEUE: u32 = 12;
const V3D_PARAM_MAX_PERF_COUNTERS: u32 = 13;
const V3D_PARAM_SUPPORTS_SUPER_PAGES: u32 = 14;
const V3D_PARAM_GLOBAL_RESET_COUNTER: u32 = 15;
const V3D_PARAM_CONTEXT_RESET_COUNTER: u32 = 16;

// THE IDENTITY. Mesa decodes these three registers and refuses any version it
// does not compile support for, so they are not decoration — they select the
// code path for every shader Mesa will ever emit against this device
// (`v3d_device_info.c:32`, `v3d_screen.c:796`):
//
//   ver         = ((IDENT0 >> 24) & 0xff) * 10 + (IDENT1 & 0xf)
//   vpm_size    = ((IDENT1 >> 28) & 0xf) * 8192
//   qpu_count   = ((IDENT1 >> 4) & 0xf) * ((IDENT1 >> 8) & 0xf)   // nslc * qups
//   rev         =  (HUB_IDENT3 >> 8)  & 0xff
//   compat_rev  =  (HUB_IDENT3 >> 16) & 0xff
//
// and `ver` must come out 42 or 71 — anything else is
// "V3D %d.%d not supported by this version of Mesa" and a NULL screen. The Pi 5
// is 7.1, so:
//
//   IDENT0 = 0x07443356 -> major 7. The low three bytes are the core's ASCII
//            tag, 'V' 0x56, '3' 0x33, 'D' 0x44, in ascending byte order exactly
//            as the hardware lays it out. Nothing in Mesa reads them; they are
//            written truthfully rather than zeroed so a serial dump of this
//            register looks like the register it claims to be.
//   IDENT1 = 0x20000421 -> minor 1 (=> ver 71), nslc 2, qups 4 => 8 QPUs,
//            VPM nibble 2 => 16384 bytes. 8 QPUs is the documented Pi 4/Pi 5
//            core width; VPM 16 KiB is the V3D 4.x/7.x figure. Both feed real
//            arithmetic in the compiler (`vir.c:2454` asserts vpm_size > 0 and
//            divides by a sector size; `v3d_program.c:542` sizes the spill BO
//            as qpu_count * 4 * ...), so a zero in either is a divide-by-zero
//            or a zero-sized allocation later, not a cosmetic wrong number.
//   HUB_IDENT3 = 0x00040600 -> rev 6, compat_rev 4. Not arbitrary: Mesa's
//            `v3d_device_info.h:105` branches on exactly `rev == 6 &&
//            compat_rev >= 4`, which is a real silicon point, and several
//            workarounds key on `ver == 71 && rev < 6`. Claiming rev 6 selects
//            the same paths a Pi 5 does, which is the whole point of a stub
//            that exists to de-risk the hardware phase.
const V3D_IDENT0: u64 = 0x0744_3356;
const V3D_IDENT1: u64 = 0x2000_0421;
const V3D_HUB_IDENT3: u64 = 0x0004_0600;
/// What a BCM2712 reports: TVER 7 [3:0], REV 1 [7:4] (ver 71), NCORES 1
/// [11:8], WITH_TFU bit 17 (Linux `v3d_regs.h` layout; the old 0x0700_0101
/// decoded as "V3D 1.0"). Read by Linux's debugfs and by nothing in Mesa;
/// answered rather than refused so a probe of the whole param block does not
/// have to special-case which ids exist. The real driver forwards the register.
const V3D_HUB_IDENT1: u64 = 0x0002_0117;

/// **Zero on purpose, and load-bearing.** `v3d_get_device_info` stores this in
/// `devinfo->max_perfcnt`, and `v3dx_counter.c:41` then reads the performance
/// counter *descriptions* one of two ways: through
/// `DRM_IOCTL_V3D_PERFMON_GET_COUNTER` when `max_perfcnt` is non-zero, and from
/// Mesa's own compiled-in table when it is zero. `v3d_perfcntrs_init` runs
/// during `v3d_screen_create` and a NULL return there is a hard `goto fail`, so
/// advertising a non-zero count while PERFMON_GET_COUNTER answers ENOSYS would
/// fail screen creation outright. Zero is also the truth: there are no counters.
const V3D_MAX_PERF_COUNTERS: u64 = 0;

// ── Backend selection ────────────────────────────────────────────────────────
//
// THE CONSTRAINT. On a QEMU/virtio build every byte of today's behaviour must
// be unchanged unless the v3d backend is explicitly asked for — the same node
// answers virtgpu (Venus, virgl, Zink) and its `DRM_IOCTL_VERSION` identity is
// what Mesa's loader picks a driver by, so a backend that guessed wrong would
// silently swap the whole userspace stack.
//
// THE MECHANISM: one atomic, default off, armed through
// `DRM_IOCTL_SET_CLIENT_CAP` with a private capability id.
//
// Why SET_CLIENT_CAP and not a new ioctl: it is an *existing* entry point that
// already exists to let a client declare which contract it wants (that is
// literally what DRM_CLIENT_CAP_ATOMIC does here), it is reachable from
// userspace with no new plumbing, its handler already ignores unknown ids so
// adding one cannot break an existing caller, and it needs no edit to
// `drivers/src/lib.rs` (owned by another lane). A cargo feature was rejected
// for the opposite reason: it cannot be toggled inside one boot, so the
// A/B evidence this lane exists to produce — virtgpu behaviour and v3d
// behaviour from the same image — would need two builds and two boots.
//
// Why nothing auto-detects: the honest auto-rule is "this is a Pi 5", and this
// crate has no board identity that is not owned by another lane right now.
// "There is no virtio-GPU" is a tempting proxy and a wrong one — it is also
// true of every headless QEMU run. When the real Pi 5 v3d driver lands it
// should call `v3d_set_enabled(true)` from its own probe; that is one line and
// it belongs to the code that actually found the hardware.
//
// SCOPE: device-global, not per-open, deliberately. `DRM_IOCTL_VERSION` has no
// open identity to key on at the seam that answers it for the render node
// (`servers/drm/src/lib.rs`), and the whole point of the flag is to change the
// identity Mesa reads *before* it has created anything. Arming it is a
// statement about the device, so it reads as one.
const DRM_CLIENT_CAP_LEANDROS_V3D: u64 = 0x1000_0003;

static V3D_ENABLED: AtomicBool = AtomicBool::new(false);

/// v3d request codes already reported by the first-of-each-kind trace in
/// `v3d_dispatch`. Its own set, separate from `UNKNOWN_IOCTLS`: that one is a
/// 32-entry cap shared with every unimplemented ioctl in the driver, and a
/// noisy boot could evict the v3d entries from it.
static V3D_FIRST_SEEN: Mutex<NoteSet> = Mutex::new(NoteSet::new());

/// Is the v3d backend the one answering for this device right now?
#[inline]
pub fn v3d_active() -> bool {
    V3D_ENABLED.load(Ordering::Relaxed)
}

/// Arm or disarm the v3d backend. Called from `SET_CLIENT_CAP`, and intended to
/// be called from a real Pi 5 GPU probe once one exists.
pub fn v3d_set_enabled(on: bool) {
    // A real, probed V3D stays armed: the QEMU guard (`drmsmoke --arm-v3d`) always
    // disarms when it finishes, and on a Pi that would silently drop every later
    // Mesa client to software.
    if !on && V3D_HW_ARMED.load(Ordering::Relaxed) {
        return;
    }
    V3D_ENABLED.store(on, Ordering::Relaxed);
}

/// The open that armed the backend through `SET_CLIENT_CAP`, 0 for none.
static V3D_ARMED_BY: AtomicU32 = AtomicU32::new(0);

/// The client's switch. The flag is the whole device's, so changing it takes
/// CAP_SYS_ADMIN, or the open that armed it. Asking for what is already so, or
/// for a real GPU to be disarmed (ignored), changes nothing and is allowed.
fn v3d_switch(on: bool, open_id: u32) -> Result<(), DriverError> {
    if on == v3d_active() || (!on && v3d_hw_armed()) { return Ok(()); }
    let owner = !on && open_id != 0 && V3D_ARMED_BY.load(Ordering::Relaxed) == open_id;
    if !owner && !sched::caps::host_capable(sched::caps::CAP_SYS_ADMIN) { return Err(DriverError::Access); }
    V3D_ARMED_BY.store(if on { open_id } else { 0 }, Ordering::Relaxed);
    v3d_set_enabled(on);
    Ok(())
}

/// Set once by the Pi 5 probe (`v3d::hw::probe_boot`, phase F) when the real GPU's MMU and
/// CL queue are up. Never set on QEMU virt: that probe is `rpi5`-only.
static V3D_HW_ARMED: AtomicBool = AtomicBool::new(false);

/// Arm the v3d backend for real hardware, latched for the rest of the boot.
pub fn v3d_arm_hw() {
    V3D_HW_ARMED.store(true, Ordering::Relaxed);
    V3D_ENABLED.store(true, Ordering::Relaxed);
}

/// Was the backend armed by the hardware probe (as opposed to the QEMU client cap)?
pub fn v3d_hw_armed() -> bool {
    V3D_HW_ARMED.load(Ordering::Relaxed)
}

// ── GPU virtual address space ────────────────────────────────────────────────
//
// Every v3d BO has an address in the GPU's own 32-bit space, handed back by
// CREATE_BO (`offset`) and re-readable with GET_BO_OFFSET. It is NOT the CPU
// mmap token — MMAP_BO answers that separately — and on real hardware it is
// what the MMU page tables are keyed by. Mesa bakes it straight into command
// lists and shader uniforms, so it has to be stable for the life of the handle.
//
// Same shape as `hostvis_alloc` above (first-fit over a `BTreeMap<u64, u64>` of
// live spans in a bounded window) and for the same reason: a real allocator
// rather than a bump pointer, so a client that churns BOs reuses low addresses
// instead of walking off the end of the window.
//
// GRAIN 4 KiB — the V3D MMU's page size, so every BO starts on a page the MMU
// can map independently.
// WINDOW 0x1000 .. 0x1_0000_0000 — the full 32-bit space **minus page zero**.
// `drm_v3d_create_bo.offset` is a u32, so the top is exclusive and the largest
// address this can hand out is 0xFFFF_F000, which still fits. Leaving page 0
// out is what makes a null GPU pointer invalid, and it is also what upstream
// promises in the UAPI header: "This offset value will always be nonzero, since
// various HW units treat 0 specially."
//
// LOCK ORDER: a leaf, exactly like HOSTVIS_SPANS. Never held across a device
// round-trip, across another BO map, or across any access to user memory.
const V3D_VA_GRAIN: u64 = 4096;
const V3D_VA_BASE: u64 = 0x1000;
const V3D_VA_TOP: u64 = 0x1_0000_0000;

static V3D_VA_SPANS: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());
/// High-water marks for `v3d_va_stats_text` (spans and bytes live at once).
static V3D_VA_PEAK_SPANS: AtomicUsize = AtomicUsize::new(0);
static V3D_VA_PEAK_BYTES: AtomicU64 = AtomicU64::new(0);
/// CREATE_BO calls that failed for lack of memory or address space (ENOMEM).
static V3D_CREATE_BO_NOMEM: AtomicU64 = AtomicU64::new(0);

/// Length of the VA reservation starting at `va` (0 when there is none).
fn v3d_va_len(va: u64) -> u64 { V3D_VA_SPANS.lock().get(&va).copied().unwrap_or(0) }

/// `v3d_va:` line for /proc/drm/fence_stats: live BOs (spans), VA bytes, peaks.
pub fn v3d_va_stats_text(s: &mut alloc::string::String) {
    use ::core::fmt::Write;
    use ::core::sync::atomic::Ordering::Relaxed;
    let (n, bytes) = { let g = V3D_VA_SPANS.lock(); (g.len(), g.values().sum::<u64>()) };
    let _ = writeln!(s, "v3d_va: spans={} bytes={} peak_spans={} peak_bytes={} create_bo_nomem={}",
        n, bytes, V3D_VA_PEAK_SPANS.load(Relaxed), V3D_VA_PEAK_BYTES.load(Relaxed),
        V3D_CREATE_BO_NOMEM.load(Relaxed));
}

/// Reserve `bytes` of GPU address space. Returns the base address, or None when
/// the window (or the span table) is full.
fn v3d_va_alloc(bytes: u64) -> Option<u64> {
    if bytes == 0 { return None; }
    let need = crate::v3d_va_core::round_up(bytes, V3D_VA_GRAIN)?;
    let mut spans = V3D_VA_SPANS.lock();
    // First fit, ascending, from V3D_VA_BASE: page 0 is never a candidate (see above).
    let cursor = crate::v3d_va_core::first_fit(&spans, need, V3D_VA_BASE, V3D_VA_TOP)?;
    spans.insert(cursor, need);
    let n = spans.len();
    let total: u64 = spans.values().sum();
    drop(spans);
    V3D_VA_PEAK_SPANS.fetch_max(n, Ordering::Relaxed);
    V3D_VA_PEAK_BYTES.fetch_max(total, Ordering::Relaxed);
    Some(cursor)
}

/// GPU VA of a PRIME-imported dumb buffer, keyed by object id: v3dv's WSI path
/// creates its swapchain images as dumb BOs, exports them, and imports them back
/// on the render node, where GET_BO_OFFSET must answer a GPU address for them.
static V3D_DUMB_VA: Mutex<BTreeMap<u32, (u64, u64)>> = Mutex::new(BTreeMap::new());

/// Map a contiguous dumb buffer into the GPU address space (once per object).
/// Returns (va, phys, bytes).
fn v3d_dumb_va(handle: u32, open_id: u32) -> Option<(u64, usize, u64)> {
    let b = dumb_lookup(handle, open_id)?;
    if b.sg || b.phys == 0 { return None; }
    let bytes = ((1usize << b.order) * 4096) as u64;
    // One VA per object (global namespace); the object is mapped into the CALLER's page table
    // (idempotent per (object, open) in the driver).
    let existing = V3D_DUMB_VA.lock().get(&b.obj).map(|&(va, _)| va);
    let va = match existing {
        Some(va) => va,
        None => {
            let nva = v3d_va_alloc(bytes)?;
            let mut m = V3D_DUMB_VA.lock();
            match m.get(&b.obj) {
                Some(&(va2, _)) => { drop(m); v3d_va_free(nva); va2 }
                None => { m.insert(b.obj, (nva, bytes)); nva }
            }
        }
    };
    if let Some(v) = crate::v3d_class::registered() {
        if (v.map_bo)(open_id, b.obj, va, b.phys as u64, bytes) < 0 { return None; }
    }
    Some((va, b.phys, bytes))
}

fn v3d_dumb_va_release(obj: u32) {
    let e = V3D_DUMB_VA.lock().remove(&obj);
    if let Some((va, bytes)) = e {
        if let Some(v) = crate::v3d_class::registered() { (v.free_obj)(obj, va, bytes); }
        v3d_va_free(va);
    }
}

/// Release a reservation previously returned by `v3d_va_alloc`.
fn v3d_va_free(va: u64) {
    if va == 0 { return; }
    V3D_VA_SPANS.lock().remove(&va);
}

// ── The stub submit queue ────────────────────────────────────────────────────
//
// THE THING THIS EXISTS NOT TO DO. former work-tracker line 3251 records that virtgpu signals
// its EXECBUFFER out-fence at *creation* time. That is defensible there only
// because `VirtioGpu::submit` is a synchronous busy-spin, so the work really is
// finished before the ioctl returns. It is not defensible here and it is not
// what this does: a stub that retires its fence inside the submit ioctl exposes
// a fence that is never once observably outstanding, and every consumer built
// against it — Mesa's `v3d_fence`, WAIT_BO, SYNCOBJ_WAIT — gets tested against
// a shape that real hardware will not have. The asynchrony is most of what
// there is to get right, so the stub models it.
//
// HOW IT DEFERS. `drm_tick` is already registered as a 100 Hz scheduler tick
// hook (`servers/drm`'s `init`) and is already the thing that paces page-flip
// completions for exactly this reason. A submitted fence is queued here with a
// due time (`V3D_STUB_LATENCY_NS`) and retired by the tick hook, so it is
// outstanding for at least 10 ms and userspace can observe it as outstanding.
// The tick hook is the closest structural analogue this kernel has to the GPU
// completion interrupt that will replace it: it runs in interrupt-driven
// context, it is not the submitting thread, and it retires in issue order.
//
// IN-ORDER, WHICH THE WATERMARK REQUIRES. `syncobj_retire_fence` publishes a
// high-water mark, so fence ids must be per-queue monotonic and must retire in
// issue order or a later fence would signal earlier ones that have not
// finished. One queue, one counter, one FIFO, drained from the front only —
// and `V3D_FENCE_NEXT` is never reused within a boot, so a stale id resolves to
// "long since retired" rather than to somebody else's work.
//
// IDLE COST. `V3D_INFLIGHT_N` is the reason `drm_tick` can consult this with a
// single relaxed load when nothing is in flight. `idletest` asserts that an
// idle system issues no wakes at all, and taking a `Mutex` per tick to discover
// an empty queue would put a lock acquisition on the idle path for no reason.
/// The least time a stub submission stays outstanding.
///
/// Counted on the monotonic clock, not in `sched::ticks()`: that counter moves
/// only in the boot CPU's timer interrupt. While the host holds that CPU up it
/// stands still, then jumps, so a due tick taken from the old value has passed
/// at once and the fence retired right behind its submit. The tick hook finds
/// the fence due at the first tick after this time: 10 to 20 ms.
const V3D_STUB_LATENCY_NS: u64 = 10_000_000;

/// Next fence id. Monotonic, never reused, starts at 1 because 0 is
/// "no fence" everywhere in this file.
static V3D_FENCE_NEXT: AtomicU64 = AtomicU64::new(1);

/// (fence, due time in monotonic ns), oldest first. Drained only from the front.
static V3D_INFLIGHT: Mutex<VecDeque<(u64, u64)>> = Mutex::new(VecDeque::new());

/// `V3D_INFLIGHT.len()`, readable without the lock. See IDLE COST above.
static V3D_INFLIGHT_N: AtomicUsize = AtomicUsize::new(0);

/// Bound on outstanding stub submissions. A client that submits faster than the
/// tick retires would otherwise grow the queue without limit; refusing at the
/// cap is the same back-pressure a real ring gives.
const MAX_V3D_INFLIGHT: usize = 256;

/// Allocate a fence id and queue it for deferred retirement. None when too much
/// is already outstanding (answer EBUSY).
fn v3d_submit_fence() -> Option<u64> {
    let mut q = V3D_INFLIGHT.lock();
    if q.len() >= MAX_V3D_INFLIGHT { return None; }
    let fence = V3D_FENCE_NEXT.fetch_add(1, Ordering::Relaxed);
    q.push_back((fence, sched::monotonic_ns() + V3D_STUB_LATENCY_NS));
    V3D_INFLIGHT_N.store(q.len(), Ordering::Relaxed);
    Some(fence)
}

/// Retire every stub submission whose deferral has elapsed. Called from
/// `drm_tick`; the stand-in for a GPU completion ISR.
///
/// Retires strictly from the front, so the watermark
/// `syncobj_retire_fence` publishes never skips an unfinished fence. The `>=`
/// comparison is on the monotonic clock, and the queue is short, so this
/// is a couple of compares per tick in the worst case.
fn v3d_tick() {
    // Real V3D (Pi 5): polled IRQ fallback, hang timer, dependency re-checks.
    if let Some(v) = crate::v3d_class::ops() { (v.tick)(); }
    if V3D_INFLIGHT_N.load(Ordering::Relaxed) == 0 { return; }
    let now = sched::monotonic_ns();
    let mut highest = 0u64;
    {
        // try_lock, not lock: this runs in tick context and a submitting thread
        // may hold the queue. Missing a tick costs 10 ms of extra latency on a
        // stub; spinning in a tick hook costs the machine.
        let mut q = match V3D_INFLIGHT.try_lock() { Some(g) => g, None => return };
        while let Some(&(fence, due)) = q.front() {
            if now < due { break; }
            q.pop_front();
            highest = fence;
        }
        V3D_INFLIGHT_N.store(q.len(), Ordering::Relaxed);
    }
    // Outside the lock: `syncobj_retire_fence` wakes pollers, and a wake taken
    // under a leaf lock held in tick context is the 82d0cc3 ordering hazard.
    // One call with the highest id retires everything below it — that is what a
    // watermark means — so a burst costs one wake, not one per fence.
    if highest != 0 { syncobj_retire_fence(highest); }
}

/// Has `fence` retired? Reads the same `SYNCOBJ_FENCES` as `fence_is_done`, so
/// WAIT_BO and SYNCOBJ_WAIT can never disagree about one fence.
fn v3d_fence_done(fence: u64) -> bool {
    SYNCOBJ_FENCES.is_done(fence)
}

/// A v3d BO pinned for scanout by a KMS backend (`v3d_scanout`).
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "v3d-core"))]
pub struct V3dScanoutBo {
    pub obj: u32,
    pub phys: u64,
    pub size: u64,
    /// Ordinary (cacheable) memory the CPU may have written, not a GPU buffer.
    pub dumb: bool,
}

/// Take a framebuffer reference on the v3d BO `handle` names (None: not a v3d BO this open may
/// reach). The reference keeps the pages alive past GEM_CLOSE until `v3d_scanout_unref`.
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "v3d-core"))]
pub fn v3d_scanout_ref(handle: u32, open_id: u32) -> Option<V3dScanoutBo> {
    let b = blob_lookup(handle, open_id)?;
    if b.v3d_va == 0 || b.phys == 0 { return None; }
    let obj = fb_bo_ref(handle, open_id)?;
    Some(V3dScanoutBo { obj, phys: b.phys as u64, size: b.size, dumb: false })
}

/// `v3d_scanout_ref`, or the same for a contiguous dumb object: the video decoder's CAPTURE buffers
/// are such objects, and PRIME import gives the opener a handle on them.
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "v3d-core"))]
pub fn video_scanout_ref(handle: u32, open_id: u32) -> Option<V3dScanoutBo> {
    if let Some(b) = v3d_scanout_ref(handle, open_id) { return Some(b); }
    if blob_lookup(handle, open_id).is_some() { return None; }
    let b = dumb_lookup(handle, open_id).filter(|b| !b.sg && b.phys != 0)?;
    let obj = fb_bo_ref(handle, open_id)?;
    // The handle may have been closed and reused between the lookup and the reference.
    if obj != b.obj { fb_bo_unref(obj); return None; }
    Some(V3dScanoutBo { obj, phys: b.phys as u64, size: 4096u64 << b.order, dumb: true })
}

#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "v3d-core"))]
pub fn v3d_scanout_unref(obj: u32) { fb_bo_unref(obj); }

/// One more reference on the BO `obj` (from `V3dScanoutBo`), for a scanout engine that keeps
/// reading it after the framebuffer is gone. Released with `v3d_scanout_unref`. False: not a live BO.
#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
pub fn v3d_scanout_ref_obj(obj: u32) -> bool { bo_acquire_obj(obj) }

/// Wait (task context, bounded) for the last job that named BO `obj`. False on timeout.
#[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "v3d-core"))]
pub fn v3d_scanout_wait(obj: u32, timeout_ns: u64) -> bool {
    let fence = BLOB_OBJS.lock().get(&obj).map(|o| o.last_fence).unwrap_or(0);
    if let Some(v) = crate::v3d_class::ops() { return (v.wait_bo)(fence, timeout_ns); }
    let deadline = sched::monotonic_ns().saturating_add(timeout_ns);
    loop {
        if v3d_fence_done(fence) { return true; }
        if sched::monotonic_ns() >= deadline { return false; }
        sched::yield_now("v3d-scanout");
    }
}

/// `/proc/v3d_headless` (`dump` false) and `/proc/v3d_headless_fb` (`dump` true), handed to `put`; false unless
/// the Pi 5 Headless scanout sink is active.
pub fn proc_v3d_headless(dump: bool, put: &mut dyn FnMut(&[u8]) -> bool) -> bool {
    #[cfg(all(target_arch = "aarch64", feature = "rpi5", feature = "v3d-core"))]
    { return crate::v3d_scanout::proc_headless(dump, put); }
    #[allow(unreachable_code)]
    { let _ = (dump, put); false }
}

/// Phase C (pv3d-cl) seams for `crate::v3d::submit`: the shared fence namespace and V3D VA space.
/// The driver asks this about its jobs' dependencies too, which may be fences of other producers (a page flip).
pub fn v3d_fence_signalled(fence: u64) -> bool { fence_is_done(fence) }
/// The next job's fence. It stays unsignalled until `syncobj_retire_fence` names it, whatever later ones do.
pub fn v3d_alloc_fence_id() -> u64 {
    let f = V3D_FENCE_NEXT.fetch_add(1, Ordering::Relaxed);
    if !SYNCOBJ_FENCES.start(f) { crate::pci::serial_debug("[DRM] v3d: too many unfinished fences\n"); }
    f
}
pub fn v3d_kernel_va_alloc(bytes: u64) -> Option<u64> { v3d_va_alloc(bytes) }
pub fn v3d_kernel_va_free(va: u64) { v3d_va_free(va) }

/// Real V3D: one reference on a BO for the lifetime of a job (`kapi_v3d_bo_hold`).
/// `> 0` held (object id), `-2` not reachable by this open.
pub fn v3d_bo_hold(handle: u32, open_id: u32) -> i64 {
    let obj = {
        let blobs = BLOB_BUFFERS.lock();
        match blobs.get(&handle) {
            Some(h) if open_may_reach(open_id, h.owner) => h.obj,
            _ => {
                drop(blobs);
                return fb_bo_ref(handle, open_id).map_or(-2, |obj| obj as i64);
            }
        }
    };
    let mut objs = BLOB_OBJS.lock();
    match objs.get_mut(&obj) {
        Some(o) => { o.refs = o.refs.saturating_add(1); obj as i64 }
        None => -2,
    }
}

/// GPU virtual address range `(va, size)` of a v3d BO this open can reach, for the submit
/// address checks. An imported dumb buffer (a video decoder's CAPTURE buffer, a WSI image) has one
/// from its first GET_BO_OFFSET or MMAP_BO on. `None` for a handle that is unknown, unreachable, or
/// has no GPU address.
pub fn v3d_bo_span(handle: u32, open_id: u32) -> Option<(u64, u64)> {
    let obj = {
        let blobs = BLOB_BUFFERS.lock();
        match blobs.get(&handle) {
            Some(h) if open_may_reach(open_id, h.owner) => h.obj,
            Some(_) => return None,
            None => {
                drop(blobs);
                let b = dumb_lookup(handle, open_id)?;
                return V3D_DUMB_VA.lock().get(&b.obj).copied();
            }
        }
    };
    let objs = BLOB_OBJS.lock();
    let o = objs.get(&obj)?;
    if o.v3d_va == 0 { None } else { Some((o.v3d_va, v3d_va_len(o.v3d_va))) }
}

/// Drop a reference taken by `v3d_bo_hold` (`kapi_v3d_bo_unref`).
pub fn v3d_bo_unref(obj: u32) { if !blob_unref(obj, 0) { dumb_unref_by_obj(obj); } }

/// Fence a BO by handle (`kapi_v3d_bo_fence`).
/// Fences are attached after queueing, so of two submits at once the later one's may come first:
/// the BO keeps the newer.
pub fn v3d_bo_fence(handle: u32, open_id: u32, fence: u64) { bo_update_fence(handle, open_id, |old| old.max(fence)); }

// ── DRM_IOCTL_V3D_SUBMIT_CPU: kernel-side access (parsing + byte work: crate::v3d_cpu) ───────────

/// Longest a CPU job waits for the syncobjs / BO fences it depends on.
const V3D_CPU_WAIT_NS: u64 = 10_000_000_000;

/// One v3d BO a CPU job reads or writes through the kernel's linear map. Holds an object
/// reference (`v3d_bo_hold`) until dropped, so GEM_CLOSE in another thread cannot free the pages.
/// The ioctl that has one runs as `MustFinish`.
struct V3dCpuBo { obj: u32, kva: usize, len: usize }

impl V3dCpuBo {
    fn hold(handle: u32, open_id: u32) -> Result<V3dCpuBo, DriverError> {
        let obj = match v3d_bo_hold(handle, open_id) {
            o if o > 0 => o as u32,
            _ => return Err(DriverError::NotFound),
        };
        let view = {
            let objs = BLOB_OBJS.lock();
            objs.get(&obj).filter(|o| o.v3d_va != 0 && o.phys != 0).map(|o| (o.phys, o.size))
        };
        match view {
            Some((phys, size)) => Ok(V3dCpuBo { obj, kva: mm::phys_to_virt(phys) as usize, len: size as usize }),
            None => { v3d_bo_unref(obj); Err(DriverError::InvalidParameter) }
        }
    }
    /// CPU view of the BO bytes. Caches are maintained by the caller (`sync_in` / `sync_out`).
    fn bytes(&self) -> &[u8] { unsafe { slice::from_raw_parts(self.kva as *const u8, self.len) } }
    fn bytes_mut(&mut self) -> &mut [u8] { unsafe { slice::from_raw_parts_mut(self.kva as *mut u8, self.len) } }
    /// Before reading what the GPU or userspace wrote (both go around the kernel's cacheable alias).
    fn sync_in(&self) { v3d_cpu_cache_flush(self.kva, self.len); }
    /// After writing through the linear map, before the GPU or userspace reads it.
    fn sync_out(&self) { v3d_cpu_cache_flush(self.kva, self.len); }
}

impl Drop for V3dCpuBo { fn drop(&mut self) { v3d_bo_unref(self.obj); } }

/// `dc civac` over a kernel VA range (clean + invalidate), as `v3d::mmu::dcache_clean_inval`;
/// nothing on x86, which is cache coherent.
fn v3d_cpu_cache_flush(va: usize, len: usize) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let mut p = va & !63;
        let end = va + len;
        while p < end {
            ::core::arch::asm!("dc civac, {}", in(reg) p, options(nostack, preserves_flags));
            p += 64;
        }
        ::core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    { let _ = (va, len); }
}

fn v3d_cpu_err(e: crate::v3d_cpu::CpuError) -> DriverError {
    use crate::v3d_cpu::CpuError as C;
    match e { C::Inval => DriverError::InvalidParameter, C::Fault => DriverError::Errno(14), C::NoEnt => DriverError::NotFound }
}

/// Has syncobj `h` a fence and has it retired? (`drm_syncobj_fence_get` + `dma_fence_is_signaled`.)
fn v3d_cpu_sync_available(h: u32, open_id: u32) -> bool {
    matches!(syncobj_in_fences(h, open_id, 0), Ok(p) if p.is_empty())
}

/// The fences a CPU job waits for: its multisync in-syncs (only when `wait_stage` is the CPU queue;
/// a syncobj without a fence yet counts as satisfied, an unknown one is skipped as Linux does for
/// ENOENT) and the last fence of every BO it touches (Linux's implicit dependencies).
fn v3d_cpu_wait(ins: &[u32], bos: &[&V3dCpuBo], open_id: u32) -> Result<(), DriverError> {
    let mut ids: Vec<u64> = Vec::new();
    for &h in ins {
        match syncobj_in_fences(h, open_id, 0) {
            Ok(v) => ids.extend(v),
            Err(DriverError::InvalidParameter) | Err(DriverError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    for b in bos {
        // Of the object, which is held, not of the handle, which may be closed by now.
        let f = BLOB_OBJS.lock().get(&b.obj).map_or(0, |o| o.last_fence);
        if f != 0 { ids.push(f); }
    }
    let deadline = sched::monotonic_ns().saturating_add(V3D_CPU_WAIT_NS);
    wait_fences(&ids, deadline)
}

fn v3d_cpu_user_read(p: u64, buf: &mut [u8]) -> bool {
    unsafe { sched::uaccess::copy_from_user(buf.as_mut_ptr(), p as usize, buf.len()) == 0 }
}

/// Park the submitter for up to 1 ms of queue room (`kapi_v3d_queue_wait`); true when a signal is
/// pending, or the process is stopped or ends, and the submit must give up.
pub fn v3d_queue_wait(deadline: u64) -> bool {
    if wait_interrupted() { return true; }
    let _sleeper = Sleeper::new(&SYNCOBJ_WAITERS);
    syncobj_park(deadline);
    sched::block_on_poll_commit();
    wait_interrupted() // while counted: only then does a stop wait for this thread
}

/// Copy the fixed ioctl struct in (`copy_raw`: `arg` is the bounced kernel-side address) and hand
/// the driver a kernel pointer.
fn v3d_submit_copied(v: &crate::v3d_class::KV3dOps, nr: u32, arg: usize, open_id: u32) -> Result<usize, DriverError> {
    let n = ((nr >> 16) & 0x3fff) as usize;
    let mut buf = [0u8; 96];
    if arg == 0 || n > buf.len() { return Err(DriverError::InvalidParameter); }
    if unsafe { sched::uaccess::copy_raw(buf.as_mut_ptr(), arg as *const u8, n) } != 0 {
        return Err(DriverError::InvalidParameter);
    }
    // The driver holds the job's BOs and page table while it waits for queue room.
    let _finish = MustFinish::new();
    crate::v3d_class::submit_result((v.submit)(nr, buf.as_ptr() as usize, open_id))
}

// ── DRM page-flip event channel ──────────────────────────────────────────────
// PAGE_FLIP-with-event completions are NOT delivered at submission: doing so
// lets a compositor's render loop resubmit with zero delay and peg the CPU
// (there is no real vblank here). They queue in PENDING_FLIPS, each with the
// fence of the present it stands for, and are promoted into READY_EVENTS —
// which read()/poll() on the card fd drain — by whichever comes first:
//   * the present's fence retiring, observed on the completion interrupt
//     (`flip_fence_service`, reached from `gpu_fence_event`), which is the
//     host having shown the frame;
//   * `drm_tick()`, the 100 Hz tick hook, at most one per tick — the fallback
//     for an unfenced entry (a commit that moved no pixels, delivered on the
//     next tick as before) and for a fenced one the host has not answered
//     within `FLIP_FALLBACK_NS` (a lost interrupt, or a present slower
//     than that: the event then says "done" before the pixels are, which is
//     what every flip event said before the fence existed).
// Either way delivery is in queue order. This gives Smithay/kmscube a stable
// frame cadence and keeps idle CPU at zero (idletest guards it).
//
// Entry: (event bytes, present fence or 0, ns queued at, open it is for).
//
// PER OPEN. An event belongs to the card0 open that asked for it, the way a
// DRM event belongs to its `drm_file` upstream: read()/poll() on an open see
// only that open's events, and `drm_release_open` drops whatever a closed open
// still had queued. Both queues used to be global, so a client killed with a
// flip in flight (a compositor, kmscube) left its event behind and the NEXT
// client's first read() returned it — wrong `user_data`, and every later read
// of that client one event behind (drmsmoke right after SIGKILLing a zink
// kmscube: READ_FLIP_EVENT, FLIP_TS_SUBTICK and all five GPU_IRQ burst checks
// failed, 1 of 32 flips counted on the fence; lane/polish 2026-09-26).
//
// The queued-at timestamp is `arch_monotonic_ns()`, NOT `sched::ticks()`.
// This one used to be tick-counted, like every other deadline before the
// `monotonic_ns` fix (see its doc comment: "Deadlines used to be tick
// counts: ... floored to whole ticks ... released ... up to 10 ms before the
// requested interval had elapsed" — the same class as the FUTEX_WAIT_BITSET
// and timerfd ABSTIME bugs). A tick count sampled at an arbitrary phase
// within the 10 ms period means `now - queued >= 2` can go true as little as
// just over ONE tick period after queuing, not two: queue right after a tick
// increments, and the counter only needs to advance twice more. Measured on
// real virgl/iris hardware (not softpipe), present latency of ~13-15 ms is
// comfortably under a true 20 ms grace but sometimes loses that race against
// the quantized ~10-20 ms one, so `FLIP_EVENT_DELIVERED_ON_FENCE` (drmsmoke)
// flaked intermittently (wave 2026-09-24, lane/drmflake) even though every
// flip was delivered and nothing hung, timed out, or lost an interrupt. Using
// the free-running clock instead gives every entry the full, real grace
// period regardless of phase.
static PENDING_FLIPS: Mutex<VecDeque<([u8; 32], u64, u64, u32, u64)>> = Mutex::new(VecDeque::new());
/// Nanoseconds a fenced flip may wait for its fence before the tick delivers
/// it anyway: two full 100 Hz tick periods (10 ms each). One tick's worth is
/// the poller's own reap latency when no interrupt is armed, so one would
/// make the fallback race the poller it backs up.
const FLIP_FALLBACK_NS: u64 = 2 * 10_000_000;
static READY_EVENTS:  Mutex<VecDeque<(u32, [u8; 32])>> = Mutex::new(VecDeque::new());
static FLIP_SEQUENCE: AtomicU32 = AtomicU32::new(0);
static LAST_FLIP_DELIVER_TICK: AtomicU64 = AtomicU64::new(0);

/// Frame-pipeline instrumentation for cursor-latency triage: one line every
/// 2 s with page-flips submitted/delivered, DIRTYFB calls, and cumulative time
/// inside the flip path. Off by default — it writes to the UART straight from
/// the tick, bypassing CONSOLE_OUT_LOCK. Flip to `true` to re-measure.
///
/// What it established (aarch64, 1280x800, softpipe): under 60 pointer moves/s
/// the compositor submits **0.9 page flips/s**, every submitted flip is
/// delivered (so the 50 Hz `drm_tick` throttle below is nowhere near binding),
/// DIRTYFB is never used, and the kernel's own scale+flush costs only ~1.7 ms
/// per flip. The ~1 fps pointer is therefore the compositor recompositing the
/// whole screen in software, not anything in this path.
/// ON while the Zink/Venus input-stall investigation is open: the freeze that
/// follows a keystroke is a STALL with a catch-up burst after it, not a uniform
/// slowdown, and only the counters below can say which stage stops. Costs one
/// serial line every 200 ticks (2 s) plus a clock read per page flip and per
/// control-queue command. Set back to `false` once that is settled.
pub const DRM_STATS: bool = false;
static FLIPS_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static DIRTYFB_CALLS: AtomicU64 = AtomicU64::new(0);
static DIRTYFB_CLIPS: AtomicU64 = AtomicU64::new(0);
/// Cumulative microseconds spent inside the page-flip path (software scale +
/// full-screen virtio-gpu transfer). Tells apart "our flush is the bottleneck"
/// from "the compositor's softpipe recomposite is".
static FLIP_US_TOTAL: AtomicU64 = AtomicU64::new(0);
static LAST_STAT_TICK: AtomicU64 = AtomicU64::new(0);
/// Advances each time an event becomes readable — epoll's edge emulation reads
/// this as the card fd's readiness sequence (see VFS handle_poll seq contract).
static DELIVERED_SEQ: sched::edge::EdgeSeq = sched::edge::EdgeSeq::new(0);

/// Whether an event of `open_id` is queued, and the edge counter to answer a poll with.
pub fn drm_event_probe(open_id: u32) -> (bool, u64) { DELIVERED_SEQ.probe(|| drm_has_events(open_id)) }

extern "C" {
    /// Monotonic nanoseconds since boot, sub-tick resolution, never decreasing —
    /// forwarded from the arch crate (`drivers` sits below it in the dependency
    /// graph and cannot call `timer::monotonic_ns` directly; same symbol
    /// `evdev-server` uses for input event timestamps).
    fn arch_monotonic_ns() -> u64;
}

/// A queued flip entry that owes only its out fence (no PAGE_FLIP_EVENT).
fn flip_is_silent(blob: &[u8; 32]) -> bool { blob[4] == 0 }

/// Queue a FLIP_COMPLETE event for delivery. Called from the PAGE_FLIP and
/// ATOMIC ioctls (syscall context — a normal lock is fine; `drm_tick` uses
/// try_lock). `fence` is the present's (`vgpu::last_present_fence()`,
/// read by the caller right after the present it issued) or 0 for a commit
/// that presented nothing, which the tick delivers.
fn queue_flip_event(open_id: u32, crtc_id: u32, user_data: u64, fence: u64) {
    queue_flip_event_out(open_id, crtc_id, user_data, fence, 0, false)
}

/// `queue_flip_event` with the commit's out fence (slot + 1) signalled where
/// the event is delivered; `silent`: no event for userspace, only the fence
/// (a zeroed blob, which the delivery points skip).
fn queue_flip_event_out(open_id: u32, crtc_id: u32, user_data: u64, fence: u64, out: u64, silent: bool) {
    let seq = FLIP_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    // Sub-tick-resolution timestamp (interpolated inside the current 100 Hz
    // tick from the arch's free-running counter) rather than the raw tick
    // count — smithay reads this for presentation feedback, and a 10 ms-
    // granular clock reports an identical time for every flip in the same
    // tick.
    let now_ns = unsafe { arch_monotonic_ns() };
    let ev = drm_event_vblank {
        ev_type: DRM_EVENT_FLIP_COMPLETE,
        length: 32,
        user_data,
        tv_sec: (now_ns / 1_000_000_000) as u32,
        tv_usec: ((now_ns / 1_000) % 1_000_000) as u32,
        sequence: seq,
        crtc_id,
    };
    let mut blob = [0u8; 32];
    unsafe { ptr::copy_nonoverlapping(&ev as *const _ as *const u8, blob.as_mut_ptr(), 32); }
    if silent { blob = [0u8; 32]; }
    PENDING_FLIPS.lock().push_back((blob, fence, now_ns, open_id, out));
}

// ── Synthetic vblank for a KMS backend (lane nvstall) ───────────────────────
//
// The NVIDIA KMS present is synchronous: the copy engine has finished when
// the ioctl returns, so its flip event is owed at once — but delivering it
// at once lets a compositor render as fast as it can loop. These events used
// to wait for `drm_tick` (the BSP's 100 Hz tick hook, at most one per tick):
// up to 10 ms of added latency per frame, and NO events at all while the BSP
// sat with IRQs masked (boot6: seconds at a time behind the f2fs lock, which
// froze the compositor together with input polling). Now each one is
// delivered by a high-resolution one-shot timer (any CPU's deadline
// interrupt) at max(now, last delivery + 1/60 s): a 60 Hz cadence matching
// the panel, no added latency below it, and no dependency on the BSP. The
// tick still delivers such an entry after `FLIP_FALLBACK_NS` if the timer
// could not (its slot table full).
const EXT_PACED_FENCE: u64 = u64::MAX;
/// One frame of the synthetic vblank (60 Hz).
const EXT_FRAME_NS: u64 = 16_666_667;
static EXT_LAST_DELIVER_NS: AtomicU64 = AtomicU64::new(0);
static EXT_TIMER: ::core::sync::atomic::AtomicPtr<sched::hrtimer::HrTimer> =
    ::core::sync::atomic::AtomicPtr::new(ptr::null_mut());

fn ext_timer() -> Option<&'static sched::hrtimer::HrTimer> {
    let mut p = EXT_TIMER.load(Ordering::Acquire);
    if p.is_null() {
        let t = alloc::boxed::Box::into_raw(sched::hrtimer::HrTimer::new(
            ext_flip_fire, 0, sched::hrtimer::TimerMode::Irq));
        match EXT_TIMER.compare_exchange(ptr::null_mut(), t, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => p = t,
            Err(other) => {
                drop(unsafe { alloc::boxed::Box::from_raw(t) });
                p = other;
            }
        }
    }
    unsafe { p.as_ref() }
}

/// Queue the flip event of a backend present (or of a no-pixel commit under
/// a backend) and arm its delivery at the next synthetic vblank.
fn queue_ext_flip_event(open_id: u32, crtc_id: u32, user_data: u64) {
    queue_ext_flip_event_out(open_id, crtc_id, user_data, 0, false)
}

fn queue_ext_flip_event_out(open_id: u32, crtc_id: u32, user_data: u64, out: u64, silent: bool) {
    queue_flip_event_out(open_id, crtc_id, user_data, EXT_PACED_FENCE, out, silent);
    ext_arm_delivery();
}

fn ext_arm_delivery() {
    let now = unsafe { arch_monotonic_ns() };
    let due = EXT_LAST_DELIVER_NS.load(Ordering::Relaxed).saturating_add(EXT_FRAME_NS).max(now);
    if let Some(t) = ext_timer() {
        // Never pull an armed delivery later; an earlier one is fine.
        if t.is_armed() && t.expires() <= due { return; }
        let _ = t.start_at(due, 0);
    }
}

extern "C" fn ext_flip_fire(_ctx: usize) {
    // Backend-completed events left behind by a busy READY_EVENTS.
    if !hw_events_drain() {
        if let Some(t) = ext_timer() {
            let _ = t.start_at(unsafe { arch_monotonic_ns() } + 200_000, 0);
        }
        return;
    }
    match ext_flip_deliver() {
        // Lock busy: try again shortly (IRQ context, no spinning here).
        None => {
            if let Some(t) = ext_timer() {
                let _ = t.start_at(unsafe { arch_monotonic_ns() } + 200_000, 0);
            }
        }
        // More paced events queued behind: next vblank.
        Some(true) => ext_arm_delivery(),
        Some(false) => {}
    }
}

/// Deliver the front entry if it is a paced backend event. IRQ context:
/// try_lock only. `None` = a lock was busy; `Some(more)` otherwise.
fn ext_flip_deliver() -> Option<bool> {
    let mut pend = PENDING_FLIPS.try_lock()?;
    let (queued, ok) = match pend.front() {
        Some(&(_, f, q, _, _)) => (q, f == EXT_PACED_FENCE),
        None => return Some(false),
    };
    if !ok {
        // Something else is in front (a virtio entry): the tick or the
        // fence interrupt owns it; come back at the next vblank.
        return Some(pend.iter().any(|e| e.1 == EXT_PACED_FENCE));
    }
    let mut ready = READY_EVENTS.try_lock()?;
    let (blob, _, _, o, out) = pend.pop_front()?;
    if !flip_is_silent(&blob) { ready.push_back((o, blob)); }
    out_flip_signal(out);
    let more = pend.iter().any(|e| e.1 == EXT_PACED_FENCE);
    drop(ready);
    drop(pend);
    let now = unsafe { arch_monotonic_ns() };
    EXT_LAST_DELIVER_NS.store(now, Ordering::Relaxed);
    LAST_FLIP_DELIVER_TICK.store(sched::ticks(), Ordering::Relaxed);
    DELIVERED_SEQ.bump();
    ext_frame_note_delivery(now.saturating_sub(queued));
    drm_event_wake(o);
    Some(more)
}

// ── Backend-completed events (real vblank: lane kmscursor) ─────────────────
//
// A backend with `gpu_kms::KmsFlip` completes a commit's event itself, at
// the vblank that latched it (its display interrupt), with the hardware
// frame counter and a vblank timestamp. The commit takes a cookie here
// (`ext_event_new`, the slot holding open/crtc/user_data); the backend hands
// it back through `ext_event_complete` from any context — hard IRQ included:
// the slot table is an IRQ-safe spinlock, READY_EVENTS is only try-locked,
// and a contended READY_EVENTS leaves the finished event in its slot for the
// ext timer / the tick to move (`hw_events_drain`). A closing open's slots
// are freed (`drm_events_release_open`), so a late completion finds nothing.

#[derive(Clone, Copy)]
enum HwEv {
    Free,
    /// `out`: the commit's out fence (slot + 1, 0 none), signalled with the
    /// event; `silent`: no PAGE_FLIP_EVENT was asked, only the fence.
    Pending { cookie: u32, open_id: u32, crtc_id: u32, user_data: u64, out: u64, silent: bool },
    Done { seq: u64, open_id: u32, queued_ns: u64, blob: [u8; 32], out: u64, silent: bool },
}

/// Pending or finished backend events in all (flip + vblank). `HW_EV_PER_OPEN`
/// bounds the vblank events one open may queue (Linux `event_space`).
const HW_EV_SLOTS: usize = 64;
pub(crate) const HW_EV_PER_OPEN: usize = 16;
static HW_EVENTS: sched::ksync::KSpinLock<[HwEv; HW_EV_SLOTS]> =
    sched::ksync::KSpinLock::new([HwEv::Free; HW_EV_SLOTS]);
/// Finished events not yet in READY_EVENTS (lock-free fast check).
static HW_DONE_N: AtomicU32 = AtomicU32::new(0);
static HW_EV_GEN: AtomicU32 = AtomicU32::new(1);
static HW_DONE_SEQ: AtomicU64 = AtomicU64::new(0);
/// Commits refused EBUSY because one was in flight (kmscursor summary line).
static EXT_EBUSY: AtomicU64 = AtomicU64::new(0);
/// How long a blocking commit / SETCRTC waits for the flip in flight.
const EXT_BLOCKING_WAIT_NS: u64 = 250_000_000;
/// Last hardware-cursor position (x << 32 | y, both as u32): a commit that
/// names only one coordinate keeps the other. Per CRTC, as `LAST_CURSOR_FB`.
static EXT_CURSOR_POS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Test fault knob (lane kmsprecheck): a commit whose user_data is `KMS_KNOB_C_QUEUE` / `KMS_KNOB_C_EVENT`
/// makes the stub backend's pipe C (xi 2) fail its flip queue / event allocation. Stub backend only.
const KMS_KNOB_C_QUEUE: u64 = 0x4B4D_5052_4543_4B01;
const KMS_KNOB_C_EVENT: u64 = 0x4B4D_5052_4543_4B02;
fn kms_knob(px: &crate::gpu_kms::KmsPipe, xi: usize, user_data: u64, knob: u64) -> bool {
    xi == 2 && user_data == knob && px.name == "stub"
}

/// `KMS_KNOB_A_CHECK`: pipe A refuses the commit in its pre-check; `KMS_KNOB_OV_SET`: every overlay
/// `set` of the commit fails. Only with the stub extra pipes (never registered on real hardware
/// without `i915.fake` / `i915.extpipe`).
const KMS_KNOB_A_CHECK: u64 = 0x4B4D_5052_4543_4B03;
const KMS_KNOB_OV_SET: u64 = 0x4B4D_5052_4543_4B04;
/// The modeset of the extra pipes reports a failure after the hardware has the new state.
const KMS_KNOB_APPLY: u64 = 0x4B4D_5052_4543_4B05;
fn kms_knob_a(nx: usize, user_data: u64, knob: u64) -> bool {
    nx == 2 && user_data == knob && crate::gpu_kms::pipe_x(2).map_or(false, |p| p.name == "stub")
}

/// A cookie for this commit's event (nonzero), or None when the table is
/// full (answered EBUSY).
fn ext_event_new(open_id: u32, crtc_id: u32, user_data: u64) -> Option<u32> {
    // The retry timer `ext_event_complete` may need from IRQ context is
    // created here, in task context (it allocates).
    let _ = ext_timer();
    let mut t = HW_EVENTS.lock();
    let i = t.iter().position(|e| matches!(e, HwEv::Free))?;
    let gen = HW_EV_GEN.fetch_add(1, Ordering::Relaxed) & 0x00FF_FFFF;
    let cookie = gen << 8 | (i as u32 + 1);
    t[i] = HwEv::Pending { cookie, open_id, crtc_id, user_data, out: 0, silent: false };
    Some(cookie)
}

/// A cookie for a DRM_VBLANK_EVENT: as `ext_event_new`, but one open holds at
/// most `HW_EV_PER_OPEN` slots (ENOMEM beyond, like Linux's event space).
pub(crate) fn ext_event_new_vbl(open_id: u32, crtc_id: u32, user_data: u64) -> Option<u32> {
    let _ = ext_timer();
    let mut t = HW_EVENTS.lock();
    let mine = t.iter().filter(|e| match **e {
        HwEv::Pending { open_id: o, .. } | HwEv::Done { open_id: o, .. } => o == open_id,
        HwEv::Free => false,
    }).count();
    if mine >= HW_EV_PER_OPEN { return None; }
    let i = t.iter().position(|e| matches!(e, HwEv::Free))?;
    let gen = HW_EV_GEN.fetch_add(1, Ordering::Relaxed) & 0x00FF_FFFF;
    let cookie = gen << 8 | (i as u32 + 1);
    t[i] = HwEv::Pending { cookie, open_id, crtc_id, user_data, out: 0, silent: false };
    Some(cookie)
}

/// Hang the commit's out fence on `cookie` (`silent`: its event is not
/// delivered to userspace, only the fence signals).
fn ext_event_set_out(cookie: u32, out: u64, silent: bool) {
    let mut t = HW_EVENTS.lock();
    let i = (cookie & 0xFF) as usize;
    if i == 0 || i > HW_EV_SLOTS { return; }
    if let HwEv::Pending { cookie: c, out: o, silent: s, .. } = &mut t[i - 1] {
        if *c == cookie { *o = out; *s = silent; }
    }
}

/// Forget a cookie whose commit failed before the backend took it.
pub(crate) fn ext_event_cancel(cookie: u32) {
    let mut out = 0;
    {
        let mut t = HW_EVENTS.lock();
        let i = (cookie & 0xFF) as usize;
        if i == 0 || i > HW_EV_SLOTS { return; }
        if let HwEv::Pending { cookie: c, out: o, .. } = t[i - 1] {
            if c == cookie { t[i - 1] = HwEv::Free; out = o; }
        }
    }
    out_flip_signal(out);
}

/// The backend's flip for `cookie` latched: queue its FLIP_COMPLETE event
/// with `seq` (the hardware frame counter) and `ts_ns` (monotonic time of
/// the vblank). Any context, hard IRQ included. A stale cookie (its open
/// closed) is ignored.
pub fn ext_event_complete(cookie: u32, seq: u32, ts_ns: u64) {
    ext_event_complete_typed(cookie, DRM_EVENT_FLIP_COMPLETE, seq, ts_ns)
}

/// `ext_event_complete` for an event of type `ev_type` (FLIP_COMPLETE or VBLANK).
pub(crate) fn ext_event_complete_typed(cookie: u32, ev_type: u32, seq: u32, ts_ns: u64) {
    let i = (cookie & 0xFF) as usize;
    if cookie == 0 || i == 0 || i > HW_EV_SLOTS { return; }
    {
        let mut t = HW_EVENTS.lock();
        let (open_id, crtc_id, user_data, out, silent) = match t[i - 1] {
            HwEv::Pending { cookie: c, open_id, crtc_id, user_data, out, silent } if c == cookie => (open_id, crtc_id, user_data, out, silent),
            _ => return,
        };
        let mut blob = [0u8; 32];
        if ev_type == DRM_EVENT_CRTC_SEQUENCE {
            // struct drm_event_crtc_sequence { header, user_data, time_ns, sequence }
            blob[0..4].copy_from_slice(&ev_type.to_le_bytes());
            blob[4..8].copy_from_slice(&32u32.to_le_bytes());
            blob[8..16].copy_from_slice(&user_data.to_le_bytes());
            blob[16..24].copy_from_slice(&(ts_ns as i64).to_le_bytes());
            blob[24..32].copy_from_slice(&(seq as u64).to_le_bytes());
        } else {
        let ev = drm_event_vblank {
            ev_type,
            length: 32,
            user_data,
            tv_sec: (ts_ns / 1_000_000_000) as u32,
            tv_usec: ((ts_ns / 1_000) % 1_000_000) as u32,
            sequence: seq,
            crtc_id,
        };
        unsafe { ptr::copy_nonoverlapping(&ev as *const _ as *const u8, blob.as_mut_ptr(), 32); }
        }
        let seq_no = HW_DONE_SEQ.fetch_add(1, Ordering::Relaxed);
        t[i - 1] = HwEv::Done { seq: seq_no, open_id, queued_ns: unsafe { arch_monotonic_ns() }, blob, out, silent };
        HW_DONE_N.fetch_add(1, Ordering::Release);
    }
    if !hw_events_drain() {
        // READY_EVENTS was busy: the ext timer comes back for it.
        if let Some(t) = ext_timer() {
            let _ = t.start_at(unsafe { arch_monotonic_ns() } + 200_000, 0);
        }
    }
}

/// Move finished backend events into READY_EVENTS, oldest first, and wake
/// their readers. Any context (try_lock only). False when READY_EVENTS was
/// busy and something is left.
fn hw_events_drain() -> bool {
    if HW_DONE_N.load(Ordering::Acquire) == 0 { return true; }
    let Some(mut t) = HW_EVENTS.try_lock() else { return false };
    let Some(mut ready) = READY_EVENTS.try_lock() else { return false };
    let mut woke = [0u32; HW_EV_SLOTS];
    let mut nwoke = 0;
    loop {
        let mut best: Option<(usize, u64)> = None;
        for (i, e) in t.iter().enumerate() {
            if let HwEv::Done { seq, .. } = *e {
                if best.map_or(true, |(_, b)| seq < b) { best = Some((i, seq)); }
            }
        }
        let Some((i, _)) = best else { break };
        if let HwEv::Done { open_id, blob, queued_ns, out, silent, .. } = t[i] {
            if !silent {
                ready.push_back((open_id, blob));
                ext_frame_note_delivery(unsafe { arch_monotonic_ns() }.saturating_sub(queued_ns));
                if !woke[..nwoke].contains(&open_id) { woke[nwoke] = open_id; nwoke += 1; }
            }
            // The out fence signals where the event is delivered, after it.
            out_flip_signal(out);
        }
        t[i] = HwEv::Free;
        HW_DONE_N.fetch_sub(1, Ordering::Release);
    }
    drop(ready);
    drop(t);
    if nwoke != 0 {
        let now = unsafe { arch_monotonic_ns() };
        EXT_LAST_DELIVER_NS.store(now, Ordering::Relaxed);
        LAST_FLIP_DELIVER_TICK.store(sched::ticks(), Ordering::Relaxed);
        DELIVERED_SEQ.bump();
        for &o in &woke[..nwoke] { drm_event_wake(o); }
    }
    true
}

/// A closing open's backend event slots (pending or finished) are freed.
fn hw_events_release_open(open_id: u32) {
    let mut t = HW_EVENTS.lock();
    for e in t.iter_mut() {
        match *e {
            HwEv::Pending { cookie, open_id: o, crtc_id, user_data, out, .. } if o == open_id => {
                if out != 0 {
                    // The flip outlives the open: keep the slot with its event
                    // dropped; the out fence signals when the backend
                    // completes (or drops) the flip, never at close.
                    *e = HwEv::Pending { cookie, open_id: o, crtc_id, user_data, out, silent: true };
                } else {
                    *e = HwEv::Free;
                }
            }
            HwEv::Done { open_id: o, out, .. } if o == open_id => {
                HW_DONE_N.fetch_sub(1, Ordering::Release);
                *e = HwEv::Free;
                out_flip_signal(out);
            }
            _ => {}
        }
    }
}

/// `(EBUSY refusals, backend events still pending)` for the backend's
/// summary lines.
pub fn ext_event_stats() -> (u64, u32) {
    let pend = HW_EVENTS.try_lock().map_or(0, |t| t.iter().filter(|e| matches!(e, HwEv::Pending { .. })).count() as u32);
    (EXT_EBUSY.load(Ordering::Relaxed), pend)
}

// Per-frame counters of the backend scanout path, read and reset by the
// backend's periodic `[nvkms] frames` line (`ext_frame_stats_take`). Atomics
// only; a handful of relaxed RMWs per frame.
static XF_EVENTS: AtomicU64 = AtomicU64::new(0);
static XF_Q2D_NS: AtomicU64 = AtomicU64::new(0);
static XF_Q2D_MAX: AtomicU64 = AtomicU64::new(0);
static XF_D2C_ARMED: AtomicBool = AtomicBool::new(false);
static XF_D2C_N: AtomicU64 = AtomicU64::new(0);
static XF_D2C_NS: AtomicU64 = AtomicU64::new(0);
static XF_D2C_MAX: AtomicU64 = AtomicU64::new(0);
static XF_D2C_IDLE: AtomicU64 = AtomicU64::new(0);
static XF_LAST_COMMIT_NS: AtomicU64 = AtomicU64::new(0);
static XF_GAP_MAX: AtomicU64 = AtomicU64::new(0);
static XF_ACTIVE_NS: AtomicU64 = AtomicU64::new(0);
static XF_ACTIVE_N: AtomicU64 = AtomicU64::new(0);
/// A gap between two commits longer than this is idle time (nothing to
/// draw), not a slow frame.
const XF_IDLE_NS: u64 = 250_000_000;

fn ext_frame_note_delivery(q2d: u64) {
    XF_EVENTS.fetch_add(1, Ordering::Relaxed);
    XF_Q2D_NS.fetch_add(q2d, Ordering::Relaxed);
    XF_Q2D_MAX.fetch_max(q2d, Ordering::Relaxed);
    XF_D2C_ARMED.store(true, Ordering::Relaxed);
}

/// A commit reached the backend present path (syscall context).
fn ext_frame_note_commit() {
    let now = unsafe { arch_monotonic_ns() };
    if XF_D2C_ARMED.swap(false, Ordering::Relaxed) {
        let d = now.saturating_sub(EXT_LAST_DELIVER_NS.load(Ordering::Relaxed));
        if d < XF_IDLE_NS {
            XF_D2C_N.fetch_add(1, Ordering::Relaxed);
            XF_D2C_NS.fetch_add(d, Ordering::Relaxed);
            XF_D2C_MAX.fetch_max(d, Ordering::Relaxed);
        } else {
            XF_D2C_IDLE.fetch_add(1, Ordering::Relaxed);
        }
    }
    let last = XF_LAST_COMMIT_NS.swap(now, Ordering::Relaxed);
    if last != 0 {
        let gap = now.saturating_sub(last);
        XF_GAP_MAX.fetch_max(gap, Ordering::Relaxed);
        if gap < XF_IDLE_NS {
            XF_ACTIVE_NS.fetch_add(gap, Ordering::Relaxed);
            XF_ACTIVE_N.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// One window of backend frame counters (reset by taking them).
#[derive(Default, Clone, Copy)]
pub struct ExtFrameStats {
    /// Flip events delivered by the synthetic vblank, and their
    /// queue -> delivery latency (sum, max).
    pub events: u64,
    pub q2d_ns: u64,
    pub q2d_max_ns: u64,
    /// Event delivery -> the compositor's next commit (its render + fence
    /// waits), for commits under `XF_IDLE_NS`; `d2c_idle` = longer ones.
    pub d2c_n: u64,
    pub d2c_ns: u64,
    pub d2c_max_ns: u64,
    pub d2c_idle: u64,
    /// Longest commit -> commit gap; total of the non-idle gaps and how many.
    pub gap_max_ns: u64,
    pub active_ns: u64,
    pub active_n: u64,
}

pub fn ext_frame_stats_take() -> ExtFrameStats {
    let t = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
    ExtFrameStats {
        events: t(&XF_EVENTS),
        q2d_ns: t(&XF_Q2D_NS),
        q2d_max_ns: t(&XF_Q2D_MAX),
        d2c_n: t(&XF_D2C_N),
        d2c_ns: t(&XF_D2C_NS),
        d2c_max_ns: t(&XF_D2C_MAX),
        d2c_idle: t(&XF_D2C_IDLE),
        gap_max_ns: t(&XF_GAP_MAX),
        active_ns: t(&XF_ACTIVE_NS),
        active_n: t(&XF_ACTIVE_N),
    }
}

/// Promote every pending flip, in order, whose present the host has retired.
/// IRQ context (the completion interrupt or the tick): try_lock only; false
/// when a lock was busy and the fence hook should be called again.
fn flip_fence_service() -> bool {
    let mut pend = match PENDING_FLIPS.try_lock() { Some(g) => g, None => return false };
    let due = pend.front().map(|&(_, f, _, _, _)| f != 0 && crate::vgpu::fence_done(f)).unwrap_or(false);
    if !due { return true; }
    let mut ready = match READY_EVENTS.try_lock() { Some(g) => g, None => return false };
    let mut n = 0u64;
    // The distinct opens to wake, keyed; past `opens`' capacity the rest are
    // OR'ed into a bit-only wake (over-wakes, never loses).
    let mut opens = [0u32; 8];
    let mut nopens = 0usize;
    let mut tags = 0u64;
    while let Some(&(_, f, _, _, _)) = pend.front() {
        if f == 0 || !crate::vgpu::fence_done(f) { break; }
        if let Some((blob, _, _, o, out)) = pend.pop_front() {
            if !flip_is_silent(&blob) { ready.push_back((o, blob)); }
            out_flip_signal(out);
            if !opens[..nopens].contains(&o) {
                if nopens < opens.len() { opens[nopens] = o; nopens += 1; }
                else { tags |= drm_event_poll_tag(o); }
            }
            n += 1;
        }
    }
    drop(ready);
    drop(pend);
    if n != 0 {
        LAST_FLIP_DELIVER_TICK.store(sched::ticks(), Ordering::Relaxed);
        FLIPS_IRQ_DELIVERED.fetch_add(n, Ordering::Relaxed);
        DELIVERED_SEQ.add(n);
        for &o in &opens[..nopens] { drm_event_wake(o); }
        if tags != 0 && !sched::try_wake_poll_tagged(tags) { sched::request_poll_wake_tagged(tags); }
    }
    true
}

/// The targeted-wake tag of `open_id`'s event queue: what a card fd's
/// VFS_POLL reports (servers/drm) and what every READY_EVENTS push wakes.
/// It used to be neither: DRM polls reported `POLL_TAG_ALL`, which made
/// cosmic-comp's whole epoll mask a broadcast one (woken by every unix-socket
/// write, eventfd and epoll_ctl in the system), and each delivered flip woke
/// every parked poller in the system (~24 threads per flip on the idle
/// greeter).
pub fn drm_event_poll_tag(open_id: u32) -> u64 {
    sched::poll_tag(sched::poll_class::DRM, 0x4000_0000 | open_id)
}

/// The exact key of `open_id`'s event queue (same bit as
/// `drm_event_poll_tag`): what the VFS_POLL reply names and what every
/// READY_EVENTS push wakes, so a poller whose bloom mask merely shares the bit
/// is not woken (lane panelwake: the bit-only wake woke ~18 tasks per flip).
pub fn drm_event_poll_key(open_id: u32) -> u64 {
    sched::poll_key(sched::poll_class::DRM, 0x4000_0000 | open_id)
}

/// Wake the pollers of `open_id`'s event queue from IRQ/tick context, keyed;
/// a contended RUN_QUEUE defers the keyed wake to the next tick rather than
/// dropping it (the events are already queued, so a lost wake would strand
/// them).
fn drm_event_wake(open_id: u32) {
    let k = drm_event_poll_key(open_id);
    if !sched::try_wake_poll_key(k) { sched::request_poll_wake_key(k); }
}

/// Flip events delivered on their present's fence (the interrupt path), as
/// against `DELIVERED_SEQ`, which counts both paths.
static FLIPS_IRQ_DELIVERED: AtomicU64 = AtomicU64::new(0);

/// Live-object census for the `[DRMSTAT]` line: `(dumb, dumb_retired, blob_objs,
/// blob_handles)`.
///
/// DERIVED, NOT MAINTAINED. The maps *are* the census, so the numbers come from
/// `.len()` (and one filtered count) rather than from increment/decrement sites.
/// A hand-kept counter can only drift from the maps it claims to describe; this
/// one cannot.
///
/// READING IT:
///   * `bo_bhnd` sustained above `bo_blob` — more gem handles than objects —
///     is a **handle leak**: handles are being minted and never retired.
///   * `bo_blob` above `bo_bhnd` is the healthy converse: objects outliving
///     their handles because an exported dmabuf fd still pins them.
///   * `bo_dumbret` climbing monotonically is the **retention leak**: dumb
///     records retired as handles but never dropped by their last exporting fd.
///   * `bo_dumb` must be bounded over a session. Unbounded growth there means
///     handles minted by an import path are outliving their release — the
///     defect `65fb20c` fixed, reappearing. Note the expected magnitude is
///     per *exported buffer*, not per composited frame: a 185 s census of a
///     live session recorded 5 dumb creates, 5 PRIME exports and 1 free, then
///     froze, because cosmic-comp exports at allocation and not per frame.
///
/// LOCKING — the whole reason this is a separate function. `drm_tick` runs in
/// **IRQ context at 100 Hz**. A blocking `.lock()` here deadlocks the instant
/// the tick interrupts a thread on the same CPU that already holds one of these
/// mutexes from an ioctl — the `RUN_QUEUE` freeze shape, which wedges every CPU
/// with no panic. So: `try_lock()` only, never `.lock()`, and specifically NOT
/// `blob_obj_count()`, which blocks and is for syscall context.
///
/// A field that could not be sampled reads `u64::MAX`, not 0, so a missed
/// sample is legible as *missed*. Zero would be indistinguishable from "every
/// object was freed", which is exactly the conclusion this instrument exists to
/// support or refute. Occasional `u64::MAX` under load is expected; a field
/// stuck there means the lock is never free and the sample is worthless.
fn bo_census() -> (u64, u64, u64, u64) {
    const MISSED: u64 = u64::MAX;
    let (dumb, dumb_retired) = match DUMB_BUFFERS.try_lock() {
        Some(m) => (
            m.len() as u64,
            m.values().filter(|b| !b.handle_live).count() as u64,
        ),
        None => (MISSED, MISSED),
    };
    let blob_objs = match BLOB_OBJS.try_lock() {
        Some(m) => m.len() as u64,
        None => MISSED,
    };
    let blob_handles = match BLOB_BUFFERS.try_lock() {
        Some(m) => m.len() as u64,
        None => MISSED,
    };
    (dumb, dumb_retired, blob_objs, blob_handles)
}

/// 100 Hz tick hook (IRQ context): promote at most one pending flip to readable,
/// throttled to ~50 Hz. MUST be non-blocking (try_lock only) and MUST NOT wake
/// pollers when nothing is delivered — otherwise idle CPU regresses. Registered
/// by the DRM server at init. Consistent lock order (PENDING then READY) + the
/// read/flip paths each touching only one of the two means no deadlock.
pub fn drm_tick() {
    // Control-queue completions first: they retire fences and free the ring,
    // and everything below (out-fences, waiters) is downstream of them. The
    // hook that lets `ctrlq_tick` call back into this layer is installed on
    // the first tick, which is also the first moment either side runs.
    if !FENCE_HOOK_INSTALLED.swap(true, Ordering::AcqRel) {
        crate::vgpu::set_fence_event_hook(gpu_fence_event);
    }
    crate::vgpu::ctrlq_tick();
    // Backend-completed events whose IRQ-time delivery lost a try_lock.
    let _ = hw_events_drain();
    // A fence that retired while `gpu_fence_event` lost a try_lock, or that a
    // task-context reap retired without raising the hook, is delivered here.
    flip_fence_service();
    let now = sched::ticks();
    if DRM_STATS {
        let ls = LAST_STAT_TICK.load(Ordering::Relaxed);
        if now.wrapping_sub(ls) >= 200 {
            LAST_STAT_TICK.store(now, Ordering::Relaxed);
            crate::pci::serial_debug("[DRMSTAT] t=");
            crate::pci::serial_debug_hex_64(now);
            crate::pci::serial_debug(" flips_sub=");
            crate::pci::serial_debug_hex_64(FLIPS_SUBMITTED.load(Ordering::Relaxed));
            crate::pci::serial_debug(" flips_del=");
            crate::pci::serial_debug_hex_64(DELIVERED_SEQ.total());
            crate::pci::serial_debug(" dirtyfb=");
            crate::pci::serial_debug_hex_64(DIRTYFB_CALLS.load(Ordering::Relaxed));
            crate::pci::serial_debug(" clips=");
            crate::pci::serial_debug_hex_64(DIRTYFB_CLIPS.load(Ordering::Relaxed));
            crate::pci::serial_debug(" flip_us=");
            crate::pci::serial_debug_hex_64(FLIP_US_TOTAL.load(Ordering::Relaxed));
            // Primary-plane damage. `flips_sub` now counts only presents that
            // moved pixels, so `flips_sub < atomic` is the win this measures.
            crate::pci::serial_debug(" dmg_full=");
            crate::pci::serial_debug_hex_64(DAMAGE_FULL.load(Ordering::Relaxed));
            crate::pci::serial_debug(" dmg_rect=");
            crate::pci::serial_debug_hex_64(DAMAGE_RECT.load(Ordering::Relaxed));
            crate::pci::serial_debug(" dmg_skip=");
            crate::pci::serial_debug_hex_64(DAMAGE_SKIP.load(Ordering::Relaxed));
            crate::pci::serial_debug(" dmg_px=");
            crate::pci::serial_debug_hex_64(DAMAGE_PX.load(Ordering::Relaxed));
            crate::pci::serial_debug(" blobs=");
            crate::pci::serial_debug_hex_64(BLOBS_CREATED.load(Ordering::Relaxed));
            // Cursor-plane traffic. Once the atomic cursor plane is live,
            // pointer motion should show up here as `curs_mv` climbing while
            // `flips_sub` stays flat — that is the whole point of the lane.
            crate::pci::serial_debug(" curs_up=");
            crate::pci::serial_debug_hex_64(CURSOR_UPDATES.load(Ordering::Relaxed));
            crate::pci::serial_debug(" curs_mv=");
            crate::pci::serial_debug_hex_64(CURSOR_MOVES.load(Ordering::Relaxed));
            crate::pci::serial_debug(" atomic=");
            crate::pci::serial_debug_hex_64(ATOMIC_COMMITS.load(Ordering::Relaxed));
            crate::pci::serial_debug(" atest=");
            crate::pci::serial_debug_hex_64(ATOMIC_TESTS.load(Ordering::Relaxed));
            crate::pci::serial_debug(" cplane=");
            crate::pci::serial_debug_hex_64(CURSOR_PLANE_SEEN.load(Ordering::Relaxed));
            // Guest-side witness that injected input reached the kernel ring at
            // all. Without it, "pointer moves produced no cursor traffic" cannot
            // be told apart from "the moves never arrived" — QMP accepting
            // input-send-event only proves the host queued them.
            crate::pci::serial_debug(" evpush=");
            crate::pci::serial_debug_hex_64(evdev_server::events_pushed());
            // Live-object census, DERIVED from the maps (see `bo_census`). New
            // fields go at the END of the line, never in the middle: `c5abb8d`
            // inserted five `dmg_*` fields mid-line and every position-keyed
            // parser downstream silently reported zero for everything after
            // them. `0xffffffffffffffff` in any of these four means the sample
            // was skipped on lock contention, NOT that the map is empty.
            let (bo_dumb, bo_dumbret, bo_blob, bo_bhnd) = bo_census();
            crate::pci::serial_debug(" bo_dumb=");
            crate::pci::serial_debug_hex_64(bo_dumb);
            crate::pci::serial_debug(" bo_dumbret=");
            crate::pci::serial_debug_hex_64(bo_dumbret);
            crate::pci::serial_debug(" bo_blob=");
            crate::pci::serial_debug_hex_64(bo_blob);
            crate::pci::serial_debug(" bo_bhnd=");
            crate::pci::serial_debug_hex_64(bo_bhnd);
            // Poll wakes actually issued, against `evpush` above (wakes the
            // uncoalesced path would have issued). Their ratio measures
            // `evdev_server::WAKE_MODE`: equal under the baseline, ~1/2 on keys
            // and ~1/3 on motion under SYN-only, and bounded by the tick rate
            // under burst coalescing however fast input arrives. END of the
            // line, per the rule above — never inserted mid-line.
            crate::pci::serial_debug(" pollwake=");
            crate::pci::serial_debug_hex_64(evdev_server::poll_wakes());
            // Control-queue stall census. `submit` spins the vCPU for the whole
            // host round trip, so these say whether a freeze is the guest
            // waiting on the host rather than the guest being busy. Mean is
            // ctrlq_us/ctrlq_n; ctrlq_max is the outlier a mean hides.
            crate::pci::serial_debug(" ctrlq_n=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqCmds));
            crate::pci::serial_debug(" ctrlq_us=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqSpinUs));
            crate::pci::serial_debug(" ctrlq_max=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqSpinMaxUs));
            crate::pci::serial_debug(" ctrlq_to=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqTimeouts));
            // Asynchronous-submission census (END of line, per the rule above).
            // `ctrlq_us` above is now vCPU time actually spent waiting;
            // `ctrlq_lat_us` is how long the host took over the async commands
            // nobody waited for. `now_us` is `monotonic_us` itself, so a reader
            // can check every `*_us` field against wall time: `now_us / 10_000`
            // and `t` are the same clock in different units (since 2026-09-18
            // on x86_64 too — it used to be a raw TSC/1000, 4.5x fast on a
            // 7950X).
            crate::pci::serial_debug(" ctrlq_async=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqAsync));
            crate::pci::serial_debug(" ctrlq_sync=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqSync));
            crate::pci::serial_debug(" ctrlq_lat_us=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqAsyncLatUs));
            crate::pci::serial_debug(" ctrlq_lat_max=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqAsyncLatMaxUs));
            crate::pci::serial_debug(" ctrlq_room=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqRoomWaits));
            crate::pci::serial_debug(" ctrlq_refused=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqAsyncRefused));
            crate::pci::serial_debug(" outfence_n=");
            crate::pci::serial_debug_hex_64(OUT_FENCES_N.load(Ordering::Relaxed) as u64);
            crate::pci::serial_debug(" now_us=");
            crate::pci::serial_debug_hex_64(crate::snd::monotonic_us());
            crate::pci::serial_debug(" ctrlq_irqs=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqIrqs));
            crate::pci::serial_debug(" flips_irq=");
            crate::pci::serial_debug_hex_64(FLIPS_IRQ_DELIVERED.load(Ordering::Relaxed));
            crate::pci::serial_debug(" ctrlq_parked=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqParked));
            crate::pci::serial_debug(" intx_spurious=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::IntxSpurious));
            crate::pci::serial_debug(" park_kicks=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqParkKicks));
            // Since 2026-09-24 `ctrlq_parked` itself counts waits that really
            // parked, so `park_phase` repeats it (kept for the field layout).
            crate::pci::serial_debug(" park_phase=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqParked));
            for (i, h) in (0..crate::vgpu::WAIT_HIST_LEN).map(|i| (i, crate::vgpu::wait_hist(i))) {
                crate::pci::serial_debug([" wh0=", " wh1=", " wh2=", " wh3=", " wh4="][i]);
                crate::pci::serial_debug_hex_64(h);
            }
            // Synchronous waits run with VIRTIO_GPU released, and the wake
            // census: parked waits that found their answer unreaped on waking
            // (`stranded`) and the subset whose park spanned a tick
            // (`lost_wake`, woken by their own tick, not the completion).
            crate::pci::serial_debug(" unlocked_waits=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqUnlockedWaits));
            crate::pci::serial_debug(" stranded=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqParkStranded));
            crate::pci::serial_debug(" lost_wake=");
            crate::pci::serial_debug_hex_64(
                crate::vgpu::stat(crate::vgpu::VgStat::CtrlqLostWakes));
            crate::pci::serial_debug("\n");
        }
    }
    // Deferred-wake backstop for syncobj fence retirement. Ahead of the flip
    // throttle's early return because it is not a flip and must not be gated on
    // one; free when nothing is waiting (one relaxed load), which is what keeps
    // idletest's zero-idle-wake property intact.
    syncobj_tick();
    // Sync files (poll readiness) whose fence retired; one relaxed load when
    // none is pending.
    crate::sync_file::tick();

    // Deferred retirement of stub v3d submissions — the stand-in for the GPU
    // completion interrupt. Ahead of the flip throttle for the same reason
    // `syncobj_tick` is: it is not a flip and must not be paced by one. One
    // relaxed load when nothing is in flight, which is what keeps `idletest`'s
    // zero-idle-wake property intact on a build where v3d is never armed.
    v3d_tick();
    out_flip_retry();

    let last = LAST_FLIP_DELIVER_TICK.load(Ordering::Relaxed);
    // One tick (~10 ms) since the last delivery. The throttle exists so an idle
    // compositor cannot spin — one event per tick still guarantees that, and
    // idletest guards the property. Do NOT drain the whole queue here.
    if now.wrapping_sub(last) < 1 { return; }

    let mut pend = match PENDING_FLIPS.try_lock() { Some(g) => g, None => return };
    // The front entry is the tick's to deliver only when it is unfenced or its
    // fence has gone unanswered for the fallback window; a fenced one inside
    // the window belongs to `flip_fence_service`, which ran just above through
    // `ctrlq_tick` if the fence retired.
    //
    // Compared on `arch_monotonic_ns()`, NOT the tick counter `now` above —
    // see the note on `PENDING_FLIPS`'s entry shape. A tick-count comparison
    // here let the fallback fire after as little as one real tick period
    // instead of the intended two, occasionally racing ahead of a real (not
    // lost) fence retirement under real GPU present latency.
    let now_ns = unsafe { arch_monotonic_ns() };
    let tick_due = match pend.front() {
        Some(&(_, f, queued, _, _)) => f == 0 || now_ns.wrapping_sub(queued) >= FLIP_FALLBACK_NS,
        None => false,
    };
    if !tick_due { return; }
    let mut ready = match READY_EVENTS.try_lock() { Some(g) => g, None => return };
    if let Some((blob, _, _, o, out)) = pend.pop_front() {
        if !flip_is_silent(&blob) { ready.push_back((o, blob)); }
        out_flip_signal(out);
        drop(ready);
        drop(pend);
        LAST_FLIP_DELIVER_TICK.store(now, Ordering::Relaxed);
        DELIVERED_SEQ.bump();
        drm_event_wake(o);
    }
}

/// Drain whole (32-byte) DRM events of `open_id` into `out`, in order.
/// Returns bytes written (0 = EAGAIN). Other opens' events stay queued.
pub fn drm_read_events(open_id: u32, out: &mut [u8]) -> usize {
    let mut ready = READY_EVENTS.lock();
    let mut written = 0;
    let mut i = 0;
    while i < ready.len() && out.len() - written >= 32 {
        if ready[i].0 != open_id { i += 1; continue; }
        if let Some((_, ev)) = ready.remove(i) {
            out[written..written + 32].copy_from_slice(&ev);
            written += 32;
        }
    }
    written
}

/// Poll readiness for a card fd: true when an event of `open_id` is queued.
fn drm_has_events(open_id: u32) -> bool {
    READY_EVENTS.lock().iter().any(|&(o, _)| o == open_id)
}

/// Drop every event, pending or ready, that a closing open still had queued.
/// Nobody can read them any more; left in place, a pending one would also
/// hold up the queue behind it until the tick fallback.
fn drm_events_release_open(open_id: u32) {
    crate::drm_vblank::release_open(open_id);
    {
        let mut pend = PENDING_FLIPS.lock();
        let mut i = 0;
        while i < pend.len() {
            if pend[i].3 == open_id {
                if pend[i].4 != 0 {
                    // The commit outlives the open (Linux keeps it): the entry
                    // stays queued with its event dropped (silent) and its out
                    // fence signals when the flip completes, in queue order.
                    pend[i].0[4] = 0;
                    i += 1;
                } else {
                    pend.remove(i);
                }
            } else { i += 1; }
        }
    }
    hw_events_release_open(open_id);
    READY_EVENTS.lock().retain(|e| e.0 != open_id);
}

// ── DRM master ───────────────────────────────────────────────────────────────
//
// Master is per *open* of card0 and it is what decides who may move pixels into
// the shared hardware surface. Before this, SET_MASTER and DROP_MASTER were a
// pair of unconditional `Ok(0)`s and nothing anywhere returned EACCES, so
// `fb_vt_scanout_revoke` — the VT layer taking the display back — was a
// suggestion: the client's very next present re-claimed the scanout and the
// console flickered straight back out. Switching away from a live compositor
// was a race the compositor won, and switching away from a *wedged* one, which
// is the case the whole VT item exists for, could not be done at all.
//
// **Which ioctls are gated is derived, not guessed.** Every path that takes the
// surface bumps `crate::drm::device::SCANOUT_WRITES` (drm/device.rs:370 and
// :442), and those two sites are reachable only from SETCRTC, PAGE_FLIP,
// ATOMIC, DIRTYFB and the three custom LeandrOS codes 0x1001/0x1004/0x1005.
// Gating exactly that set closes the re-claim hole completely — and, just as
// importantly, no virtgpu *render* ioctl can reach it, so a Vulkan client on
// either node is untouched by any of this.
//
// The refusal happens BEFORE the dispatch `match`, which is also where the
// present counter is sampled: an ioctl that is refused never runs, so it can
// never claim.
//
// ── VT scoping ───────────────────────────────────────────────────────────────
//
// A grant is remembered together with the VT that was on screen when it was
// made, and it is armed only while that VT is still on screen. The suspension
// is therefore **derived**: a VT switch writes nothing into the DRM layer and
// cannot race a present, because the moment `ACTIVE` moves, `master_ok` is
// already false for everyone whose VT just left. Switching back re-arms it by
// the same computation.
//
// **The auto-rearm is deliberate and load-bearing.** Master is suspended, never
// destroyed. A compositor that does not re-issue SET_MASTER on resume — and
// nothing obliges it to — would otherwise come back to a permanently dead
// display with no console underneath it either, because its VT is KD_GRAPHICS
// and the console stays gated off. "Cannot present while backgrounded" is the
// property we want; "cannot ever present again" is a wedge.
//
// We cannot ask which VT a card0 fd belongs to — there is no such association,
// on Linux either — so "the caller's VT" means "the VT that was active when this
// open was granted master". That is enough for the only question anyone asks:
// whether the holder is in the foreground.
//
// ── One master per VT ────────────────────────────────────────────────────────
//
// There is one grant **per VT**, not one per device. With a single
// device-wide grant, two graphical sessions on two VTs could not both work:
// COSMIC drops master when its VT goes to the background (smithay's
// `DrmDevice::pause`), a KMS client on a text VT (DOOM) then took the one
// slot implicitly at its first present, and when the user switched back
// COSMIC's SET_MASTER was answered EBUSY for as long as that client lived —
// a desktop that could not present again. A compositor that does NOT drop
// master on pause had the mirror image: its suspended grant held the slot,
// and every present from the text VT's client was refused EACCES.
//
// Linux gets the same outcome through logind: master is revoked from the
// session whose VT goes to the background and granted to the session whose VT
// comes forward, so "the DRM master" is always the foreground VT's. Keeping a
// slot per VT is that rule with the revocation derived instead of performed:
// only the active VT's slot can present, so a background holder is suspended
// exactly as before (and re-armed on the switch back without asking), while
// another VT can still have a master of its own.

/// The card0 open holding DRM master on each VT (index = VT number - 1), or 0.
static MASTER_BY_VT: [AtomicU32; tty_server::vt::VT_COUNT] =
    [const { AtomicU32::new(0) }; tty_server::vt::VT_COUNT];

/// The slot of the VT on screen.
fn active_slot() -> &'static AtomicU32 {
    let vt = tty_server::vt::active().clamp(1, tty_server::vt::VT_COUNT);
    &MASTER_BY_VT[vt - 1]
}

/// The VT (1-based) on which `open_id` holds master, if any.
fn master_vt_of(open_id: u32) -> Option<usize> {
    MASTER_BY_VT.iter().position(|s| s.load(Ordering::SeqCst) == open_id).map(|i| i + 1)
}

/// Grant the active VT's slot to `open_id` if it is free.
fn master_grant_active(open_id: u32) -> bool {
    if tty_server::vt::release_pending() { return false; }
    let vt = tty_server::vt::active().clamp(1, tty_server::vt::VT_COUNT);
    if MASTER_BY_VT[vt - 1]
        .compare_exchange(0, open_id, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        note_master(open_id, vt);
        true
    } else {
        false
    }
}

/// Ioctls that may only be issued by the DRM master of the VT on screen.
///
/// A list, unlike the console-claim rule it sits next to, because a *refusal*
/// has to be decided before the ioctl runs and therefore cannot be derived from
/// what the ioctl did. The list is kept honest by the counter: anything added
/// later that presents will bump `SCANOUT_WRITES` from outside this set, which
/// is the same observable that caught the previous hardcoded list missing
/// DRM_IOCTL_MODE_ATOMIC.
fn requires_master(cmd: u32) -> bool {
    matches!(
        cmd,
        DRM_IOCTL_MODE_SETCRTC
            | DRM_IOCTL_MODE_PAGE_FLIP
            | DRM_IOCTL_MODE_ATOMIC
            | DRM_IOCTL_MODE_DIRTYFB
            | DRM_IOCTL_MODE_OBJ_SETPROPERTY
            | DRM_IOCTL_AUTH_MAGIC
            | 0x1001 // set mode
            | 0x1004 // flip page
            | 0x1005 // set plane
    )
}

/// May this ioctl be issued on the render node? Linux's DRM_RENDER_ALLOW flags
/// (`drm_ioctls[]` and the drivers' tables): the driver-private block except
/// i915's display calls, and of the core ioctls the identity, capabilities,
/// GEM close, PRIME and sync objects. `cmd` 0x1007 is `sys_mmap`'s own.
pub fn render_allowed(cmd: u32) -> bool {
    if cmd == 0x1007 { return true; }
    if (cmd >> 8) & 0xFF != 0x64 { return false; }
    match cmd & 0xFF {
        0x00 | 0x09 | 0x0C | 0x2D | 0x2E | 0xBF..=0xC5 | 0xCA..=0xCD | 0xCF | 0xD1 => true,
        // SETPARAM, GET_PIPE_FROM_CRTC_ID, OVERLAY_*, *_SPRITE_COLORKEY
        0x47 | 0x65 | 0x67 | 0x68 | 0x6A | 0x6B =>
            v3d_active() || crate::gpu_uapi::backend().map_or(true, |b| b.name != "i915"),
        0x40..=0x9F => true,
        _ => false,
    }
}

/// True when `open_id` holds master **and** the VT it holds it on is the one on
/// screen. Two relaxed-ish atomic loads and nothing else — this is on the path
/// of every present.
fn master_ok(open_id: u32) -> bool {
    // A VT_PROCESS release in flight suspends master for everyone: ACTIVE still
    // names the outgoing VT until the owner answers VT_RELDISP, so without this
    // a present issued from inside the release handler reached the scanout
    // (the VT-switch flash). PHASE is stored before the release signal is sent,
    // so the handler always observes it.
    open_id != 0
        && !tty_server::vt::release_pending()
        && active_slot().load(Ordering::SeqCst) == open_id
}

/// Gate one master-only ioctl, granting master implicitly on first use.
///
/// Linux hands a client implicit master at `drm_open` when the device has none.
/// We have no VFS_OPEN arm in the DRM server at all — `servers/drm/src/lib.rs`
/// sees VFS_IOCTL/READ/POLL/CLOSE and nothing else — so the first master-gated
/// ioctl from an open is our equivalent of that moment. It is what keeps every
/// existing client working unchanged: `drmsmoke` and DOOM never issue
/// SET_MASTER, and a gate that required it would have refused both.
fn master_gate(open_id: u32) -> Result<(), DriverError> {
    // An open with no identity cannot be arbitrated in either direction: there
    // is nothing to record as the holder and nothing to compare a later ioctl
    // against. That is the legacy `Driver::handle` path, which behaves exactly
    // as it did before.
    if open_id == 0 { return Ok(()); }
    if master_ok(open_id) { return Ok(()); }
    // The implicit grant stands in for Linux's grant at *open*, so an open gets
    // it at most once. One that has held master and dropped it is a non-master
    // from then on until it issues SET_MASTER again — exactly Linux, where a
    // present after DROP_MASTER is EACCES. Without this, a compositor whose
    // seat backend drops master on a switch away (smithay's `DrmDevice::pause`)
    // would silently re-take it on its next in-flight present — on the VT it
    // just left, painting over the console the user switched to.
    if master_was_held(open_id) {
        vtstats::MASTER_GATE_REFUSED.fetch_add(1, Ordering::Relaxed);
        return Err(DriverError::Access);
    }
    // One grant per open: an open holding master on a background VT is
    // suspended there, not handed a second VT by presenting on this one.
    if master_vt_of(open_id).is_none() && master_grant_active(open_id) {
        vtstats::MASTER_IMPLICIT.fetch_add(1, Ordering::Relaxed);
        Ok(())
    } else {
        vtstats::MASTER_GATE_REFUSED.fetch_add(1, Ordering::Relaxed);
        Err(DriverError::Access)
    }
}

use tty_server::vt::stats as vtstats;

/// card0 opens that have held master at some point (and are still open). See
/// `master_gate`. 64 covers every concurrent card0 open in practice; an open
/// that does not fit is simply not remembered, which degrades to the previous
/// behaviour (it may be granted implicitly again) rather than refusing it.
static MASTER_HELD: spin::Mutex<[u32; 64]> = spin::Mutex::new([0; 64]);

fn master_was_held(open_id: u32) -> bool {
    MASTER_HELD.lock().iter().any(|&o| o == open_id)
}

fn master_mark_held(open_id: u32) {
    let mut t = MASTER_HELD.lock();
    if t.iter().any(|&o| o == open_id) { return; }
    if let Some(slot) = t.iter_mut().find(|o| **o == 0) { *slot = open_id; }
}

fn master_forget(open_id: u32) {
    for o in MASTER_HELD.lock().iter_mut() { if *o == open_id { *o = 0; } }
}

/// Mirror a grant (`open_id` != 0) or a release of `vt`'s slot into
/// `/proc/vtstat` (measurement only).
fn note_master(open_id: u32, vt: usize) {
    if open_id != 0 { master_mark_held(open_id); }
    if (1..=tty_server::vt::VT_COUNT).contains(&vt) {
        vtstats::MASTER_BY_VT[vt - 1].store(open_id, Ordering::Relaxed);
    }
    vtstats::MASTER_HOLDER.store(open_id, Ordering::Relaxed);
    vtstats::MASTER_HOLDER_VT.store(if open_id == 0 { 0 } else { vt as u32 }, Ordering::Relaxed);
}

/// Release every slot `open_id` holds (at most one). True if it held any.
fn master_release(open_id: u32) -> bool {
    let mut any = false;
    for (i, slot) in MASTER_BY_VT.iter().enumerate() {
        if slot.compare_exchange(open_id, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            note_master(0, i + 1);
            any = true;
        }
    }
    any
}

/// True while any open holds DRM master on any VT.
pub fn any_master() -> bool { MASTER_BY_VT.iter().any(|s| s.load(Ordering::SeqCst) != 0) }

/// Diagnostic klog line for master hand-over (lane lapgreet). dmesg only;
/// rate-limited to 8 lines per boot so a spinning client cannot flood it.
fn master_trace(msg: alloc::string::String) {
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 8 { return; }
    extern "C" { fn klog_write_only(s: *const u8, len: usize); }
    let line = alloc::format!("drm: {}\n", msg);
    unsafe { klog_write_only(line.as_ptr(), line.len()); }
}

/// A failed extra-pipe check/apply of an atomic commit (TEST_ONLY included): the
/// errno and the config, rate-limited to 32 lines per boot.
fn commit_fail_trace(what: &str, e: &DriverError, cfg: &crate::gpu_kms::KmsPipeCfg) {
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 32 { return; }
    extern "C" { fn klog_write_only(s: *const u8, len: usize); }
    let mut c = alloc::string::String::new();
    for (i, e) in cfg.iter().enumerate() {
        match e { Some((conn, t)) => c.push_str(&alloc::format!(" pipe{}=conn{} {}x{}@{}kHz", i + 2, conn, t.h[0], t.v[0], t.clock_khz)), None => c.push_str(&alloc::format!(" pipe{}=off", i + 2)) }
    }
    let line = alloc::format!("drm: atomic commit: extra-pipe {} failed: {:?};{}\n", what, e, c);
    unsafe { klog_write_only(line.as_ptr(), line.len()); }
}

/// Part of an atomic commit the driver refused after another part was applied (see
/// `std_handle_atomic`): the commit still succeeds. Rate-limited to 32 lines per boot.
fn commit_late_fail(what: &str, crtc: usize, e: &DriverError) {
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) >= 32 { return; }
    extern "C" { fn klog_write_only(s: *const u8, len: usize); }
    let line = alloc::format!("drm: atomic commit: {} of CRTC {} failed after the check: {:?}; the plane keeps its old contents\n", what, crtc + 1, e);
    unsafe { klog_write_only(line.as_ptr(), line.len()); }
}

/// `DRM_IOCTL_SET_MASTER`.
fn master_set(open_id: u32) -> Result<usize, DriverError> {
    if open_id == 0 { return Ok(0); }
    if let Some(vt) = master_vt_of(open_id) {
        // Already master. Answering 0 is required — a compositor re-asserts
        // master on every session resume and must not be told EBUSY by itself.
        // Backgrounded, the honest answer is EACCES: the grant is intact but
        // suspended, and the caller cannot present with it. Note this does NOT
        // move the grant to the current VT; re-arming is the switch back's job,
        // not a client's, or a background SET_MASTER would be a way to steal a
        // console.
        return if vt == tty_server::vt::active() {
            vtstats::MASTER_SET_OK.fetch_add(1, Ordering::Relaxed);
            Ok(0)
        } else {
            vtstats::MASTER_SET_ACCES.fetch_add(1, Ordering::Relaxed);
            Err(DriverError::Access)
        };
    }
    if master_grant_active(open_id) {
        vtstats::MASTER_SET_OK.fetch_add(1, Ordering::Relaxed);
        Ok(0)
    } else {
        // The VT on screen has a master already.
        vtstats::MASTER_SET_BUSY.fetch_add(1, Ordering::Relaxed);
        master_trace(alloc::format!(
            "SET_MASTER EBUSY open_id {} (holder open_id {})",
            open_id, vtstats::MASTER_HOLDER.load(Ordering::Relaxed)));
        Err(DriverError::Busy)
    }
}

/// `DRM_IOCTL_DROP_MASTER`.
fn master_drop(open_id: u32) -> Result<usize, DriverError> {
    if open_id == 0 { return Ok(0); }
    if master_release(open_id) {
        vtstats::MASTER_DROP_OK.fetch_add(1, Ordering::Relaxed);
        Ok(0)
    } else {
        vtstats::MASTER_DROP_INVAL.fetch_add(1, Ordering::Relaxed);
        Err(DriverError::NotMaster)
    }
}

/// Forget master grants. `open_id` 0 clears every VT's, whoever holds them.
///
/// Two call sites, for two different reasons: a card0 open going away (its
/// master dies with it, or the VT is unusable until reboot), and the panic
/// handler's `console_force_reclaim`, which takes the display back
/// unconditionally and must not leave a master able to take it away again.
pub fn drm_master_clear(open_id: u32) {
    if open_id == 0 {
        for (i, slot) in MASTER_BY_VT.iter().enumerate() {
            if slot.swap(0, Ordering::SeqCst) != 0 { note_master(0, i + 1); }
        }
        return;
    }
    if master_release(open_id) {
        master_trace(alloc::format!("master released open_id {} (last close)", open_id));
        vtstats::MASTER_CLEARED.fetch_add(1, Ordering::Relaxed);
    }
}

/// DRM device interface for userspace communication
pub struct DrmDeviceInterface {
    driver: DrmDriver,
    _device_path: &'static str,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FramebufferInfo {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
}

impl DrmDeviceInterface {
    /// Create new DRM device interface
    pub fn new() -> Self {
        Self {
            driver: DrmDriver::new(),
            _device_path: "/dev/dri/card0",
        }
    }

    /// Handle incoming IPC messages.
    ///
    /// `open_id` identifies which *open* of card0 this ioctl arrived on (the
    /// VFS's per-open cookie, ioctl slot 4). It is a parameter, not state on
    /// `self`, because port handlers run synchronously on the caller's thread:
    /// this method is re-entrant across clients and faults on user memory.
    /// 0 means "no open identity" — the 3D arms refuse it.
    /// PAN: bounce the ioctl's top-level argument struct (size/direction from
    /// the `_IOC` encoding of `cmd`) through kernel memory so the handlers never
    /// touch user memory directly; pointers nested inside the struct go through
    /// `uread`/`ucp_in`/`ucp_out`. Like Linux, the struct is copied back out
    /// whatever the handler returned.
    pub fn handle_ioctl(&mut self, cmd: u32, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        let (dir, size) = match legacy_arg_size(cmd) {
            Some(n) => (3, n),
            None => ((cmd >> 30) & 3, ((cmd >> 16) & 0x3fff) as usize),
        };
        if dir == 0 || size == 0 || backend_takes_user_arg(cmd) {
            return self.handle_ioctl_inner(cmd, arg, open_id);
        }
        // Every command that gets here has an argument struct: no handler below sees a pointer that is not `kbuf`.
        if arg == 0 { return Err(DriverError::Errno(14)); } // EFAULT
        // Linux drm_ioctl(): dispatch on the NR, copy min(user, kernel) bytes
        // in (rest zero-filled) and min(user, kernel) back out, so a struct
        // that grew in newer userspace (virtgpu RESOURCE_CREATE_BLOB 48 -> 56
        // with blob_hints) or an older shorter one both work.
        let user_size = size;
        let (cmd, size) = match canon_drm_cmd(cmd) {
            Some(c) => (c, ((c >> 16) & 0x3fff) as usize),
            None => (cmd, size),
        };
        let copy_len = ::core::cmp::min(user_size, size);
        let mut kbuf = vec![0u64; (size + 7) / 8 + 1];
        let kp = kbuf.as_mut_ptr() as *mut u8;
        if dir & 1 != 0 || dir == 3 {
            if unsafe { sched::uaccess::copy_from_user(kp, arg, copy_len) } != 0 {
                return Err(DriverError::InvalidParameter);
            }
        }
        let r = self.handle_ioctl_inner(cmd, kp as usize, open_id);
        if dir & 2 != 0 {
            if unsafe { sched::uaccess::copy_to_user(arg, kp, copy_len) } != 0 && r.is_ok() {
                return Err(DriverError::InvalidParameter);
            }
        }
        r
    }

    fn handle_ioctl_inner(&mut self, cmd: u32, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        PRESENT_OPEN.store(open_id, Ordering::SeqCst);
        crate::pci::rdebug("[DRM-IF] handle_ioctl cmd=");
        crate::pci::rdebug_hex(cmd);
        crate::pci::rdebug("\n");

        // MASTER GATE. Deliberately ahead of the present-counter sample and the
        // dispatch `match` below: a refused ioctl must not reach a handler, and
        // therefore cannot claim the scanout on its way out. Putting it after
        // the match — refusing the *result* — would let the present land first
        // and leave the console gated off by the very ioctl we rejected.
        if requires_master(cmd) {
            master_gate(open_id)?;
        }

        // The DRM device lock is a spin::Mutex. It must NOT be held across any
        // dereference of user memory: a demand-paging fault taken under a spinlock
        // is the 82d0cc3 all-vCPU freeze class (no panic, IF=0 on every vCPU).
        // We therefore lock PER ARM, only around device-state access. The new K4
        // arms strictly copy the user struct into a kernel local BEFORE locking
        // and write results back AFTER dropping the lock. The pre-existing arms
        // operate on small fixed ioctl structs that the caller filled on its own
        // always-resident stack immediately before the syscall.
        //
        // SCANOUT CLAIM: whichever open just moved pixels into the hardware
        // surface owns it, and the framebuffer console must stop painting over
        // it — the console draws into that same buffer, and its scroll memmoves
        // the whole thing (see `drm_scanout_claim` in
        // drivers/src/framebuffer.rs). Sampling the present counter across the
        // dispatch is what replaces the old hardcoded list of "console-killing"
        // ioctl numbers: that list named SETCRTC and PAGE_FLIP and two custom
        // codes, and missed DRM_IOCTL_MODE_ATOMIC entirely, so an atomic
        // compositor scanned out with the console still live underneath it.
        // Deriving the claim from the present itself covers every path,
        // including ones added later.
        //
        // Two card0 opens issuing ioctls on two vCPUs in the same instant can
        // misattribute a present to the wrong open. The cost is the console
        // returning one close early rather than late, and a KMS master is
        // single here — where it was not, this would need the open id threaded
        // down to the composite instead.
        let presents_before = crate::drm::device::SCANOUT_WRITES.load(Ordering::Relaxed);

        // V3D FIRST, AND ONLY WHEN ARMED. Two v3d request codes are bit-identical
        // to two virtgpu ones (see `v3d_dispatch`), so a flat `match` cannot hold
        // both and the active backend is the only thing that disambiguates them.
        // Disarmed — which is every QEMU/virtio build unless a client explicitly
        // asks — this is one relaxed load and the `match` below is reached
        // bit-identically.
        let v3d_res = if v3d_active() { self.v3d_dispatch(cmd, arg, open_id) } else { None };
        // A GPU backend's driver-private block (nr >= DRM_COMMAND_BASE), for
        // the same reason v3d goes first: its request codes may equal
        // virtgpu ones. Unregistered — every QEMU/virtio build — this is one
        // relaxed load.
        let v3d_res = match v3d_res {
            Some(r) => Some(r),
            None => match crate::gpu_uapi::backend() {
                Some(b) if (cmd >> 8) & 0xFF == 0x64 && (cmd & 0xFF) >= DRM_COMMAND_BASE => (b.ioctl)(cmd, arg, open_id),
                _ => None,
            },
        };
        let res = match v3d_res { Some(r) => r, None => match cmd {
            // ── Mode setting ioctls (Custom LeandrOS / DOOM path) ──
            0x1001 => self.handle_set_mode(arg),
            0x1003 => self.handle_get_mode_safe(arg),
            0x1002 => self.handle_create_framebuffer(arg, open_id),
            0x4600 => { let d = get_drm_device(); let mut g = d.lock(); self.handle_fbioget_vscreeninfo(&mut g, arg) },
            0x1004 => {
                let fb = unsafe { (arg as *const u32).read_volatile() };
                let r = { let d = get_drm_device(); let mut g = d.lock(); self.handle_flip_page(&mut g, arg) };
                if r.is_ok() {
                    vtstats::FLIP_PRESENTS.fetch_add(1, Ordering::Relaxed);
                    vtstats::FLIP_LAST_FB.store(fb, Ordering::Relaxed);
                    vtstats::FLIP_LAST_OPEN.store(open_id, Ordering::Relaxed);
                }
                r
            },
            0x1005 => { let d = get_drm_device(); let mut g = d.lock(); self.handle_set_plane(&mut g, arg) },
            0x1006 => self.handle_get_capabilities(arg),
            0x1008 => Self::handle_gpu_irq_stats(arg),
            0x1009 => Self::handle_gpu_park_spin(arg),
            0x100A => Self::handle_ctx_drain_us(arg),
            0x100B => Self::handle_fake_hpd(arg),
            // No device lock: the handler reads no device state, and a backend's
            // token check takes its own STATE lock (L1.14 per-open check).
            0x1007 => self.handle_ioctl_mmap(arg, open_id),

            // ── Standard Linux DRM IOCTLs (already wired) ──
            DRM_IOCTL_VERSION => self.std_handle_version(arg),
            DRM_IOCTL_MODE_GETRESOURCES => { GETRES_CALLS.fetch_add(1, Ordering::Relaxed); let d = get_drm_device(); let mut g = d.lock(); self.std_handle_get_resources(&mut g, arg) },
            // No DRM device lock: the handler reads no device state and writes up to
            // 17 modes into user memory, which may demand-fault (82d0cc3).
            DRM_IOCTL_MODE_GETCONNECTOR => { GETCONN_CALLS.fetch_add(1, Ordering::Relaxed); self.std_handle_get_connector(arg) },
            DRM_IOCTL_MODE_GETENCODER => { let d = get_drm_device(); let mut g = d.lock(); self.std_handle_get_encoder(&mut g, arg) },
            DRM_IOCTL_MODE_GETCRTC => { let d = get_drm_device(); let mut g = d.lock(); self.std_handle_get_crtc(&mut g, arg) },
            DRM_IOCTL_MODE_CREATE_DUMB => self.std_handle_create_dumb(arg, open_id),
            DRM_IOCTL_MODE_MAP_DUMB => { let d = get_drm_device(); let mut g = d.lock(); self.std_handle_map_dumb(&mut g, arg, open_id) },
            // SETCRTC and PAGE_FLIP try the KMS backend first (gpu_kms,
            // "Backend framebuffers"), WITHOUT the device lock: the backend
            // makes RM calls and waits for its copy. Unregistered, each is one
            // relaxed load and the locked arm runs exactly as before.
            DRM_IOCTL_MODE_ADDFB => self.std_handle_addfb(arg, open_id),
            DRM_IOCTL_MODE_SETCRTC => match Self::ext_set_crtc(arg, open_id) {
                Some(r) => r,
                None => { let d = get_drm_device(); let mut g = d.lock(); self.std_handle_set_crtc(&mut g, arg) }
            },
            DRM_IOCTL_MODE_PAGE_FLIP => match Self::ext_page_flip(arg, open_id) {
                Some(r) => r,
                None => { let d = get_drm_device(); let mut g = d.lock(); self.std_handle_page_flip(&mut g, arg, open_id) }
            },

            // ── Virtio-GPU 3D IOCTLs (lock VIRTIO_GPU, not the DRM device) ──
            DRM_IOCTL_VIRTGPU_RESOURCE_CREATE => self.virtgpu_handle_resource_create(arg, open_id),
            DRM_IOCTL_VIRTGPU_EXECBUFFER => self.virtgpu_handle_execbuffer(arg, open_id),
            DRM_IOCTL_VIRTGPU_GET_CAPS => self.virtgpu_handle_get_caps(arg),
            DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST => self.virtgpu_handle_transfer(arg, open_id, true),
            DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST => self.virtgpu_handle_transfer(arg, open_id, false),
            DRM_IOCTL_VIRTGPU_GETPARAM => self.virtgpu_handle_getparam(arg, open_id),
            DRM_IOCTL_VIRTGPU_CONTEXT_INIT => self.virtgpu_handle_context_init(arg, open_id),
            DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB => self.virtgpu_handle_resource_create_blob(arg, open_id),
            DRM_IOCTL_VIRTGPU_MAP => self.virtgpu_handle_map(arg, open_id),
            DRM_IOCTL_VIRTGPU_RESOURCE_INFO => self.virtgpu_handle_resource_info(arg, open_id),
            DRM_IOCTL_VIRTGPU_WAIT => self.virtgpu_handle_wait(arg, open_id),

            // ── K4: Mesa/GBM buffer + Smithay/libdrm KMS surface ──
            DRM_IOCTL_GET_CAP => self.std_handle_get_cap(arg),
            DRM_IOCTL_WAIT_VBLANK => Self::std_wait_vblank(arg, open_id),
            DRM_IOCTL_CRTC_GET_SEQUENCE => Self::std_crtc_get_sequence(arg),
            DRM_IOCTL_CRTC_QUEUE_SEQUENCE => Self::std_crtc_queue_sequence(arg, open_id),
            DRM_IOCTL_SET_CLIENT_CAP => self.std_handle_set_client_cap(arg, open_id),
            DRM_IOCTL_SET_MASTER => master_set(open_id),
            DRM_IOCTL_DROP_MASTER => master_drop(open_id),
            DRM_IOCTL_GET_MAGIC => self.std_handle_get_magic(arg),
            DRM_IOCTL_AUTH_MAGIC => Ok(0),
            DRM_IOCTL_GEM_CLOSE => self.std_handle_gem_close(arg, open_id),
            DRM_IOCTL_MODE_DESTROY_DUMB => self.std_handle_destroy_dumb(arg, open_id),
            DRM_IOCTL_MODE_ADDFB2 => self.std_handle_addfb2(arg, open_id),
            DRM_IOCTL_MODE_RMFB => self.std_handle_rmfb(arg, open_id),
            DRM_IOCTL_MODE_DIRTYFB => self.std_handle_dirtyfb(arg, open_id),
            DRM_IOCTL_MODE_OBJ_GETPROPERTIES => self.std_handle_obj_get_properties(arg),
            DRM_IOCTL_MODE_GETPLANERESOURCES => self.std_handle_get_plane_resources(arg),
            DRM_IOCTL_MODE_GETPLANE => self.std_handle_get_plane(arg),
            DRM_IOCTL_MODE_GETPROPERTY => self.std_handle_get_property(arg),
            DRM_IOCTL_MODE_OBJ_SETPROPERTY => Self::std_handle_obj_set_property(arg, open_id),

            // ── Atomic KMS ──
            DRM_IOCTL_MODE_ATOMIC => self.std_handle_atomic(arg, open_id),
            DRM_IOCTL_MODE_CREATEPROPBLOB => self.std_handle_create_blob(arg, open_id),
            DRM_IOCTL_MODE_DESTROYPROPBLOB => self.std_handle_destroy_blob(arg, open_id),
            DRM_IOCTL_MODE_GETPROPBLOB => self.std_handle_get_blob(arg),

            // ── Sync objects ──
            // Binary syncobjs are implemented; the timeline family and sync-file
            // export answer ENOSYS explicitly (see `syncobj_timeline_stub`).
            // None of these is master-gated and none can present, so they are
            // absent from `requires_master` by construction.
            DRM_IOCTL_SYNCOBJ_CREATE => self.syncobj_handle_create(arg, open_id),
            DRM_IOCTL_SYNCOBJ_DESTROY => self.syncobj_handle_destroy(arg, open_id),
            DRM_IOCTL_SYNCOBJ_WAIT | DRM_IOCTL_SYNCOBJ_WAIT_DL => self.syncobj_handle_wait(arg, open_id),
            DRM_IOCTL_SYNCOBJ_RESET => self.syncobj_handle_array(arg, open_id, false),
            DRM_IOCTL_SYNCOBJ_SIGNAL => self.syncobj_handle_array(arg, open_id, true),
            DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT | DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT_DL => {
                self.syncobj_handle_timeline_wait(arg, open_id)
            }
            DRM_IOCTL_SYNCOBJ_QUERY => self.syncobj_handle_query(arg, open_id),
            DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL => self.syncobj_handle_timeline_signal(arg, open_id),
            DRM_IOCTL_SYNCOBJ_TRANSFER => self.syncobj_handle_transfer(arg, open_id),
            DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD
            | DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE
            | DRM_IOCTL_SYNCOBJ_EVENTFD => self.syncobj_fd_stub(arg),
            // No PRIME (single node, render==scanout) — Mesa falls back to software.
            DRM_IOCTL_PRIME_HANDLE_TO_FD | DRM_IOCTL_PRIME_FD_TO_HANDLE => Err(DriverError::Unsupported),

            // An ioctl this driver does not implement. Historically this arm was
            // a silent `Err(Unsupported)`, which is indistinguishable — from the
            // outside and from the serial log — from an ioctl that ran and
            // failed. A missing arm then looks like a broken one, and costs a
            // session to find. Report the number so the gap names itself.
            //
            // `nr` and `size` are the identifying halves of the encoded request
            // (`_IOC(dir, type, nr, size)`): `nr` is what to look up in
            // `drm.h`/`virtgpu_drm.h`, and a matching `nr` with the wrong `size`
            // is the other failure this makes visible — a struct whose layout
            // drifted from the caller's.
            _ => {
                if UNKNOWN_IOCTLS.lock().first(cmd) {
                    crate::pci::serial_debug("[DRM] unimplemented ioctl cmd=");
                    crate::pci::serial_debug_hex(cmd);
                    crate::pci::serial_debug(" nr=");
                    crate::pci::serial_debug_hex(cmd & 0xFF);
                    crate::pci::serial_debug(" type=");
                    crate::pci::serial_debug_hex((cmd >> 8) & 0xFF);
                    crate::pci::serial_debug(" size=");
                    crate::pci::serial_debug_hex((cmd >> 16) & 0x3FFF);
                    crate::pci::serial_debug(" (reported once per boot)\n");
                }
                Err(DriverError::Unsupported)
            }
        }};
        match cmd {
            DRM_IOCTL_PRIME_HANDLE_TO_FD => { (if res.is_ok() { &PRIME_EXPORTS } else { &PRIME_EXPORT_ERRS }).fetch_add(1, Ordering::Relaxed); }
            DRM_IOCTL_PRIME_FD_TO_HANDLE => { (if res.is_ok() { &PRIME_IMPORTS } else { &PRIME_IMPORT_ERRS }).fetch_add(1, Ordering::Relaxed); }
            DRM_IOCTL_GEM_CLOSE if res.is_ok() => { GEM_CLOSES.fetch_add(1, Ordering::Relaxed); }
            _ => {}
        }

        // Re-check master on the way out, not just on the way in. The gate
        // above refuses ioctls that have not started; it cannot recall one that
        // is already inside a handler, and on a software-scaled 1920x1080
        // present that handler runs for tens of milliseconds under TCG. A VT
        // switch landing in that window used to leave the console repainted,
        // gated back OFF by the claim this in-flight present made on its way
        // out, and silent from then on — a black screen that answered every
        // keystroke and showed none of them. Measured on x86_64, where the
        // window is wide; the same race exists on aarch64 under HVF, ~30x
        // narrower.
        //
        // A present whose VT left while it ran is stale by definition, so it
        // does not get to silence the console. `open_id` 0 keeps the legacy
        // `Driver::handle` behaviour, which has no master to check.
        if crate::drm::device::SCANOUT_WRITES.load(Ordering::Relaxed) != presents_before
            && (open_id == 0 || master_ok(open_id))
        {
            crate::framebuffer::drm_scanout_claim(open_id);
        } else if crate::drm::device::SCANOUT_WRITES.load(Ordering::Relaxed) != presents_before
            && open_id != 0
            && !tty_server::vt::active_is_graphics()
            && crate::framebuffer::scanout_owner() == 0
        {
            // A stale present on a path `present_blob_fb`'s gate does not
            // cover (the CPU-copy present) still moved pixels after a switch
            // to a text VT: give the screen straight back, as `ext_present`.
            extern "C" { fn vt_console_reclaim() -> bool; }
            EXT_VT_REPAINTS.fetch_add(1, Ordering::Relaxed);
            crate::gpu_kms::console_restore();
            ext_extras_off();
            unsafe { vt_console_reclaim(); }
        }

        crate::pci::rdebug("[DRM-IF] handle_ioctl finished, returning Result\n");
        res
    }

    /// Handle DRM_IOCTL_SET_MODE
    fn handle_set_mode(&mut self, arg: usize) -> Result<usize, DriverError> {
        // arg points to [width, height, refresh] array
        let mode_data = unsafe {
            slice::from_raw_parts(arg as *const u32, 3)
        };

        let width = mode_data[0];
        let height = mode_data[1];
        let refresh = mode_data[2];

        // Set display mode using our DRM subsystem
        match ModeSet::set_display_mode(width, height, refresh) {
            Ok(()) => Ok(0),
            Err(_) => Err(DriverError::Io),
        }
    }

    /// Handle DRM_IOCTL_GET_MODE safely by not holding the lock during userspace write
    fn handle_get_mode_safe(&mut self, arg: usize) -> Result<usize, DriverError> {
        crate::pci::rdebug("[DRM-IF] handle_get_mode_safe starting\n");
        
        if arg == 0 { return Err(DriverError::InvalidParameter); }

        let mut width = 0;
        let mut height = 0;
        let mut refresh = 60;
        let mut found = false;

        // 1. Get info from device (acquiring lock briefly)
        {
            crate::pci::rdebug("[DRM-IF] Locking DRM_DEVICE briefly...\n");
            let device = get_drm_device().lock();
            if let Some(crtc) = device.crtcs.first() {
                if let Some(mode) = &crtc.mode {
                    crate::pci::rdebug("[DRM-IF] Got mode from CRTC\n");
                    width = mode.hdisplay as u32;
                    height = mode.vdisplay as u32;
                    refresh = mode.vrefresh;
                    found = true;
                }
            }
            crate::pci::rdebug("[DRM-IF] Unlocked DRM_DEVICE\n");
        }

        if !found {
            crate::pci::rdebug("[DRM-IF] Falling back to VFS info\n");
            // Get mode from existing KMS framebuffer console
            extern "C" {
                fn vfs_get_framebuffer_info(info: &mut FramebufferInfo);
            }

            let mut fb_info = FramebufferInfo { width: 0, height: 0, pitch: 0 };
            unsafe { vfs_get_framebuffer_info(&mut fb_info); }

            if fb_info.width > 0 && fb_info.height > 0 {
                crate::pci::rdebug("[DRM-IF] Got mode from VFS: ");
                crate::pci::rdebug_hex(fb_info.width);
                crate::pci::rdebug("x");
                crate::pci::rdebug_hex(fb_info.height);
                crate::pci::rdebug("\n");

                width = fb_info.width;
                height = fb_info.height;
                refresh = 60;
            } else {
                crate::pci::rdebug("[DRM-IF] Final fallback to 640x480\n");
                width = 640;
                height = 480;
                refresh = 60;
            }
        }

        // 2. Write to userspace
        crate::pci::rdebug("[DRM-IF] Writing to userspace at ");
        crate::pci::rdebug_hex(arg as u32);
        crate::pci::rdebug("\n");

        unsafe {
            let ptr = arg as *mut u32;
            ptr.write_volatile(width);
            ptr.add(1).write_volatile(height);
            ptr.add(2).write_volatile(refresh);
        }

        crate::pci::rdebug("[DRM-IF] handle_get_mode_safe finished OK\n");
        Ok(0)
    }

    /// A card0 open closed: give the framebuffer console the scanout back, but
    /// only if this is the open that took it.
    ///
    /// It used to hand the console back on every card0 close, which meant a
    /// second, short-lived open of the node — a probe, a libseat handshake —
    /// wiped a live compositor's display, because reclaim clears the screen and
    /// prints a banner. `open_id` 0 means "no open identity" and releases
    /// unconditionally.
    pub fn release(&mut self, open_id: u32) {
        let _ = V3D_ARMED_BY.compare_exchange(open_id, 0, Ordering::Relaxed, Ordering::Relaxed);
        crate::framebuffer::drm_scanout_release(open_id);
        if crate::framebuffer::scanout_owner() == 0 && crate::gpu_kms::extra_crtcs() > 0
            && (open_id == 0 || EXT_OWNER.load(Ordering::Relaxed) == open_id) {
            ext_extras_off();
            crate::i915::lastclose();
        }
    }

    /// Handle DRM_IOCTL_CREATE_FB: a dumb buffer and a framebuffer on it in one
    /// call, both owned by the calling open and made by the same code as
    /// CREATE_DUMB and ADDFB2.
    fn handle_create_framebuffer(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        // arg points to [width, height, format, fb_id_out, buffer_ptr_out, mmap_offset_out]
        let mut fb_data = uread::<[u32; 6]>(arg)?;
        let (width, height) = (fb_data[0], fb_data[1]);
        let buffer = DrmDumbBuffer::create(width, height, 32, open_id)?;
        let mut cmd2 = drm_mode_fb_cmd2 { width, height, pixel_format: crate::drm_fmt::XR24, ..Default::default() };
        cmd2.handles[0] = buffer.handle;
        cmd2.pitches[0] = buffer.pitch;
        // Opaque 32-bit offset naming the buffer (`drm_offset::FAKE32_BASE`).
        let offset = crate::drm_offset::offset_for32(buffer.mmap_offset as u64, buffer.size as u64)
            .ok_or(DriverError::Unsupported);
        let r = offset.and_then(|o| self.std_handle_addfb2(&mut cmd2 as *mut _ as usize, open_id).map(|_| o));
        let offset = match r {
            Ok(o) => o,
            Err(e) => { Self::free_dumb(buffer.handle, open_id); return Err(e); }
        };
        fb_data[3] = cmd2.fb_id;
        fb_data[4] = 0; // no direct buffer pointer: the caller maps slot 5
        fb_data[5] = offset;
        uwrite(arg, &fb_data)?;
        Ok(0)
    }

    /// Handle DRM_IOCTL_FLIP_PAGE with hardware scaling
    fn handle_flip_page(&mut self, device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        // arg points to [fb_id, flags, src_width, src_height] for scaling support
        let flip_data = unsafe {
            slice::from_raw_parts(arg as *const u32, 4)
        };

        let fb_id = DrmObjectId(flip_data[0]);
        let _flags = flip_data[1];
        let src_width = if flip_data[2] != 0 { flip_data[2] } else { 320 };
        let src_height = if flip_data[3] != 0 { flip_data[3] } else { 200 };

        // A host-memory blob framebuffer is scanned out directly; there are no
        // guest pixels for the software-scaling path below to copy.
        if let Some(r) = present_blob_fb(device, fb_id, None) {
            return r.map(|_| 0);
        }

        crate::pci::rdebug("[DRM-IF] handle_flip_page fb_id=");
        crate::pci::rdebug_hex(fb_id.0);
        crate::pci::rdebug(" src=");
        crate::pci::rdebug_hex(src_width);
        crate::pci::rdebug("x");
        crate::pci::rdebug_hex(src_height);
        crate::pci::rdebug("\n");

        // Get first CRTC for page flip
        if let Some(crtc) = device.crtcs.first() {
            let crtc_id = crtc.id();

            // Get display dimensions
            let (display_width, display_height) = if let Some(mode) = &crtc.mode {
                (mode.hdisplay as u32, mode.vdisplay as u32)
            } else {
                // Fallback to VFS info if mode not initialized
                extern "C" {
                    fn vfs_get_framebuffer_info(info: &mut FramebufferInfo);
                }
                let mut info = FramebufferInfo { width: 0, height: 0, pitch: 0 };
                unsafe { vfs_get_framebuffer_info(&mut info); }
                (info.width, info.height)
            };

            crate::pci::rdebug("[DRM-IF] flip display=");
            crate::pci::rdebug_hex(display_width);
            crate::pci::rdebug("x");
            crate::pci::rdebug_hex(display_height);
            crate::pci::rdebug("\n");

            if display_width == 0 || display_height == 0 {
                crate::pci::rdebug("[DRM-IF] flip aborted: zero display dims\n");
                return Err(DriverError::NotFound);
            }

            // Set the new framebuffer on the primary plane with hardware scaling
            if let Some(plane) = device.planes.first() {
                let plane_id = plane.id();

                // Create atomic state for hardware-scaled page flip
                let mut atomic_state = AtomicModeSet::begin();

                // Use hardware scaling from source framebuffer to full display
                AtomicModeSet::set_plane(
                    &mut atomic_state,
                    plane_id,
                    Some(crtc_id),
                    Some(fb_id),
                    0, 0, display_width, display_height, // Dst
                    0, 0, src_width << 16, src_height << 16, // Src
                );

                // Commit the atomic state with hardware scaling
                // Pass device directly to avoid deadlock
                AtomicModeSet::commit(device, atomic_state, 0)?;
                Ok(0)
            } else {
                Err(DriverError::NotFound)
            }
        } else {
            Err(DriverError::NotFound)
        }
    }

    /// Handle DRM_IOCTL_SET_PLANE
    fn handle_set_plane(&mut self, device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        // arg points to plane configuration data
        let plane_data = unsafe {
            slice::from_raw_parts(arg as *const u32, 12)
        };

        let plane_id = DrmObjectId(plane_data[0]);
        let crtc_id = if plane_data[1] != 0 { Some(DrmObjectId(plane_data[1])) } else { None };
        let fb_id = if plane_data[2] != 0 { Some(DrmObjectId(plane_data[2])) } else { None };
        let crtc_x = plane_data[3] as i32;
        let crtc_y = plane_data[4] as i32;
        let crtc_w = plane_data[5];
        let crtc_h = plane_data[6];
        let src_x = plane_data[7];
        let src_y = plane_data[8];
        let src_w = plane_data[9];
        let src_h = plane_data[10];

        if let Some(f) = fb_id {
            if device.get_framebuffer(f).map_or(false, |fb| fb.fourcc != 0 && !plane_supports(plane_id.0, fb.fourcc, fb.modifier)) {
                return Err(DriverError::InvalidParameter);
            }
        }
        let mut atomic_state = AtomicModeSet::begin();

        AtomicModeSet::set_plane(
            &mut atomic_state,
            plane_id,
            crtc_id,
            fb_id,
            crtc_x,
            crtc_y,
            crtc_w,
            crtc_h,
            src_x,
            src_y,
            src_w,
            src_h,
        );

        AtomicModeSet::commit(device, atomic_state, 0)?;
        Ok(0)
    }

    /// Handle DRM_IOCTL_GET_CAPS
    fn handle_get_capabilities(&mut self, arg: usize) -> Result<usize, DriverError> {
        // arg points to [capability, value_out]
        let caps_data = unsafe {
            slice::from_raw_parts_mut(arg as *mut u32, 2)
        };

        let capability = caps_data[0];

        let value = match capability {
            0x1 => 1, // DRM_CAP_DUMB_BUFFER - supported
            0x2 => 1, // DRM_CAP_VBLANK - supported
            0x3 => 0, // DRM_CAP_PRIME - not supported
            0x7 => 1, // DRM_CAP_ASYNC_PAGE_FLIP - supported
            0x8 => 64, // DRM_CAP_CURSOR_WIDTH
            0x9 => 64, // DRM_CAP_CURSOR_HEIGHT
            _ => 0,
        };

        caps_data[1] = value;
        Ok(0)
    }

    /// LeandrOS 0x1008: the virtio-gpu completion-interrupt census, for
    /// drmsmoke's regression test of the interrupt path. Read-only, no device
    /// lock. `arg` points to eight u64s:
    ///   [0] irq_armed (0/1)   [1] ctrlq_irqs      [2] flips_irq (fence path)
    ///   [3] ctrlq_parked      [4] intx_spurious   [5] flips delivered (both)
    ///   [6] ctrlq_sync        [7] ctrlq_timeouts
    fn handle_gpu_irq_stats(arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // No virtio-gpu (Pi 5 v3d/pi_kms): there is no census to read; drmsmoke SKIPs.
        if !crate::vgpu::present() { return Err(DriverError::Unsupported); }
        let out = unsafe { slice::from_raw_parts_mut(arg as *mut u64, 8) };
        out[0] = crate::vgpu::irq_armed() as u64;
        out[1] = crate::vgpu::stat(crate::vgpu::VgStat::CtrlqIrqs);
        out[2] = FLIPS_IRQ_DELIVERED.load(Ordering::Relaxed);
        out[3] = crate::vgpu::stat(crate::vgpu::VgStat::CtrlqParked);
        out[4] = crate::vgpu::stat(crate::vgpu::VgStat::IntxSpurious);
        out[5] = DELIVERED_SEQ.total();
        out[6] = crate::vgpu::stat(crate::vgpu::VgStat::CtrlqSync);
        out[7] = crate::vgpu::stat(crate::vgpu::VgStat::CtrlqTimeouts);
        Ok(0)
    }

    /// LeandrOS 0x1009: read and set how long a synchronous control-queue
    /// wait spins before it parks (`virtio_gpu::set_park_spin_us`). `arg`
    /// points to one u64: the new value in microseconds (clamped to 100 ms),
    /// replaced by the old one. drmsmoke sets 0 to force the parked path and
    /// restores what it read. Root only: a long spin costs every GPU user.
    fn handle_gpu_park_spin(arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        if !sched::caps::host_capable(sched::caps::CAP_SYS_ADMIN) { return Err(DriverError::Access); }
        let p = arg as *mut u64;
        let old = crate::vgpu::set_park_spin_us(unsafe { p.read_volatile() });
        unsafe { p.write_volatile(old); }
        Ok(0)
    }

    /// LeandrOS 0x100A: read and set `CTX_DRAIN_US_OVERRIDE` (one u64, new in,
    /// old out; u64::MAX = default). Root only; a test knob.
    fn handle_ctx_drain_us(arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        if !sched::caps::host_capable(sched::caps::CAP_SYS_ADMIN) { return Err(DriverError::Access); }
        let p = arg as *mut u64;
        let old = CTX_DRAIN_US_OVERRIDE.swap(unsafe { p.read_volatile() },
                                             ::core::sync::atomic::Ordering::Relaxed);
        unsafe { p.write_volatile(old); }
        Ok(0)
    }

    /// LeandrOS 0x100B: queue a DRM `change` uevent on /dev/input/hotplug, the
    /// same record the i915 HPD thread sends (DRM_DEBUG_FAKE_HPD). Root only; test hook.
    /// With a nonzero `arg` (`ddi | event << 8`, ddi 1 = B, 2 = C; event 0 unplug,
    /// 1 plug, 2 DP short pulse) the driver's simulated sink is toggled and its HPD
    /// thread runs the whole reprobe -> uevent path; no record is queued here.
    fn handle_fake_hpd(arg: usize) -> Result<usize, DriverError> {
        if !sched::caps::host_capable(sched::caps::CAP_SYS_ADMIN) { return Err(DriverError::Access); }
        if arg != 0 {
            return if crate::gpu_kms::fake_hpd((arg & 0xff) as u32, ((arg >> 8) & 0xff) as u32) { Ok(0) } else { Err(DriverError::NotFound) };
        }
        evdev_server::hp_drm_change(0);
        Ok(0)
    }

    // ── Standard Linux DRM IOCTL Handlers ─────────────────────────────────────

    fn std_handle_version(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // `arg` is the caller's struct: copy it in, answer on the kernel
        // copy, copy it back (PAN-safe, EFAULT-tolerant).
        let mut v: drm_version = unsafe { ::core::mem::zeroed() };
        if !user_struct_in(&mut v, arg) { return Err(DriverError::InvalidParameter); }
        let r = self.std_handle_version_k(&mut v);
        if !user_struct_out(arg, &v) { return Err(DriverError::InvalidParameter); }
        r
    }

    fn std_handle_version_k(&mut self, v: &mut drm_version) -> Result<usize, DriverError> {

        // ── GPU backend (gpu_uapi) ───────────────────────────────────────────
        // A registered backend owns the device identity on both nodes (the
        // render node answers it in servers/drm). Same no-NUL rule as v3d.
        if let Some(b) = crate::gpu_uapi::backend() {
            fill_drm_version(v, b.version, b.name, b.date, b.desc);
            return Ok(0);
        }

        // ── v3d ──────────────────────────────────────────────────────────────
        // Ahead of everything below, and an early return, because when the v3d
        // backend is armed there is no virtio question left to ask: this node
        // answers the v3d ABI and nothing else.
        //
        // THE NAME MUST BE EXACTLY `v3d`. Mesa's pipe loader reads
        // `DRM_IOCTL_VERSION.name` (`pipe_loader_drm.c:276`) and plain
        // `strcmp`s it against each driver's descriptor (`:98`). There is no
        // fuzzy match and no diagnostic: an unrecognised name silently selects
        // the software backend, which is the identical failure the virgl lane
        // already paid for once with `leandros-drm`.
        //
        // Version 1.0.0 is upstream's v3d DRIVER_MAJOR/MINOR/PATCHLEVEL.
        //
        // ⚠ THE STRINGS BELOW CARRY NO TRAILING NUL, unlike the two arms after
        // this one, and that is a fix rather than an inconsistency. libdrm's
        // `drmGetVersion` is a two-pass protocol: pass one asks with null
        // pointers, `malloc`s `name_len + 1`, passes `name_len` BACK UNCHANGED
        // in pass two, and NUL-terminates the result itself. The sibling arms
        // report `"virtio_gpu\0".len()` — 11 for a 10-character name — so the
        // capacity guard is `name_len >= 11` and libdrm's honest reply of 11
        // satisfies it by luck: the count it was given is the count it hands
        // back. Reporting the true `strlen` while still guarding on
        // `len + 1` would NOT satisfy it, and the copy would silently not
        // happen, which is how this was found — `v3d` reported as 4 characters.
        //
        // Upstream Linux reports `strlen` and copies `min(user_len, strlen)`
        // bytes, leaving termination to the caller. That is what this arm does.
        // The sibling arms now follow the same rule (lane gpuq).
        if v3d_active() {
            v.version_major = 1;
            v.version_minor = 0;
            v.version_patchlevel = 0;
            let name = "v3d";
            let date = "20180419";
            let desc = "Broadcom V3D graphics";
            if v.name != 0 && v.name_len >= name.len() {
                unsafe { sched::uaccess::copy_to_user(v.name as usize, name.as_ptr(), name.len()); }
            }
            v.name_len = name.len();
            if v.date != 0 && v.date_len >= date.len() {
                unsafe { sched::uaccess::copy_to_user(v.date as usize, date.as_ptr(), date.len()); }
            }
            v.date_len = date.len();
            if v.desc != 0 && v.desc_len >= desc.len() {
                unsafe { sched::uaccess::copy_to_user(v.desc as usize, desc.as_ptr(), desc.len()); }
            }
            v.desc_len = desc.len();
            return Ok(0);
        }

        // The identity FOLLOWS the device we actually got — see the note below.
        let virgl = crate::vgpu::virgl_negotiated();
        if virgl {
            // Upstream virtio_gpu's DRIVER_MAJOR/MINOR/PATCHLEVEL, matching the
            // render node (servers/drm/src/lib.rs `render_node_version`).
            v.version_major = 0;
            v.version_minor = 1;
            v.version_patchlevel = 0;
        } else {
            v.version_major = 1;
            v.version_minor = 6;
            v.version_patchlevel = 0;
        }

        // card0 used to report `leandros-drm` ON PURPOSE: Mesa's DRI loader
        // picks a driver by exactly this string (`loader_get_driver_for_fd`),
        // and an unrecognised name falls through to the software backend. That
        // was the right call while the shipped megadriver was softpipe-only —
        // claiming to be virtio_gpu would have sent the loader hunting for a
        // virgl driver that was not in the image.
        //
        // The megadriver now ships `virgl` alongside softpipe, so the fallback
        // this name bought is exactly what we no longer want: `leandros-drm`
        // made Mesa pick kms_swrast and report `renderer: "softpipe"` even
        // with a working virglrenderer on the host. Reporting the upstream
        // identity is also the truth — every ioctl behind this node is the
        // virtgpu ABI.
        //
        // ⚠ The tradeoff the old comment warned about is real: on the virgl
        // identity there is no silent software fallback on this fd. If virgl
        // cannot initialise, GBM/EGL fail outright rather than degrading. That
        // is why the name is CONDITIONAL on the host having actually negotiated
        // VIRTIO_GPU_F_VIRGL — on a plain `virtio-vga` (or `run-qemu.sh
        // --no-virgl`) we keep the old identity and the software path is
        // untouched, so the fallback is chosen by the device, not by luck.
        let (name, date, desc) = if virgl {
            ("virtio_gpu", "0", "virtio GPU")
        } else {
            ("leandros-drm", "20261201", "LeandrOS DRM driver")
        };
        let ver = (v.version_major, v.version_minor, v.version_patchlevel);
        fill_drm_version(v, ver, name, date, desc);

        Ok(0)
    }

    fn std_handle_get_resources(&mut self, _device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |res: &mut drm_mode_card_res| {
        
        // We report 1 of each for a simple virtual device
        let crtc_ids = [1u32, DRM_CRTC2_ID, DRM_CRTC3_ID];
        let ncrtc = 1 + crate::gpu_kms::extra_crtcs();
        let connector_ids = [1u32];
        let encoder_ids = [1u32];

        if res.crtc_id_ptr != 0 && res.count_crtcs as usize >= ncrtc {
            unsafe { sched::uaccess::copy_to_user(res.crtc_id_ptr as usize, crtc_ids.as_ptr() as *const u8, ncrtc * 4); }
        }
        res.count_crtcs = ncrtc as u32;

        // Extra connectors/encoders of a backend's other outputs (lane lapdisp).
        let next = crate::gpu_kms::ext_count();
        if res.connector_id_ptr != 0 && res.count_connectors as usize >= 1 + next {
            unsafe { sched::uaccess::copy_to_user(res.connector_id_ptr as usize, connector_ids.as_ptr() as *const u8, (1) * 4); }
            for i in 0..next {
                let id = crate::gpu_kms::EXT_CONN_BASE + i as u32;
                unsafe { sched::uaccess::copy_to_user(res.connector_id_ptr as usize + 4 * (1 + i), &id as *const u32 as *const u8, 4); }
            }
        }
        res.count_connectors = 1 + next as u32;

        if res.encoder_id_ptr != 0 && res.count_encoders as usize >= 1 + next {
            unsafe { sched::uaccess::copy_to_user(res.encoder_id_ptr as usize, encoder_ids.as_ptr() as *const u8, (1) * 4); }
            for i in 0..next {
                let id = crate::gpu_kms::EXT_ENC_BASE + i as u32;
                unsafe { sched::uaccess::copy_to_user(res.encoder_id_ptr as usize + 4 * (1 + i), &id as *const u32 as *const u8, 4); }
            }
        }
        res.count_encoders = 1 + next as u32;

        res.min_width = 320;
        res.max_width = 4096;
        res.min_height = 200;
        res.max_height = 4096;

        Ok(0)
        })
    }

    fn std_handle_get_connector(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |conn: &mut drm_mode_get_connector| {
        if let Some(i) = crate::gpu_kms::ext_index(conn.connector_id, crate::gpu_kms::EXT_CONN_BASE) {
            return Self::ext_get_connector(conn, i);
        }
        conn.connector_id = 1;
        // 11 is DRM_MODE_CONNECTOR_HDMIA (VIRTUAL is 15), kept as before. A
        // backend with real extra outputs (i915) drives the internal panel:
        // report eDP-1 so it never shares a name with an HDMI-A-1 port.
        conn.connector_type = if crate::gpu_kms::internal_panel() { 14 } else { 11 };
        conn.connector_type_id = 1;
        conn.connection = 1; // Connected
        if !crate::gpu_kms::conn_a_connected() {
            conn.connection = 2; // Disconnected: no modes, as for an extra connector
            conn.mm_width = 0;
            conn.mm_height = 0;
            conn.subpixel = 1; // UNKNOWN
            if conn.encoders_ptr != 0 && conn.count_encoders >= 1 {
                let e = 1u32;
                unsafe { sched::uaccess::copy_to_user(conn.encoders_ptr as usize, &e as *const u32 as *const u8, 4); }
            }
            conn.count_encoders = 1;
            conn.count_modes = 0;
            conn.encoder_id = if CRTC_ACTIVE[0].load(Ordering::Relaxed) != 0 { 1 } else { 0 };
            return Ok(0);
        }

        let (sizes, n) = primary_modes();
        let (nw, nh) = (sizes[0].0, sizes[0].1);
        // Physical size at 100 DPI, the same figure QEMU's generated EDID uses
        // (hw/display/edid-generate.c, dpi=100). It used to be a fixed 320x200
        // mm whatever the resolution, so any other resolution got a skewed DPI
        // and aspect ratio in output management (cosmic-randr / Displays).
        conn.mm_width = nw * 254 / 1000;
        conn.mm_height = nh * 254 / 1000;

        if conn.encoders_ptr != 0 && conn.count_encoders >= 1 {
            let encoders = [1u32];
            unsafe { sched::uaccess::copy_to_user(conn.encoders_ptr as usize, encoders.as_ptr() as *const u8, (1) * 4); }
        }
        conn.count_encoders = 1;

        // A backend with a pipe-A modeset hook lists the sink's own modes (preferred first).
        let (ta, na) = crate::gpu_kms::modes_a();
        if na > 0 {
            if conn.modes_ptr != 0 {
                for (i, t) in ta[..na.min(conn.count_modes as usize)].iter().enumerate() {
                    let mode = timing_modeinfo(t, i == 0);
                    unsafe {
                        sched::uaccess::copy_to_user((conn.modes_ptr as *mut drm_mode_modeinfo).add(i) as usize, &mode as *const drm_mode_modeinfo as *const u8, ::core::mem::size_of::<drm_mode_modeinfo>());
                    }
                }
            }
            conn.count_modes = na as u32;
            conn.mm_width = ta[0].h[0] as u32 * 254 / 1000;
            conn.mm_height = ta[0].v[0] as u32 * 254 / 1000;
            conn.encoder_id = 1;
            return Ok(0);
        }
        if conn.modes_ptr != 0 {
            let fit = (conn.count_modes as usize).min(n);
            for (i, &(w, h)) in sizes[..fit].iter().enumerate() {
                // The panel's EDID preferred timing (eDP AUX) replaces the synthetic 60 Hz one.
                let mode = match crate::gpu_kms::panel_timing() {
                    Some(t) if i == 0 && (t.h[0] as u32, t.v[0] as u32) == (w, h) => timing_modeinfo(&t, true),
                    _ => mode_60hz(w, h, i == 0),
                };
                unsafe {
                    sched::uaccess::copy_to_user((conn.modes_ptr as *mut drm_mode_modeinfo).add(i) as usize, &mode as *const drm_mode_modeinfo as *const u8, ::core::mem::size_of::<drm_mode_modeinfo>());
                }
            }
        }
        conn.count_modes = n as u32;
        conn.encoder_id = 1;

        Ok(0)
        })
    }

    /// GETCONNECTOR of extra connector `i` (lane lapdisp): the backend's
    /// probed status and EDID modes, no encoder bound.
    fn ext_get_connector(conn: &mut drm_mode_get_connector, i: usize) -> Result<usize, DriverError> {
        let inf = match crate::gpu_kms::outputs().and_then(|o| (o.info)(i)) {
            Some(c) => c,
            None => return Err(DriverError::InvalidParameter),
        };
        conn.connector_type = inf.conn_type;
        conn.connector_type_id = inf.type_id;
        // No CRTC can drive it: hide from clients (cosmic-comp bails on a connected output without one).
        let hidden = crate::gpu_kms::ext_crtc_mask(i) == 0 && crate::nvidia_probe::cmdline_opt("i915.extout_show") != Some(1);
        let inf = if hidden { crate::gpu_kms::KmsConnInfo { connected: false, nmodes: 0, ..inf } } else { inf };
        conn.connection = if inf.connected { 1 } else { 2 };
        conn.mm_width = inf.mm_w;
        conn.mm_height = inf.mm_h;
        conn.subpixel = 1; // UNKNOWN
        conn.encoder_id = if EXT_CONN_CRTC[i].load(Ordering::Relaxed) != 0 { crate::gpu_kms::EXT_ENC_BASE + i as u32 } else { 0 };
        if conn.encoders_ptr != 0 && conn.count_encoders >= 1 {
            let e = crate::gpu_kms::EXT_ENC_BASE + i as u32;
            unsafe { sched::uaccess::copy_to_user(conn.encoders_ptr as usize, &e as *const u32 as *const u8, 4); }
        }
        conn.count_encoders = 1;
        let n = if inf.connected { inf.nmodes } else { 0 };
        if conn.modes_ptr != 0 {
            for (k, t) in inf.modes[..n.min(conn.count_modes as usize)].iter().enumerate() {
                let mode = timing_modeinfo(t, k == 0);
                unsafe {
                    sched::uaccess::copy_to_user((conn.modes_ptr as *mut drm_mode_modeinfo).add(k) as usize, &mode as *const drm_mode_modeinfo as *const u8, ::core::mem::size_of::<drm_mode_modeinfo>());
                }
            }
        }
        conn.count_modes = n as u32;
        conn.count_props = 0;
        Ok(0)
    }

    fn std_handle_get_encoder(&mut self, _device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |enc: &mut drm_mode_get_encoder| {
        if let Some(i) = crate::gpu_kms::ext_index(enc.encoder_id, crate::gpu_kms::EXT_ENC_BASE) {
            // Not bound, and no CRTC can drive it yet (no second-pipe modeset).
            enc.encoder_type = crate::gpu_kms::outputs().and_then(|o| (o.cached)(i)).map_or(2, |c| c.enc_type);
            enc.crtc_id = if crate::gpu_kms::extra_crtcs() > 0 { EXT_CONN_CRTC[i].load(Ordering::Relaxed) } else { 0 };
            enc.possible_crtcs = crate::gpu_kms::ext_crtc_mask(i);
            enc.possible_clones = 0;
            return Ok(0);
        }
        enc.encoder_id = 1;
        enc.encoder_type = 3; // DRM_MODE_ENCODER_VIRTUAL
        enc.crtc_id = 1;
        enc.possible_crtcs = 1;
        Ok(0)
        })
    }

    fn std_handle_get_crtc(&mut self, device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |crtc_out: &mut drm_mode_crtc| {
        if matches!(crtc_out.crtc_id, DRM_CRTC2_ID | DRM_CRTC3_ID) {
            let p2 = crate::gpu_kms::pipe_x(crtc_out.crtc_id as usize - 1).ok_or(DriverError::NotFound)?;
            crtc_out.fb_id = 0;
            crtc_out.x = 0;
            crtc_out.y = 0;
            crtc_out.mode_valid = 0;
            if let Some((w, h, r)) = (p2.mode)() {
                crtc_out.mode.hdisplay = w as u16;
                crtc_out.mode.vdisplay = h as u16;
                crtc_out.mode.vrefresh = r;
                crtc_out.mode_valid = 1;
            }
            return Ok(0);
        }
        let crtc_id = DrmObjectId(crtc_out.crtc_id);
        if let Some(crtc) = device.get_crtc(crtc_id) {
            // Find FB ID from planes associated with this CRTC
            crtc_out.fb_id = device.planes.iter()
                .find(|p| p.crtc_id == Some(crtc_id))
                .and_then(|p| p.fb_id)
                .map(|id| id.0)
                .unwrap_or(0);
            crtc_out.x = crtc.x as u32;
            crtc_out.y = crtc.y as u32;
            if let Some(mode) = &crtc.mode {
                crtc_out.mode.hdisplay = mode.hdisplay as u16;
                crtc_out.mode.vdisplay = mode.vdisplay as u16;
                crtc_out.mode.vrefresh = mode.vrefresh;
            }
            crtc_out.mode_valid = if crtc.mode.is_some() { 1 } else { 0 };
            Ok(0)
        } else {
            Err(DriverError::NotFound)
        }
        })
    }

    fn std_handle_create_dumb(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |create: &mut drm_mode_create_dumb| {
        let buffer = DrmDumbBuffer::create(create.width, create.height, create.bpp, open_id)?;
        
        create.handle = buffer.handle;
        create.pitch = buffer.pitch;
        create.size = buffer.size as u64;

        Ok(0)
        })
    }

    fn std_handle_map_dumb(&mut self, _device: &mut DrmDevice, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |map: &mut drm_mode_map_dumb| {

        // An opaque offset naming the buffer (never its physical address);
        // `handle_ioctl_mmap` resolves it. Scattered: the token is the first
        // frame and sys_mmap maps the runs.
        match dumb_lookup(map.handle, open_id) {
            Some(b) => match dumb_fake_offset(&b) {
                Some(o) => { map.offset = o; Ok(0) }
                None => Err(DriverError::Unsupported),
            },
            None => Err(DriverError::NotFound),
        }
        })
    }

    /// DRM_IOCTL_MODE_ADDFB, as Linux `drm_mode_addfb`: bpp and depth name the
    /// format, everything else is ADDFB2.
    fn std_handle_addfb(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut add = uread::<drm_mode_fb_cmd>(arg)?;
        let pixel_format = crate::drm_fmt::legacy_format(add.bpp, add.depth).ok_or(DriverError::InvalidParameter)?;
        let mut cmd2 = drm_mode_fb_cmd2 { width: add.width, height: add.height, pixel_format, ..Default::default() };
        cmd2.handles[0] = add.handle;
        cmd2.pitches[0] = add.pitch;
        self.std_handle_addfb2(&mut cmd2 as *mut _ as usize, open_id)?;
        add.fb_id = cmd2.fb_id;
        uwrite(arg, &add)?;
        Ok(0)
    }
    fn std_handle_set_crtc(&mut self, device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |set: &mut drm_mode_crtc| {
        let crtc_id = DrmObjectId(set.crtc_id);
        let fb_id_val = set.fb_id;
        let fb_id = Some(DrmObjectId(fb_id_val));
        let mode = Some(DrmModeInfo::new(set.mode.hdisplay, set.mode.vdisplay, set.mode.vrefresh));

        device.set_crtc(crtc_id, mode, set.x, set.y, &[], fb_id)?;

        // drmModeSetCrtc semantics require the given framebuffer to be presented
        // immediately. device.set_crtc only updates internal CRTC/plane state; it
        // does NOT push pixels to the virtio-gpu scanout (unlike handle_flip_page).
        // A compositor that mode-sets and then waits for the frame to appear (or
        // for the vblank of a follow-up page-flip) would otherwise never see its
        // first frame — the display stays on the stale kernel console. smithay's
        // legacy surface, for instance, does set_crtc(fb) then a page_flip(fb);
        // without presenting here the first frame is invisible until (and unless)
        // that flip lands. Mirror handle_flip_page's software-scale + gpu.flush so
        // the framebuffer is scanned out now. kmscube's continuous page-flips make
        // it immune to this gap; anvil/cosmic-comp are not.
        if fb_id_val != 0 {
            let mut src_w = set.mode.hdisplay as u32;
            let mut src_h = set.mode.vdisplay as u32;
            if let Some(fb) = device.get_framebuffer(DrmObjectId(fb_id_val)) {
                src_w = fb.width;
                src_h = fb.height;
            }
            let flip_args = [fb_id_val, 0u32, src_w, src_h];
            let _ = self.handle_flip_page(device, flip_args.as_ptr() as usize);
        }
        Ok(0)
        })
    }

    /// SETCRTC while a KMS backend is registered: refuse any mode but the
    /// scanout's own; put a backend framebuffer on screen through the
    /// backend. `None`: the locked legacy arm handles it (no backend, a dumb
    /// framebuffer, or a CRTC disable).
    fn ext_set_crtc(arg: usize, open_id: u32) -> Option<Result<usize, DriverError>> {
        if !crate::gpu_kms::active() || arg == 0 { return None; }
        let set = uread::<drm_mode_crtc>(arg).ok()?;
        // Pipe B is driven by atomic commits only (v1).
        if crtc_xi(set.crtc_id).is_some() {
            return Some(Err(DriverError::InvalidParameter));
        }
        if set.mode_valid != 0 && mode_refused(set.mode.hdisplay as u32, set.mode.vdisplay as u32, "SETCRTC") {
            return Some(Err(DriverError::InvalidParameter));
        }
        if set.fb_id == 0 || ext_fb_token(set.fb_id) == 0 { return None; }
        // The synchronous present must not overtake a queued real-vblank flip.
        if let Some(f) = crate::gpu_kms::flip() { let _ = (f.wait_idle)(EXT_BLOCKING_WAIT_NS); }
        let mode = if set.mode_valid != 0 {
            Some(DrmModeInfo::new(set.mode.hdisplay, set.mode.vdisplay, set.mode.vrefresh))
        } else {
            None
        };
        {
            let d = get_drm_device();
            let mut g = d.lock();
            if let Err(e) = g.set_crtc(DrmObjectId(set.crtc_id), mode, set.x, set.y, &[], Some(DrmObjectId(set.fb_id))) {
                return Some(Err(e));
            }
        }
        Some(ext_present(set.fb_id, open_id, (set.x, set.y), None).unwrap_or(Ok(())).map(|_| 0))
    }

    /// PAGE_FLIP of a backend framebuffer: the copy completes inside the
    /// ioctl, so the event is queued unfenced and the next tick delivers it
    /// (the synthetic vblank). `None`: not a backend framebuffer.
    fn ext_page_flip(arg: usize, open_id: u32) -> Option<Result<usize, DriverError>> {
        if !crate::gpu_kms::active() || arg == 0 { return None; }
        let flip = uread::<drm_mode_crtc_page_flip>(arg).ok()?;
        if ext_fb_token(flip.fb_id) == 0 { return None; }
        if let Some(xi) = crtc_xi(flip.crtc_id) {
            let p2 = crate::gpu_kms::pipe_x(xi)?;
            if (p2.busy)() {
                EXT_EBUSY.fetch_add(1, Ordering::Relaxed);
                return Some(Err(DriverError::Errno(EBUSY)));
            }
            let ev = if flip.flags & DRM_MODE_PAGE_FLIP_EVENT != 0 {
                match ext_event_new(open_id, flip.crtc_id, flip.user_data) {
                    Some(c) => c,
                    None => return Some(Err(DriverError::Errno(EBUSY))),
                }
            } else { 0 };
            let r = (p2.queue)(ext_fb_token(flip.fb_id), 0, 0, ev);
            match r {
                Ok(()) => { FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed); SHOWN_FB.lock()[xi] = (flip.fb_id, 0, 0); }
                Err(_) => if ev != 0 { ext_event_cancel(ev); },
            }
            return Some(r.map(|_| 0));
        }
        if let Some(f) = crate::gpu_kms::flip() {
            // Real vblank: queue it; EBUSY while one is pending (Linux's
            // legacy page flip answers the same).
            if (f.busy)() {
                EXT_EBUSY.fetch_add(1, Ordering::Relaxed);
                return Some(Err(DriverError::Errno(EBUSY)));
            }
            let ev = if flip.flags & DRM_MODE_PAGE_FLIP_EVENT != 0 {
                match ext_event_new(open_id, flip.crtc_id, flip.user_data) {
                    Some(c) => c,
                    None => return Some(Err(DriverError::Errno(EBUSY))),
                }
            } else { 0 };
            let r = ext_present_async(flip.fb_id, open_id, (0, 0), ev, flip.flags & DRM_MODE_PAGE_FLIP_ASYNC != 0, &[])?;
            match r {
                Ok(()) => { FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed); }
                Err(_) => if ev != 0 { ext_event_cancel(ev); },
            }
            return Some(r.map(|_| 0));
        }
        let r = ext_present(flip.fb_id, open_id, (0, 0), None)?;
        if r.is_ok() {
            FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
            if flip.flags & DRM_MODE_PAGE_FLIP_EVENT != 0 {
                queue_ext_flip_event(open_id, flip.crtc_id, flip.user_data);
            }
        }
        Some(r.map(|_| 0))
    }

    fn std_handle_page_flip(&mut self, device: &mut DrmDevice, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        with_user_struct(arg, |flip: &mut drm_mode_crtc_page_flip| {

        let mut src_w = 320;
        let mut src_h = 200;
        if let Some(fb) = device.get_framebuffer(DrmObjectId(flip.fb_id)) {
            src_w = fb.width;
            src_h = fb.height;
        }

        let flags = flip.flags;
        let user_data = flip.user_data;
        let crtc_id = flip.crtc_id;
        let flip_args = [flip.fb_id, flip.flags, src_w, src_h];
        let t0 = if DRM_STATS { crate::snd::monotonic_us() } else { 0 };
        let r = self.handle_flip_page(device, flip_args.as_ptr() as usize);
        if DRM_STATS {
            FLIP_US_TOTAL.fetch_add(crate::snd::monotonic_us().wrapping_sub(t0), Ordering::Relaxed);
        }
        // On success, if the client asked for a completion event, queue one for
        // throttled delivery (drm_tick). This is what lets a compositor schedule
        // the next frame.
        if r.is_ok() { FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed); }
        if r.is_ok() && (flags & DRM_MODE_PAGE_FLIP_EVENT != 0) {
            queue_flip_event(open_id, crtc_id, user_data,
                crate::vgpu::last_present_fence().load(Ordering::Acquire));
        }
        r
        })
    }

    // ── K4 IOCTL handlers (copy-in-before-lock; see handle_ioctl note) ─────────

    /// Retire a dumb buffer's gem handle and drop the reference it held.
    ///
    /// The pages go back to the buddy allocator only once the LAST reference is
    /// gone, which for an exported buffer is when the dmabuf fd's tmpfs slot
    /// dies. Freeing them here unconditionally — what this used to do — is the
    /// pre-existing half of the use-after-free described under `BO LIFETIME`:
    /// `read()` on a still-open exported fd walked frames the allocator had
    /// already handed to someone else.
    ///
    /// Idempotent. GEM_CLOSE calls this for every handle it is given (the two
    /// handle spaces are disjoint but the call is unconditional), and a client
    /// may legitimately issue both DESTROY_DUMB and GEM_CLOSE; `handle_live`
    /// makes the handle's single reference droppable exactly once.
    ///
    /// A handle of another open is not touched.
    fn free_dumb(handle: u32, open_id: u32) {
        let mut map = DUMB_BUFFERS.lock();
        if !map.get(&handle).map_or(false, |b| open_may_reach(open_id, b.owner)) { return; }
        let zero = match map.get_mut(&handle) {
            // An import alias owns no pages: retiring it removes the alias and
            // drops the one reference it held on its primary. The primary's
            // own `handle_live` is untouched — that handle is the exporter's.
            Some(b) if b.alias_of != 0 => {
                let pkey = b.alias_of;
                map.remove(&handle);
                match map.get_mut(&pkey) {
                    Some(p) => {
                        p.refs = p.refs.saturating_sub(1);
                        if p.refs == 0 { map.remove(&pkey) } else { None }
                    }
                    None => None,
                }
            }
            Some(b) if !b.handle_live => return, // already retired
            Some(b) => {
                b.handle_live = false;
                b.refs = b.refs.saturating_sub(1);
                if b.refs == 0 { map.remove(&handle) } else { None }
            }
            None => return,
        };
        drop(map);
        if let Some(b) = zero {
            if let Some((t, _)) = dumb_token(&b) { crate::drm_offset::release(t); }
            dumb_release_host_resource(b.res_id);
            dumb_free_backing(&b);
        }
    }

    /// DRM_IOCTL_WAIT_VBLANK (CRTC 0; CRTC 1/2 = pipes B/C through `_DRM_VBLANK_HIGH_CRTC_MASK`
    /// or `_DRM_VBLANK_SECONDARY`, with a pipe `frame` hook), `drm_wait_vblank_ioctl`: sleep until the
    /// vblank counter reaches the requested sequence and report the counter and
    /// the vblank time; RELATIVE / absolute, NEXTONMISS for both. With EVENT
    /// the ioctl returns at once (`reply.sequence` = the target) and a
    /// DRM_EVENT_VBLANK is queued when it is reached (`drm_vblank`). SIGNAL
    /// stays EINVAL (obsolete in Linux too). No DRM lock is held.
    fn std_wait_vblank(arg: usize, open_id: u32) -> Result<usize, DriverError> {
        const RELATIVE: u32 = 1;
        const HIGH_CRTC_MASK: u32 = 0x3e;
        const EVENT: u32 = 0x0400_0000;
        const NEXTONMISS: u32 = 0x1000_0000;
        const SECONDARY: u32 = 0x2000_0000;
        const SIGNAL: u32 = 0x4000_0000;
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut v = uread::<drm_wait_vblank>(arg)?;
        if v.typ & !(RELATIVE | HIGH_CRTC_MASK | EVENT | NEXTONMISS | SECONDARY | SIGNAL) != 0 { return Err(DriverError::InvalidParameter); }
        if v.typ & SIGNAL != 0 { return Err(DriverError::InvalidParameter); }
        let crtc = if v.typ & HIGH_CRTC_MASK != 0 { (v.typ & HIGH_CRTC_MASK) >> 1 } else if v.typ & SECONDARY != 0 { 1 } else { 0 };
        let crtc = crtc as usize;
        if crtc > 2 || (crtc > 0 && !vbl_extra_ok(crtc)) { return Err(DriverError::InvalidParameter); }
        WAIT_VBLANKS.fetch_add(1, Ordering::Relaxed);
        use crate::drm_vblank as vbl;
        let _stay = sched::ksync::must_finish(); // the reference is given back below
        vbl::get(crtc)?;
        let (cur, _) = vbl::now(crtc);
        let mut target = if v.typ & RELATIVE != 0 { cur.wrapping_add(v.seq) } else { v.seq };
        if v.typ & NEXTONMISS != 0 && vbl::passed(cur, target) { target = cur.wrapping_add(1); }
        if v.typ & EVENT != 0 {
            // The reference taken above stays with the queued event until delivery.
            // `signal` (the request's second word) is the event's user data.
            let r = vbl::queue_event(crtc, open_id, v.tv_sec as u64, target);
            if r.is_err() { vbl::put(crtc); r?; }
            v.seq = target;
            return match uwrite(arg, &v) { Ok(()) => Ok(0), Err(e) => Err(e) };
        }
        let r = if vbl::passed(cur, target) { Ok(vbl::now(crtc)) } else { vbl::wait(crtc, target, vbl::WAIT_NS) };
        vbl::put(crtc);
        let (got, ts) = r?;
        v.seq = got;
        v.tv_sec = (ts / 1_000_000_000) as i64;
        v.tv_usec = ((ts % 1_000_000_000) / 1_000) as i64;
        uwrite(arg, &v)?;
        Ok(0)
    }

    /// CRTC index of a CRTC object id with a working vblank (Linux: EINVAL for an unknown
    /// or inactive CRTC, which has no vblank).
    fn seq_crtc(crtc_id: u32) -> Result<usize, DriverError> {
        let ci = match crtc_id { DRM_CRTC_ID => 0, DRM_CRTC2_ID => 1, DRM_CRTC3_ID => 2, _ => return Err(DriverError::InvalidParameter) };
        if ci > 0 && !vbl_extra_ok(ci) { return Err(DriverError::InvalidParameter); }
        Ok(ci)
    }

    /// DRM_IOCTL_CRTC_GET_SEQUENCE (`drm_crtc_get_sequence_ioctl`): the counter now and the
    /// time of its vblank, no wait. The vblank reference is held for the read.
    fn std_crtc_get_sequence(arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut s = uread::<drm_crtc_get_sequence>(arg)?;
        let ci = Self::seq_crtc(s.crtc_id)?;
        crate::drm_vblank::get(ci)?;
        let (c, ts) = crate::drm_vblank::now(ci);
        crate::drm_vblank::put(ci);
        s.active = 1;
        s.sequence = c as u64;
        s.sequence_ns = ts as i64;
        uwrite(arg, &s)?;
        Ok(0)
    }

    /// DRM_IOCTL_CRTC_QUEUE_SEQUENCE (`drm_crtc_queue_sequence_ioctl`): queue a
    /// DRM_EVENT_CRTC_SEQUENCE (with `user_data`) for when the counter reaches the sequence;
    /// RELATIVE adds the current count, NEXT_ON_MISS moves a missed target to the next
    /// vblank. The reply carries the sequence the event is queued for. The vblank reference
    /// stays with the event until it is delivered or the open closes.
    fn std_crtc_queue_sequence(arg: usize, open_id: u32) -> Result<usize, DriverError> {
        const RELATIVE: u32 = 1;
        const NEXT_ON_MISS: u32 = 2;
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut q = uread::<drm_crtc_queue_sequence>(arg)?;
        if q.flags & !(RELATIVE | NEXT_ON_MISS) != 0 { return Err(DriverError::InvalidParameter); }
        let ci = Self::seq_crtc(q.crtc_id)?;
        use crate::drm_vblank as vbl;
        vbl::get(ci)?;
        let (cur, _) = vbl::now(ci);
        let cur64 = cur as u64;
        let mut target = if q.flags & RELATIVE != 0 { cur64.wrapping_add(q.sequence) } else { q.sequence };
        if q.flags & NEXT_ON_MISS != 0 && cur64.wrapping_sub(target) < (1u64 << 63) {
            // target <= cur (missed): Linux `(req_seq - current_seq) > U64_MAX / 2`
            target = cur64.wrapping_add(1);
        }
        let r = vbl::queue_seq_event(ci, open_id, q.user_data, target as u32);
        if r.is_err() { vbl::put(ci); r?; }
        q.sequence = target;
        uwrite(arg, &q)?;
        Ok(0)
    }

    /// DRM_IOCTL_GET_CAP — Smithay/Mesa best-effort capability probe.
    fn std_handle_get_cap(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut cap = uread::<drm_get_cap>(arg)?;
        cap.value = match cap.capability {
            DRM_CAP_DUMB_BUFFER => 1,
            DRM_CAP_TIMESTAMP_MONOTONIC => 1,
            DRM_CAP_CRTC_IN_VBLANK_EVENT => 1,
            // Modifiers are honoured only by a KMS backend (gpu_kms), which
            // advertises them in IN_FORMATS and checks them at ADDFB2.
            DRM_CAP_ADDFB2_MODIFIERS => crate::gpu_kms::active() as u64,
            // Mesa's softpipe (our only sw rasterizer) gates its dmabuf path on
            // drmGetCap(DRM_CAP_PRIME): with EXPORT clear, GBM's gbm_bo_create
            // falls back to create_dumb, which yields a gbm_bo whose ->image is
            // NULL. dri2_drm_image_get_buffers then hands that NULL back with the
            // BACK bit set, and dri2_allocate_textures NULL-derefs it. Reporting
            // EXPORT (matching every real DRM driver, which always returns
            // IMPORT|EXPORT) routes GBM through the proper DRIimage path where the
            // bo is backed by a real gallium resource GL can render into. Our dumb
            // buffers are KMS-scanout-capable; kmscube consumes the KMS handle,
            // not a PRIME fd, so PRIME_HANDLE_TO_FD need not be implemented here.
            DRM_CAP_PRIME => DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT,
            DRM_CAP_ASYNC_PAGE_FLIP => crate::gpu_kms::flip().map_or(false, |f| f.queue_async.is_some()) as u64,
            // The host's cursor is fixed at 64x64 and silently drops anything
            // else, so advertise exactly that. Reporting 0 (the old `_ => 0`)
            // makes smithay skip the cursor plane entirely.
            // A KMS backend's hardware cursor says its own size.
            DRM_CAP_CURSOR_WIDTH | DRM_CAP_CURSOR_HEIGHT => crate::gpu_kms::cursor().map_or(64, |c| c.size as u64),
            // Binary sync objects: CREATE/DESTROY/WAIT/RESET/SIGNAL are real.
            // v3d's Vulkan and gallium drivers use them unconditionally.
            DRM_CAP_SYNCOBJ => 1,
            // Timeline sync objects: NOT implemented, and this zero is the
            // load-bearing half of that decision, not a placeholder. It is the
            // flag Mesa's `vk_sync_timeline` reads to fall back to emulating
            // timelines on binary syncobjs, and the one v3dv reads into
            // `caps.multisync`. Reporting 1 here while TIMELINE_WAIT answers
            // ENOSYS would make clients take a path that cannot work.
            //
            // With a GPU backend registered (`gpu_uapi`: NVK requires timeline
            // syncobjs and has no binary emulation) the timeline ioctls are
            // real and this reports 1; see `syncobj_timeline_ok`.
            // `i915.timeline=0`: hide it anyway (A/B of the timeline paths in
            // Mesa/smithay; the ioctls stay real).
            DRM_CAP_SYNCOBJ_TIMELINE => (crate::gpu_uapi::active()
                && crate::nvidia_probe::cmdline_opt("i915.timeline") != Some(0)) as u64,
            // Unknown caps: value 0 + success. Smithay probes many optional caps
            // and treats an ioctl error differently from "cap == 0".
            _ => 0,
        };
        uwrite(arg, &cap)?;
        Ok(0)
    }

    /// DRM_IOCTL_SET_CLIENT_CAP — refuse ATOMIC so Smithay selects the legacy
    /// (non-atomic) KMS path we implement; accept UNIVERSAL_PLANES and others.
    fn std_handle_set_client_cap(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let cap = uread::<drm_set_client_cap>(arg)?;
        match cap.capability {
            DRM_CLIENT_CAP_ATOMIC => {
                ATOMIC_CLIENT.store(cap.value != 0, Ordering::Relaxed);
                Ok(0)
            }
            DRM_CLIENT_CAP_UNIVERSAL_PLANES => Ok(0),
            // Private, and the ONE way the v3d backend is armed. See "Backend
            // selection". Deliberately in the client-cap space rather than as a
            // new ioctl number: this entry point exists to let a client say
            // which contract it wants, unknown ids here have always been
            // accepted-and-ignored so nothing existing can be broken by adding
            // one, and no Mesa/libdrm caller sets a capability above 6.
            DRM_CLIENT_CAP_LEANDROS_V3D => {
                v3d_switch(cap.value != 0, open_id)?;
                crate::pci::serial_debug(if cap.value != 0 {
                    "[DRM] v3d backend ARMED (card0 and renderD128 now report \"v3d\")\n"
                } else {
                    if v3d_hw_armed() { "[DRM] v3d disarm ignored (real hardware, latched)\n" }
                    else { "[DRM] v3d backend disarmed\n" }
                });
                Ok(0)
            }
            _ => Ok(0),
        }
    }

    /// DRM_IOCTL_MODE_OBJ_GETPROPERTIES — report zero properties on every object.
    ///
    /// No KMS object-property model exists yet. The only consumer on the legacy
    /// path is smithay's LegacyDrmDevice reset (set_connector_state), which
    /// enumerates a connector's properties solely to find "DPMS" and toggle it;
    /// an empty set makes that loop a no-op (leaving the connector in its current
    /// state) and lets LegacyDrmDevice init proceed. The caller passes its buffer
    /// capacity in count_props (offset 16); overwrite it with the number actually
    /// written (0). Runs synchronously in the caller's address space and takes no
    /// device lock, so a plain unaligned write is safe (82d0cc3 concerns only
    /// apply to user-memory access under a spinlock).
    fn std_handle_obj_get_properties(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // struct drm_mode_obj_get_properties { u64 props_ptr@0; u64 prop_values_ptr@8;
        //   u32 count_props@16; u32 obj_id@20; u32 obj_type@24; }
        // The single primary plane (obj_id 30) exposes exactly one property, "type"
        // = PRIMARY, which smithay's planes() requires (plane_type panics on absence).
        // Every other object (connectors etc.) reports zero properties — enough for
        // the legacy DPMS reset, which just enumerates and finds nothing to toggle.
        let obj_id   = unsafe { ptr::read_unaligned((arg + 20) as *const u32) };
        let obj_type = unsafe { ptr::read_unaligned((arg + 24) as *const u32) };
        let ids = object_props(obj_id, obj_type);

        let props_ptr = uread::<u64>(arg)?;
        let vals_ptr  = unsafe { ptr::read_unaligned((arg + 8) as *const u64) };
        let cap       = unsafe { ptr::read_unaligned((arg + 16) as *const u32) };
        if props_ptr != 0 && vals_ptr != 0 && cap as usize >= ids.len() {
            for (i, &pid) in ids.iter().enumerate() {
                unsafe {
                    sched::uaccess::copy_to_user((props_ptr as *mut u32).add(i) as usize, &pid as *const u32 as *const u8, ::core::mem::size_of::<u32>());
                    let pv: u64 = Self::current_prop_value(obj_id, pid);
                    ucp_out(vals_ptr + 8 * i as u64, &pv as *const u64 as *const u8, 8);
                }
            }
        }
        // The true count goes back on every pass — the caller sizes its arrays
        // from the first call and re-reads the count on the second.
        unsafe { ptr::write_unaligned((arg + 16) as *mut u32, ids.len() as u32); }
        Ok(0)
    }

    /// Current value of `prop_id` on `obj_id`. Only the values a compositor
    /// actually reads back matter here; the rest report 0, which is the correct
    /// "unset" state for an unconfigured plane.
    fn current_prop_value(obj_id: u32, prop_id: u32) -> u64 {
        // With a second pipe the per-object state is real; without one the
        // old zeroes stay (default behaviour unchanged).
        let two = crate::gpu_kms::extra_crtcs() > 0;
        match prop_id {
            PROP_TYPE => match obj_id {
                DRM_CURSOR_PLANE_ID | DRM_CURSOR2_PLANE_ID | DRM_CURSOR3_PLANE_ID => DRM_PLANE_TYPE_CURSOR as u64,
                _ if ov_index(obj_id).is_some() => DRM_PLANE_TYPE_OVERLAY as u64,
                _ => DRM_PLANE_TYPE_PRIMARY as u64,
            },
            // Pipe C (extra pipe 2) cannot render-decompress on gen9: no CCS modifier there.
            PROP_IN_FORMATS => plane_in_formats_blob(obj_id) as u64,
            PROP_CONN_EDID => match crate::gpu_kms::ext_index(obj_id, crate::gpu_kms::EXT_CONN_BASE) {
                Some(i) => ext_edid_blob(i) as u64,
                None => edid_blob() as u64,
            },
            PROP_IN_FENCE_FD => -1i64 as u64,
            PROP_OUT_FENCE_PTR => 0,
            PROP_VRR_ENABLED => CRTC_VRR[crtc_xi(obj_id).unwrap_or(0)].load(Ordering::Relaxed) as u64,
            PROP_VRR_CAPABLE => conn_vrr_capable(obj_id) as u64,
            PROP_LINK_STATUS => crate::gpu_kms::ext_index(obj_id, crate::gpu_kms::EXT_CONN_BASE)
                .map_or(0, |i| crate::gpu_kms::link_is_bad(i) as u64),
            PROP_NON_DESKTOP => 0,
            PROP_ZPOS => ov_index(obj_id).map_or(0, |oi| crate::gpu_kms::overlay()
                .map_or(0, |o| (o.zpos)(ov_crtc_index(oi), oi % crate::gpu_kms::OVERLAY_MAX) as u64)),
            PROP_ALPHA => ov_index(obj_id).map_or(0, |oi| OV_STATE.lock()[oi].alpha as u64),
            PROP_BLEND => ov_index(obj_id).map_or(0, |oi| OV_STATE.lock()[oi].blend as u64),
            PROP_ROTATION => ov_index(obj_id).map_or(1, |oi| OV_STATE.lock()[oi].rotation as u64),
            PROP_COLOR_ENCODING => ov_index(obj_id).map_or(1, |oi| OV_STATE.lock()[oi].color_enc as u64),
            PROP_COLOR_RANGE => ov_index(obj_id).map_or(0, |oi| OV_STATE.lock()[oi].color_range as u64),
            PROP_PLANE_CRTC_ID if ov_index(obj_id).is_some() => OV_CRTC[ov_index(obj_id).unwrap()].load(Ordering::Relaxed) as u64,
            PROP_CONN_CRTC_ID if two => {
                if obj_id == DRM_CONNECTOR_ID { CONN_CRTC.load(Ordering::Relaxed) as u64 }
                else { crate::gpu_kms::ext_index(obj_id, crate::gpu_kms::EXT_CONN_BASE)
                        .map_or(0, |i| EXT_CONN_CRTC[i].load(Ordering::Relaxed) as u64) }
            }
            PROP_ACTIVE if two => CRTC_ACTIVE[crtc_xi(obj_id).unwrap_or(0)].load(Ordering::Relaxed) as u64,
            PROP_MODE_ID if two => CRTC_MODE_BLOB[crtc_xi(obj_id).unwrap_or(0)].load(Ordering::Relaxed) as u64,
            PROP_PLANE_CRTC_ID if two && plane_xi(obj_id).is_some() => {
                let (xi, cur) = plane_xi(obj_id).unwrap();
                PLANE_X_CRTC[xi - 1][cur as usize].load(Ordering::Relaxed) as u64
            }
            _ => 0,
        }
    }

    /// DRM_IOCTL_MODE_GETPLANERESOURCES — expose a single (primary) plane.
    /// smithay's DrmCompositor needs at least one primary plane bound to the crtc
    /// to build a scanout surface; without it connector setup bails and nothing is
    /// ever composited. struct drm_mode_get_plane_res { u64 plane_id_ptr@0; u32 count_planes@8; }.
    fn std_handle_get_plane_resources(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        const ALL_PLANES: [u32; 2] = [DRM_PLANE_ID, DRM_CURSOR_PLANE_ID];
        // A KMS backend's scanout has a cursor plane only with a hardware
        // cursor (see `object_props`).
        let mut plist = [0u32; 8 + OV_TOTAL];
        let mut np = 0usize;
        plist[np] = DRM_PLANE_ID; np += 1;
        if crate::gpu_kms::cursor_plane_exposed() { plist[np] = DRM_CURSOR_PLANE_ID; np += 1; }
        for (xi, (pl, cu)) in [(DRM_PLANE2_ID, DRM_CURSOR2_PLANE_ID), (DRM_PLANE3_ID, DRM_CURSOR3_PLANE_ID)].into_iter().enumerate() {
            if let Some(p) = crate::gpu_kms::pipe_x(xi + 1) {
                plist[np] = pl; np += 1;
                if p.cursor.is_some() { plist[np] = cu; np += 1; }
            }
        }
        for oi in 0..OV_TOTAL { if ov_index(OVERLAY_BASE + oi as u32).is_some() { plist[np] = OVERLAY_BASE + oi as u32; np += 1; } }
        let _ = ALL_PLANES;
        let planes: &[u32] = &plist[..np];
        let ptr_planes = uread::<u64>(arg)?;
        let cap = unsafe { ptr::read_unaligned((arg + 8) as *const u32) };
        if ptr_planes != 0 && cap as usize >= planes.len() {
            ucp_out(ptr_planes as u64, planes.as_ptr() as *const u8, planes.len() * 4);
        }
        unsafe { ptr::write_unaligned((arg + 8) as *mut u32, planes.len() as u32); }
        Ok(0)
    }

    /// DRM_IOCTL_MODE_GETPLANE — describe the primary plane. It is usable on crtc
    /// index 0 (possible_crtcs bit 0) and advertises linear XRGB/ARGB8888.
    /// struct drm_mode_get_plane { u32 plane_id@0; crtc_id@4; fb_id@8; possible_crtcs@12;
    ///   gamma_size@16; count_format_types@20; u64 format_type_ptr@24; }.
    fn std_handle_get_plane(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        const XR24: u32 = 0x3432_5258;
        const AR24: u32 = 0x3432_5241;
        const PRIMARY_FORMATS: [u32; 2] = [XR24, AR24];
        // The cursor plane advertises AR24 only: the host composites it as an
        // overlay and needs the alpha channel. Offering XR24 invites smithay to
        // pick a format the host would render fully opaque.
        const CURSOR_FORMATS: [u32; 1] = [AR24];

        let plane_id = uread::<u32>(arg)?;
        let formats: &[u32] = match plane_id {
            DRM_CURSOR_PLANE_ID if !crate::gpu_kms::cursor_plane_exposed() => return Err(DriverError::NotFound),
            DRM_CURSOR_PLANE_ID => &CURSOR_FORMATS,
            DRM_PLANE_ID => &PRIMARY_FORMATS,
            _ if plane_xi(plane_id).map_or(false, |(_, c)| !c) => &PRIMARY_FORMATS,
            _ if plane_xi(plane_id).is_some() => &CURSOR_FORMATS,
            _ if ov_index(plane_id).is_some() => &PRIMARY_FORMATS,
            _ => return Err(DriverError::NotFound),
        };
        // A plane with its own table (backend hook / drm.testfmts) lists that.
        let own = plane_table(plane_id).map(|t| t.0);
        let formats: &[u32] = own.as_deref().unwrap_or(formats);
        let possible: u32 = match plane_xi(plane_id) {
            Some((xi, _)) => 1 << xi,
            None => ov_index(plane_id).map_or(1, |oi| 1 << ov_crtc_index(oi)),
        };
        unsafe {
            ptr::write_unaligned((arg + 4) as *mut u32, 0);  // crtc_id: not currently bound
            ptr::write_unaligned((arg + 8) as *mut u32, 0);  // fb_id
            ptr::write_unaligned((arg + 12) as *mut u32, possible); // possible_crtcs: the pipe's CRTC index bit
            ptr::write_unaligned((arg + 16) as *mut u32, 0); // gamma_size
        }
        let cap = unsafe { ptr::read_unaligned((arg + 20) as *const u32) };
        let fmt_ptr = unsafe { ptr::read_unaligned((arg + 24) as *const u64) };
        if fmt_ptr != 0 && cap as usize >= formats.len() {
            ucp_out(fmt_ptr as u64, formats.as_ptr() as *const u8, formats.len() * 4);
        }
        unsafe { ptr::write_unaligned((arg + 20) as *mut u32, formats.len() as u32); }
        Ok(0)
    }

    /// DRM_IOCTL_MODE_GETPROPERTY — only the plane "type" property is defined.
    /// smithay's plane_type() reads just the property name; leaving the value/enum
    /// counts at 0 makes drm-ffi's get_property a single-pass call (no array fetch).
    /// struct drm_mode_get_property { u64 values_ptr@0; u64 enum_blob_ptr@8; u32 prop_id@16;
    ///   u32 flags@20; char name[32]@24; u32 count_values@56; u32 count_enum_blobs@60; }.
    /// DRM_IOCTL_MODE_OBJ_SETPROPERTY: the legacy single-property write. Only
    /// the CRTC `VRR_ENABLED` property is settable this way (everything else a
    /// legacy client toggles goes through its own ioctl); an immutable or
    /// unknown property is EINVAL, as Linux, and the caller must be master.
    fn std_handle_obj_set_property(arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let value = uread::<u64>(arg)?;
        let prop_id = unsafe { ptr::read_unaligned((arg + 8) as *const u32) };
        let obj_id = unsafe { ptr::read_unaligned((arg + 12) as *const u32) };
        if open_id != 0 && !master_ok(open_id) { return Err(DriverError::Errno(EACCES)); }
        if prop_id != PROP_VRR_ENABLED || value > 1 { return Err(DriverError::InvalidParameter); }
        let idx = if obj_id == DRM_CRTC_ID { 0 }
            else if let Some(xi) = crtc_xi(obj_id) { xi }
            else { return Err(DriverError::InvalidParameter) };
        CRTC_VRR[idx].store(value as u32, Ordering::Relaxed);
        Ok(0)
    }

    fn std_handle_get_property(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let prop_id = unsafe { ptr::read_unaligned((arg + 16) as *const u32) };
        let def = match prop_def(prop_id) {
            Some(d) => d,
            None => return Err(DriverError::Unsupported),
        };

        // Enum properties report their values like Linux (count_values = entries).
        let ents = prop_enums(def.id);
        let mut values = [0u64; 4];
        let count = if ents.is_empty() {
            let v = prop_values(def.kind);
            values[0] = v[0]; values[1] = v[1];
            prop_value_count(def.kind)
        } else {
            for (k, e) in ents.iter().enumerate().take(4) { values[k] = e.0; }
            ents.len().min(4) as u32
        };
        let values_ptr = uread::<u64>(arg)?;
        let in_count = unsafe { ptr::read_unaligned((arg + 56) as *const u32) };

        unsafe {
            ptr::write_unaligned((arg + 20) as *mut u32, prop_flags(def.kind)
                | if matches!(def.id, PROP_VRR_CAPABLE | PROP_CONN_EDID | PROP_NON_DESKTOP) || (def.id == PROP_ZPOS && !crate::gpu_kms::zpos_mutable_any()) { DRM_MODE_PROP_IMMUTABLE } else { 0 });
            // name[32] — zero the field first so a shorter name never inherits
            // the caller's stack bytes.
            ptr::write_bytes((arg + 24) as *mut u8, 0, 32);
            let n = def.name.len().min(32);
            ptr::copy_nonoverlapping(def.name.as_ptr(), (arg + 24) as *mut u8, n);
        }

        // Fill the value array only when the caller supplied one big enough.
        // drm-rs indexes values[0] (OBJECT) and values[0..2] (RANGE and
        // SIGNED_RANGE) without checking the count, so the count reported here
        // must always be the real one — and identical on both passes, because
        // drm-ffi does Vec::set_len from the *second* call's count.
        if values_ptr != 0 && in_count >= count && count > 0 {
            ucp_out(values_ptr as u64, values.as_ptr() as *const u8, count as usize * 8);
        }
        unsafe {
            ptr::write_unaligned((arg + 56) as *mut u32, count);
            // Enum entries (struct drm_mode_property_enum { u64 value; char name[32]; }).
            let ents = prop_enums(def.id);
            let enum_ptr = ptr::read_unaligned((arg + 8) as *const u64);
            let in_enums = ptr::read_unaligned((arg + 60) as *const u32) as usize;
            if enum_ptr != 0 && in_enums >= ents.len() {
                for (k, (v, name)) in ents.iter().enumerate() {
                    let mut e = [0u8; 40];
                    e[..8].copy_from_slice(&v.to_le_bytes());
                    e[8..8 + name.len().min(32)].copy_from_slice(&name[..name.len().min(32)]);
                    ucp_out(enum_ptr + (k * 40) as u64, e.as_ptr(), 40);
                }
            }
            ptr::write_unaligned((arg + 60) as *mut u32, ents.len() as u32); // count_enum_blobs
        }
        Ok(0)
    }

    // ── Property blobs ───────────────────────────────────────────────────────

    /// DRM_IOCTL_MODE_CREATEPROPBLOB.
    /// struct drm_mode_create_blob { u64 data@0; u32 length@8; u32 blob_id@12; }
    fn std_handle_create_blob(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let data = uread::<u64>(arg)?;
        let length = unsafe { ptr::read_unaligned((arg + 8) as *const u32) } as usize;
        if data == 0 || length == 0 || length > 64 * 1024 {
            return Err(DriverError::InvalidParameter);
        }
        // Copy the user array in BEFORE taking BLOBS: a demand-paging fault on
        // `data` with that lock held is the 82d0cc3 freeze class. This ordering
        // is the whole reason the copy is not folded into the insert below.
        let mut buf = vec![0u8; length];
        ucp_in(buf.as_mut_ptr(), data as u64, length);

        let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
        let uid = sched::ruid_of(sched::current_pid());
        {
            let mut own = BLOB_OWNERS.lock();
            let cost = length.max(256);
            if !own.users.add(uid, cost, PROP_BLOB_BYTES_PER_USER) { return Err(DriverError::Errno(12)); }
            own.map.insert(id, (open_id, cost, uid));
            BLOBS.lock().insert(id, buf);
        }
        if DRM_STATS { BLOBS_CREATED.fetch_add(1, Ordering::Relaxed); }
        unsafe { ptr::write_unaligned((arg + 12) as *mut u32, id); }
        Ok(0)
    }

    /// DRM_IOCTL_MODE_DESTROYPROPBLOB. struct { u32 blob_id@0; }
    fn std_handle_destroy_blob(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let id = uread::<u32>(arg)?;
        let mut own = BLOB_OWNERS.lock();
        if !own.map.get(&id).map_or(false, |o| open_may_reach(open_id, o.0)) {
            return Err(DriverError::Errno(if BLOBS.lock().contains_key(&id) { 1 } else { 2 })); // EPERM, ENOENT
        }
        prop_blob_drop(&mut own, id);
        Ok(0)
    }

    /// DRM_IOCTL_MODE_GETPROPBLOB — two-pass like GETPROPERTY.
    /// struct drm_mode_get_blob { u32 blob_id@0; u32 length@4; u64 data@8; }
    fn std_handle_get_blob(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let id = uread::<u32>(arg)?;
        let in_len = unsafe { ptr::read_unaligned((arg + 4) as *const u32) } as usize;
        let data = unsafe { ptr::read_unaligned((arg + 8) as *const u64) };

        // Copy out from under the lock: a demand-paging fault on `data` taken
        // with BLOBS held is the 82d0cc3 freeze class.
        let blob = match BLOBS.lock().get(&id) {
            Some(b) => b.clone(),
            None => return Err(DriverError::NotFound),
        };
        if data != 0 && in_len >= blob.len() {
            ucp_out(data as u64, blob.as_ptr(), blob.len());
        }
        unsafe { ptr::write_unaligned((arg + 4) as *mut u32, blob.len() as u32); }
        Ok(0)
    }

    // ── Atomic modesetting ───────────────────────────────────────────────────

    /// DRM_IOCTL_MODE_ATOMIC.
    /// struct drm_mode_atomic { u32 flags@0; u32 count_objs@4; u64 objs_ptr@8;
    ///   u64 count_props_ptr@16; u64 props_ptr@24; u64 prop_values_ptr@32;
    ///   u64 reserved@40; u64 user_data@48; }
    ///
    /// `objs_ptr` carries bare object ids with no type tag. Our synthetic crtc,
    /// connector and encoder all have id 1, so the type is recovered from the
    /// property id instead — the property-id ranges are disjoint per object
    /// class exactly so this is unambiguous.
    fn std_handle_atomic(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }

        // Copy the entire request into kernel memory BEFORE taking any lock: a
        // demand-paging fault under the DRM spinlock is the 82d0cc3 freeze.
        let flags = uread::<u32>(arg)?;
        let count_objs = unsafe { ptr::read_unaligned((arg + 4) as *const u32) } as usize;
        let objs_ptr = unsafe { ptr::read_unaligned((arg + 8) as *const u64) };
        let counts_ptr = unsafe { ptr::read_unaligned((arg + 16) as *const u64) };
        let props_ptr = unsafe { ptr::read_unaligned((arg + 24) as *const u64) };
        let vals_ptr = unsafe { ptr::read_unaligned((arg + 32) as *const u64) };
        let user_data = unsafe { ptr::read_unaligned((arg + 48) as *const u64) };

        // An empty commit is legal and is a no-op.
        if count_objs == 0 { return Ok(0); }
        // We expose 4 objects; anything wildly larger is a malformed request.
        if count_objs > 64 || objs_ptr == 0 || counts_ptr == 0 {
            return Err(DriverError::InvalidParameter);
        }

        let mut objs = vec![0u32; count_objs];
        let mut counts = vec![0u32; count_objs];
        ucp_in(objs.as_mut_ptr() as *mut u8, objs_ptr as u64, count_objs * 4);
        ucp_in(counts.as_mut_ptr() as *mut u8, counts_ptr as u64, count_objs * 4);

        let mut total = 0usize;
        for &c in &counts {
            total = total.saturating_add(c as usize);
        }
        if total > 1024 { return Err(DriverError::InvalidParameter); }
        if total > 0 && (props_ptr == 0 || vals_ptr == 0) {
            return Err(DriverError::InvalidParameter);
        }
        let mut pids = vec![0u32; total];
        let mut pvals = vec![0u64; total];
        if total > 0 {
            ucp_in(pids.as_mut_ptr() as *mut u8, props_ptr as u64, total * 4);
            ucp_in(pvals.as_mut_ptr() as *mut u8, vals_ptr as u64, total * 8);
        }

        // ── Fold the flattened (obj, prop, value) triples into a request ──
        let mut primary = AtomicPlaneReq::default();
        let mut cursor = AtomicPlaneReq::default();
        let mut want_active: Option<u64> = None;
        let mut want_mode: Option<u64> = None;
        let mut want_conn_crtc: Option<u64> = None;
        // Extra pipes (lane lapdisp C1, multicrtc): index 1 = CRTC 2 / pipe B,
        // 2 = CRTC 3 / pipe C; all inert unless a pipe is registered.
        let nx = crate::gpu_kms::extra_crtcs();
        let b_on = nx > 0;
        let mut primary_x: [AtomicPlaneReq; 3] = Default::default();
        let mut cursor_x: [AtomicPlaneReq; 3] = Default::default();
        let mut want_active_x: [Option<u64>; 3] = [None; 3];
        let mut want_mode_x: [Option<u64>; 3] = [None; 3];
        let mut ext_conn: [Option<u64>; crate::gpu_kms::EXT_MAX] = [None; crate::gpu_kms::EXT_MAX];
        // `link-status` written GOOD: a retrain by modeset of that connector's pipe.
        let mut ext_retrain = [false; crate::gpu_kms::EXT_MAX];
        let mut touch_x = [false; 3];
        let mut a_obj = false;
        let mut want_vrr: [Option<u32>; 3] = [None; 3];
        let mut ov: [OvReq; OV_TOTAL] = [OvReq::default(); OV_TOTAL];

        let mut k = 0usize;
        for (i, &obj) in objs.iter().enumerate() {
            for _ in 0..counts[i] {
                let pid = pids[k];
                let val = pvals[k];
                k += 1;

                match pid {
                    // ── crtc ──
                    // Linux: a value outside the 0..1 range is EINVAL; vrr_capable
                    // is immutable (EINVAL); an unknown object is ENOENT-ish EINVAL.
                    PROP_VRR_ENABLED => {
                        if val > 1 { return Err(DriverError::InvalidParameter); }
                        if obj == DRM_CRTC_ID { want_vrr[0] = Some(val as u32); }
                        else if let Some(xi) = crtc_xi(obj) { want_vrr[xi] = Some(val as u32); }
                        else { return Err(DriverError::InvalidParameter); }
                    }
                    PROP_VRR_CAPABLE | PROP_CONN_EDID | PROP_NON_DESKTOP => return Err(DriverError::InvalidParameter),
                    // Writable by userspace as GOOD only (a retrain request).
                    PROP_LINK_STATUS => {
                        let Some(ei) = crate::gpu_kms::ext_index(obj, crate::gpu_kms::EXT_CONN_BASE) else { return Err(DriverError::InvalidParameter) };
                        if val != 0 { return Err(DriverError::InvalidParameter); }
                        ext_retrain[ei] = true;
                        let cur = EXT_CONN_CRTC[ei].load(Ordering::Relaxed);
                        if let Some(xi) = crtc_xi(cur) { touch_x[xi] = true; }
                    }
                    // Validated and minted by the syscall layer (the pointer
                    // is user memory, the fd is in its table); CRTC only.
                    PROP_OUT_FENCE_PTR => {
                        if obj != DRM_CRTC_ID && crtc_xi(obj).is_none() { return Err(DriverError::InvalidParameter); }
                    }
                    PROP_ACTIVE if crtc_xi(obj).is_some() => { let xi = crtc_xi(obj).unwrap(); touch_x[xi] = true; want_active_x[xi] = Some(val); }
                    PROP_MODE_ID if crtc_xi(obj).is_some() => { let xi = crtc_xi(obj).unwrap(); touch_x[xi] = true; want_mode_x[xi] = Some(val); }
                    PROP_ACTIVE => {
                        if obj != DRM_CRTC_ID { return Err(DriverError::InvalidParameter); }
                        a_obj = true;
                        want_active = Some(val);
                    }
                    PROP_MODE_ID => {
                        if obj != DRM_CRTC_ID { return Err(DriverError::InvalidParameter); }
                        a_obj = true;
                        want_mode = Some(val);
                    }
                    // ── connector ──
                    // An extra connector binds to one of the extra CRTCs in its mask.
                    PROP_CONN_CRTC_ID if obj != DRM_CONNECTOR_ID
                        && crate::gpu_kms::ext_index(obj, crate::gpu_kms::EXT_CONN_BASE).is_some() => {
                        let ei = crate::gpu_kms::ext_index(obj, crate::gpu_kms::EXT_CONN_BASE).unwrap();
                        if val != 0 {
                            let Some(xi) = crtc_xi(val as u32) else { return Err(DriverError::InvalidParameter) };
                            if crate::gpu_kms::ext_crtc_mask(ei) & (1 << (val - 1)) == 0 { return Err(DriverError::InvalidParameter); }
                            touch_x[xi] = true;
                        }
                        if b_on {
                            ext_conn[ei] = Some(val);
                            if let Some(xi) = crtc_xi(EXT_CONN_CRTC[ei].load(Ordering::Relaxed)) { touch_x[xi] = true; }
                        }
                    }
                    PROP_CONN_CRTC_ID => {
                        if obj != DRM_CONNECTOR_ID { return Err(DriverError::InvalidParameter); }
                        if b_on && val > 1 { return Err(DriverError::InvalidParameter); }
                        a_obj = true;
                        want_conn_crtc = Some(val);
                    }
                    // ── planes ──
                    _ => {
                        // The CRTC id this plane may be bound to.
                        let mut plane_crtc = DRM_CRTC_ID;
                        let mut ovi: Option<usize> = None;
                        let p = match obj {
                            DRM_PLANE_ID => { a_obj = true; &mut primary }
                            DRM_CURSOR_PLANE_ID => {
                                if DRM_STATS {
                                    CURSOR_PLANE_SEEN.fetch_add(1, Ordering::Relaxed);
                                }
                                a_obj = true;
                                &mut cursor
                            }
                            _ if plane_xi(obj).is_some() => {
                                let (xi, cur) = plane_xi(obj).unwrap();
                                touch_x[xi] = true;
                                plane_crtc = crtc_id_of_index(xi);
                                if cur { &mut cursor_x[xi] } else { &mut primary_x[xi] }
                            }
                            _ if ov_index(obj).is_some() => {
                                let oi = ov_index(obj).unwrap();
                                let ci = ov_crtc_index(oi);
                                if ci == 0 { a_obj = true; } else { touch_x[ci] = true; }
                                plane_crtc = crtc_id_of_index(ci);
                                ovi = Some(oi);
                                ov[oi].touched = true;
                                &mut ov[oi].req
                            }
                            _ => return Err(DriverError::InvalidParameter),
                        };
                        match pid {
                            PROP_TYPE => {} // immutable; ignore writes
                            // A plane may bind only to its own pipe's CRTC.
                            PROP_PLANE_CRTC_ID if b_on && val != 0 && val != plane_crtc as u64 => {
                                return Err(DriverError::InvalidParameter);
                            }
                            PROP_PLANE_CRTC_ID => p.crtc_id = Some(val as u32),
                            PROP_FB_ID => {
                                if val != 0 && !fb_fits_plane(obj, val as u32) { return Err(DriverError::InvalidParameter); }
                                p.fb_id = Some(val as u32)
                            }
                            // 16.16 fixed point, kept as such up to the driver.
                            PROP_SRC_X => p.src_x = Some(Fx16::from_prop(val).ok_or(DriverError::InvalidParameter)?),
                            PROP_SRC_Y => p.src_y = Some(Fx16::from_prop(val).ok_or(DriverError::InvalidParameter)?),
                            PROP_SRC_W => p.src_w = Some(Fx16::from_prop(val).ok_or(DriverError::InvalidParameter)?),
                            PROP_SRC_H => p.src_h = Some(Fx16::from_prop(val).ok_or(DriverError::InvalidParameter)?),
                            PROP_CRTC_X => p.crtc_x = Some(val as i32),
                            PROP_CRTC_Y => p.crtc_y = Some(val as i32),
                            PROP_CRTC_W => p.crtc_w = Some(val as u32),
                            PROP_CRTC_H => p.crtc_h = Some(val as u32),
                            PROP_FB_DAMAGE_CLIPS => p.damage_blob = Some(val as u32),
                            // Overlay-only: zpos is fixed, alpha and blend mode are per commit.
                            PROP_ZPOS if ovi.is_some() => {
                                let oi = ovi.unwrap();
                                let fixed = crate::gpu_kms::overlay().map_or(0, |o| (o.zpos)(ov_crtc_index(oi), oi % crate::gpu_kms::OVERLAY_MAX));
                                if crate::gpu_kms::zpos_mutable(ov_crtc_index(oi)) {
                                    if val > 254 { return Err(DriverError::InvalidParameter); }
                                    ov[oi].zpos = Some(val as u32);
                                } else if val != fixed as u64 { return Err(DriverError::InvalidParameter); }
                            }
                            PROP_ALPHA if ovi.is_some() => {
                                if val > 0xffff { return Err(DriverError::InvalidParameter); }
                                ov[ovi.unwrap()].alpha = Some(val as u16);
                            }
                            PROP_BLEND if ovi.is_some() => {
                                if val > 2 { return Err(DriverError::InvalidParameter); }
                                ov[ovi.unwrap()].blend = Some(val as u8);
                            }
                            PROP_ROTATION if ovi.is_some() && crate::gpu_kms::overlay_props() & crate::gpu_kms::OVERLAY_ROTATION != 0 => {
                                if !crate::gpu_kms::rotation_ok(val) { return Err(DriverError::InvalidParameter); }
                                ov[ovi.unwrap()].rotation = Some(val as u8);
                            }
                            PROP_COLOR_ENCODING | PROP_COLOR_RANGE if ovi.is_some() && crate::gpu_kms::overlay_props() & crate::gpu_kms::OVERLAY_COLOR != 0 => {
                                let o = &mut ov[ovi.unwrap()];
                                let (last, slot) = if pid == PROP_COLOR_ENCODING { (2, &mut o.color_enc) } else { (1, &mut o.color_range) };
                                if val > last { return Err(DriverError::InvalidParameter); }
                                *slot = Some(val as u8);
                            }
                            // Already waited for (and validated) by the syscall layer.
                            PROP_IN_FENCE_FD if crate::gpu_kms::active() && !is_cursor_plane(obj) => {}
                            _ => return Err(DriverError::InvalidParameter),
                        }
                    }
                }
            }
        }
        let touch_any_x = touch_x[1] || touch_x[2];

        // ── Modeset gating ──
        // Without ALLOW_MODESET a request that *changes* ACTIVE, MODE_ID or the
        // connector's CRTC_ID must be rejected. That rejection is precisely how
        // smithay discovers it needs a modeset, so getting it wrong either
        // wedges startup or makes every frame a modeset.
        let allow_modeset = flags & DRM_MODE_ATOMIC_ALLOW_MODESET != 0;
        let test_only = flags & DRM_MODE_ATOMIC_TEST_ONLY != 0;
        let cur_active = CRTC_ACTIVE[0].load(Ordering::Relaxed) as u64;
        let cur_mode = CRTC_MODE_BLOB[0].load(Ordering::Relaxed) as u64;
        let cur_conn = CONN_CRTC.load(Ordering::Relaxed) as u64;
        let changes_modeset = want_active.map_or(false, |v| v != cur_active)
            || want_mode.map_or(false, |v| v != cur_mode)
            || want_conn_crtc.map_or(false, |v| v != cur_conn);

        // ── Extra pipe validation ──
        // For each extra CRTC: the extra connector bound to it afterwards (at
        // most one), its timing and the framebuffer token, all resolved before
        // anything is applied.
        let mut xs: [XState; 3] = Default::default();
        let mut changes_x_any = false;
        if b_on {
            for xi in 1..=nx {
                let cid = crtc_id_of_index(xi) as u64;
                let st = &mut xs[xi];
                for i in 0..crate::gpu_kms::ext_count() {
                    let v = ext_conn[i].unwrap_or(EXT_CONN_CRTC[i].load(Ordering::Relaxed) as u64);
                    if v == cid {
                        if st.conn.is_some() { return Err(DriverError::InvalidParameter); }
                        st.conn = Some(i);
                    }
                }
                st.act = want_active_x[xi].unwrap_or(CRTC_ACTIVE[xi].load(Ordering::Relaxed) as u64);
                st.mode = want_mode_x[xi].unwrap_or(CRTC_MODE_BLOB[xi].load(Ordering::Relaxed) as u64);
                st.old_conn = (0..crate::gpu_kms::ext_count()).find(|&i| EXT_CONN_CRTC[i].load(Ordering::Relaxed) as u64 == cid);
                st.changes = want_active_x[xi].map_or(false, |v| v != CRTC_ACTIVE[xi].load(Ordering::Relaxed) as u64)
                    || want_mode_x[xi].map_or(false, |v| v != CRTC_MODE_BLOB[xi].load(Ordering::Relaxed) as u64)
                    || st.conn != st.old_conn
                    || st.conn.map_or(false, |c| ext_retrain[c]);
                if st.act != 0 {
                    // An active CRTC needs a connector and a valid mode.
                    if st.conn.is_none() || st.mode == 0 { return Err(DriverError::InvalidParameter); }
                    st.timing = blob_timing(st.mode as u32);
                    if st.timing.is_none() { return Err(DriverError::InvalidParameter); }
                } else if primary_x[xi].fb_id.map_or(false, |f| f != 0) || primary_x[xi].crtc_id.map_or(false, |c| c != 0) {
                    // Showing a plane on an inactive CRTC.
                    return Err(DriverError::InvalidParameter);
                }
                if let Some(fb) = primary_x[xi].fb_id.filter(|&f| f != 0) {
                    st.token = ext_fb_token(fb);
                    let dumb_ok = crate::gpu_kms::pipe_x(xi).map_or(false, |p| p.dumb_ok);
                    let known = st.token != 0 || (dumb_ok && get_drm_device().lock().get_framebuffer(DrmObjectId(fb)).is_some());
                    if !known { return Err(DriverError::InvalidParameter); }
                    // Linux drm_atomic_plane_check: the plane's source rectangle (the whole mode
                    // here, no scaler on the extra pipes) must lie inside the framebuffer. The
                    // sequencer programs the plane size and stride from the mode, so a smaller
                    // buffer (a console sized for another mode) would be read past its end.
                    if st.act != 0 {
                        if let Some(t) = st.timing.as_ref() {
                            let fit = get_drm_device().lock().get_framebuffer(DrmObjectId(fb)).map(|f| (f.width, f.height, f.pitch));
                            if let Some((fw, fh, fp)) = fit {
                                let (hd, vd) = (t.h[0] as u64, t.v[0] as u64);
                                let (sx, sy) = (primary_x[xi].src_x.map_or(0, |v| v.trunc()) as u64, primary_x[xi].src_y.map_or(0, |v| v.trunc()) as u64);
                                if (fw as u64) < sx + hd || (fh as u64) < sy + vd || (fp as u64) < (sx + hd) * 4 { return Err(DriverError::InvalidParameter); }
                            }
                        }
                    }
                    st.fb = true;
                }
                changes_x_any |= st.changes;
            }
            // Two connectors of one DDI (DP-n + HDMI-A-n) cannot both be lit.
            for xi in 1..=nx {
                for xj in xi + 1..=nx {
                    if let (Some(a), Some(b)) = (xs[xi].conn, xs[xj].conn) {
                        if matches!((crate::gpu_kms::ddi_of(a), crate::gpu_kms::ddi_of(b)), (Some(da), Some(db)) if da == db) {
                            return Err(DriverError::InvalidParameter);
                        }
                    }
                }
            }
        }
        // The whole desired state of the extra pipes, for the driver's global check/apply.
        let mut pipe_cfg: crate::gpu_kms::KmsPipeCfg = [None, None];
        for xi in 1..=nx {
            if xs[xi].act != 0 {
                if let (Some(c), Some(t)) = (xs[xi].conn, xs[xi].timing) { pipe_cfg[xi - 1] = Some((c, t)); }
            }
        }
        // What the extra pipes show now, for undoing a modeset that fails half way.
        let mut old_cfg: crate::gpu_kms::KmsPipeCfg = [None, None];
        for xi in 1..=nx {
            if CRTC_ACTIVE[xi].load(Ordering::Relaxed) == 0 { continue; }
            if let (Some(c), Some(t)) = (xs[xi].old_conn, blob_timing(CRTC_MODE_BLOB[xi].load(Ordering::Relaxed))) { old_cfg[xi - 1] = Some((c, t)); }
        }
        if (changes_modeset || changes_x_any) && !allow_modeset {
            return Err(DriverError::InvalidParameter);
        }
        // Pipe A's own modeset hook (a backend with real modes on connector 1).
        let a_timing = if crate::gpu_kms::modeset_a().is_some() {
            want_mode.filter(|&m| m != 0 && m != cur_mode).and_then(|m| blob_timing(m as u32))
        } else { None };
        if let (Some(m), Some(t)) = (crate::gpu_kms::modeset_a(), a_timing.as_ref()) { (m.check)(t)?; }
        if changes_x_any {
            if let Some(ps) = crate::gpu_kms::pipes() { (ps.check)(&pipe_cfg).map_err(|e| { commit_fail_trace("check", &e, &pipe_cfg); e })?; }
        }
        let touch_a = !touch_any_x || a_obj;

        // Overlay planes: resolve each touched plane's full request and check it.
        let mut ov_reqs: [Option<(usize, crate::gpu_kms::KmsOverlayReq, u32)>; OV_TOTAL] = [None; OV_TOTAL];
        for oi in 0..OV_TOTAL {
            if !ov[oi].touched { continue; }
            let o = crate::gpu_kms::overlay().ok_or(DriverError::InvalidParameter)?;
            let ci = ov_crtc_index(oi);
            let cur = OV_STATE.lock()[oi];
            let r = &ov[oi].req;
            let crtc_id = r.crtc_id.unwrap_or(OV_CRTC[oi].load(Ordering::Relaxed));
            let mut q = cur;
            q.token = match r.fb_id { Some(0) => 0, Some(fb) => {
                let mut t = ext_fb_token(fb);
                // A plain dumb framebuffer is acceptable to a pipe that takes them (the stub): its id is the token.
                let dumb_ok = crate::gpu_kms::pipe_x(ci).map_or(false, |p| p.dumb_ok);
                if t == 0 && dumb_ok && get_drm_device().lock().get_framebuffer(DrmObjectId(fb)).is_some() { t = fb; }
                if t == 0 { return Err(DriverError::InvalidParameter); }
                t
            } None => cur.token };
            if crtc_id == 0 { q.token = 0; }
            if let Some(v) = r.src_x { q.src[0] = v; }
            if let Some(v) = r.src_y { q.src[1] = v; }
            if let Some(v) = r.src_w { q.src[2] = v; }
            if let Some(v) = r.src_h { q.src[3] = v; }
            if let Some(v) = r.crtc_x { q.crtc_x = v; }
            if let Some(v) = r.crtc_y { q.crtc_y = v; }
            if let Some(v) = r.crtc_w { q.crtc_w = v; }
            if let Some(v) = r.crtc_h { q.crtc_h = v; }
            if let Some(v) = ov[oi].alpha { q.alpha = v; }
            if let Some(v) = ov[oi].blend { q.blend = v; }
            if let Some(v) = ov[oi].rotation { q.rotation = v; }
            if let Some(v) = ov[oi].color_enc { q.color_enc = v; }
            if let Some(v) = ov[oi].color_range { q.color_range = v; }
            q.zpos = match ov[oi].zpos { Some(z) if crate::gpu_kms::zpos_mutable(ci) => z, _ => (o.zpos)(ci, oi % crate::gpu_kms::OVERLAY_MAX) };
            // A visible overlay needs an active CRTC and a nonempty rectangle.
            if q.token != 0 {
                let active = if ci == 0 { true } else { xs[ci].act != 0 };
                if !active || q.crtc_w == 0 || q.crtc_h == 0 || q.src[2].trunc() == 0 || q.src[3].trunc() == 0 { return Err(DriverError::InvalidParameter); }
            }
            (o.check)(ci, oi % crate::gpu_kms::OVERLAY_MAX, &q)?;
            ov_reqs[oi] = Some((oi, q, crtc_id));
        }

        // A MODE_ID blob must exist if one was named.
        if let Some(mode_blob) = want_mode {
            if mode_blob != 0 && !BLOBS.lock().contains_key(&(mode_blob as u32)) {
                return Err(DriverError::InvalidParameter);
            }
        }
        // A KMS backend's scanout has exactly one mode (gpu_kms): refuse any
        // other here, TEST_ONLY included, which is how smithay learns it.
        if crate::gpu_kms::active() {
            if let Some(mode_blob) = want_mode.filter(|&m| m != 0) {
                let dims = BLOBS.lock().get(&(mode_blob as u32)).and_then(|b| {
                    if b.len() < 16 { return None; }
                    Some((u16::from_le_bytes([b[4], b[5]]) as u32, u16::from_le_bytes([b[14], b[15]]) as u32))
                });
                if let Some((w, h)) = dims {
                    if mode_refused(w, h, "ATOMIC MODE_ID") {
                        return Err(DriverError::InvalidParameter);
                    }
                }
            }
            // The cursor plane is advertised only with a hardware cursor.
            if cursor != AtomicPlaneReq::default() && crate::gpu_kms::cursor().is_none() {
                return Err(DriverError::InvalidParameter);
            }
        }
        if let Some(c) = crate::gpu_kms::cursor() { cursor_check(c, &cursor)?; }
        for xi in 1..=nx {
            if let Some(c) = crate::gpu_kms::pipe_x(xi).and_then(|p| p.cursor) { cursor_check(c, &cursor_x[xi])?; }
        }

        // Every primary-plane flip of the commit, as its driver would judge it: asked for a real
        // commit too, before anything is applied (Linux drm_atomic_check_only), so neither pipe A
        // nor an extra pipe can refuse its framebuffer once another pipe's flip is queued.
        for xi in 1..=nx {
            if !touch_x[xi] || !xs[xi].fb { continue; }
            let (sx, sy) = (primary_x[xi].src_x.map_or(0, |v| v.trunc()), primary_x[xi].src_y.map_or(0, |v| v.trunc()));
            if let Some(f) = crate::gpu_kms::pipe_x(xi).and_then(|p| p.flip_check) { f(xs[xi].token, sx, sy)?; }
        }
        let a_check = |asyn: bool| -> Result<(), DriverError> {
            let Some(fb) = primary.fb_id.filter(|&f| f != 0 && touch_a) else { return Ok(()) };
            match ext_fb_token(fb) {
                0 if touch_any_x && get_drm_device().lock().get_framebuffer(DrmObjectId(fb)).is_none() => Err(DriverError::InvalidParameter),
                0 => Ok(()),
                t => crate::gpu_kms::flip().and_then(|f| f.flip_check).map_or(Ok(()), |f| f(t, primary.src_x.map_or(0, |v| v.trunc()), primary.src_y.map_or(0, |v| v.trunc()), asyn)),
            }
        };
        a_check(false)?;

        // TEST_ONLY: everything above is the validation. Never present.
        // smithay issues these constantly; a spurious failure here silently
        // disables the cursor plane rather than producing a visible error.
        if test_only {
            if DRM_STATS { ATOMIC_TESTS.fetch_add(1, Ordering::Relaxed); }
            return Ok(0);
        }

        // A backend with real-vblank flips (gpu_kms::flip): one commit in
        // flight per CRTC, as Linux — a nonblocking commit while the previous
        // one has not completed is EBUSY, a blocking one waits for it. Before
        // any state is applied, so an EBUSY commit changes nothing.
        let hw_flip = crate::gpu_kms::flip();
        // IN_FENCE_FD fences the syscall layer staged (NONBLOCK only). A NONBLOCK
        // primary-plane flip of pipe A or of one extra pipe (modeset or not) hands
        // them to the backend's worker and returns at once; anything else (a
        // blocking commit, an async flip, overlays, too many) waits them here,
        // interruptibly, before any state is applied.
        let mut fenced_ids = take_in_fence();
        let a_fb = primary.fb_id.map_or(false, |f| f != 0);
        let n_x_fb = (1..=nx).filter(|&xi| xs[xi].fb).count();
        // The one flipping plane the staged fences belong to when it is an extra pipe's.
        let fence_x: Option<usize> = if !a_fb && n_x_fb == 1 { (1..=nx).find(|&xi| xs[xi].fb) } else { None };
        if !fenced_ids.is_empty() {
            // A modeset in the commit is applied right here (the fence guards the buffer, not
            // the mode): only the flip waits for the fence, in the pipe's worker.
            let plain = flags & DRM_MODE_ATOMIC_NONBLOCK != 0 && flags & DRM_MODE_PAGE_FLIP_ASYNC == 0
                && ov.iter().all(|o| !o.touched) && fenced_ids.len() <= 8;
            let fast = plain && (
                (a_fb && touch_a && !touch_any_x && hw_flip.map_or(false, |f| f.queue_fenced.is_some()))
                || fence_x.map_or(false, |xi| crate::gpu_kms::pipe_x(xi).map_or(false, |p| p.queue_fenced.is_some())));
            if !fast {
                EXEC_IN_FENCE_WAITS.fetch_add(1, Ordering::Relaxed);
                match wait_fences(&fenced_ids, u64::MAX) {
                    Ok(()) => {}
                    Err(DriverError::Busy) => return Err(DriverError::Errno(62)),
                    Err(_) => return Err(DriverError::Errno(4)),
                }
                fenced_ids.clear();
            }
        }
        // DRM_MODE_PAGE_FLIP_ASYNC: needs a backend that can flip mid-frame,
        // and is never a modeset (Linux: EINVAL both ways).
        if flags & DRM_MODE_PAGE_FLIP_ASYNC != 0
            && (hw_flip.map_or(true, |f| f.queue_async.is_none()) || allow_modeset || changes_modeset)
        {
            return Err(DriverError::InvalidParameter);
        }
        for xi in 1..=nx {
            if !touch_x[xi] { continue; }
            let Some(px) = crate::gpu_kms::pipe_x(xi) else { continue };
            if (px.busy)() {
                if flags & DRM_MODE_ATOMIC_NONBLOCK != 0 || !(px.wait_idle)(EXT_BLOCKING_WAIT_NS) {
                    EXT_EBUSY.fetch_add(1, Ordering::Relaxed);
                    return Err(DriverError::Errno(EBUSY));
                }
            }
        }
        if let Some(f) = hw_flip.filter(|_| touch_a) {
            if (f.busy)() {
                if flags & DRM_MODE_ATOMIC_NONBLOCK != 0 || !(f.wait_idle)(EXT_BLOCKING_WAIT_NS) {
                    EXT_EBUSY.fetch_add(1, Ordering::Relaxed);
                    return Err(DriverError::Errno(EBUSY));
                }
            }
        }
        // An asynchronous flip is judged against the buffer on screen, which the flip just waited
        // for may have changed.
        if flags & DRM_MODE_PAGE_FLIP_ASYNC != 0 { a_check(true)?; }
        if kms_knob_a(nx, user_data, KMS_KNOB_A_CHECK) { return Err(DriverError::Errno(EBUSY)); }
        // Its event cookie: allocated before anything is presented, so a
        // flip that latches at once has somewhere to complete to.
        // OUT_FENCE_PTR rides the same cookie (a silent one when no event was
        // asked): its fence signals where the event is delivered.
        let out_a = if hw_flip.is_some() && touch_a { take_out_fence(0) } else { 0 };
        let want_ev = flags & DRM_MODE_PAGE_FLIP_EVENT != 0;
        let hw_ev = match hw_flip {
            Some(_) if touch_a && (want_ev || out_a != 0) => match ext_event_new(open_id, DRM_CRTC_ID, user_data) {
                Some(c) => { if out_a != 0 { ext_event_set_out(c, out_a, !want_ev); } c }
                None => { out_flip_signal(out_a); return Err(DriverError::Errno(EBUSY)); }
            },
            _ => 0,
        };
        let hw_ev_owned = ::core::cell::Cell::new(hw_ev != 0);
        // Any error return while the commit still owns the cookie cancels it
        // (retiring its out fence), instead of leaking it Pending.
        struct HwEvGuard<'a>(&'a ::core::cell::Cell<bool>, u32);
        impl Drop for HwEvGuard<'_> {
            fn drop(&mut self) { if self.0.get() && self.1 != 0 { ext_event_cancel(self.1); } }
        }
        let _hw_ev_guard = HwEvGuard(&hw_ev_owned, hw_ev);

        // ── Extra pipes: allocate every event (the flips are checked above) before ANY state is applied
        // (modesets included) or any flip queued, so a failure here leaves the commit unapplied: no
        // earlier pipe's flip is queued and no event is delivered (the guard cancels the cookies).
        let ev_pre: [::core::cell::Cell<u32>; 3] = [::core::cell::Cell::new(0), ::core::cell::Cell::new(0), ::core::cell::Cell::new(0)];
        struct ExEvGuard<'a>(&'a [::core::cell::Cell<u32>; 3]);
        impl Drop for ExEvGuard<'_> {
            fn drop(&mut self) { for c in self.0.iter() { if c.get() != 0 { ext_event_cancel(c.get()); } } }
        }
        let _ex_ev_guard = ExEvGuard(&ev_pre);
        for xi in 1..=nx {
            if !touch_x[xi] { continue; }
            let px = crate::gpu_kms::pipe_x(xi).ok_or(DriverError::InvalidParameter)?;
            let out_x = take_out_fence(xi);
            if xs[xi].fb {
                if kms_knob(px, xi, user_data, KMS_KNOB_C_QUEUE) { out_flip_signal(out_x); return Err(DriverError::Errno(EBUSY)); }
            }
            if flags & DRM_MODE_PAGE_FLIP_EVENT != 0 || out_x != 0 {
                if kms_knob(px, xi, user_data, KMS_KNOB_C_EVENT) { out_flip_signal(out_x); return Err(DriverError::Errno(EBUSY)); }
                match ext_event_new(open_id, crtc_id_of_index(xi), user_data) {
                    Some(c) => { if out_x != 0 { ext_event_set_out(c, out_x, flags & DRM_MODE_PAGE_FLIP_EVENT == 0); } ev_pre[xi].set(c); }
                    None => { out_flip_signal(out_x); return Err(DriverError::Errno(EBUSY)); }
                }
            }
        }

        // Modesets before any core state is stored: a refused modeset changes nothing.
        // ── Modesets: pipe A's hook, then the extra pipes (one KmsPipes::apply
        // with the whole desired state, else each pipe's own modeset/disable).
        // Synchronous, no DRM lock held; the driver disables before it enables.
        // A hardware failure here is still an error to the caller, with the pipes put back.
        if let (Some(m), Some(t)) = (crate::gpu_kms::modeset_a(), a_timing.as_ref()) { (m.modeset)(t)?; }
        if changes_x_any {
            if let Some(ps) = crate::gpu_kms::pipes() {
                let r = (ps.apply)(&pipe_cfg);
                if let Err(e) = if kms_knob_a(nx, user_data, KMS_KNOB_APPLY) { r.and(Err(DriverError::Io)) } else { r } {
                    commit_fail_trace("apply", &e, &pipe_cfg);
                    // The core still holds the previous state: bring the hardware back to it.
                    if let Err(e2) = (ps.apply)(&old_cfg) { commit_fail_trace("restore", &e2, &old_cfg); }
                    if a_timing.is_some() {
                        if let (Some(m), Some(t)) = (crate::gpu_kms::modeset_a(), blob_timing(cur_mode as u32)) { let _ = (m.modeset)(&t); }
                    }
                    Self::reshow(&old_cfg, a_timing.is_some(), open_id);
                    return Err(e);
                }
            }
            else {
                // Modesets first, then the pure disables: a failing modeset must not leave the other pipe off.
                for pass in 0..2 {
                    for xi in 1..=nx {
                        let st = &xs[xi];
                        if !st.changes { continue; }
                        let Some(px) = crate::gpu_kms::pipe_x(xi) else { continue };
                        match (st.act != 0, st.conn, st.timing) {
                            (true, Some(i), Some(t)) => if pass == 0 { (px.modeset)(i, &t)? },
                            _ => if pass == 1 && (st.old_conn.is_some() || want_active_x[xi].is_some()) { (px.disable)() },
                        }
                    }
                }
            }
            for i in 0..crate::gpu_kms::ext_count() {
                if ext_retrain[i] || ext_conn[i].map_or(false, |v| v != 0) { crate::gpu_kms::link_good(i); }
            }
        }
        if changes_x_any && open_id != 0 { EXT_OWNER.store(open_id, Ordering::Relaxed); }
        for xi in 1..=nx {
            if !touch_x[xi] { continue; }
            CRTC_ACTIVE[xi].store(xs[xi].act as u32, Ordering::Relaxed);
            CRTC_MODE_BLOB[xi].store(xs[xi].mode as u32, Ordering::Relaxed);
            if primary_x[xi].fb_id == Some(0) { SHOWN_FB.lock()[xi].0 = 0; }
            if let Some(c) = primary_x[xi].crtc_id { PLANE_X_CRTC[xi - 1][0].store(c, Ordering::Relaxed); }
            if let Some(c) = cursor_x[xi].crtc_id { PLANE_X_CRTC[xi - 1][1].store(c, Ordering::Relaxed); }
        }
        for i in 0..crate::gpu_kms::ext_count() {
            if let Some(v) = ext_conn[i] { EXT_CONN_CRTC[i].store(v as u32, Ordering::Relaxed); }
        }

        for i in 0..3 { if let Some(v) = want_vrr[i] { CRTC_VRR[i].store(v, Ordering::Relaxed); } }
        if let Some(v) = want_active { CRTC_ACTIVE[0].store(v as u32, Ordering::Relaxed); }
        if let Some(v) = want_mode { CRTC_MODE_BLOB[0].store(v as u32, Ordering::Relaxed); }

        // Carry a MODE_ID change into the CRTC's mode. GETCRTC and the
        // software (non-blob) present path size the scanout from crtc.mode;
        // left at the boot mode, a switch to e.g. 1024x768 would be stretched
        // back to the native size there. The blob is decoded first, under
        // BLOBS only: BLOBS and the DRM device mutex are never nested.
        if let Some(mode_blob) = want_mode {
            let dims = if mode_blob == 0 {
                None
            } else {
                BLOBS.lock().get(&(mode_blob as u32)).and_then(|b| {
                    // struct drm_mode_modeinfo: hdisplay u16 @4, vdisplay u16 @14,
                    // vrefresh u32 @24.
                    if b.len() < 28 { return None; }
                    let hd = u16::from_le_bytes([b[4], b[5]]);
                    let vd = u16::from_le_bytes([b[14], b[15]]);
                    let vr = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
                    (hd != 0 && vd != 0).then_some((hd, vd, if vr == 0 { 60 } else { vr }))
                })
            };
            if let Some((hd, vd, vr)) = dims {
                let d = get_drm_device();
                let mut g = d.lock();
                if let Some(crtc) = g.crtcs.first_mut() {
                    crtc.mode = Some(DrmModeInfo::new(hd, vd, vr));
                }
            }
        }
        if let Some(v) = want_conn_crtc { CONN_CRTC.store(v as u32, Ordering::Relaxed); }

        // ── Extra pipes' flips and events (lane lapdisp C1, multicrtc) ──
        // One event (and OUT_FENCE) per CRTC, each completing on its own vblank.
        //
        // From the first modeset or flip on the commit cannot be taken back, so it no longer fails
        // (Linux: nothing after drm_atomic_helper_swap_state can). What a driver refuses in spite of
        // the checks (a framebuffer removed by another thread meanwhile, a hardware error) keeps
        // that plane as it was, is logged, and its event is still delivered.
        let mut applied = a_timing.is_some() || changes_x_any;
        // Overlay planes of a driver that shows them in the same list as the primary: handed over before the
        // flips, so the frame with the new overlay is the one with the new primary.
        let ov_stage = crate::gpu_kms::overlay_stage();
        struct StagedOverlays(Option<&'static crate::gpu_kms::KmsOverlayStage>, ::core::cell::Cell<u32>);
        impl StagedOverlays {
            /// The flips are queued: anything of `ci` no flip took is shown now.
            fn show(&self, ci: usize) -> Result<(), DriverError> {
                match self.0 { Some(o) if self.1.get() & 1 << ci != 0 => { self.1.set(self.1.get() & !(1 << ci)); (o.show)(ci) } _ => Ok(()) }
            }
        }
        impl Drop for StagedOverlays {
            fn drop(&mut self) { if let Some(o) = self.0 { for ci in 0..3 { if self.1.get() & 1 << ci != 0 { (o.drop)(ci); } } } }
        }
        let staged = StagedOverlays(ov_stage, ::core::cell::Cell::new(0));
        if let Some(o) = ov_stage {
            for slot in ov_reqs.iter_mut() {
                let Some((oi, q, _)) = *slot else { continue };
                let ci = ov_crtc_index(oi);
                staged.1.set(staged.1.get() | 1 << ci);
                if let Err(e) = (o.stage)(ci, oi % crate::gpu_kms::OVERLAY_MAX, &q) {
                    if !applied { return Err(e); }
                    commit_late_fail("overlay", ci, &e);
                    *slot = None;
                }
            }
        }
        // The core's copy of the overlay state of CRTC `ci`, once its planes are on their way.
        let ov_commit = |ci: usize| for (oi, q, crtc_id) in ov_reqs.iter().flatten().filter(|o| ov_crtc_index(o.0) == ci) {
            OV_STATE.lock()[*oi] = *q;
            OV_CRTC[*oi].store(*crtc_id, Ordering::Relaxed);
        };
        for xi in 1..=nx {
            if !touch_x[xi] { continue; }
            let px = crate::gpu_kms::pipe_x(xi).ok_or(DriverError::InvalidParameter)?;
            let ev_x = ev_pre[xi].replace(0);
            if xs[xi].fb {
                let (sx, sy) = (primary_x[xi].src_x.map_or(0, |v| v.trunc()), primary_x[xi].src_y.map_or(0, |v| v.trunc()));
                let r = match px.queue_fenced {
                    Some(qf) if fence_x == Some(xi) && !fenced_ids.is_empty() => qf(xs[xi].token, sx, sy, ev_x, &fenced_ids),
                    _ => (px.queue)(xs[xi].token, sx, sy, ev_x),
                };
                match r {
                    Ok(()) => {
                        applied = true;
                        FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed);
                        SHOWN_FB.lock()[xi] = (primary_x[xi].fb_id.unwrap_or(0), sx, sy);
                    }
                    Err(e) if applied => { commit_late_fail("extra pipe flip", xi, &e); if ev_x != 0 { (px.event)(ev_x); } }
                    Err(e) => { if ev_x != 0 { ext_event_cancel(ev_x); } return Err(e); }
                }
            } else {
                // Owed at the next vblank, once the overlays below are taken.
                ev_pre[xi].set(ev_x);
            }
        }
        // Overlay planes (every CRTC): after the primaries, so a failed primary changes nothing. Pipe A's staged
        // ones wait for its flip below, when the commit has one.
        for ci in 0..=nx {
            if ov_stage.is_none() || staged.1.get() & 1 << ci == 0 || (ci == 0 && a_fb && touch_a) { continue; }
            match staged.show(ci) {
                Ok(()) => { applied = true; ov_commit(ci); }
                Err(e) if applied => commit_late_fail("overlay", ci, &e),
                Err(e) => return Err(e),
            }
        }
        for slot in ov_reqs.iter().filter(|_| ov_stage.is_none()) {
            let Some((oi, q, crtc_id)) = *slot else { continue };
            let o = crate::gpu_kms::overlay().ok_or(DriverError::InvalidParameter)?;
            let ci = ov_crtc_index(oi);
            let r = if kms_knob_a(nx, user_data, KMS_KNOB_OV_SET) { Err(DriverError::Io) }
                else { (o.set)(ci, oi % crate::gpu_kms::OVERLAY_MAX, &q) };
            if let Err(e) = r {
                if !applied { return Err(e); }
                commit_late_fail("overlay", ci, &e);
                continue;
            }
            applied = true;
            OV_STATE.lock()[oi] = q;
            OV_CRTC[oi].store(crtc_id, Ordering::Relaxed);
        }
        // The extra pipes' cursors, after the picture they lie on.
        for xi in 1..=nx {
            if !touch_x[xi] { continue; }
            let (Some(c), q) = (crate::gpu_kms::pipe_x(xi).and_then(|p| p.cursor), &cursor_x[xi]) else { continue };
            if xs[xi].act != 0 { Self::commit_cursor_plane_ext(c, q, xi, xs[xi].changes); }
            // Dark: remembered for the modeset that lights the pipe again.
            else if q.crtc_id == Some(0) || q.fb_id == Some(0) { LAST_CURSOR_FB[xi].store(0, Ordering::Relaxed); }
            else if let Some(fb) = q.fb_id { LAST_CURSOR_FB[xi].store(fb, Ordering::Relaxed); }
        }
        for xi in 1..=nx {
            let ev_x = ev_pre[xi].replace(0);
            if ev_x != 0 { if let Some(px) = crate::gpu_kms::pipe_x(xi) { (px.event)(ev_x); } }
        }
        if !touch_a { return Ok(0); }

        // ── Present ──
        //
        // FB_DAMAGE_CLIPS bounds the pixel work. Resolve the blob to rects here,
        // BEFORE the DRM device lock is taken: BLOBS and that mutex must never
        // be nested, in either order.
        let mut presented = false;
        let mut ext_presented = false;
        let mut refused = false;
        if let Some(fb_id) = primary.fb_id {
            if fb_id != 0 {
                let blob = primary.damage_blob.unwrap_or(0);
                // A modeset repaints unconditionally — a clip list describes the
                // surface as it was under the previous mode and means nothing
                // after it. Same for the first present of a framebuffer.
                let full_repaint = changes_modeset || want_mode.is_some();
                let unchanged = !full_repaint
                    && blob != 0
                    && fb_id == LAST_PRIMARY_FB.load(Ordering::Relaxed)
                    && blob == LAST_PRIMARY_DAMAGE.load(Ordering::Relaxed);
                let rects = if full_repaint { None } else { damage_rects(blob) };

                if unchanged {
                    // smithay re-sent the previous plane config byte for byte:
                    // its damage tracker found nothing to draw. Present nothing;
                    // the completion event below is still owed and still sent.
                    if DRM_STATS { DAMAGE_SKIP.fetch_add(1, Ordering::Relaxed); }
                } else {
                    let t0 = if DRM_STATS { crate::snd::monotonic_us() } else { 0 };
                    // A KMS backend's framebuffer is presented by the backend,
                    // with no DRM lock held ("Backend framebuffers"); with
                    // real-vblank flips only queued, and the event cookie
                    // goes with it.
                    let src = (primary.src_x.map_or(0, |v| v.trunc()), primary.src_y.map_or(0, |v| v.trunc()));
                    let ext = if hw_flip.is_some() {
                        let r = ext_present_async(fb_id, open_id, src, hw_ev, flags & DRM_MODE_PAGE_FLIP_ASYNC != 0, &fenced_ids);
                        if r.is_some() { hw_ev_owned.set(false); }
                        r
                    } else {
                        ext_present(fb_id, open_id, src, rects.as_deref())
                    };
                    if let Some(Err(_)) = ext {
                        // Refused: the cookie was not taken. It is cancelled, or completes at the
                        // next vblank when the rest of the commit is already on its way.
                        if applied { hw_ev_owned.set(hw_ev != 0); }
                        else if hw_ev != 0 { ext_event_cancel(hw_ev); hw_ev_owned.set(false); }
                    }
                    ext_presented = ext.is_some();
                    let r = if let Some(r) = ext { r.map(|_| 0usize) } else {
                        let d = get_drm_device();
                        let mut g = d.lock();
                        match rects.as_deref() {
                            Some(clips) => {
                                if DRM_STATS {
                                    DAMAGE_RECT.fetch_add(1, Ordering::Relaxed);
                                    DAMAGE_PX.fetch_add(damage_area(clips), Ordering::Relaxed);
                                }
                                match present_blob_fb(&mut g, DrmObjectId(fb_id), Some(clips)) {
                                    Some(r) => r.map(|_| 0usize),
                                    None => g.present_damaged(DrmObjectId(fb_id), clips).map(|_| 0usize),
                                }
                            }
                            None => {
                                if DRM_STATS { DAMAGE_FULL.fetch_add(1, Ordering::Relaxed); }
                                let (mut src_w, mut src_h) = (320u32, 200u32);
                                if let Some(fb) = g.get_framebuffer(DrmObjectId(fb_id)) {
                                    src_w = fb.width;
                                    src_h = fb.height;
                                }
                                let flip_args = [fb_id, 0u32, src_w, src_h];
                                self.handle_flip_page(&mut g, flip_args.as_ptr() as usize)
                            }
                        }
                    };
                    if DRM_STATS {
                        FLIP_US_TOTAL
                            .fetch_add(crate::snd::monotonic_us().wrapping_sub(t0), Ordering::Relaxed);
                    }
                    let shown = r.is_ok();
                    if let Err(e) = r {
                        if !applied { return Err(e); }
                        commit_late_fail("pipe A flip", 0, &e);
                    }
                    // Counts presents that moved pixels, not atomic commits. It
                    // used to be the same number by construction, which is what
                    // made "smithay flips the primary every frame" unfalsifiable.
                    if shown { FLIPS_SUBMITTED.fetch_add(1, Ordering::Relaxed); }
                    if DRM_STATS {
                        let now = crate::snd::monotonic_us();
                        mm::gap2::s("[FLIP] t_us="); mm::gap2::h(now as usize);
                        mm::gap2::kv(" pid=", sched::current_pid() as usize);
                        mm::gap2::kv(" inp_age_us=", now.wrapping_sub(evdev_server::last_push_us()) as usize);
                        mm::gap2::kv(" n=", FLIPS_SUBMITTED.load(Ordering::Relaxed) as usize);
                        mm::gap2::nl();
                    }
                    presented = shown;
                    refused = !shown;
                }

                if !refused {
                    LAST_PRIMARY_FB.store(fb_id, Ordering::Relaxed);
                    LAST_PRIMARY_DAMAGE.store(blob, Ordering::Relaxed);
                }
            }
        }

        // Taken by the flip above, or shown now (an unchanged or refused primary).
        if staged.1.get() & 1 != 0 {
            match staged.show(0) {
                Ok(()) => ov_commit(0),
                Err(e) if applied || presented => commit_late_fail("overlay", 0, &e),
                Err(e) => return Err(e),
            }
        }

        match crate::gpu_kms::cursor() {
            Some(c) => Self::commit_cursor_plane_ext(c, &cursor, 0, a_timing.is_some()),
            None => Self::commit_cursor_plane(&cursor),
        }
        if DRM_STATS { ATOMIC_COMMITS.fetch_add(1, Ordering::Relaxed); }

        // Real-vblank backend: a commit that queued no flip (cursor only,
        // nothing changed) completes its event at the next vblank.
        if let Some(f) = hw_flip {
            if hw_ev_owned.replace(false) { (f.event)(hw_ev); }
            return Ok(0);
        }

        // A commit that only reconfigured the cursor plane still owes the
        // client its completion event, otherwise smithay's frame loop stalls.
        let out_t = take_out_fence(0);
        if flags & DRM_MODE_PAGE_FLIP_EVENT != 0 || out_t != 0 {
            let silent = flags & DRM_MODE_PAGE_FLIP_EVENT == 0;
            // A backend present completed inside this ioctl: unfenced, the
            // tick delivers it (the synthetic vblank).
            let fence = if presented && !ext_presented {
                crate::vgpu::last_present_fence().load(Ordering::Acquire)
            } else {
                0
            };
            // Under a KMS backend (the NVIDIA card) every unfenced event —
            // a backend present or a commit that moved no pixels — is paced
            // by the synthetic 60 Hz vblank instead of the BSP tick.
            if fence == 0 && crate::gpu_kms::active() {
                queue_ext_flip_event_out(open_id, DRM_CRTC_ID, user_data, out_t, silent);
            } else {
                queue_flip_event_out(open_id, DRM_CRTC_ID, user_data, fence, out_t, silent);
            }
        }
        Ok(0)
    }

    /// The old configuration was brought back after a modeset that failed: a pipe that was lit again scans out
    /// its driver's black buffer, so the picture each pipe had (primary, overlays, cursor) is put back. The
    /// client learns from the error that its commit was not applied and draws nothing by itself.
    fn reshow(old_cfg: &crate::gpu_kms::KmsPipeCfg, pipe_a: bool, open_id: u32) {
        let shown = *SHOWN_FB.lock();
        for (ci, &(fb, x, y)) in shown.iter().enumerate() {
            let lit = if ci == 0 { pipe_a } else { old_cfg.get(ci - 1).map_or(false, |c| c.is_some()) };
            if !lit || fb == 0 { continue; }
            let r = if ci == 0 {
                match crate::gpu_kms::flip() {
                    Some(_) => ext_present_async(fb, open_id, (x, y), 0, false, &[]).unwrap_or(Ok(())),
                    None => ext_present(fb, open_id, (x, y), None).unwrap_or(Ok(())),
                }
            } else if let Some(px) = crate::gpu_kms::pipe_x(ci) {
                let _ = (px.wait_idle)(EXT_BLOCKING_WAIT_NS);
                (px.queue)(ext_fb_token(fb), x, y, 0)
            } else { Ok(()) };
            if let Err(e) = r { commit_late_fail("picture after a failed modeset", ci, &e); }
            let cur = if ci == 0 { crate::gpu_kms::cursor() } else { crate::gpu_kms::pipe_x(ci).and_then(|p| p.cursor) };
            if let Some(c) = cur { Self::commit_cursor_plane_ext(c, &AtomicPlaneReq::default(), ci, true); }
            let Some(o) = crate::gpu_kms::overlay() else { continue };
            let ovs = *OV_STATE.lock();
            for (oi, q) in ovs.iter().enumerate().filter(|(oi, q)| ov_crtc_index(*oi) == ci && q.token != 0) {
                if let Err(e) = (o.set)(ci, oi % crate::gpu_kms::OVERLAY_MAX, q) { commit_late_fail("overlay after a failed modeset", ci, &e); }
            }
        }
    }

    /// Apply the cursor plane's share of an atomic commit to the virtio-gpu
    /// cursor queue.
    ///
    /// The whole point of the plane is that repositioning is free, so pixels
    /// move only when the commit actually names a different framebuffer.
    /// A commit that carries CRTC_X/CRTC_Y and nothing else — smithay's
    /// "repositioning cursor plane", by far the common case — issues a single
    /// MOVE_CURSOR and touches no pixel data at all.
    fn commit_cursor_plane(req: &AtomicPlaneReq) {
        // Unbinding the plane (either the crtc or the fb going to 0) hides it.
        let unbound = req.crtc_id == Some(0) || req.fb_id == Some(0);
        if unbound {
            LAST_CURSOR_FB[0].store(0, Ordering::Relaxed);
            crate::vgpu::cursor_hide();
            return;
        }

        // Position: CRTC_X/CRTC_Y already carry the hotspot baked in (smithay
        // does not send a hotspot property), so the host hotspot stays (0, 0).
        // Negative coordinates are clamped — the host takes unsigned values.
        let x = req.crtc_x.unwrap_or(0).max(0) as u32;
        let y = req.crtc_y.unwrap_or(0).max(0) as u32;

        match req.fb_id {
            // A framebuffer we have not uploaded yet: copy its pixels into the
            // cursor resource and publish it.
            Some(fb_id) if fb_id != LAST_CURSOR_FB[0].load(Ordering::Relaxed) => {
                let (px, w, h, _hold) = {
                    let dev = get_drm_device();
                    let g = dev.lock();
                    match g.get_framebuffer(DrmObjectId(fb_id)) {
                        Some(fb) => match FbHold::take(fb) {
                            Some(hold) => (fb.cpu_pixels(), fb.width as usize, fb.height as usize, hold),
                            None => return,
                        },
                        None => return,
                    }
                };
                // Nothing to read (a buffer without guest pages, or no 32-bit
                // pixels): the previous cursor stays.
                let Some((phys, pitch)) = px else {
                    crate::pci::serial_debug("[DRM] cursor fb has no physical backing\n");
                    return;
                };
                // The host's cursor is CURSOR_W x CURSOR_H without padding.
                let (cw, ch) = (crate::vgpu::CURSOR_W as usize, crate::vgpu::CURSOR_H as usize);
                let mut img = vec![0u32; cw * ch];
                let base = mm::phys_to_virt(phys as usize) as *const u32;
                for y in 0..h.min(ch) {
                    // Inside the buffer: ADDFB2 checked offset + pitch * height.
                    unsafe { ptr::copy_nonoverlapping(base.add(y * pitch), img.as_mut_ptr().add(y * cw), w.min(cw)); }
                }
                let src = unsafe { slice::from_raw_parts(img.as_ptr() as *const u8, img.len() * 4) };
                if crate::vgpu::cursor_update(src, 0, 0, x, y) {
                    LAST_CURSOR_FB[0].store(fb_id, Ordering::Relaxed);
                    if DRM_STATS { CURSOR_UPDATES.fetch_add(1, Ordering::Relaxed); }
                }
            }
            // Same framebuffer, or none named: position only. No pixel traffic.
            _ => {
                if req.crtc_x.is_some() || req.crtc_y.is_some() {
                    if crate::vgpu::cursor_move(x, y) {
                        if DRM_STATS { CURSOR_MOVES.fetch_add(1, Ordering::Relaxed); }
                    }
                }
            }
        }
    }

    /// The cursor plane's share of an atomic commit on a KMS backend's
    /// hardware cursor (`gpu_kms::cursor`). Same rules as the virtio-gpu one:
    /// pixels move only when a different framebuffer is named; a position
    /// change is a register write. Coordinates keep their sign (the hardware
    /// clips a cursor hanging off the top/left edge).
    fn commit_cursor_plane_ext(c: &crate::gpu_kms::KmsCursor, req: &AtomicPlaneReq, ci: usize, relit: bool) {
        let (shown, pos) = (&LAST_CURSOR_FB[ci], &EXT_CURSOR_POS[ci]);
        // A modeset leaves the pipe without its cursor: load the image again, the old one if none is named.
        let again = if relit { shown.swap(0, Ordering::Relaxed) } else { 0 };
        let req = &AtomicPlaneReq { fb_id: req.fb_id.or((again != 0).then_some(again)), ..*req };
        if req.crtc_id == Some(0) || req.fb_id == Some(0) {
            shown.store(0, Ordering::Relaxed);
            (c.hide)();
            return;
        }
        let last = pos.load(Ordering::Relaxed);
        let x = req.crtc_x.unwrap_or((last >> 32) as i32);
        let y = req.crtc_y.unwrap_or(last as u32 as i32);
        pos.store((x as u32 as u64) << 32 | y as u32 as u64, Ordering::Relaxed);
        match req.fb_id {
            Some(fb_id) if fb_id != shown.load(Ordering::Relaxed) => {
                let (src, _hold) = {
                    let dev = get_drm_device();
                    let g = dev.lock();
                    match g.get_framebuffer(DrmObjectId(fb_id)) {
                        Some(fb) => match FbHold::take(fb) {
                            Some(hold) => (crate::gpu_kms::KmsCursorSrc {
                                token: fb.ext_fb, phys: fb.cpu_pixels().map_or(0, |p| p.0), pitch: fb.pitch,
                                width: fb.width, height: fb.height,
                            }, hold),
                            None => return,
                        },
                        None => return,
                    }
                };
                if src.token == 0 && src.phys == 0 {
                    crate::pci::serial_debug("[DRM] cursor fb has no physical backing\n");
                    return;
                }
                if (c.set)(&src, x, y) {
                    shown.store(fb_id, Ordering::Relaxed);
                    if DRM_STATS { CURSOR_UPDATES.fetch_add(1, Ordering::Relaxed); }
                }
            }
            _ => {
                if req.crtc_x.is_some() || req.crtc_y.is_some() {
                    (c.move_to)(x, y);
                    if DRM_STATS { CURSOR_MOVES.fetch_add(1, Ordering::Relaxed); }
                }
            }
        }
    }

    /// DRM_IOCTL_GET_MAGIC — single-seat stub: return a nonzero magic.
    fn std_handle_get_magic(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut a = uread::<drm_auth>(arg)?;
        a.magic = 1;
        uwrite(arg, &a)?;
        Ok(0)
    }

    /// DRM_IOCTL_GEM_CLOSE — free the handle's backing (Ok even if unknown).
    ///
    /// Open-scoped for blob BOs: a handle belonging to another open is left
    /// alone, and the call still reports success, because from this open's point
    /// of view the handle simply names nothing — which is the same answer it
    /// already gave for a handle that was never allocated. Dumb buffers follow
    /// the same rule (see `open_may_reach`).
    fn std_handle_gem_close(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let c = uread::<drm_gem_close>(arg)?;
        if let Some(b) = crate::gpu_uapi::backend() {
            if let Some(r) = (b.gem_close)(c.handle, open_id) {
                return r;
            }
        }
        Self::gem_handle_delete(c.handle, open_id);
        Ok(0)
    }

    /// Retire a blob gem handle unconditionally and drop the reference it held.
    /// The object — host resource, window reservation, guest pages — survives
    /// until the last reference goes, which may be an exported dmabuf fd's.
    ///
    /// The removal is a statement of its own so the `BLOB_BUFFERS` guard is
    /// DEAD before `blob_unref` takes `VIRTIO_GPU` and busy-spins on a device
    /// round-trip. Written as `if let Some(..) = LOCK.remove(..)` it was not:
    /// the temporary guard in an `if let` scrutinee lives to the end of the
    /// whole `if let`, so the old body ran the entire teardown with the handle
    /// map held. `free_blob_owned` was already written this way for exactly
    /// that reason; this is the same shape.
    fn free_blob(handle: u32) {
        let taken = BLOB_BUFFERS.lock().remove(&handle);
        if let Some(h) = taken {
            blob_unref(h.obj, h.ctx);
        }
    }

    /// GEM_CLOSE's entry point: free `handle` only if `open_id` may reach it.
    /// The ownership test and the removal happen under one acquisition of
    /// BLOB_BUFFERS, so two opens racing to close the same handle cannot both
    /// pass the test and both drop the object's reference.
    fn free_blob_owned(handle: u32, open_id: u32) {
        let taken = {
            let mut map = BLOB_BUFFERS.lock();
            let may = match map.get(&handle) {
                Some(h) => open_may_reach(open_id, h.owner),
                None => false,
            };
            if may { map.remove(&handle) } else { None }
        };
        if let Some(h) = taken {
            blob_unref(h.obj, h.ctx);
        }
    }

    /// The one handle-retirement path. Upstream, GEM_CLOSE and MODE_DESTROY_DUMB
    /// are literally the same operation (both land in drm_gem_handle_delete, and
    /// DESTROY_DUMB does NOT check that the handle names a dumb buffer). They are
    /// the same operation here too, so the two ioctls cannot drift apart again.
    ///
    /// Exactly one reference is dropped, from whichever registry minted the
    /// handle: `free_dumb` is idempotent on an already-retired dumb handle, and
    /// `free_blob_owned` tests ownership and removes under a single
    /// `BLOB_BUFFERS` acquisition, so two opens racing here cannot both unref.
    /// The two handle spaces are disjoint, so calling both is not a double drop.
    fn gem_handle_delete(handle: u32, open_id: u32) {
        Self::free_dumb(handle, open_id);
        Self::free_blob_owned(handle, open_id);
    }

    /// DRM_IOCTL_MODE_DESTROY_DUMB — retire the handle's gem handle.
    ///
    /// Not dumb-only, despite the name. Mesa's kms-dri winsys releases *every*
    /// handle it owns this way — the ones it minted with CREATE_DUMB and the
    /// ones it minted with drmPrimeFDToHandle alike — and `GEM_CLOSE` appears
    /// nowhere in that file (`kms_dri_sw_winsys.c:295`, return value discarded).
    /// Routing through `gem_handle_delete` matches upstream, where DESTROY_DUMB
    /// does not check that the handle names a dumb buffer either.
    ///
    /// An unknown handle is `Ok(0)`, not `-ENOENT`, for three reasons.
    /// `servers/drm/src/lib.rs:237` collapses every `DriverError` to
    /// `err_reply(-1)`, which the VFS reports as EPERM, so `-ENOENT` is not even
    /// expressible without first plumbing real errnos through the port protocol.
    /// Mesa discards the return value at the call site above, so the distinction
    /// would reach no caller. And an error here would contradict the idempotence
    /// invariant landed in `49399f9` (see `free_dumb`), under which issuing both
    /// DESTROY_DUMB and GEM_CLOSE on one handle is legitimate and drops one
    /// reference in total — the second call must succeed and do nothing.
    fn std_handle_destroy_dumb(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let d = uread::<drm_mode_destroy_dumb>(arg)?;
        Self::gem_handle_delete(d.handle, open_id);
        Ok(0)
    }

    /// DRM_IOCTL_MODE_ADDFB2, and through it ADDFB and CREATE_FB: Linux
    /// `drm_internal_framebuffer_create`. `framebuffer_check` first, then every
    /// plane must fit the buffer its handle names (`drm_gem_fb_size_check`),
    /// whatever made the buffer. The framebuffer records its format, modifier,
    /// pitches and offsets; a plane commit checks the first two against the
    /// plane's table.
    fn std_handle_addfb2(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        use crate::drm_fmt as f;
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut cmd2 = uread::<drm_mode_fb_cmd2>(arg)?;
        let r = f::Fb2 {
            width: cmd2.width, height: cmd2.height, pixel_format: cmd2.pixel_format, flags: cmd2.flags,
            handles: cmd2.handles, pitches: cmd2.pitches, offsets: cmd2.offsets, modifier: cmd2.modifier,
        };
        let info = f::framebuffer_check(&r, 16384, 16384).map_err(|_| DriverError::InvalidParameter)?;
        let planes = info.num_planes as usize;
        let mods = cmd2.flags & f::FB_MODIFIERS != 0;
        let modifier = if mods { cmd2.modifier[0] } else { f::MOD_LINEAR };
        // DRM_FORMAT_MOD_INVALID means "implicit modifier": linear here.
        let listed = any_plane_has_format(cmd2.pixel_format, if modifier == f::MOD_INVALID { f::MOD_LINEAR } else { modifier });
        if planes > 2 || planes > 1 && !listed { return Err(DriverError::InvalidParameter); }

        // A buffer whose size only its KMS backend knows is the backend's to
        // check (`fb_create`); it must then also claim the handle. Several
        // planes need a known size here.
        let mut sizes = [0u64; 4];
        let mut sized = true;
        for i in 0..planes {
            match any_bo_size(cmd2.handles[i], open_id) {
                Some(sz) => sizes[i] = sz,
                None if planes == 1 => sized = false,
                None => return Err(DriverError::NotFound),
            }
        }
        if sized { f::fb_size_check(info, &r, &sizes).map_err(|_| DriverError::InvalidParameter)?; }

        // A KMS backend's own GEM handle (gpu_kms): see "Backend framebuffers".
        let p1 = if planes > 1 { (cmd2.handles[1], cmd2.pitches[1], cmd2.offsets[1]) }
                 else { crate::i915::hw::fb2_plane1(mods, cmd2.handles[1], cmd2.pitches[1], cmd2.offsets[1]) };
        let req = crate::gpu_kms::KmsFbReq {
            handle: cmd2.handles[0], width: cmd2.width, height: cmd2.height, pitch: cmd2.pitches[0],
            offset: cmd2.offsets[0], fourcc: cmd2.pixel_format, modifier: if mods { Some(modifier) } else { None },
            handle1: p1.0, pitch1: p1.1, offset1: p1.2,
        };
        let mut fb = match ext_framebuffer(&req, open_id) {
            Some(fb) => fb?,
            None => {
                if !sized { return Err(DriverError::NotFound); }
                // The copying presents and the host's 2D resources take whole 32-bit pixels.
                if planes == 1 && (!listed || cmd2.pitches[0] % 4 != 0 || cmd2.offsets[0] % 4 != 0) {
                    return Err(DriverError::InvalidParameter);
                }
                if planes == 1 { Self::core_framebuffer(&cmd2, modifier, open_id)? } else {
                    // Metadata only (planes, pitches, offsets, modifier), for the plane commit to judge.
                    let mut fb = DrmFramebuffer::new(cmd2.width, cmd2.height, DrmFormat::Xrgb8888, cmd2.handles[0], cmd2.pitches[0]);
                    fb.bo_obj = fb_bo_ref(cmd2.handles[0], open_id).ok_or(DriverError::NotFound)?;
                    for i in 1..planes {
                        match fb_bo_ref(cmd2.handles[i], open_id) {
                            Some(o) => fb.bo_more[i - 1] = o,
                            None => { fb_unref_all(&fb); return Err(DriverError::NotFound); }
                        }
                    }
                    if let Some(b) = dumb_lookup(cmd2.handles[0], open_id) { fb.physical_addresses[0] = b.phys as u64; }
                    fb
                }
            }
        };
        if planes > 1 { fb.handles[..planes].copy_from_slice(&cmd2.handles[..planes]); }
        fb.pitches[..planes].copy_from_slice(&cmd2.pitches[..planes]);
        fb.offsets[..planes].copy_from_slice(&cmd2.offsets[..planes]);
        fb.fourcc = cmd2.pixel_format;
        fb.modifier = modifier;
        fb.owner = open_id;
        fb.uid = sched::ruid_of(sched::current_pid());
        let fb_id = fb.id().0;
        {
            let mut d = get_drm_device().lock();
            if !FB_USERS.lock().add(fb.uid, 1, FBS_PER_USER) {
                drop(d);
                fb_unref_all(&fb);
                if fb.ext_fb != 0 { ext_fb_destroy(&[fb.ext_fb]); }
                return Err(DriverError::Errno(12));
            }
            d.framebuffers.insert(fb.id(), fb);
        }
        cmd2.fb_id = fb_id;
        uwrite(arg, &cmd2)?;
        Ok(0)
    }

    /// The DRM layer's own single-plane framebuffer: on a v3d BO, a virtio-gpu
    /// blob or a dumb / virgl buffer. Arguments and size are already checked.
    /// The framebuffer holds its own reference on the BO ("Framebuffer
    /// lifetime"), taken before any host resource is made for a dumb buffer.
    fn core_framebuffer(cmd2: &drm_mode_fb_cmd2, modifier: u64, open_id: u32) -> Result<DrmFramebuffer, DriverError> {
        let (handle, width, height, pitch) = (cmd2.handles[0], cmd2.width, cmd2.height, cmd2.pitches[0]);
        let own = |mut fb: DrmFramebuffer| {
            fb.bo_obj = fb_bo_ref(handle, open_id).ok_or(DriverError::NotFound)?;
            Ok(fb)
        };
        if let Some(r) = v3d_framebuffer(handle, open_id, width, height, pitch, cmd2.offsets[0], modifier) {
            return own(r?);
        }
        // A blob BO keeps the host resource it already has; see "Blob framebuffers".
        if let Some(fb) = blob_framebuffer(handle, open_id, width, height, pitch,
                                           cmd2.offsets[0], cmd2.pixel_format, modifier) {
            return own(fb);
        }
        // A handle naming no BO this open may reach is refused, never given a
        // framebuffer over guest address 0. A scattered buffer is a virgl
        // RESOURCE_CREATE resource: ADDFB keeps its host resource
        // (fb_resource_id) and scanout never reads guest pages, so phys 0 ("no
        // contiguous backing") is all it needs here.
        let phys_addr = dumb_lookup(handle, open_id).filter(|b| !b.sg || b.res_id != 0).map(|b| b.phys).ok_or(DriverError::NotFound)?;
        let mut fb = own(DrmFramebuffer::new(width, height, DrmFormat::Xrgb8888, handle, pitch))?;
        fb.physical_addresses[0] = phys_addr as u64;

        // Bind a virtio-gpu resource so SETCRTC/PAGE_FLIP/DIRTYFB can transfer the
        // CPU-rendered pixels to the host. A BO that already owns a host resource
        // (a VIRTGPU_RESOURCE_CREATE 3D buffer, or a re-ADDFB) keeps it. Looked
        // up before VIRTIO_GPU is taken, so the BO maps never nest inside it.
        let existing_res = fb_resource_id(handle);
        let mut bound_res: Option<u32> = None;
        if let Some(gpu) = &mut crate::vgpu::lock_sync() {
            let res_id = match existing_res {
                Some(r) => r,
                None => {
                    let r = gpu.alloc_resource_id();
                    gpu.create_resource_2d(r, width, height);
                    // At most the buffer: pitch >= width * 4 and the size check.
                    gpu.attach_backing(r, phys_addr as u64, width * height * 4);
                    r
                }
            };
            fb.handles[0] = res_id;
            bound_res = Some(res_id);
        }
        if let Some(r) = bound_res { fb_set_resource_id(handle, r); }
        Ok(fb)
    }

    /// DRM_IOCTL_MODE_RMFB — remove a framebuffer (arg is a bare u32 fb_id).
    ///
    /// Upstream `drm_mode_rmfb`: only the open that created the framebuffer
    /// may remove it (anyone else gets -ENOENT), and removing one that is being
    /// scanned out disables that plane first. The framebuffer's BO reference is
    /// dropped after the device lock, because the last one talks to the host.
    fn std_handle_rmfb(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let fb_id = uread::<u32>(arg)?;
        let fb = {
            let dev = get_drm_device();
            let mut g = dev.lock();
            let id = DrmObjectId(fb_id);
            let may = match g.framebuffers.get(&id) {
                Some(fb) => open_may_reach(open_id, fb.owner),
                None => false,
            };
            if !may { return Err(DriverError::NotFound); }
            let fb = match g.framebuffers.remove(&id) {
                Some(fb) => fb,
                None => return Err(DriverError::NotFound),
            };
            fb_detach_scanout(&mut g, &fb, "RMFB");
            fb
        };
        FB_USERS.lock().sub(fb.uid, 1);
        fb_unref_all(&fb);
        ext_fb_destroy(&[fb.ext_fb]);
        Ok(0)
    }

    /// DRM_IOCTL_MODE_DIRTYFB — flush a CPU-rendered fb to the host display.
    fn std_handle_dirtyfb(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let cmd = uread::<drm_mode_fb_dirty_cmd>(arg)?;
        if DRM_STATS {
            DIRTYFB_CALLS.fetch_add(1, Ordering::Relaxed);
            DIRTYFB_CLIPS.fetch_add(cmd.num_clips as u64, Ordering::Relaxed);
        }
        // Front-buffer rendering into a backend framebuffer: copy it again.
        if let Some(r) = ext_present(cmd.fb_id, open_id, (0, 0), None) {
            return r.map(|_| 0);
        }
        let flush_args = {
            let dev = get_drm_device();
            let g = dev.lock();
            g.get_framebuffer(DrmObjectId(cmd.fb_id))
                .map(|fb| (fb.handles[0], fb.width, fb.height, fb.blob_res != 0 && fb.physical_addresses[0] == 0))
        };
        if let Some((res_id, w, h, host_blob)) = flush_args {
            if let Some(mut gpu) = crate::vgpu::lock_held().dev() {
                if host_blob {
                    // Nothing to transfer: the host already holds the pixels.
                    gpu.resource_flush(res_id, 0, 0, w, h);
                } else {
                    gpu.flush(res_id, 0, 0, w, h);
                }
            }
        }
        Ok(0)
    }

    /// Handle FBIOGET_VSCREENINFO (0x4600)
    fn handle_fbioget_vscreeninfo(&self, _device: &mut DrmDevice, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }

        let (width, height, _pitch) = if let Some((_, w, h, p)) = crate::framebuffer::get_hardware_fb_info() {
            (w as u32, h as u32, p as u32)
        } else {
            (1280, 800, 1280 * 4)
        };

        let data = unsafe { slice::from_raw_parts_mut(arg as *mut u32, 8) };
        data[0] = width;
        data[1] = height;
        data[2] = width; // xres_virtual
        data[3] = height; // yres_virtual
        data[4] = 0; // xoffset
        data[5] = 0; // yoffset
        data[6] = 32; // bits_per_pixel
        data[7] = 0; // grayscale

        Ok(0)
    }

    /// Handle DRM_IOCTL_MMAP - returns physical address of framebuffer
    ///
    /// L1.14: the token must name an object THIS open (`open_id`, one
    /// `drm_file`) holds a gem handle on -- its own, or one it imported over
    /// PRIME (the import mints a handle for the importer). Linux gets the same
    /// from `drm_vma_node_is_allowed`. Tokens are predictable (physical
    /// addresses / window offsets), so a global "is it live" check let any
    /// open of the node map any other client's buffer. open_id 0 is the
    /// kernel-internal legacy path (VFS opens are never 0) and stays unscoped.
    fn handle_ioctl_mmap(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        // `arg` is the offset the caller passed to mmap(): 0 (the firmware
        // framebuffer) or a fake offset from `drm_offset` that names a BO.
        // Translate it to the BO's real token (physical base, scattered-buffer
        // token or shared-memory window address) first; everything below,
        // including the per-open ownership check, works on the real token.
        // A raw physical address is refused: userspace is never told one.
        // `open_id == 0` (kernel-internal legacy callers) still passes real
        // tokens and stays unscoped.
        let raw = arg as u64;
        let requested_phys = if raw == 0 {
            0
        } else if let Some(real) = crate::drm_offset::resolve(raw) {
            real
        } else if open_id == 0 {
            raw
        } else {
            return Err(DriverError::InvalidParameter);
        };
        // A GPU backend's token (its GEM_NEW map_handle): the backend checks
        // that `open_id` holds a handle on the token's object; `None` (not
        // ours, or not this open's) falls through to the DRM layer's check,
        // which refuses it.
        if requested_phys != 0 {
            if let Some(b) = crate::gpu_uapi::backend() {
                if let Some((phys, uncached)) = (b.mmap)(requested_phys, open_id) {
                    // The backend's caching answer rides in bit 0 of the
                    // (page-aligned) result; servers/drm strips it into the
                    // reply's mapping hint.
                    return Ok(phys as usize | if uncached { MMAP_RET_UNCACHED } else { 0 });
                }
            }
        }


        if requested_phys == 0 {
            // Token 0 is the firmware framebuffer — the scanout itself, not a
            // BO anyone owns. Only the DRM master may map it (granted
            // implicitly to the first card0 open when no master exists, as
            // Linux's open-time grant); the render node is refused in
            // servers/drm before it gets here.
            if open_id != 0 { master_gate(open_id)?; }
            extern "C" {
                fn vfs_get_framebuffer_base() -> u64;
            }

            let fb_base = unsafe { vfs_get_framebuffer_base() };
            if fb_base == 0 {
                return Err(DriverError::NotFound);
            }
            Ok(fb_base as usize)
        } else {
            // The mmap token was passed as the offset to mmap(). Under this
            // driver's scheme (see `virtgpu_handle_map`) the token IS a
            // guest-physical address, so the answer is the token itself — but
            // only for a token this device actually handed out, otherwise a
            // caller could map arbitrary physical memory through this device.
            //
            // Three token spaces resolve here:
            //   1. dumb buffers      — buddy base;
            //   2. guest-backed blobs — buddy base;
            //   3. host-visible blobs — `window.phys + win_off`, which is NOT
            //      guest RAM at all but a range of the virtio-gpu shared-memory
            //      BAR. Accepted anywhere inside the blob's own reservation so a
            //      partial map of a large blob works; `map_phys` is non-zero only
            //      after RESOURCE_MAP_BLOB succeeded, so an unmapped blob's
            //      window space is never reachable.
            //
            // The two scans are separate statements so only one map is ever
            // locked at a time (`||` in one expression keeps both temporaries
            // alive to the end of the statement). A dumb record whose gem
            // handle has been retired is skipped: it survives only to keep an
            // exported fd's frames alive, and that fd maps through its own
            // tmpfs VMO, never through this device token.
            let known_dumb = DUMB_BUFFERS
                .lock()
                .values()
                .any(|b| b.handle_live
                    && open_may_reach(open_id, b.owner)
                    && if b.sg {
                    sg_token_of_obj(b.obj) == Some(requested_phys as usize)
                } else {
                    b.phys == requested_phys as usize
                });
            // Objects whose token this is, then: does this open hold a handle
            // on one of them? (Two statements: one map locked at a time.)
            let known_blob = || {
                let objs: alloc::vec::Vec<u32> = BLOB_OBJS.lock().iter().filter(|(_, b)| {
                    (b.phys != 0 && b.phys == requested_phys as usize)
                        || (b.map_phys != 0
                            && requested_phys >= b.map_phys
                            && requested_phys - b.map_phys < b.size)
                }).map(|(k, _)| *k).collect();
                if objs.is_empty() { return false; }
                BLOB_BUFFERS.lock().values().any(|h| {
                    objs.contains(&h.obj) && open_may_reach(open_id, h.owner)
                })
            };
            if !known_dumb && !known_blob() {
                return Err(DriverError::InvalidParameter);
            }
            Ok(requested_phys as usize)
        }
    }

    // ── Virtio-GPU IOCTL Handlers ───────────────────────────────────────────

    fn virtgpu_handle_resource_create(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // Copy the request out of user memory before taking the device lock.
        let req = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_resource_create) };

        // ── Guest backing store ──────────────────────────────────────────────
        // The old code created a host resource and stopped. That left a BO with
        // no guest pages and no entry in any registry, so:
        //   * PRIME_HANDLE_TO_FD could not resolve the handle at all, which is
        //     what smithay reported as `AsDmabufError(InvalidFD(InvalidFdError))`
        //     for every scanout format, ending in "Backend initialized without
        //     output"; and
        //   * TRANSFER_TO_HOST_3D had nothing to transfer *from*.
        //
        // Mesa supplies `size` (and `stride`); fall back to a tight 4-byte
        // packing when it asks us to choose, which is what the 2D scanout
        // formats virgl hands to KMS all are.
        let stride = if req.stride != 0 { req.stride } else { req.width.saturating_mul(4) };
        let size = if req.size != 0 {
            req.size as usize
        } else {
            (stride as usize).saturating_mul(req.height.max(1) as usize)
        };
        if size == 0 { return Err(DriverError::InvalidParameter); }

        // Upstream parity: `virtio_gpu_resource_create_ioctl` creates the
        // open's context first (lazily, host-default capset) and
        // `virtio_gpu_gem_object_open` then CTX_ATTACH_RESOURCEs the new BO to
        // it. We did neither, so virglrenderer's per-context resource table
        // never held the resource: the first TRANSFER_3D that named it failed
        // with `Illegal resource N`, the renderer put the whole context in the
        // error state, and every later draw/blit was silently dropped — the
        // virgl scanout showed noise (kmscube) or black (cosmic-greeter).
        let ctx = ctx_ensure(open_id);

        let pages = size.div_ceil(4096);
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let obj = NEXT_BO_OBJ.fetch_add(1, Ordering::Relaxed);
        // Fast path: one contiguous block. Under fragmentation (or for a large
        // texture the power-of-two rounding would double) fall back to a list of
        // 2 MiB chunks and single pages covering exactly `pages`.
        let mut frames: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();
        let first = if force_scatter() { None } else {
            match block_alloc(order, usize::MAX) { Ok(p) => Some(p), Err(true) if order == 0 => return Err(DriverError::Errno(12)), Err(_) => None }
        };
        let phys = match first {
            Some(p) => p,
            None => {
                let mut left = pages;
                while left > 0 && frames.len() < 4096 {
                    let want = if left >= 512 { 9 } else { 0 };
                    let got = block_alloc(want, usize::MAX).ok().map(|p| (p, want))
                        .or_else(|| if want > 0 { block_alloc(0, usize::MAX).ok().map(|p| (p, 0)) } else { None });
                    match got {
                        Some((p, o)) => { frames.push((p, o)); left -= 1usize << o; }
                        None => break,
                    }
                }
                if left > 0 {
                    for &(p, o) in &frames { pages_free(p, o); }
                    return Err(DriverError::Errno(12));
                }
                0
            }
        };
        let free_all = |frames: &[(usize, usize)]| {
            if frames.is_empty() { pages_free(phys, order); }
            else { for &(p, o) in frames { pages_free(p, o); } }
        };

        let res_handle = {
            let mut guard = crate::vgpu::lock_sync();
            let gpu = match guard.as_mut() {
                Some(g) => g,
                None => { free_all(&frames); return Err(DriverError::NotFound); }
            };
            // Allocate a real resource id rather than the fixed 1 the stub used,
            // and pass the caller's geometry through instead of an empty command
            // body (which, with the old opcode, was not even RESOURCE_CREATE_3D).
            let rid = gpu.alloc_resource_id();
            if !gpu.create_resource_3d_full(
                rid, req.target, req.format, req.bind,
                req.width, req.height, req.depth.max(1), req.array_size.max(1),
                req.last_level, req.nr_samples, req.flags,
            ) {
                free_all(&frames);
                return Err(DriverError::Io);
            }
            // Without ATTACH_BACKING the host resource has no guest memory bound
            // and every transfer is a no-op the host silently accepts.
            let ents: alloc::vec::Vec<(u64, u32)> = if frames.is_empty() {
                alloc::vec![(phys as u64, size as u32)]
            } else {
                let mut left = size;
                frames.iter().map(|&(p, o)| {
                    let l = left.min((1usize << o) * 4096);
                    left -= l;
                    (p as u64, l as u32)
                }).collect()
            };
            if !gpu.attach_backing_sg(rid, &ents) {
                free_all(&frames);
                return Err(DriverError::Io);
            }
            // Logged, not propagated — as in the blob path and upstream.
            if ctx != 0 && !gpu.ctx_attach_resource(ctx, rid) {
                crate::pci::serial_debug("[DRM] RESOURCE_CREATE: CTX_ATTACH_RESOURCE refused ctx=");
                crate::pci::serial_debug_hex(ctx);
                crate::pci::serial_debug(" res=");
                crate::pci::serial_debug_hex(rid);
                crate::pci::serial_debug("\n");
            }
            rid
        };
        // The host renders into it; presents must not 2D-transfer over it.
        crate::vgpu::mark_host_rendered(res_handle);

        // Register in the dumb registry so PRIME export / MAP / ADDFB2 and the
        // refcounted BO lifetime resolve this handle exactly like any other BO.
        // The gem handle and the host resource id are DIFFERENT namespaces; the
        // stub returned the resource id as both, which would have collided with
        // dumb handles the moment anything else allocated one.
        let handle = DrmDumbBuffer::next_handle();
        let sg = !frames.is_empty();
        if sg {
            let n = SCATTER_CREATES.fetch_add(1, Ordering::Relaxed);
            if n < 4 {
                crate::pci::serial_debug("[DRM] virgl RESOURCE_CREATE: scattered backing, frames=");
                crate::pci::serial_debug_hex(frames.len() as u32);
                crate::pci::serial_debug("\n");
            }
            DUMB_SG.lock().insert(obj, frames);
        }
        DUMB_BUFFERS.lock().insert(handle, DumbBuf {
            phys,
            order,
            sg,
            last_fence: 0,
            obj,
            refs: 1,
            handle_live: true,
            res_id: res_handle,
            owner: open_id,
            alias_of: 0,
        });

        // bo_handle @40, res_handle @44, size @48, stride @52.
        unsafe {
            (arg as *mut u8).add(40).cast::<u32>().write_volatile(handle);
            (arg as *mut u8).add(44).cast::<u32>().write_volatile(res_handle);
            (arg as *mut u8).add(48).cast::<u32>().write_volatile(size as u32);
            (arg as *mut u8).add(52).cast::<u32>().write_volatile(stride);
        }
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_EXECBUFFER — forward the real command stream.
    ///
    /// The previous implementation bound `_exec` and never touched it, then
    /// submitted `&[]`: every command stream userspace ever produced was thrown
    /// away while the ioctl reported success.
    ///
    /// WHAT OF THE REQUEST IS HONOURED, AND WHAT IS NOT.
    ///
    /// Honoured: `command`/`size` (the stream itself) and, since this change,
    /// `ring_idx` when the caller sets VIRTGPU_EXECBUF_RING_IDX — it travels in
    /// `hdr.ring_idx` with VIRTIO_GPU_FLAG_INFO_RING_IDX, the upstream encoding,
    /// so the host creates the completion fence on the ring Mesa asked for
    /// instead of always on ring 0.
    ///
    /// Also honoured, since the per-BO fence landed: `bo_handles` /
    /// `num_bo_handles`. Upstream resolves the array to GEM objects BEFORE
    /// touching the device (a handle that names nothing fails the whole ioctl
    /// with -ENOENT) and attaches the submission's fence to each object, which
    /// is what makes a later WAIT on one of those BOs report on THIS submission.
    /// Both halves are done here now — see "THE FENCE MODEL" on `BlobObj` for
    /// what that does and does not change while submission is synchronous.
    ///
    /// Also honoured, since the SIMULATE_SYNCOBJ fix: a **fence-only** request,
    /// i.e. `command == 0 && size == 0`. See the block comment on the check
    /// below for why that is a legitimate request and not a malformed one.
    ///
    /// `fence_fd` with FENCE_FD_OUT is honoured too, but NOT here — the out-fence
    /// fd is minted by `kernel/src/syscall.rs::sys_ioctl`, which is the only
    /// layer that has the caller's fd table (same split as PRIME_HANDLE_TO_FD).
    /// This function is deliberately unaware of it; all it has to guarantee is
    /// that a fence-only request is *not* refused.
    ///
    /// NOT honoured, and reported once per distinct shape rather than dropped in
    /// silence:
    ///   * `fence_fd` with FENCE_FD_IN — sync_file *import* needs the fd to be
    ///     resolved back to a fence object and waited on before submission. The
    ///     driver layer has no channel to read the caller's fd table, and unlike
    ///     the OUT direction there is no signalled-by-construction shortcut.
    ///   * `in_syncobjs` / `out_syncobjs` / `syncobj_stride` — same.
    ///   * any flag outside VIRTGPU_EXECBUF_FLAGS_KNOWN. Upstream answers EINVAL
    ///     for those; we deliberately do not, because refusing a flag from a
    ///     newer uAPI would turn a client that works today into one that fails
    ///     outright. It is logged instead.
    fn virtgpu_handle_execbuffer(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // Read the request out of user memory BEFORE any device lock is taken.
        let exec = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_execbuffer) };
        // A FENCE-ONLY submission: no command stream, just "give me a fence for
        // everything submitted so far". Mesa's venus backend issues exactly this
        // once per process from `sim_syncobj_create` (vn_renderer_virtgpu.c:145),
        // with `flags = RING_IDX | FENCE_FD_OUT` and every other field zero, and
        // treats a failure as "syncobj simulation unavailable" — which disables
        // every `vn_renderer_sync`, and with it the ring-teardown submit in
        // `vn_ring_destroy`. Refusing it is therefore not a safe conservative
        // choice; it silently leaks a host-side ring per Venus instance.
        //
        // It is answerable without submitting anything: "a fence for
        // everything so far" is this open's most recent fence
        // (`open_last_fence`), which the syscall layer arms the out-fence fd on
        // after this returns — signalled already if that work has retired,
        // later if it has not. Submission is asynchronous, so the latter is
        // the common case.
        //
        // Only BOTH-zero is a fence-only request. `size` without `command`, or
        // `command` without `size`, stays malformed and stays refused.
        let fence_only = exec.command == 0 && exec.size == 0;
        if !fence_only && (exec.command == 0 || exec.size == 0) {
            return Err(DriverError::InvalidParameter);
        }
        const MAX_CMD_BYTES: usize = 4 << 20;
        let size = exec.size as usize;
        if size > MAX_CMD_BYTES { return Err(DriverError::InvalidParameter); }
        // Upstream bounds `num_bo_handles` only by what `kvmalloc_array` will
        // serve. A tighter bound belongs here because the value is caller-
        // controlled and decides a kernel allocation: 1024 is orders of
        // magnitude above what Mesa's Venus backend submits (a handful of BOs
        // per command stream) and far below anything that could pressure the
        // allocator.
        const MAX_BO_HANDLES: u32 = 1024;

        let ctx = ctx_ensure(open_id);
        if ctx == 0 {
            crate::pci::serial_debug("[DRM] EXECBUFFER: no context and none could be created\n");
            return Err(DriverError::InvalidParameter);
        }
        let entry = ctx_lookup_entry(open_id);

        gdbg("[EXECDBG] ctx=");
        gdbg_hex(ctx);
        gdbg(" size=");
        gdbg_hex(exec.size);
        gdbg(" flags=");
        gdbg_hex(exec.flags);
        gdbg(" ring=");
        gdbg_hex(exec.ring_idx);
        gdbg(" nbo=");
        gdbg_hex(exec.num_bo_handles);
        gdbg(" cmd=");
        gdbg_hex_64(exec.command);
        gdbg("\n");

        // ── Ring selection (implemented) ────────────────────────────────────
        // Upstream reads `ring_idx` only when the caller opted in with the
        // flag, and rejects an index at or past the ring count the context was
        // created with. Without the flag the submission is unringed, which is
        // what every caller before this change effectively got.
        let ring_idx: Option<u8> = if exec.flags & VIRTGPU_EXECBUF_RING_IDX != 0 {
            let num_rings = entry.map(|c| c.num_rings).unwrap_or(0);
            if exec.ring_idx >= num_rings {
                crate::pci::serial_debug("[DRM] EXECBUFFER ring_idx=");
                crate::pci::serial_debug_hex(exec.ring_idx);
                crate::pci::serial_debug(" >= context num_rings=");
                crate::pci::serial_debug_hex(num_rings);
                crate::pci::serial_debug("\n");
                return Err(DriverError::Errno(22)); // EINVAL, as upstream
            }
            Some(exec.ring_idx as u8)
        } else {
            None
        };

        // ── bo_handles (implemented) ────────────────────────────────────────
        // Copied out of user memory here, with every other user read, and
        // BEFORE any lock is taken. `num_bo_handles == 0` with a non-null
        // pointer is not an error — upstream gates entirely on the count.
        let bo_handles: Vec<u32> = if exec.num_bo_handles != 0 {
            if exec.bo_handles == 0 || exec.num_bo_handles > MAX_BO_HANDLES {
                crate::pci::serial_debug("[DRM] EXECBUFFER: bad bo_handles array, n=");
                crate::pci::serial_debug_hex(exec.num_bo_handles);
                crate::pci::serial_debug("\n");
                return Err(DriverError::InvalidParameter);
            }
            let n = exec.num_bo_handles as usize;
            let mut v = vec![0u32; n];
            ucp_in(v.as_mut_ptr() as *mut u8, exec.bo_handles as u64, n * 4);
            v
        } else {
            Vec::new()
        };

        // Resolve the whole array before the device is touched, exactly as
        // `virtio_gpu_array_from_handles` does: a submission that names a BO
        // that does not exist is rejected outright rather than executed with
        // the bad handle quietly skipped. Nothing has been submitted at this
        // point, so returning here leaves no half-done work behind.
        for &h in bo_handles.iter() {
            if !bo_exists(h, open_id) {
                crate::pci::serial_debug("[DRM] EXECBUFFER: unknown bo_handle=");
                crate::pci::serial_debug_hex(h);
                crate::pci::serial_debug("\n");
                return Err(DriverError::NotFound);
            }
        }

        // ── RING_IDX on a virgl context (lane gpuq) ─────────────────────────
        // QEMU's virgl backend answers a fenced SUBMIT_3D carrying
        // INFO_RING_IDX by calling `virgl_renderer_context_create_fence`, and
        // vrend serves only ring 0: the call fails, QEMU logs it and returns
        // WITHOUT responding, so the chain stays parked and the fence never
        // retires (it used to sit until the 10 s fence watchdog). Upstream
        // Linux cannot tell either, but the answer is fixed by the capset, so
        // refuse it here, before anything reaches the host.
        if let (Some(r), Some(c)) = (ring_idx, entry) {
            let _ = r; // any ring, including 0: a ring-0 fence on a context destroyed mid-flight hung the host too
            if !fence_only && (c.capset == 1 || c.capset == 2) {
                crate::pci::serial_debug("[DRM] EXECBUFFER refused: RING_IDX on a virgl context\n");
                return Err(DriverError::Errno(22)); // EINVAL
            }
        }

        // ── in/out syncobjs (lane gpuq; upstream virtio_gpu_parse_deps /
        // virtio_gpu_parse_post_deps) ─────────────────────────────────────
        const VIRTGPU_EXECBUF_SYNCOBJ_RESET: u32 = 0x01;
        const SYNCOBJ_DESC: u32 = 16; // { u32 handle; u32 flags; u64 point; }
        const MAX_SYNCOBJS: u32 = 256;
        let read_descs = |p: u64, n: u32| -> Result<Vec<(u32, u32, u64)>, DriverError> {
            if n == 0 { return Ok(Vec::new()); }
            if exec.syncobj_stride != SYNCOBJ_DESC || p == 0 || n > MAX_SYNCOBJS {
                return Err(DriverError::Errno(22));
            }
            let mut v = Vec::with_capacity(n as usize);
            for i in 0..n as u64 {
                let b = (p + i * SYNCOBJ_DESC as u64) as *const u8;
                {
                    let ba = b as usize;
                    v.push((uread_user::<u32>(ba)?, uread_user::<u32>(ba + 4)?, uread_user::<u64>(ba + 8)?));
                }
            }
            Ok(v)
        };
        let in_syncs = read_descs(exec.in_syncobjs, exec.num_in_syncobjs)?;
        let out_syncs = read_descs(exec.out_syncobjs, exec.num_out_syncobjs)?;
        let mut in_wait: Vec<u64> = Vec::new();
        for &(h, fl, pt) in in_syncs.iter() {
            if fl & !VIRTGPU_EXECBUF_SYNCOBJ_RESET != 0 { return Err(DriverError::Errno(22)); }
            // ENOENT (no such syncobj) or EINVAL (no fence yet), as upstream.
            match syncobj_in_fences(h, open_id, pt) {
                Ok(v) => in_wait.extend(v),
                Err(DriverError::NotFound) => return Err(DriverError::Errno(2)),
                Err(_) => return Err(DriverError::Errno(22)),
            }
        }
        for &(h, fl, _) in out_syncs.iter() {
            if fl != 0 { return Err(DriverError::Errno(22)); }
            if !syncobj_exists(h, open_id) { return Err(DriverError::Errno(2)); }
        }
        // Upstream waits for foreign in-fences on the CPU before queueing
        // (`virtio_gpu_wait_in_fences`, interruptible). No lock is held here.
        if !in_wait.is_empty() {
            EXEC_IN_FENCE_WAITS.fetch_add(1, Ordering::Relaxed);
            wait_fences(&in_wait, u64::MAX).map_err(|_| DriverError::Errno(4))?; // EINTR
        }
        let post_deps = |fence: u64| {
            for &(h, _, pt) in out_syncs.iter() {
                let _ = syncobj_install(h, open_id, pt, fence);
            }
            for &(h, fl, _) in in_syncs.iter() {
                if fl & VIRTGPU_EXECBUF_SYNCOBJ_RESET != 0 { syncobj_reset_one(h, open_id); }
            }
        };

        // ── Divergence report (logged only) ─────────────────────────────────
        // Keyed by the shape of what was asked for, not by the call, so a
        // per-frame submission logs its first frame and nothing after. The key
        // packs: which unhandled fields were non-zero, and which flag bits were
        // set, so two different divergences never collapse into one report.
        let unknown_flags = exec.flags & !VIRTGPU_EXECBUF_FLAGS_KNOWN;
        // FENCE_FD_OUT is no longer in this list: `sys_ioctl` mints a signalled
        // eventfd and writes it into `fence_fd` on the way back out, so claiming
        // it is unhonoured would be a false report. FENCE_FD_IN is still ignored,
        // and so is a non-zero incoming `fence_fd` that nothing asked us to
        // consume — both mean the caller expected an in-fence wait we do not do.
        // FENCE_FD_IN is waited on in `sys_ioctl` (it owns the fd table) and
        // syncobjs just above, so neither is a divergence any more.
        let ignored_fence_fd = false;
        let ignored_syncobj = false;
        if ignored_fence_fd || ignored_syncobj || unknown_flags != 0 {
            let key = (exec.flags & 0xFFFF)
                | (ignored_fence_fd as u32) << 17
                | (ignored_syncobj as u32) << 18;
            if EXEC_DIVERGENCE.lock().first(key) {
                crate::pci::serial_debug("[DRM] EXECBUFFER: fields asked for but NOT honoured —");
                if ignored_fence_fd {
                    crate::pci::serial_debug(" fence_fd");
                }
                if ignored_syncobj {
                    crate::pci::serial_debug(" syncobjs(in=");
                    crate::pci::serial_debug_hex(exec.num_in_syncobjs);
                    crate::pci::serial_debug(" out=");
                    crate::pci::serial_debug_hex(exec.num_out_syncobjs);
                    crate::pci::serial_debug(")");
                }
                if unknown_flags != 0 {
                    crate::pci::serial_debug(" unknown_flags=");
                    crate::pci::serial_debug_hex(unknown_flags);
                }
                crate::pci::serial_debug(" flags=");
                crate::pci::serial_debug_hex(exec.flags);
                crate::pci::serial_debug(" (reported once per shape)\n");
            }
        }

        // A fence-only request submits nothing. Returning here — rather than
        // handing `submit_3d` an empty slice, which it refuses — is the point:
        // there is no stream to execute and no new fence to mint; the out-fence
        // rides the open's last fence. Deliberately NOT touching
        // `ctx_record_fence`: recording a fence id that was never sent to the
        // host would make a later WAIT report on a submission that does not
        // exist. `bo_handles` was still validated above, so a fence-only
        // request naming a bogus BO is still refused, exactly as a real one is.
        if fence_only {
            post_deps(open_last_fence(open_id));
            return Ok(0);
        }

        // Copy the stream into kernel memory while no spinlock is held: touching
        // a user page can demand-fault, and faulting under the device spinlock is
        // the 82d0cc3 all-vCPU freeze class.
        let mut cmds = vec![0u8; size];
        ucp_in(cmds.as_mut_ptr(), exec.command as u64, size);

        let fence = {
            let mut guard = crate::vgpu::lock_held();
            let mut gpu = guard.dev().ok_or(DriverError::NotFound)?;
            match gpu.submit_3d(ctx, &cmds, ring_idx) {
                Ok(f) => f,
                Err(e) => {
                    let busy = e == crate::vgpu::Submit3dErr::Busy;
                    drop(guard);
                    if busy { sched::yield_now("gpu-fence-ceiling"); }
                    return Err(if busy { DriverError::Errno(11) } else if e == crate::vgpu::Submit3dErr::BadRing { DriverError::Errno(22) } else if e == crate::vgpu::Submit3dErr::Canceled { DriverError::Errno(125) } else { DriverError::Io });
                }
            }
        };

        // Attach the fence to every BO the submission named, and record it as
        // this open's most recent — the two replacements for the single global
        // `LAST_EXEC_FENCE`. A BO that vanished since validation (concurrent
        // GEM_CLOSE) is skipped: it is gone, so nothing can wait on it.
        for &h in bo_handles.iter() {
            let _ = bo_attach_fence(h, open_id, fence);
        }
        ctx_record_fence(open_id, fence);
        post_deps(fence);
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_GET_CAPS — copy the host's capset blob back to
    /// `caps.addr`. The previous implementation issued a (wrongly numbered)
    /// GET_CAPSET and discarded the response entirely.
    fn virtgpu_handle_get_caps(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let caps = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_get_caps) };
        if caps.addr == 0 || caps.size == 0 {
            return Err(DriverError::InvalidParameter);
        }
        const MAX_CAPS_BYTES: usize = 1 << 20;
        let want = (caps.size as usize).min(MAX_CAPS_BYTES);

        // Decided before the device lock: NoteSet locks are leaves.
        let note = GET_CAPS_NOTED.lock().first((caps.cap_set_id & 0xffff) | (caps.cap_set_ver << 16));

        // Fetch into a kernel buffer under the device lock …
        let blob = {
            let mut guard = crate::vgpu::lock_sync();
            let gpu = guard.as_mut().ok_or(DriverError::NotFound)?;

            // Like Linux: resolve the capset id against the host's table first.
            // A capset the host does not expose is EINVAL, not a buffer of
            // zeros — which is the difference between "Venus is present" and
            // "the ioctl returned 0".
            let (max_ver, max_size) = match gpu.find_capset(caps.cap_set_id) {
                Some(v) => v,
                None => {
                    if note {
                        crate::pci::serial_debug("[DRM] GET_CAPS: host exposes no capset id ");
                        crate::pci::serial_debug_hex(caps.cap_set_id);
                        crate::pci::serial_debug(" (first request; repeats not logged)\n");
                    }
                    return Err(DriverError::InvalidParameter);
                }
            };
            if note {
                crate::pci::serial_debug("[DRM] GET_CAPS capset=");
                crate::pci::serial_debug_hex(caps.cap_set_id);
                crate::pci::serial_debug(" ver=");
                crate::pci::serial_debug_hex(caps.cap_set_ver);
                crate::pci::serial_debug(" host max_ver=");
                crate::pci::serial_debug_hex(max_ver);
                crate::pci::serial_debug(" max_size=");
                crate::pci::serial_debug_hex(max_size);
                crate::pci::serial_debug(" (first request; repeats not logged)\n");
            }
            if max_size == 0 {
                return Err(DriverError::InvalidParameter);
            }
            let n = want.min(max_size as usize);
            gpu.get_capset(caps.cap_set_id, caps.cap_set_ver, n)
                .map_err(|_| DriverError::Io)?
        };
        // … and copy it out only after the lock is released.
        let n = blob.len().min(want);
        ucp_out(caps.addr as u64, blob.as_ptr(), n);
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_GETPARAM. Mesa's venus backend probes these before it
    /// will do anything else and refuses to proceed if they read back wrong, so
    /// each answer is derived from what was actually negotiated rather than
    /// hardcoded.
    ///
    /// `open_id` is threaded in the same way EXECBUFFER / CONTEXT_INIT /
    /// RESOURCE_CREATE_BLOB already take it, and for the same reason: one param
    /// (`VIRTGPU_PARAM_LEANDROS_CTX_ID`) answers about the calling open rather
    /// than about the device.
    fn virtgpu_handle_getparam(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut req: drm_virtgpu_getparam = unsafe { ::core::mem::zeroed() };
        if !user_struct_in(&mut req, arg) { return Err(DriverError::InvalidParameter); }

        // Answered before any device lock is taken. It is pure per-open
        // bookkeeping (no device round-trip), and taking VIRTGPU_CTXS
        // underneath VIRTIO_GPU would invert the lock order documented on
        // VIRTGPU_CTXS. It also stays answerable when the GPU is absent.
        if req.param == VIRTGPU_PARAM_LEANDROS_CTX_ID {
            let ctx = ctx_lookup(open_id) as u64;
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            uwrite_user(req.value as usize, &((ctx as u32) as u32))?;
            return Ok(0);
        }
        // Same treatment, same reason as CTX_ID: per-open bookkeeping behind a
        // leaf lock, read into a local before the user pointer is touched.
        if req.param == VIRTGPU_PARAM_LEANDROS_LAST_FENCE {
            let f = ctx_lookup_entry(open_id).map(|c| c.last_fence).unwrap_or(0);
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            uwrite_user(req.value as usize, &((f as u32) as u32))?;
            return Ok(0);
        }
        // Same treatment, same reason: a leaf lock, no device round-trip, and
        // the count is read out of the guard into a local BEFORE the user
        // pointer is touched (never write user memory under a spinlock).
        if req.param == VIRTGPU_PARAM_LEANDROS_HOSTVIS_SPANS {
            hostvis_reap();
            let n = HOSTVIS_SPANS.lock().spans.len() as u32;
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            uwrite_user(req.value as usize, &((n) as u32))?;
            return Ok(0);
        }
        // Likewise: BLOB_OBJS is a leaf, the count is copied out of the guard
        // into a local, and the user pointer is written with no lock held.
        if req.param == VIRTGPU_PARAM_LEANDROS_DUMB_OBJS
            || req.param == VIRTGPU_PARAM_LEANDROS_FB_STATS
        {
            let n = if req.param == VIRTGPU_PARAM_LEANDROS_DUMB_OBJS {
                dumb_obj_count()
            } else {
                // Low 16: framebuffers removed while scanned out; high 16:
                // framebuffers swept on close. Both saturate at 0xFFFF.
                let d = FB_SCANOUT_DISABLES.load(Ordering::Relaxed).min(0xFFFF) as u32;
                let w = FB_SWEPT.load(Ordering::Relaxed).min(0xFFFF) as u32;
                (w << 16) | d
            };
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            uwrite_user(req.value as usize, &((n) as u32))?;
            return Ok(0);
        }
        // In/out through the user pointer: read the input, answer from a
        // leaf lock into a local, write with no lock held.
        if req.param == VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_OF
            || req.param == VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_REFS
        {
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            let input = uread_user::<u32>(req.value as usize)?;
            let n = if req.param == VIRTGPU_PARAM_LEANDROS_DUMB_OBJ_OF {
                dumb_obj_of_handle(input, open_id)
            } else {
                dumb_obj_refs(input)
            };
            uwrite_user(req.value as usize, &((n) as u32))?;
            return Ok(0);
        }
        if req.param == VIRTGPU_PARAM_LEANDROS_CTRLQ_STAT {
            use ::core::sync::atomic::Ordering::Relaxed;
            use crate::vgpu as vg;
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            let sel = uread_user::<u32>(req.value as usize)?;
            let n: u64 = match sel {
                0 => vg::stat(vg::VgStat::CtxChainsParked) + vg::stat(vg::VgStat::CtxOrphansNow),
                1 => vg::stat(vg::VgStat::CtxChainsReclaimed),
                2 => vg::stat(vg::VgStat::CtxFencesAbandoned),
                7 => vg::stat(vg::VgStat::CtxOrphansNow),
                8 => vg::stat(vg::VgStat::FencesWrittenOff),
                9 => vg::stat(vg::VgStat::CtxsLostTotal),
                3 | 4 => {
                    let mut g = crate::vgpu::lock_held();
                    g.dev().map(|d| d.inflight_census().0 as u64 * (sel == 3) as u64
                        + d.inflight_census().1 as u64 * (sel == 4) as u64).unwrap_or(0)
                }
                5 => vg::stat(vg::VgStat::CtrlqRoomWaits),
                6 => EXEC_IN_FENCE_WAITS.load(Relaxed),
                _ => return Err(DriverError::InvalidParameter),
            };
            { let o = n.min(u32::MAX as u64) as u32; ucp_out(req.value as u64, &o as *const u32 as *const u8, 4); }
            return Ok(0);
        }
        if req.param == VIRTGPU_PARAM_LEANDROS_FREE_CTXS {
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            let n = VIRTGPU_CTXS.lock().iter().filter(|c| c.open_id == 0).count() as u32;
            uwrite_user(req.value as usize, &n)?;
            return Ok(0);
        }
        if req.param == VIRTGPU_PARAM_LEANDROS_HOSTVIS_LAST_OFF {
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            let pages = (HOSTVIS_LAST_WIN_OFF.load(Ordering::Relaxed) >> 12) as u32;
            uwrite_user(req.value as usize, &pages)?;
            return Ok(0);
        }
        if req.param == VIRTGPU_PARAM_LEANDROS_SCATTER {
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            let sel: u32 = uread_user(req.value as usize)?;
            let n: u64 = match sel {
                0 => SCATTER_CREATES.load(Ordering::Relaxed),
                1 => DUMB_SG.lock().len() as u64,
                2 => force_scatter() as u64,
                3 | 4 => {
                    let old = force_scatter() as u64;
                    FORCE_SCATTER.store((sel == 3) as u8, Ordering::Relaxed);
                    old
                }
                _ => return Err(DriverError::InvalidParameter),
            };
            uwrite_user(req.value as usize, &(n.min(u32::MAX as u64) as u32))?;
            return Ok(0);
        }
        if req.param == VIRTGPU_PARAM_LEANDROS_BLOB_OBJS {
            let n = blob_obj_count();
            if req.value == 0 { return Err(DriverError::InvalidParameter); }
            uwrite_user(req.value as usize, &((n) as u32))?;
            return Ok(0);
        }

        let value: u64 = {
            let mut guard = crate::vgpu::lock_sync();
            let gpu = guard.as_mut().ok_or(DriverError::NotFound)?;
            use crate::vgpu as vg;
            match req.param {
                VIRTGPU_PARAM_3D_FEATURES => gpu.has_feature(vg::VIRTIO_GPU_F_VIRGL) as u64,
                // We implement GET_CAPSET_INFO as a distinct command with a real
                // index→id mapping, which is exactly what this "fix" denotes.
                VIRTGPU_PARAM_CAPSET_QUERY_FIX => 1,
                VIRTGPU_PARAM_RESOURCE_BLOB => {
                    gpu.has_feature(vg::VIRTIO_GPU_F_RESOURCE_BLOB) as u64
                }
                // Host-visible blob memory needs both the blob feature and an
                // actual shared-memory BAR window to map it into.
                VIRTGPU_PARAM_HOST_VISIBLE => {
                    (gpu.has_feature(vg::VIRTIO_GPU_F_RESOURCE_BLOB)
                        && gpu.shared_mem_region().is_some()) as u64
                }
                // No PRIME / cross-device sharing on this node.
                VIRTGPU_PARAM_CROSS_DEVICE => 0,
                VIRTGPU_PARAM_CONTEXT_INIT => {
                    gpu.has_feature(vg::VIRTIO_GPU_F_CONTEXT_INIT) as u64
                }
                VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS => {
                    let n = gpu.num_capsets().min(16);
                    let mut mask = 0u64;
                    for i in 0..n {
                        if let Ok((id, _ver, _sz)) = gpu.get_capset_info(i) {
                            if id < 64 { mask |= 1u64 << id; }
                        }
                    }
                    mask
                }
                // CTX_CREATE carries a debug_name and we populate it.
                VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME => 1,
                // LeandrOS-private: host-visible window geometry, in MiB.
                VIRTGPU_PARAM_LEANDROS_HOSTVIS_MIB => {
                    gpu.shared_mem_region().map(|r| r.len >> 20).unwrap_or(0)
                }
                _ => return Err(DriverError::InvalidParameter),
            }
        };

        // `value` is a USER POINTER (u64_to_user_ptr), not an out-field.
        // Upstream virtio_gpu_getparam_ioctl does
        //     copy_to_user(u64_to_user_ptr(param->value), &value, sizeof(int))
        // i.e. it writes a 32-bit int THROUGH the pointer. Mesa's Venus ICD
        // reads back that pointee, not the struct field, so writing the value
        // in place made every param read as 0 for Mesa.
        if req.value == 0 { return Err(DriverError::InvalidParameter); }
        uwrite_user(req.value as usize, &((value as u32) as u32))?;
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_CONTEXT_INIT — create the 3D context whose type is
    /// selected by VIRTGPU_CONTEXT_PARAM_CAPSET_ID (4 = Venus).
    fn virtgpu_handle_context_init(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let init = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_context_init) };
        let n = init.num_params as usize;
        if init.ctx_set_params == 0 || n == 0 || n > 8 {
            return Err(DriverError::InvalidParameter);
        }

        // Copy the whole param array before locking anything.
        let mut params = [drm_virtgpu_context_set_param { param: 0, value: 0 }; 8];
        for i in 0..n {
            params[i] = uread_user::<drm_virtgpu_context_set_param>(
                init.ctx_set_params as usize + i * ::core::mem::size_of::<drm_virtgpu_context_set_param>(),
            )?;
        }

        let mut capset_id: u32 = 0;
        // Upstream's cap. `num_rings` only ever gates `execbuffer.ring_idx`, so
        // recording it costs nothing and turns a ring index we would otherwise
        // forward blind into a bounds-checked one.
        const MAX_RINGS: u32 = 64;
        let mut num_rings: u32 = 0;
        for p in params[..n].iter() {
            match p.param {
                VIRTGPU_CONTEXT_PARAM_CAPSET_ID => capset_id = p.value as u32,
                VIRTGPU_CONTEXT_PARAM_NUM_RINGS => {
                    if p.value > MAX_RINGS as u64 { return Err(DriverError::InvalidParameter); }
                    num_rings = p.value as u32;
                }
                // Accepted and ignored: nothing here polls rings, and the debug
                // name is already supplied by `ctx_create`.
                VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK
                | VIRTGPU_CONTEXT_PARAM_DEBUG_NAME => {}
                _ => return Err(DriverError::InvalidParameter),
            }
        }
        if capset_id == 0 {
            return Err(DriverError::InvalidParameter);
        }

        // Second CONTEXT_INIT on the SAME open. Linux answers EEXIST here.
        //
        // TODO(errno): we answer Ok(0) instead, and that is a deliberate
        // deviation — servers/drm/src/lib.rs collapses every Err from this
        // function to err_reply(-1) (EPERM), so EEXIST is simply not
        // expressible without plumbing real errnos through
        // Result<usize, DriverError>. Reporting success for a re-init with the
        // capset the open already has is the harmless reading; a re-init asking
        // for a *different* capset is genuinely wrong, so that still fails.
        if let Some(existing) = ctx_lookup_entry(open_id) {
            return if existing.capset == capset_id {
                Ok(0)
            } else {
                Err(DriverError::InvalidParameter)
            };
        }

        let ctx = {
            let mut guard = crate::vgpu::lock_sync();
            let gpu = guard.as_mut().ok_or(DriverError::NotFound)?;
            gpu.ctx_create(capset_id, "leandros-venus")
                .map_err(|_| DriverError::Io)?
        };
        if let Err(winner) = ctx_bind(open_id, ctx, capset_id, num_rings) {
            // Nothing else may reach this context, so drop it either way.
            {
                let mut guard = crate::vgpu::lock_sync();
                if let Some(gpu) = guard.as_mut() { gpu.ctx_destroy(ctx); }
            }
            if winner != CTX_BIND_NO_SLOT {
                // A concurrent init on this same open got there first; the open
                // has a context, which is all the caller asked for.
                return Ok(0);
            }
            crate::pci::serial_debug("[DRM] CONTEXT_INIT: no free per-open context slot\n");
            return Err(DriverError::Io);
        }
        crate::pci::serial_debug("[DRM] virtgpu context created, capset=");
        crate::pci::serial_debug_hex(capset_id);
        crate::pci::serial_debug(" ctx_id=");
        crate::pci::serial_debug_hex(ctx);
        crate::pci::serial_debug("\n");
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB.
    fn virtgpu_handle_resource_create_blob(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let req =
            unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_resource_create_blob) };
        const MAX_BLOB_BYTES: u64 = 64 << 20;
        if req.size == 0 || req.size > MAX_BLOB_BYTES || req.blob_mem == 0 {
            return Err(DriverError::InvalidParameter);
        }

        use crate::vgpu as vg;
        // GUEST and HOST3D_GUEST blobs are backed by guest pages we allocate and
        // hand over as mem entries; a pure HOST3D blob lives host-side and the
        // guest owns no pages for it.
        let guest_backed = req.blob_mem == vg::VIRTIO_GPU_BLOB_MEM_GUEST
            || req.blob_mem == vg::VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST;

        let size = req.size as usize;
        let order = vg::order_for_bytes(size);
        let obj = NEXT_BO_OBJ.fetch_add(1, Ordering::Relaxed);
        let phys = if guest_backed {
            block_alloc(order, usize::MAX).map_err(|_| DriverError::Errno(12))?
        } else {
            // A blob in host memory takes no pages here and counts as one.
            bo_charge_obj(obj)?;
            0
        };
        let undo = || if phys != 0 { pages_free(phys, order); } else { bo_uncharge_obj(obj); };

        let ctx = ctx_lookup(open_id);
        let backing = if guest_backed { Some((phys as u64, size as u32)) } else { None };

        // Upstream parity (virtio_gpu_resource_create_blob_ioctl): `cmd` is a
        // context command stream submitted BEFORE the create, so the host
        // object the blob names by `blob_id` exists when CREATE_BLOB looks it
        // up. virgl's HOST3D blobs need it (a PIPE_RESOURCE_CREATE carrying the
        // blob_id); Venus creates its object through EXECBUFFER and sends none.
        // Skipping it made every virgl host-visible blob fail host-side (0x1200).
        if req.cmd_size != 0 {
            const MAX_BLOB_CMD: u32 = 64 * 1024;
            if ctx == 0 || req.cmd == 0 || req.cmd_size > MAX_BLOB_CMD || req.cmd_size % 4 != 0 {
                undo();
                return Err(DriverError::InvalidParameter);
            }
            let mut cmds = vec![0u8; req.cmd_size as usize];
            ucp_in(cmds.as_mut_ptr(), req.cmd, cmds.len());
            let sub = {
                let mut guard = crate::vgpu::lock_held();
                match guard.dev() { Some(mut gpu) => gpu.submit_3d(ctx, &cmds, None), None => Err(crate::vgpu::Submit3dErr::Other) }
            };
            if let Err(e) = sub {
                undo();
                if e == crate::vgpu::Submit3dErr::Busy {
                    sched::yield_now("gpu-fence-ceiling");
                    return Err(DriverError::Errno(11));
                }
                return Err(DriverError::Io);
            }
        }

        let res_handle = {
            let mut guard = crate::vgpu::lock_sync();
            let gpu = match guard.as_mut() {
                Some(g) => g,
                None => {
                    undo();
                    return Err(DriverError::NotFound);
                }
            };
            let rid = gpu.alloc_resource_id();
            match gpu.resource_create_blob(
                ctx, rid, req.blob_mem, req.blob_flags, req.blob_id, req.size, backing,
            ) {
                Ok(()) => {
                    // Upstream parity. `virtio_gpu_gem_object_open()` sends
                    // CTX_ATTACH_RESOURCE for every GEM object opened on a 3D
                    // `drm_file`, which is how the host learns that this
                    // resource belongs to this context; without it the host's
                    // per-context resource table stays empty and a renderer is
                    // entitled to reject any command stream referring to the
                    // resource. `free_blob` has always sent the matching
                    // CTX_DETACH_RESOURCE, so until now the pair was
                    // half-written: a detach for an attach that never happened.
                    //
                    // Failure is logged, not propagated — exactly as upstream,
                    // where the attach is issued for effect and
                    // `virtio_gpu_gem_object_open` returns 0 regardless. A host
                    // that refuses the attach still gave us a valid resource,
                    // and turning that into a failed ioctl would break blob
                    // creation on hosts where it works today.
                    if ctx != 0 && !gpu.ctx_attach_resource(ctx, rid) {
                        crate::pci::serial_debug("[DRM] CTX_ATTACH_RESOURCE refused ctx=");
                        crate::pci::serial_debug_hex(ctx);
                        crate::pci::serial_debug(" res=");
                        crate::pci::serial_debug_hex(rid);
                        crate::pci::serial_debug("\n");
                    }
                    rid
                }
                Err(()) => {
                    drop(guard);
                    undo();
                    return Err(DriverError::Io);
                }
            }
        };

        // The object, then the handle that names it. The handle IS the object's
        // one initial reference (`BO LIFETIME`); an exported dmabuf fd later
        // takes a second, which is what makes the buffer outlive GEM_CLOSE.
        BLOB_OBJS.lock().insert(
            obj,
            BlobObj {
                phys,
                order,
                res_handle,
                size: req.size,
                blob_mem: req.blob_mem,
                // Nothing has been submitted against a brand-new BO.
                last_fence: 0,
                // Host-visible mapping is established lazily, by VIRTGPU_MAP.
                win_off: 0,
                map_phys: 0,
                map_info: 0,
                refs: 1,
                // A virtgpu blob has no GPU virtual address: the host owns the
                // GPU-side mapping. Zero here is also what keeps it out of
                // every v3d path (see `BlobObj::v3d_va`).
                v3d_va: 0,
            },
        );
        let handle = NEXT_BLOB_HANDLE.fetch_add(1, Ordering::Relaxed);
        BLOB_BUFFERS.lock().insert(
            handle,
            BlobHandle {
                obj,
                // The creating open owns it, whether or not it has a context.
                owner: open_id,
                ctx,
            },
        );

        // Write back only bo_handle (offset 8) and res_handle (offset 12) rather
        // than the whole struct, so nothing the caller set is clobbered.
        unsafe {
            (arg as *mut u8).add(8).cast::<u32>().write_volatile(handle);
            (arg as *mut u8).add(12).cast::<u32>().write_volatile(res_handle);
        }
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_MAP — turn a BO handle into the mmap offset for it.
    ///
    /// MMAP TOKEN SCHEME. This driver's device-fd convention is that the offset
    /// passed to `mmap()` IS the guest-physical address of the memory to map;
    /// `handle_ioctl_mmap` validates it against the buffers it handed out and the
    /// kernel then maps that physical range (see kernel/src/syscall.rs, the
    /// DynamicDevice arm of `sys_mmap`). Both blob kinds produce a token under
    /// that one scheme, so userspace never has to know which kind it holds:
    ///   * guest-backed (BLOB_MEM_GUEST / HOST3D_GUEST, and dumb buffers) —
    ///     the token is the buddy allocation's physical base;
    ///   * host-side (BLOB_MEM_HOST3D) — the token is
    ///     `shmem_window.phys + win_off`, the guest-physical address the host
    ///     places the resource at inside the shared-memory BAR window. Nothing
    ///     backs it in guest RAM; the BAR does.
    ///
    /// The host-side path is the one Mesa's Venus ICD needs: it allocates its
    /// command ring as a HOST3D + USE_MAPPABLE blob and maps it here, and every
    /// `vkCreateInstance` fails with VK_ERROR_OUT_OF_HOST_MEMORY if this refuses.
    ///
    /// The mapping is established lazily and exactly once per blob: the window
    /// reservation and the RESOURCE_MAP_BLOB round-trip happen on the first MAP,
    /// and a repeat MAP of the same handle re-reports the same token rather than
    /// asking the host to map an already-mapped resource (which it refuses).
    ///
    /// CACHEABILITY: the token still carries no cache type, but the blob record
    /// does. `sys_mmap`'s DynamicDevice arm asks `blob_map_cache_type` about the
    /// token it just validated and maps the range non-cached when the host
    /// answered VIRTIO_GPU_MAP_CACHE_UNCACHED or _WC. Only those two change
    /// anything: _CACHED — which is what the host reports for the Venus command
    /// ring — and the two guest-RAM token spaces stay write-back exactly as
    /// they were.
    ///
    /// This is not a nicety. A blob the host maps write-combining is host memory
    /// we have no cache coherence with, so a write-back guest mapping may serve
    /// a stale cache line indefinitely. That is what stalled `vkrender`'s
    /// `s0_submit` under x86_64/KVM while both TCG runs passed: Mesa's
    /// fence-feedback slot lands in the first HOST_COHERENT memory type, which
    /// is not HOST_CACHED, so the host asks for map_info = 0x03 (WC) — and
    /// `vn_GetFenceStatus` polls it with a plain load that never touches the
    /// ring. TCG hides it on both arches because TCG models no guest cache.
    ///
    /// LOCKING: user memory is read before any lock is taken and written after
    /// every lock is dropped, and no two of BLOB_BUFFERS / HOSTVIS_SPANS /
    /// VIRTIO_GPU are ever held at the same time — the 82d0cc3 discipline.
    fn virtgpu_handle_map(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // `struct drm_virtgpu_map { u64 offset; u32 handle; u32 pad; }`.
        let handle = unsafe { (arg as *const u8).add(8).cast::<u32>().read_volatile() };

        // Copy the blob record out; hold nothing. Scoped to the calling open:
        // another client's blob reads as a handle that does not exist, so this
        // cannot be used to obtain an mmap token for it.
        let blob = blob_lookup(handle, open_id);

        let (token, size): (u64, u64) = match blob {
            // ── Host-side blob memory ────────────────────────────────────────
            Some(b) if b.blob_mem == crate::vgpu::VIRTIO_GPU_BLOB_MEM_HOST3D => {
                if b.map_phys != 0 {
                    (b.map_phys, b.size) // already mapped — idempotent
                } else {
                    // One first MAP at a time: the host places a resource once, and
                    // another thread may have placed this one meanwhile. The held
                    // sleeping lock also makes a kill wait for the end, and the
                    // reference keeps the object until its placement is recorded.
                    let _one = FIRST_MAP.lock();
                    if !bo_acquire_obj(b.obj) { return Err(DriverError::InvalidParameter); }
                    let placed = BLOB_OBJS.lock().get(&b.obj).map_or(0, |o| o.map_phys);
                    let r = if placed != 0 { Ok(placed) } else { self.hostvis_map_blob(b) };
                    bo_release_exported(b.obj);
                    (r?, b.size)
                }
            }
            // ── Guest-backed blob ────────────────────────────────────────────
            Some(b) if b.phys != 0 => (b.phys as u64, b.size),
            Some(_) => {
                // A guest-backed blob with no pages cannot happen (creation
                // allocates or fails), so this is a HOST3D_GUEST/GUEST record
                // whose backing went missing. Refuse rather than hand out 0.
                crate::pci::serial_debug("[DRM] VIRTGPU_MAP: blob has no backing\n");
                return Err(DriverError::Unsupported);
            }
            None => {
                let b = dumb_lookup(handle, open_id).ok_or(DriverError::InvalidParameter)?;
                // Scattered backing: the first frame is the token (sys_mmap
                // maps the frame runs, see `sg_mmap_runs`).
                dumb_token(&b).ok_or(DriverError::Unsupported)?
            }
        };
        // Userspace gets an opaque offset naming the BO, never the token.
        let off = crate::drm_offset::offset_for(token, size).ok_or(DriverError::Unsupported)?;

        // `offset` is the first u64 of drm_virtgpu_map. Written with no lock held.
        unsafe { (arg as *mut u64).write_volatile(off) };
        Ok(0)
    }

    /// First MAP of a HOST3D blob: reserve window space, ask the host to place
    /// the resource there, and record the resulting token. Returns the token.
    ///
    /// Split out of `virtgpu_handle_map` so the lock discipline is visible in one
    /// place: HOSTVIS_SPANS is taken and released inside `hostvis_alloc`,
    /// VIRTIO_GPU is taken and released on its own, and BLOB_OBJS is taken last
    /// to record the result. Never two at once, never any across the device
    /// round-trip's busy-spin.
    fn hostvis_map_blob(&mut self, b: BlobView) -> Result<u64, DriverError> {
        // The window the device advertised at probe time. Deliberately NOT mapped
        // anywhere yet — it is gigabytes wide; only the sub-range this blob lands
        // in ever becomes a mapping, and only in the calling process.
        let window = {
            let mut guard = crate::vgpu::lock_held();
            match guard.dev().and_then(|g| g.shared_mem_region()) {
                Some(r) if r.phys != 0 && r.len != 0 => r,
                _ => {
                    crate::pci::serial_debug(
                        "[DRM] VIRTGPU_MAP: host-visible blob but no shared-memory window\n",
                    );
                    return Err(DriverError::Unsupported);
                }
            }
        };

        HOSTVIS_WIN_LEN.store(window.len, Ordering::Release);
        HOSTVIS_WIN_PHYS.store(window.phys, Ordering::Release);
        // Spans whose last mapping went since the last DRM call go back first.
        hostvis_reap();

        let off = match hostvis_alloc(b.size, window.len) {
            Some(o) => o,
            None => {
                crate::pci::serial_debug("[DRM] VIRTGPU_MAP: host-visible window full, size=");
                crate::pci::serial_debug_hex(b.size as u32);
                crate::pci::serial_debug("\n");
                return Err(DriverError::Io);
            }
        };

        let map_info = {
            let mut guard = crate::vgpu::lock_sync();
            match guard.as_mut() {
                Some(gpu) => gpu.resource_map_blob(b.res_handle, off),
                None => Err(()),
            }
        };
        let map_info = match map_info {
            Ok(mi) => mi,
            Err(()) => {
                // The host kept nothing, so neither do we.
                hostvis_free(off);
                crate::pci::serial_debug("[DRM] VIRTGPU_MAP: RESOURCE_MAP_BLOB refused res=");
                crate::pci::serial_debug_hex(b.res_handle);
                crate::pci::serial_debug("\n");
                return Err(DriverError::Io);
            }
        };

        let token = window.phys + off;

        // Record it on the OBJECT, not on the handle: the placement is a
        // property of the host resource, and a second handle on the same object
        // must see the same token rather than ask the host to map an
        // already-mapped resource (which it refuses).
        //
        // Keying the rollback on the object is also what keeps it correct now
        // that a BO can have more than one handle. If the check were still
        // "did the HANDLE vanish", a concurrent GEM_CLOSE of one handle while
        // another still held the object would undo a map the surviving handle
        // is entitled to — and, worse, `hostvis_free` a span the object's own
        // teardown would later free again. The rollback fires only when the
        // OBJECT is gone, in which case nothing else can be holding the span
        // and `blob_unref` could not have seen a reservation that did not exist
        // yet.
        let recorded = {
            let mut map = BLOB_OBJS.lock();
            match map.get_mut(&b.obj) {
                Some(e) => { e.win_off = off; e.map_phys = token; e.map_info = map_info; true }
                None => false,
            }
        };
        if !recorded {
            {
                let mut guard = crate::vgpu::lock_sync();
                if let Some(gpu) = guard.as_mut() { gpu.resource_unmap_blob(b.res_handle); }
            }
            hostvis_free(off);
            return Err(DriverError::InvalidParameter);
        }

        HOSTVIS_LAST_WIN_OFF.store(off as u64, Ordering::Relaxed);
        crate::pci::serial_debug("[DRM] host-visible blob mapped: res=");
        crate::pci::serial_debug_hex(b.res_handle);
        crate::pci::serial_debug(" win_off=");
        crate::pci::serial_debug_hex(off as u32);
        crate::pci::serial_debug(" phys_hi=");
        crate::pci::serial_debug_hex((token >> 32) as u32);
        crate::pci::serial_debug(" phys_lo=");
        crate::pci::serial_debug_hex(token as u32);
        crate::pci::serial_debug(" map_info=");
        crate::pci::serial_debug_hex(map_info);
        crate::pci::serial_debug("\n");
        if map_info & crate::vgpu::VIRTIO_GPU_MAP_CACHE_MASK
            > crate::vgpu::VIRTIO_GPU_MAP_CACHE_CACHED
        {
            // WC (3) or UNCACHED (2). Recorded above and honoured by sys_mmap
            // through `blob_map_cache_type`; still logged, because a non-cached
            // mapping is a throughput cliff worth seeing in a trace — no longer
            // because it is a divergence.
            crate::pci::serial_debug(
                "[DRM] non-cached blob mapping honoured (uncached)\n",
            );
        }
        Ok(token)
    }

    /// DRM_IOCTL_VIRTGPU_RESOURCE_INFO — describe the resource behind a BO
    /// handle. This is the last virtgpu ioctl Mesa's Venus ICD needs from us.
    ///
    /// Mirrors upstream `virtio_gpu_resource_info_ioctl`: look the GEM object up
    /// by `bo_handle`, then report
    ///   * `res_handle` — the host's resource id,
    ///   * `size`       — the GEM object's size, i.e. the PAGE-ALIGNED creation
    ///                    size (upstream reads `qobj->base.base.size`, and
    ///                    `virtio_gpu_object_create` rounds the request up to a
    ///                    page). Deliberately NOT the buddy allocation, which is
    ///                    rounded further to a power of two: Mesa takes this
    ///                    value as the mmap size for the blob, so over-reporting
    ///                    would hand it a window past the resource.
    ///   * `blob_mem`   — the blob memory type, which upstream leaves at the
    ///                    caller's zero for a non-blob resource.
    /// `bo_handle` is an input and is left exactly as the caller set it.
    ///
    /// Mesa's two callers (`virtgpu_bo_create_from_dma_buf`,
    /// `virtgpu_bo_create_from_device_memory` in vn_renderer_virtgpu.c) both
    /// require `blob_mem` to equal the type they allocate with and `size` to be
    /// at least the size they asked for, so all three outputs are load-bearing —
    /// returning 0 here would fail the import rather than degrade it.
    ///
    /// Open-scoped, like the other handle-consuming ioctls. The note that used
    /// to sit here said this was deliberately NOT scoped because MAP and
    /// GEM_CLOSE were not either, and that scoping only the query would be
    /// incoherent — a handle another open could still map and close, but not
    /// describe. That reasoning was right, and the fix was to scope all three
    /// together rather than to leave all three global: `BlobHandle::owner` now
    /// carries the ownership that upstream's per-`drm_file` GEM table carries.
    /// It costs Mesa nothing: it creates and queries on the same fd.
    ///
    /// Blob BOs, plus virgl 3D BOs from VIRTGPU_RESOURCE_CREATE (dumb registry,
    /// `res_id` host-rendered) — the latter also take a CTX_ATTACH_RESOURCE
    /// for the asking open, the only VIRTIO_GPU lock taken here and with no
    /// user memory touched under it. A plain 2D dumb buffer is still refused
    /// with NotFound — upstream's -ENOENT for a handle lookup miss.
    fn virtgpu_handle_resource_info(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // Read the input BEFORE taking any lock, and write the outputs back
        // AFTER dropping it: a demand fault taken under a spinlock is the
        // 82d0cc3 all-vCPU freeze class. No device round-trip is needed — this
        // is pure guest-side bookkeeping — so VIRTIO_GPU is never locked at all.
        let req = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_resource_info) };

        // A virgl 3D BO (VIRTGPU_RESOURCE_CREATE) lives in the dumb registry,
        // not the blob maps. Mesa's virgl winsys imports every dmabuf with
        // PRIME_FD_TO_HANDLE + RESOURCE_INFO, so refusing it here failed every
        // cross-process import: cosmic-comp answered cosmic-panel's
        // linux-dmabuf `create_immed` with "produced an invalid wl_buffer" and
        // the panel/dock never appeared under virgl. Answer it, and attach the
        // resource to the asking open's context the way upstream's
        // `virtio_gpu_gem_object_open` does for an imported object — the host
        // refuses commands naming a resource its context was never given.
        if blob_lookup(req.bo_handle, open_id).is_none() {
            if let Some(d) = dumb_lookup(req.bo_handle, open_id).filter(|d| {
                d.res_id != 0 && crate::vgpu::is_host_rendered(d.res_id)
            }) {
                let ctx = ctx_ensure(open_id);
                if ctx != 0 {
                    if let Some(mut gpu) = crate::vgpu::lock_held().dev() {
                        let _ = gpu.ctx_attach_resource(ctx, d.res_id);
                    }
                }
                let size = ((1usize << d.order) * 4096) as u32;
                unsafe {
                    (arg as *mut u8).add(4).cast::<u32>().write_volatile(d.res_id);
                    (arg as *mut u8).add(8).cast::<u32>().write_volatile(size);
                    (arg as *mut u8).add(12).cast::<u32>().write_volatile(0);
                }
                return Ok(0);
            }
        }

        let blob = match blob_lookup(req.bo_handle, open_id) {
            Some(b) => b,
            None => {
                crate::pci::serial_debug("[DRM] RESOURCE_INFO: unknown bo_handle=");
                crate::pci::serial_debug_hex(req.bo_handle);
                crate::pci::serial_debug("\n");
                return Err(DriverError::NotFound);
            }
        };

        // Page-align, as the GEM object size is. The cast cannot truncate:
        // RESOURCE_CREATE_BLOB caps `size` at MAX_BLOB_BYTES (64 MiB).
        let size = ((blob.size + 0xFFF) & !0xFFFu64) as u32;

        // Write the three output fields individually (offsets 4/8/12), leaving
        // the caller's `bo_handle` at offset 0 untouched — same discipline as
        // RESOURCE_CREATE_BLOB's write-back.
        unsafe {
            (arg as *mut u8).add(4).cast::<u32>().write_volatile(blob.res_handle);
            (arg as *mut u8).add(8).cast::<u32>().write_volatile(size);
            (arg as *mut u8).add(12).cast::<u32>().write_volatile(blob.blob_mem);
        }
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_WAIT — block until the work submitted against the BO
    /// named by `handle` has retired.
    ///
    /// `handle` is a BO handle and is now used as one. Upstream
    /// (`virtio_gpu_wait_ioctl`) looks the GEM object up and waits on ITS fence,
    /// answering -ENOENT for a handle that names nothing. This used to ignore
    /// the handle entirely and consult the process-global `LAST_EXEC_FENCE`, so
    /// a wait on one open's buffer was answered from another open's submission.
    ///
    /// Three outcomes, all of them meaning something distinct:
    ///   * handle names no BO this open may reach → refused (upstream -ENOENT);
    ///   * BO exists, `last_fence == 0` → it was never named in any submission,
    ///     so nothing is outstanding for it: success, with no device round-trip;
    ///   * BO has a fence → ask the device whether it retired.
    /// Submission is a synchronous busy-spin, so the third case is always
    /// already retired today; it is asked rather than assumed so that the answer
    /// stays correct when that stops being true.
    fn virtgpu_handle_wait(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let w = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_3d_wait) };
        if w.handle == 0 { return Err(DriverError::InvalidParameter); }

        let fence = match bo_fence(w.handle, open_id) {
            Some(f) => f,
            None => {
                crate::pci::serial_debug("[DRM] VIRTGPU_WAIT: unknown bo_handle=");
                crate::pci::serial_debug_hex(w.handle);
                crate::pci::serial_debug("\n");
                return Err(DriverError::NotFound);
            }
        };
        if fence == 0 {
            return Ok(0);
        }
        // Upstream: NOWAIT is a pure probe (`dma_resv_test_signaled`), anything
        // else waits up to 15 s (`dma_resv_wait_timeout(..., 15 * HZ)`) and
        // answers -EBUSY on timeout. Submission is asynchronous now, so the
        // blocking half is real: the task parks on the fence tag with the
        // three-phase poll protocol (see `syncobj_handle_wait`) and is woken by
        // `gpu_fence_event` from the reap that retires the fence. The probe
        // reaps first (`fence_retired_now`) so it answers about the used ring
        // as it is, not as of the last tick. No lock is held across the park.
        const VIRTGPU_WAIT_NOWAIT: u32 = 1;
        let probe = |fence: u64| -> Result<bool, DriverError> {
            let mut guard = crate::vgpu::lock_held();
            let mut gpu = guard.dev().ok_or(DriverError::NotFound)?;
            Ok(gpu.fence_retired_now(fence))
        };
        // A busy BO is `Busy` (EBUSY, see `is_virtgpu_wait_ioctl`), exactly as
        // upstream answers both a NOWAIT probe of a busy BO and a timed-out
        // wait. It used to be `Io`, which reached Mesa as errno 1 (EPERM):
        // virgl then took every busy BO for idle and wrote into buffers whose
        // previous contents a submitted, not yet executed, command stream was
        // still going to read (DISCARD_WHOLE_RESOURCE maps write in place
        // instead of reallocating; the resource cache hands busy BOs out
        // again). The host then uploaded the NEW bytes for the OLD draw:
        // stale, missing and misplaced content in Firefox's WebRender.
        if probe(fence)? { return Ok(0); }
        if w.flags & VIRTGPU_WAIT_NOWAIT != 0 { return Err(DriverError::Busy); }

        let dl = sched::monotonic_ns().saturating_add(15_000_000_000);
        let tag = sched::poll_tag(sched::poll_class::DRM, FENCE_POLL_INDEX);
        let sleeper = Sleeper::new(&FENCE_WAITERS);
        let outcome = loop {
            if sched::monotonic_ns() >= dl { break Err(DriverError::Busy); }
            if wait_interrupted() { break Err(DriverError::Errno(4)); }
            sched::block_on_poll_prepare_masked(nap_end(dl), tag);
            match probe(fence) {
                Err(e) => { sched::block_on_poll_cancel(); break Err(e); }
                Ok(true) => { sched::block_on_poll_cancel(); break Ok(0); }
                Ok(false) => {}
            }
            if sched::monotonic_ns() >= dl || wait_interrupted() {
                sched::block_on_poll_cancel();
                continue;
            }
            sched::block_on_poll_commit();
        };
        drop(sleeper);
        outcome
    }

    // ── DRM_IOCTL_SYNCOBJ_* ──────────────────────────────────────────────────
    //
    // ERRNO IS THE CONTRACT HERE. These arms return `DriverError` like every
    // other arm, but the DRM server maps them through a *syncobj-specific*
    // table (`servers/drm/src/lib.rs`) because Mesa branches on the value:
    //
    //   InvalidParameter -> EINVAL (22)   bad flags/count, NULL fence w/o
    //                                     WAIT_FOR_SUBMIT, DESTROY of nothing
    //   NotFound         -> ENOENT (2)    a handle no such open may reach
    //   Busy             -> ETIME  (62)   WAIT ran out of time
    //   Io               -> EINTR  (4)    WAIT interrupted by a signal
    //   Unsupported      -> ENOSYS (38)   timeline / fd-export, not implemented
    //
    // `Busy`/`Io` are puns: `drivers/src/lib.rs` has no Timeout or Interrupted
    // variant and is owned elsewhere. They are unambiguous because the mapping
    // is keyed on the ioctl being a syncobj one, and no syncobj arm returns
    // either for any other reason.

    /// DRM_IOCTL_SYNCOBJ_CREATE. `flags` may only be CREATE_SIGNALED.
    fn syncobj_handle_create(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let mut c = uread::<drm_syncobj_create>(arg)?;
        if c.flags & !DRM_SYNCOBJ_CREATE_SIGNALED != 0 {
            return Err(DriverError::InvalidParameter);
        }
        let handle = syncobj_create(open_id, c.flags & DRM_SYNCOBJ_CREATE_SIGNALED != 0).ok_or(DriverError::Errno(12))?;
        // Write-back with the map dropped: user memory, never under a lock.
        c.handle = handle;
        uwrite(arg, &c)?;
        Ok(0)
    }

    /// DRM_IOCTL_SYNCOBJ_DESTROY. Upstream answers **EINVAL**, not ENOENT, for
    /// a handle that is not there (`drm_syncobj_destroy_ioctl` fails the
    /// `idr_remove`), which is why this one arm differs from RESET/SIGNAL/WAIT.
    fn syncobj_handle_destroy(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let d = uread::<drm_syncobj_destroy>(arg)?;
        if d.pad != 0 { return Err(DriverError::InvalidParameter); }
        let mut map = SYNCOBJS.lock();
        match map.get(&d.handle) {
            Some(s) if open_may_reach(open_id, s.owner) => {}
            _ => return Err(DriverError::InvalidParameter),
        }
        syncobj_put(&mut map, d.handle);
        Ok(0)
    }

    /// DRM_IOCTL_SYNCOBJ_RESET / _SIGNAL — both take `drm_syncobj_array`.
    ///
    /// All-or-nothing, like upstream's `drm_syncobj_array_find`: every handle
    /// is validated before any of them is mutated, so a bad handle late in the
    /// array cannot leave the earlier ones half-signalled.
    fn syncobj_handle_array(
        &mut self,
        arg: usize,
        open_id: u32,
        signal: bool,
    ) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let a = uread::<drm_syncobj_array>(arg)?;
        if a.pad != 0 { return Err(DriverError::InvalidParameter); }
        // Copied out of user memory BEFORE the lock — see `syncobj_read_handles`.
        let handles = syncobj_read_handles(a.handles, a.count_handles)?;
        {
            let mut map = SYNCOBJS.lock();
            for &h in &handles {
                match map.get(&h) {
                    Some(s) if open_may_reach(open_id, s.owner) => {}
                    _ => return Err(DriverError::NotFound),
                }
            }
            for &h in &handles {
                if let Some(s) = map.get_mut(&h) {
                    if signal {
                        // A stub already-signalled fence, upstream's
                        // `drm_syncobj_replace_fence(syncobj, stub)`.
                        s.payload.replace(Fence::Signaled);
                    } else {
                        // RESET installs the NULL fence: the whole payload
                        // goes, so a since-retired id cannot re-signal the
                        // container the client just cleared.
                        s.payload.reset();
                    }
                }
            }
        }
        if signal { syncobj_wake(); }
        Ok(0)
    }

    /// DRM_IOCTL_SYNCOBJ_WAIT (binary) and TIMELINE_WAIT.
    ///
    /// HOW IT BLOCKS. The three-phase `block_on_poll_*` protocol, verbatim from
    /// `sys_epoll_wait` — prepare (publish Blocked-on-poll while still
    /// running), re-probe, then commit or cancel. The re-probe is what closes
    /// the check-then-sleep lost wake: a `SIGNAL` landing after the first probe
    /// either finds this task already Blocked (and `wake_poll` flips it Ready)
    /// or shows up in the re-probe. A zero/past timeout returns without ever
    /// entering the loop body, and a real timeout sleeps to its deadline tick
    /// — except while a GPU-backend fence is pending, which re-probes every
    /// `EXT_FENCE_REPROBE_NS` in case its interrupt never comes.
    ///
    /// NO LOCK IS HELD ACROSS THE BLOCK. `syncobj_probe` takes and drops
    /// `SYNCOBJS` inside itself; the handle array was copied out of user memory
    /// before the first probe; the only thing live across `yield` is a kernel
    /// `Vec`. That is the `82d0cc3` rule applied to a path that sleeps, where
    /// breaking it would not merely fault under a spinlock but hold one for the
    /// entire duration of a GPU job.
    ///
    /// STRUCT SIZES. Both requests grew a trailing `u64 deadline_nsec`
    /// (Linux 6.4); the libdrm this image ships sends the long form
    /// (0xC02864C3 / 0xC03064CA) and older callers the short one. The prefix
    /// is identical, so both are read through the short layout and only
    /// `first_signaled` is written back. `deadline_nsec` is a boost hint with
    /// nothing here to boost; ignoring it is upstream's behaviour for a fence
    /// without `set_deadline`.
    fn syncobj_handle_wait_any(
        &mut self,
        arg: usize,
        open_id: u32,
        timeline: bool,
    ) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        // Unify the two layouts: (handles, points, timeout, count, flags, pad).
        let (handles_ptr, points_ptr, timeout_nsec, count, flags, pad, first_off) = if timeline {
            let w = uread::<drm_syncobj_timeline_wait>(arg)?;
            (w.handles, w.points, w.timeout_nsec, w.count_handles, w.flags, w.pad,
             ::core::mem::offset_of!(drm_syncobj_timeline_wait, first_signaled))
        } else {
            let w = uread::<drm_syncobj_wait>(arg)?;
            (w.handles, 0, w.timeout_nsec, w.count_handles, w.flags, w.pad,
             ::core::mem::offset_of!(drm_syncobj_wait, first_signaled))
        };
        const KNOWN_FLAGS: u32 = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL
            | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT
            | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE
            | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE;
        if flags & !KNOWN_FLAGS != 0 { return Err(DriverError::InvalidParameter); }
        if pad != 0 { return Err(DriverError::InvalidParameter); }
        let handles = syncobj_read_handles(handles_ptr, count)?;
        let points = if timeline { Some(syncobj_read_points(points_ptr, count)?) } else { None };
        // WAIT_AVAILABLE only has meaning on a timeline: binary waits keep the
        // historic behaviour of treating it as a known, ignored flag rather
        // than silently turning an upstream EINVAL into an unbounded wait.
        let flags = if timeline { flags } else { flags & !DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE };
        // WAIT_DEADLINE only asks the driver to *boost* toward the deadline.
        // We have no scheduler to boost, so honouring it is a no-op.
        let deadline = syncobj_deadline_ns(timeout_nsec);
        let pts = points.as_deref();

        let t_wait0 = sched::monotonic_ns();
        let mut waited = false;
        let sleeper = Sleeper::new(&SYNCOBJ_WAITERS);
        let outcome = loop {
            let (r, ext) = syncobj_probe(&handles, pts, open_id, flags);
            match r {
                Err(e) => break Err(e),
                Ok(Some(first)) => break Ok(first),
                Ok(None) => {}
            }
            // A zero or already-expired timeout is a pure poll. This is also
            // the only exit for a wait that genuinely runs out of time.
            let dl = match deadline {
                None => break Err(DriverError::Busy), // ETIME
                Some(d) => d,
            };
            if sched::monotonic_ns() >= dl { break Err(DriverError::Busy); }
            // Upstream sleeps TASK_INTERRUPTIBLE and answers -ERESTARTSYS.
            // Returning EINTR is the honest equivalent at this seam; the
            // deadline is absolute, so a caller that restarts the ioctl waits
            // for exactly the time it had left.
            if wait_interrupted() { break Err(DriverError::Errno(4)); }

            waited = true;
            syncobj_park(wait_poll_deadline(dl, ext));
            let ready = !matches!(syncobj_probe(&handles, pts, open_id, flags).0, Ok(None));
            if ready || sched::monotonic_ns() >= dl || wait_interrupted() {
                sched::block_on_poll_cancel();
                continue;
            }
            sched::block_on_poll_commit();
        };
        drop(sleeper);
        if waited { fence_wait_note(sched::monotonic_ns().saturating_sub(t_wait0), true); }

        let first = outcome?;
        // Write-back only on success, and only with every lock dropped.
        unsafe { ptr::write_unaligned((arg + first_off) as *mut u32, first); }
        Ok(0)
    }

    fn syncobj_handle_wait(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        self.syncobj_handle_wait_any(arg, open_id, false)
    }

    /// Timeline sync objects are answered only while a GPU backend that
    /// produces timeline fences is registered (`gpu_uapi`). Without one this
    /// stays the historic ENOSYS, matching the `DRM_CAP_SYNCOBJ_TIMELINE = 0`
    /// that `std_handle_get_cap` reports then — Mesa's `vk_sync_timeline` and
    /// v3dv read that cap to stay on binary syncobjs, so a virtio or v3d
    /// session behaves exactly as before.
    fn syncobj_timeline_ok() -> Result<(), DriverError> {
        if crate::gpu_uapi::active() { Ok(()) } else { Err(DriverError::Unsupported) }
    }

    /// DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT.
    fn syncobj_handle_timeline_wait(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        Self::syncobj_timeline_ok()?;
        self.syncobj_handle_wait_any(arg, open_id, true)
    }

    /// DRM_IOCTL_SYNCOBJ_QUERY: the highest point reached (or, with
    /// `DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED`, submitted) per handle,
    /// written into the caller's `points` array.
    fn syncobj_handle_query(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        Self::syncobj_timeline_ok()?;
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let a = uread::<drm_syncobj_timeline_array>(arg)?;
        if a.flags & !crate::syncobj_core::QUERY_LAST_SUBMITTED != 0 {
            return Err(DriverError::InvalidParameter);
        }
        let handles = syncobj_read_handles(a.handles, a.count_handles)?;
        // Validate the output array is writable before taking the lock.
        let _ = syncobj_read_points(a.points, a.count_handles)?;
        let mut out = vec![0u64; handles.len()];
        {
            let mut map = SYNCOBJS.lock();
            for (i, &h) in handles.iter().enumerate() {
                let s = match map.get_mut(&h) {
                    Some(s) if open_may_reach(open_id, s.owner) => s,
                    _ => return Err(DriverError::NotFound),
                };
                s.payload.gc(&fence_is_done);
                out[i] = if a.flags & crate::syncobj_core::QUERY_LAST_SUBMITTED != 0 {
                    s.payload.last_point()
                } else {
                    s.payload.query(&fence_is_done)
                };
            }
        }
        for (i, v) in out.iter().enumerate() {
            ucp_out(a.points as u64 + 8 * i as u64, v as *const u64 as *const u8, 8);
        }
        Ok(0)
    }

    /// DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: a CPU signal of point `points[i]`
    /// (0: replace the whole payload with a signalled stub, as upstream).
    fn syncobj_handle_timeline_signal(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        Self::syncobj_timeline_ok()?;
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let a = uread::<drm_syncobj_timeline_array>(arg)?;
        if a.flags != 0 { return Err(DriverError::InvalidParameter); }
        let handles = syncobj_read_handles(a.handles, a.count_handles)?;
        let points = syncobj_read_points(a.points, a.count_handles)?;
        {
            let mut map = SYNCOBJS.lock();
            for &h in &handles {
                match map.get(&h) {
                    Some(s) if open_may_reach(open_id, s.owner) => {}
                    _ => return Err(DriverError::NotFound),
                }
            }
            for (i, &h) in handles.iter().enumerate() {
                if let Some(s) = map.get_mut(&h) {
                    if points[i] == 0 {
                        s.payload.replace(Fence::Signaled);
                    } else {
                        s.payload.add_point(points[i], Fence::Signaled);
                        s.payload.gc(&fence_is_done);
                    }
                }
            }
        }
        syncobj_wake();
        Ok(0)
    }

    /// DRM_IOCTL_SYNCOBJ_TRANSFER: copy the fence of (src, src_point) into
    /// (dst, dst_point) — binary or timeline on either side. A source point
    /// that has not been submitted is EINVAL unless the caller passed
    /// WAIT_FOR_SUBMIT, in which case this waits (bounded) for the
    /// submission, as upstream's `drm_syncobj_find_fence` does.
    fn syncobj_handle_transfer(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        Self::syncobj_timeline_ok()?;
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let t = uread::<drm_syncobj_transfer>(arg)?;
        if t.pad != 0 || t.flags & !(DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE) != 0 {
            return Err(DriverError::InvalidParameter);
        }
        let deadline = sched::monotonic_ns().saturating_add(10_000_000_000);
        loop {
            let found = {
                let map = SYNCOBJS.lock();
                let src = match map.get(&t.src_handle) {
                    Some(s) if open_may_reach(open_id, s.owner) => s,
                    _ => return Err(DriverError::NotFound),
                };
                match map.get(&t.dst_handle) {
                    Some(d) if open_may_reach(open_id, d.owner) => {}
                    _ => return Err(DriverError::NotFound),
                }
                src.payload.lookup(t.src_point, &fence_is_done)
            };
            match found {
                Lookup::Ready(f) => {
                    {
                        let mut map = SYNCOBJS.lock();
                        let d = match map.get_mut(&t.dst_handle) {
                            Some(d) => d,
                            None => return Err(DriverError::NotFound),
                        };
                        if t.dst_point == 0 {
                            d.payload.replace(f);
                        } else {
                            d.payload.add_point(t.dst_point, f);
                            if d.payload.len() > SYNCOBJ_GC_LINKS { d.payload.gc(&fence_is_done); }
                        }
                    }
                    syncobj_wake();
                    return Ok(0);
                }
                Lookup::NotSubmitted => {
                    if t.flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT == 0 {
                        return Err(DriverError::InvalidParameter);
                    }
                    if sched::monotonic_ns() >= deadline { return Err(DriverError::Busy); }
                    if sched::has_deliverable_signal() { return Err(DriverError::Errno(4)); }
                    sched::kthread::msleep(1);
                }
            }
        }
    }

    /// Sync-file and opaque-fd export (HANDLE_TO_FD / FD_TO_HANDLE) and
    /// EVENTFD — **ENOSYS, on purpose**, and reported as such rather than as
    /// a generic failure. Minting an fd is a VFS/syscall-layer operation and
    /// there is no seam for it inside this crate — the PRIME arms below are
    /// intercepted a layer up for the same reason. Mesa only needs them for
    /// external semaphores, which no client here uses yet.
    fn syncobj_fd_stub(&mut self, _arg: usize) -> Result<usize, DriverError> {
        Err(DriverError::Unsupported)
    }

    // ── V3D ioctl handlers ───────────────────────────────────────────────────

    /// Route a `DRM_IOCTL_V3D_*` request, or `None` if this is not one.
    ///
    /// A SEPARATE DISPATCH, AHEAD OF THE MAIN `match cmd`, AND NOT AN ARM OF IT.
    /// That is forced, not stylistic: **two v3d request codes are bit-identical
    /// to two virtgpu ones**, because both drivers number their private ioctls
    /// from `DRM_COMMAND_BASE` and two of the structs happen to be the same
    /// size —
    ///
    /// ```text
    /// 0xC0106441 = V3D_WAIT_BO (16 B)  = VIRTGPU_MAP      (16 B)
    /// 0xC0106443 = V3D_MMAP_BO (16 B)  = VIRTGPU_GETPARAM (16 B)
    /// ```
    ///
    /// A flat `match` cannot hold both; the number alone does not identify the
    /// operation, and only the active backend does. Routing v3d first, and only
    /// when armed, gives exactly the required property: with the backend
    /// disarmed this function is one relaxed load and every existing arm is
    /// reached bit-identically, and with it armed the whole `DRM_COMMAND_BASE`
    /// block is v3d's, which is what "this device answers one driver ABI"
    /// means.
    ///
    /// `None` for a code in the block that is not a v3d code — a size that does
    /// not match, say — so it falls through to the main match's unknown-ioctl
    /// reporter, which prints `nr` and `size` and is precisely the diagnostic
    /// for a struct whose layout drifted from the caller's.
    fn v3d_dispatch(
        &mut self,
        cmd: u32,
        arg: usize,
        open_id: u32,
    ) -> Option<Result<usize, DriverError>> {
        // FIRST OF EACH KIND, ONCE PER BOOT. Not a debug hack — it is the only
        // way to tell "Mesa never opened this device" from "Mesa got as far as
        // CREATE_BO and then died in its own code", and those two look
        // identical from userspace when the client crashes with no output. One
        // `NoteSet` compare after the first call of each code, so a client in a
        // per-frame submit loop pays nothing. Its own note set rather than
        // `UNKNOWN_IOCTLS`, which is capped at 32 entries and is about a
        // different question.
        //
        // AFTER the `match`, not before it. Written the other way round it fired
        // for every ioctl that merely *reached* this function — VERSION,
        // GETRESOURCES, GETCONNECTOR — because the `_ => return None` arm had
        // not run yet, and a trace that reports non-v3d ioctls as v3d ones is
        // worse than no trace.
        let out = match cmd {
            DRM_IOCTL_V3D_GET_PARAM => self.v3d_handle_get_param(arg),
            DRM_IOCTL_V3D_CREATE_BO => self.v3d_handle_create_bo(arg, open_id),
            DRM_IOCTL_V3D_MMAP_BO => self.v3d_handle_mmap_bo(arg, open_id),
            DRM_IOCTL_V3D_GET_BO_OFFSET => self.v3d_handle_get_bo_offset(arg, open_id),
            DRM_IOCTL_V3D_WAIT_BO => self.v3d_handle_wait_bo(arg, open_id),
            DRM_IOCTL_V3D_SUBMIT_CL => self.v3d_handle_submit_cl(arg, open_id),
            DRM_IOCTL_V3D_SUBMIT_TFU | DRM_IOCTL_V3D_SUBMIT_CSD => self.v3d_handle_submit_tfu_csd(cmd, arg, open_id),
            DRM_IOCTL_V3D_SUBMIT_CPU => self.v3d_handle_submit_cpu(arg, open_id),
            DRM_IOCTL_V3D_PERFMON_CREATE
            | DRM_IOCTL_V3D_PERFMON_DESTROY
            | DRM_IOCTL_V3D_PERFMON_GET_VALUES
            | DRM_IOCTL_V3D_PERFMON_GET_COUNTER
            | DRM_IOCTL_V3D_PERFMON_SET_GLOBAL => Self::v3d_enosys(cmd),
            _ => return None,
        };
        // GET_PARAM is keyed on the PARAM rather than the request code, because
        // every one of Mesa's device-info reads shares one code: without the
        // param id the trace cannot distinguish "Mesa read IDENT0 and died"
        // from "Mesa read all nine and died", which is the whole question when a
        // client crashes silently during screen creation. Read back out of the
        // caller's struct, which the handler has already validated.
        let key = if cmd == DRM_IOCTL_V3D_GET_PARAM && arg != 0 {
            0x8000_0000 | uread::<u32>(arg).ok()?
        } else {
            cmd
        };
        if V3D_FIRST_SEEN.lock().first(key) {
            crate::pci::serial_debug("[V3D] first ");
            if cmd == DRM_IOCTL_V3D_GET_PARAM {
                crate::pci::serial_debug("GET_PARAM param=");
                crate::pci::serial_debug_hex(key & 0x7FFF_FFFF);
            } else {
                crate::pci::serial_debug("ioctl nr=");
                crate::pci::serial_debug_hex(cmd & 0xFF);
            }
            crate::pci::serial_debug(if out.is_ok() { " -> ok\n" } else { " -> err\n" });
        }
        Some(out)
    }

    /// The v3d ioctls this backend deliberately does not implement.
    ///
    /// **ENOSYS, explicitly, not a generic failure.** Each one is a whole
    /// engine, and a stub for any of them would be a lie a caller could not
    /// detect:
    ///   * SUBMIT_TFU — the texture formatting unit. `DRM_V3D_PARAM_SUPPORTS_TFU`
    ///     reports 1 because that is what a Pi 5 reports and it is what
    ///     `v3d_screen.c:298` reads to advertise `PIPE_CAP_GENERATE_MIPMAP`.
    ///     The mismatch is intentional and is the one place this backend is
    ///     knowingly inconsistent: screen creation and every path that does not
    ///     generate a mipmap work, and a path that does gets a hard ENOSYS at
    ///     the exact ioctl instead of silently wrong texture data. Reporting 0
    ///     instead would change which Mesa code path runs and therefore reduce
    ///     what this stub covers, which is the opposite of its purpose.
    ///   * SUBMIT_CSD — compute. `SUPPORTS_CSD` reports 0, so Mesa never issues
    ///     one; the arm exists so that if it ever does, it is told why.
    ///   * SUBMIT_CPU — the CPU-job queue. `SUPPORTS_CPU_QUEUE` reports 0 on the stub, 1 on the real Pi 5 queue.
    ///   * PERFMON_* — `SUPPORTS_PERFMON` reports 0 and `MAX_PERF_COUNTERS`
    ///     reports 0, which together keep Mesa on its compiled-in counter table
    ///     and off this family entirely (see `V3D_MAX_PERF_COUNTERS`).
    ///
    /// Logged once per code per boot, through the same `UNKNOWN_IOCTLS` note set
    /// the unimplemented-ioctl reporter uses, so a client that retries in a loop
    /// cannot flood the console.
    /// SUBMIT_TFU / SUBMIT_CSD: the real Pi 5 queue (phase D) once it is up; ENOSYS on the stub.
    fn v3d_handle_submit_tfu_csd(&mut self, cmd: u32, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if let Some(v) = crate::v3d_class::ops() {
            return v3d_submit_copied(v, cmd, arg, open_id);
        }
        let _ = (arg, open_id);
        Self::v3d_enosys(cmd)
    }

    /// DRM_IOCTL_V3D_SUBMIT_CPU — `struct drm_v3d_submit_cpu` (24 bytes); Linux `v3d_submit_cpu_ioctl`.
    ///
    /// Real Pi 5 queue only (`SUPPORTS_CPU_QUEUE` is 1 there); ENOSYS on the stub. Parsing and the
    /// byte-level work live in `crate::v3d_cpu`. Unlike Linux's CPU scheduler queue the job runs
    /// here, on the submitting thread, after a bounded wait (`V3D_CPU_WAIT_NS`) for its dependencies,
    /// and its out-syncs get an already-signalled fence; the indirect-CSD job then queues its CSD on
    /// the real queue and the out-syncs follow that job's fence.
    fn v3d_handle_submit_cpu(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        let v = match crate::v3d_class::ops() { Some(v) => v, None => return Self::v3d_enosys(DRM_IOCTL_V3D_SUBMIT_CPU) };
        (v.reap)();
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let raw: [u8; crate::v3d_cpu::SUBMIT_CPU_SIZE] = uread(arg)?;
        let a = crate::v3d_cpu::SubmitCpuArgs::parse(&raw);
        let parsed = crate::v3d_cpu::parse(&a, &mut v3d_cpu_user_read).map_err(v3d_cpu_err)?;
        let _finish = MustFinish::new();
        Self::v3d_cpu_run(v, &a, parsed, open_id)
    }

    fn v3d_cpu_run(v: &crate::v3d_class::KV3dOps, a: &crate::v3d_cpu::SubmitCpuArgs, parsed: crate::v3d_cpu::Parsed,
                   open_id: u32) -> Result<usize, DriverError> {
        use crate::v3d_cpu::*;
        let Parsed { multisync, job } = parsed;
        // BOs of the job (`v3d_lookup_bos`: unknown handle -> ENOENT).
        let handles = if a.bo_handle_count == 0 { Vec::new() } else { read_u32s(a.bo_handles, a.bo_handle_count, &mut v3d_cpu_user_read).map_err(v3d_cpu_err)? };
        let mut bos: Vec<V3dCpuBo> = Vec::with_capacity(handles.len());
        for &h in handles.iter() { bos.push(V3dCpuBo::hold(h, open_id)?); }
        // Syncobjs: a query's must exist (`drm_syncobj_find` -> ENOENT), a multisync out-sync too
        // (Linux answers EINVAL there).
        let query_syncs: Vec<u32> = match &job {
            CpuJob::TimestampQuery(q) | CpuJob::ResetTimestampQuery(q) => q.iter().map(|q| q.sync).collect(),
            CpuJob::CopyTimestampQuery { queries, .. } => queries.iter().map(|q| q.sync).collect(),
            CpuJob::ResetPerformanceQuery { syncs } | CpuJob::CopyPerformanceQuery { syncs, .. } => syncs.clone(),
            CpuJob::IndirectCsd(_) => Vec::new(),
        };
        if query_syncs.iter().any(|&h| !syncobj_exists(h, open_id)) { return Err(DriverError::NotFound); }
        let outs: &[u32] = multisync.as_ref().map_or(&[], |m| &m.outs);
        if outs.iter().any(|&h| !syncobj_exists(h, open_id)) { return Err(DriverError::InvalidParameter); }
        let ins: &[u32] = multisync.as_ref().map_or(&[], |m| m.gating_ins());

        match job {
            CpuJob::IndirectCsd(ind) => {
                // `v3d_setup_csd_jobs_and_bos`: the CSD needs BOs, and every one must exist.
                let csd_count = u32::from_le_bytes([ind.submit[56], ind.submit[57], ind.submit[58], ind.submit[59]]);
                if csd_count == 0 { return Err(DriverError::InvalidParameter); }
                let csd_ptr = u64::from_le_bytes(ind.submit[48..56].try_into().unwrap());
                let csd_handles = read_u32s(csd_ptr, csd_count, &mut v3d_cpu_user_read).map_err(v3d_cpu_err)?;
                for &h in csd_handles.iter() { drop(V3dCpuBo::hold(h, open_id)?); }
                let mut uni = V3dCpuBo::hold(ind.indirect, open_id)?;
                v3d_cpu_wait(ins, &[&bos[0], &uni], open_id)?;
                // Workgroup counts (`v3d_rewrite_csd_job_wg_counts_from_indirect`).
                bos[0].sync_in();
                let src = bos[0].bytes();
                if !(ind.offset as u64 + 12 <= src.len() as u64) { return Err(DriverError::InvalidParameter); }
                let o = ind.offset as usize;
                let wg = [0, 4, 8].map(|k| u32::from_le_bytes([src[o + k], src[o + k + 1], src[o + k + 2], src[o + k + 3]]));
                let mut submit = ind.submit;
                if rewrite_csd_cfg(&mut submit, wg, ind.wg_size) {
                    check_uniform_rewrites(&ind.wg_uniform_offsets, uni.len).map_err(v3d_cpu_err)?;
                    uni.sync_in();
                    apply_uniform_rewrites(uni.bytes_mut(), &ind.wg_uniform_offsets, wg);
                    uni.sync_out();
                }
                // Hand the CSD to the queue: the user's chain supplies the out-syncs, which Linux
                // signals from the cache-clean job after the CSD; `out_sync` of the embedded struct is unused there.
                let ext = multisync.as_ref().map_or(0, |m| m.ptr);
                submit[64..68].copy_from_slice(&0u32.to_le_bytes());
                submit[72..80].copy_from_slice(&ext.to_le_bytes());
                submit[80..84].copy_from_slice(&(if ext != 0 { SUBMIT_EXTENSION } else { 0 }).to_le_bytes());
                let mut buf = [0u8; 96];
                buf[..SUBMIT_CSD_SIZE].copy_from_slice(&submit);
                return crate::v3d_class::submit_result((v.submit)(0xC058_6447, buf.as_ptr() as usize, open_id));
            }
            CpuJob::TimestampQuery(queries) => {
                let refs: Vec<&V3dCpuBo> = bos.iter().collect();
                v3d_cpu_wait(ins, &refs, open_id)?;
                run_timestamp_query(bos[0].bytes_mut(), &queries, sched::monotonic_ns()).map_err(v3d_cpu_err)?;
                bos[0].sync_out();
                for q in queries.iter() { let _ = syncobj_install(q.sync, open_id, 0, 0); }
            }
            CpuJob::ResetTimestampQuery(queries) => {
                let refs: Vec<&V3dCpuBo> = bos.iter().collect();
                v3d_cpu_wait(ins, &refs, open_id)?;
                run_reset_timestamp_queries(bos[0].bytes_mut(), &queries).map_err(v3d_cpu_err)?;
                bos[0].sync_out();
                for q in queries.iter() { syncobj_reset_one(q.sync, open_id); }
            }
            CpuJob::CopyTimestampQuery { copy, queries } => {
                let refs: Vec<&V3dCpuBo> = bos.iter().collect();
                v3d_cpu_wait(ins, &refs, open_id)?;
                let avail: Vec<bool> = queries.iter().map(|q| v3d_cpu_sync_available(q.sync, open_id)).collect();
                // Values first (read-only view of the timestamp BO), then the destination.
                bos[1].sync_in();
                let ts = bos[1].bytes();
                let mut values = Vec::with_capacity(queries.len());
                for (q, &av) in queries.iter().zip(avail.iter()) {
                    if !(av || copy.do_partial) { values.push(0); continue; }
                    let o = q.offset as u64;
                    if o.checked_add(8).map_or(true, |e| e > ts.len() as u64) { return Err(DriverError::InvalidParameter); }
                    let o = o as usize;
                    values.push(u64::from_le_bytes(ts[o..o + 8].try_into().unwrap()));
                }
                run_copy_timestamp(bos[0].bytes_mut(), &copy, &values, &avail).map_err(v3d_cpu_err)?;
                bos[0].sync_out();
            }
            CpuJob::ResetPerformanceQuery { syncs } => {
                // No perfmon can be found (none exists): Linux skips each missing one, then resets the syncobj.
                v3d_cpu_wait(ins, &[], open_id)?;
                for &h in syncs.iter() { syncobj_reset_one(h, open_id); }
            }
            CpuJob::CopyPerformanceQuery { copy, ncounters, syncs } => {
                let refs: Vec<&V3dCpuBo> = bos.iter().collect();
                v3d_cpu_wait(ins, &refs, open_id)?;
                let avail: Vec<bool> = syncs.iter().map(|&h| v3d_cpu_sync_available(h, open_id)).collect();
                run_copy_performance(bos[0].bytes_mut(), &copy, ncounters, &avail).map_err(v3d_cpu_err)?;
                bos[0].sync_out();
            }
        }
        // `drm_syncobj_replace_fence(out, done_fence)`: the job already ran, its fence is signalled.
        for &h in outs.iter() { let _ = syncobj_install(h, open_id, 0, 0); }
        Ok(0)
    }

    fn v3d_enosys(cmd: u32) -> Result<usize, DriverError> {
        if UNKNOWN_IOCTLS.lock().first(cmd) {
            crate::pci::serial_debug("[DRM] v3d ioctl not implemented (ENOSYS) cmd=");
            crate::pci::serial_debug_hex(cmd);
            crate::pci::serial_debug(" nr=");
            crate::pci::serial_debug_hex(cmd & 0xFF);
            crate::pci::serial_debug(" (reported once per boot)\n");
        }
        Err(DriverError::Unsupported)
    }

    /// DRM_IOCTL_V3D_GET_PARAM — `struct drm_v3d_get_param { u32 param; u32 pad;
    /// u64 value; }`.
    ///
    /// **This is the gate on the whole driver.** `v3d_get_device_info` fails
    /// screen creation outright if either CORE0_IDENT0 or CORE0_IDENT1 errors
    /// (`v3d_device_info.c:52,58`), and `v3d_screen_create` then `goto fail`s
    /// (`v3d_screen.c:796`). See the IDENTITY block for what the values decode
    /// to and why each one is the number it is.
    ///
    /// An unknown param is EINVAL, as upstream's `v3d_get_param_ioctl` answers,
    /// and NOT a zero value: `v3d_has_feature` reads the return code, so
    /// answering 0 successfully for an id we have never heard of would claim we
    /// understood the question.
    fn v3d_handle_get_param(&mut self, arg: usize) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let param = uread::<u32>(arg)?;
        let pad = unsafe { ptr::read_unaligned((arg as *const u32).add(1)) };
        if pad != 0 { return Err(DriverError::InvalidParameter); }

        // Real V3D (Pi 5): identity from the registers, real feature bits, live reset counter.
        if let Some(v) = crate::v3d_class::ops() {
            let mut val = 0u64;
            if (v.param)(param, &mut val) {
                unsafe { ((arg as *mut u8).add(8) as *mut u64).write_unaligned(val) };
                return Ok(0);
            }
        }

        let value: u64 = match param {
            V3D_PARAM_CORE0_IDENT0 => V3D_IDENT0,
            V3D_PARAM_CORE0_IDENT1 => V3D_IDENT1,
            // Per-core config (TMU/slice geometry) that Mesa never reads.
            V3D_PARAM_CORE0_IDENT2 => 0,
            V3D_PARAM_HUB_IDENT1 => V3D_HUB_IDENT1,
            // Hub MMU/AXI config. Not read by the gallium driver.
            V3D_PARAM_HUB_IDENT2 => 0,
            V3D_PARAM_HUB_IDENT3 => V3D_HUB_IDENT3,
            // UIF (Uniform InterleaveD Format) memory configuration. Mesa's UIF
            // layout code uses its own compiled-in constants
            // (`V3D_UIFCFG_BANKS`/`_PAGE_SIZE`/`_XOR_VALUE` in v3d_screen.h) and
            // never reads this register, so it is answered rather than refused
            // only so a probe of the whole block does not have to know that.
            V3D_PARAM_UIFCFG => 0,

            // Feature bits. Each one selects a Mesa code path; see `v3d_enosys`
            // for why TFU is 1 while SUBMIT_TFU is not implemented.
            V3D_PARAM_SUPPORTS_TFU => 1,
            V3D_PARAM_SUPPORTS_CSD => 0,
            // Costs nothing here (there are no caches to flush) and keeps Mesa
            // on the same submit path a Pi 5 takes: it sets
            // DRM_V3D_SUBMIT_CL_FLUSH_CACHE in `flags`, which SUBMIT_CL below
            // accepts as a known flag.
            V3D_PARAM_SUPPORTS_CACHE_FLUSH => 1,
            V3D_PARAM_SUPPORTS_PERFMON => 0,
            // **0 on purpose.** Advertising it turns every submit into an
            // extension chain (`drm_v3d_multi_sync` hung off `extensions`)
            // instead of the flat `in_sync_bcl`/`in_sync_rcl`/`out_sync` fields,
            // which is strictly more decode surface for no capability we have.
            V3D_PARAM_SUPPORTS_MULTISYNC_EXT => 0,
            V3D_PARAM_SUPPORTS_CPU_QUEUE => 0,
            V3D_PARAM_SUPPORTS_SUPER_PAGES => 0,
            V3D_PARAM_MAX_PERF_COUNTERS => V3D_MAX_PERF_COUNTERS,
            // GPU reset accounting. Answered (rather than refused) with 0: the
            // ioctl succeeding is what sets `devinfo->has_reset_counter`, and 0
            // is the truth — this device has never been reset, because it has
            // never run anything.
            V3D_PARAM_GLOBAL_RESET_COUNTER => 0,
            V3D_PARAM_CONTEXT_RESET_COUNTER => 0,

            _ => return Err(DriverError::InvalidParameter),
        };

        // `value` is at offset 8. Written with no lock held.
        unsafe { ((arg as *mut u8).add(8) as *mut u64).write_unaligned(value) };
        Ok(0)
    }

    /// DRM_IOCTL_V3D_CREATE_BO — `struct drm_v3d_create_bo { u32 size; u32
    /// flags; u32 handle; u32 offset; }`.
    ///
    /// Allocates physically contiguous guest pages and a GPU virtual address,
    /// and returns the gem handle plus that address. Contiguous because there is
    /// no V3D MMU behind this stub to scatter-gather with; when the real driver
    /// lands it will program the MMU instead and this becomes a
    /// non-contiguous allocation with the same interface.
    ///
    /// **NON-ROUND SIZES ARE THE NORMAL CASE, not an edge case.** Mesa
    /// over-allocates every resource it creates: `v3d_resource.c:113-116` adds
    /// `V3D_TFU_READAHEAD_SIZE` (64 B) to every non-`PIPE_BUFFER` resource and 4 B
    /// to every `PIPE_BUFFER`, precisely so the TFU's and `ldunifa`'s read-ahead
    /// cannot run off the end of the last page. So a 4096-byte texture arrives
    /// here as 4160 and MUST become a two-page allocation. Rounding down, or
    /// rejecting, would fail the very allocation Mesa makes most often.
    fn v3d_handle_create_bo(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let size = uread::<u32>(arg)?;
        let flags = unsafe { ptr::read_unaligned((arg as *const u32).add(1)) };
        // Upstream: "There are currently no values for the flags argument", and
        // `v3d_create_bo_ioctl` refuses a non-zero one. Refusing keeps a flag
        // added later from being silently ignored.
        if flags != 0 { return Err(DriverError::InvalidParameter); }
        if size == 0 { return Err(DriverError::InvalidParameter); }

        let pages = ((size as usize) + 4095) / 4096;
        // Buddy order convention, as at `kms.rs:117`: ceil_log2 of the page
        // count. Freeing with a different order corrupts the allocator, so the
        // order is stored on the object and never recomputed at teardown.
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let alloc_bytes = ((1usize << order) * 4096) as u64;

        // The GPU VA reservation covers the requested pages only; the physical
        // allocation stays a power of two (`alloc_bytes`, `BlobObj.size`).
        let va_bytes = (pages as u64) * 4096;
        let obj = NEXT_BO_OBJ.fetch_add(1, Ordering::Relaxed);
        let phys = match pages_alloc(order) {
            Some(p) => p,
            None => { V3D_CREATE_BO_NOMEM.fetch_add(1, Ordering::Relaxed); return Err(DriverError::Errno(12)); }
        };
        // Zeroed, like every other BO this driver hands out. A GPU BO whose
        // contents are whatever the buddy allocator last had there is an
        // information leak across processes, and the one class of bug that
        // looks like a rendering artefact rather than like a security hole.
        // `pages_alloc` clears the whole block.

        let va = match v3d_va_alloc(va_bytes) {
            Some(v) => v,
            None => {
                pages_free(phys, order);
                V3D_CREATE_BO_NOMEM.fetch_add(1, Ordering::Relaxed);
                return Err(DriverError::Errno(12));
            }
        };

        // Real V3D (Pi 5, probed): back the GPU address with PTEs in THIS open's page table
        // (per-client contexts). Inactive (QEMU, stub, failed probe) leaves this path exactly as
        // it was.
        let mut cleaned = 0usize;
        if let Some(v) = crate::v3d_class::registered() {
            // 0 mapped, 1 driver inactive (leave the path as it was), -12 no memory for this
            // client's table (fail closed), < 0 failed.
            let r = (v.map_bo)(open_id, obj, va, phys as u64, va_bytes);
            if r < 0 {
                v3d_va_free(va);
                pages_free(phys, order);
                V3D_CREATE_BO_NOMEM.fetch_add(1, Ordering::Relaxed);
                // ENOMEM for every failure: EINTR would make drmIoctl() retry forever.
                return Err(DriverError::Errno(12));
            }
            if r == 0 { cleaned = va_bytes as usize; }
        }
        // The zeroes were written through the cacheable linear map, but userspace maps the BO
        // uncached: a line still dirty hides them from it (it reads what the last owner left in
        // memory) and may later be written back over its data. `map_bo` cleaned what it mapped;
        // the rest of the block can be mapped by userspace too.
        v3d_cpu_cache_flush(mm::phys_to_virt(phys) as usize + cleaned, alloc_bytes as usize - cleaned);

        // Object then handle, exactly as RESOURCE_CREATE_BLOB does it: the
        // handle IS the object's one initial reference (`BO LIFETIME`).
        BLOB_OBJS.lock().insert(
            obj,
            BlobObj {
                phys,
                order,
                // No host virtio-gpu resource exists behind a v3d BO. This is
                // what keeps `blob_unref` from talking to a device about it.
                res_handle: 0,
                // The ALLOCATED size, not the requested one: `handle_ioctl_mmap`
                // and `blob_map_cache_type` both test containment against it,
                // and a caller that mmaps its whole BO must be inside.
                size: alloc_bytes,
                blob_mem: 0,
                last_fence: 0,
                win_off: 0,
                map_phys: 0,
                map_info: 0,
                refs: 1,
                v3d_va: va,
            },
        );
        let handle = NEXT_BLOB_HANDLE.fetch_add(1, Ordering::Relaxed);
        BLOB_BUFFERS.lock().insert(handle, BlobHandle { obj, owner: open_id, ctx: 0 });

        // handle at offset 8, offset at offset 12. Written after every lock is
        // dropped.
        unsafe {
            (arg as *mut u8).add(8).cast::<u32>().write_unaligned(handle);
            (arg as *mut u8).add(12).cast::<u32>().write_unaligned(va as u32);
        }
        Ok(0)
    }

    /// DRM_IOCTL_V3D_MMAP_BO — `struct drm_v3d_mmap_bo { u32 handle; u32 flags;
    /// u64 offset; }`.
    ///
    /// Despite the name this performs no mapping; it turns a gem handle into the
    /// offset to pass to `mmap()` on the drm fd. That is this driver's existing
    /// token scheme unchanged — the offset IS the guest-physical base, validated
    /// on the way back in by `handle_ioctl_mmap` (0x1007) so a caller cannot map
    /// physical memory this device never handed out.
    ///
    /// The **cacheability** is the part that is not free. `blob_map_cache_type`
    /// answers write-combine for a v3d BO, which propagates through
    /// `servers/drm`'s `MMAP_HINT_UNCACHED` into `sys_mmap`. See the note there
    /// for why CACHED would pass under QEMU and fail on the Pi.
    fn v3d_handle_mmap_bo(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let handle = uread::<u32>(arg)?;
        let flags = unsafe { ptr::read_unaligned((arg as *const u32).add(1)) };
        if flags != 0 { return Err(DriverError::InvalidParameter); }

        let (phys, size) = match blob_lookup(handle, open_id).filter(|b| b.v3d_va != 0 && b.phys != 0) {
            Some(b) => (b.phys as u64, b.size),
            None => match v3d_dumb_va(handle, open_id) {
                Some((_, p, n)) => (p as u64, n),
                None => return Err(DriverError::NotFound),
            },
        };
        let off = crate::drm_offset::offset_for(phys, size).ok_or(DriverError::Unsupported)?;
        unsafe { ((arg as *mut u8).add(8) as *mut u64).write_unaligned(off) };
        Ok(0)
    }

    /// DRM_IOCTL_V3D_GET_BO_OFFSET — `struct drm_v3d_get_bo_offset { u32 handle;
    /// u32 offset; }`.
    ///
    /// The GPU address CREATE_BO already returned. It exists for the handle that
    /// arrived some other way (an import), and Mesa calls it on the BO-cache
    /// path, so it must answer the same value for the life of the handle — which
    /// it does, because the address lives on the object and is released only
    /// when the object dies.
    fn v3d_handle_get_bo_offset(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let handle = uread::<u32>(arg)?;
        let blob = blob_lookup(handle, open_id).filter(|b| b.v3d_va != 0);
        let va = match blob {
            Some(b) => b.v3d_va,
            // A PRIME-imported dumb buffer (v3dv WSI swapchain image).
            None => v3d_dumb_va(handle, open_id).ok_or(DriverError::NotFound)?.0,
        };
        unsafe { (arg as *mut u8).add(4).cast::<u32>().write_unaligned(va as u32) };
        Ok(0)
    }

    /// DRM_IOCTL_V3D_WAIT_BO — `struct drm_v3d_wait_bo { u32 handle; u32 pad;
    /// u64 timeout_ns; }`.
    ///
    /// Waits for the last submission that named this BO. Built on the existing
    /// per-BO `bo_fence` state and the same `SYNCOBJ_FENCES`
    /// SYNCOBJ_WAIT reads, so the two can never disagree about one fence.
    ///
    /// `timeout_ns` is a **RELATIVE** duration here, unlike `drm_syncobj_wait`'s
    /// absolute `timeout_nsec` — upstream v3d runs it through
    /// `nsecs_to_jiffies_timeout`, and it decrements the field by the elapsed
    /// time on the way out so an interrupted caller can re-issue the ioctl and
    /// wait only the remainder. Both behaviours are reproduced; getting the
    /// absolute/relative distinction wrong is a wait that either returns
    /// instantly forever or never returns.
    ///
    /// Timeout is ETIME (`DriverError::Busy`, punned as the syncobj family
    /// already does — `drivers/src/lib.rs` has no `Timeout` variant and is owned
    /// by another lane; the pun is unambiguous because `drm_errno` consults the
    /// v3d table only for v3d ioctls). An unknown handle is EINVAL, matching
    /// upstream's `drm_gem_dma_resv_wait`, not ENOENT.
    fn v3d_handle_wait_bo(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if let Some(v) = crate::v3d_class::ops() { (v.reap)(); }
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let handle = uread::<u32>(arg)?;
        let pad = unsafe { ptr::read_unaligned((arg as *const u32).add(1)) };
        if pad != 0 { return Err(DriverError::InvalidParameter); }
        let timeout_ns = unsafe { ((arg as *const u8).add(8) as *const u64).read_unaligned() };

        // Resolve BEFORE parking, and refuse an unknown handle even when the
        // timeout is zero: a poll of a handle that does not exist is still a
        // bad handle.
        let fence = bo_fence(handle, open_id).ok_or(DriverError::InvalidParameter)?;

        let start_ns = unsafe { arch_monotonic_ns() };
        // Relative -> absolute, then reuse the one deadline converter so the
        // rounding-up rule (never truncate a sub-tick timeout to a busy-poll —
        // the `fb398c7` class) is stated in exactly one place.
        let deadline = if timeout_ns == 0 {
            None
        } else {
            syncobj_deadline_ns(start_ns.saturating_add(timeout_ns).min(i64::MAX as u64) as i64)
        };

        // Registered in the SYNCOBJ waiter count on purpose: that counter is
        // what `syncobj_retire_fence` consults before issuing a wake, and this
        // is a task parked on exactly the fence it retires. A separate counter
        // would mean a retirement that woke syncobj waiters and left BO waiters
        // asleep until the next tick.
        let sleeper = Sleeper::new(&SYNCOBJ_WAITERS);
        let outcome = loop {
            if v3d_fence_done(fence) { break Ok(()); }
            let dl = match deadline {
                None => break Err(DriverError::Busy), // ETIME — pure poll
                Some(d) => d,
            };
            if sched::monotonic_ns() >= dl { break Err(DriverError::Busy); }
            // Upstream sleeps interruptibly and answers -ERESTARTSYS; EINTR is
            // the honest equivalent at this seam, and the deadline written back
            // below is what makes a restart wait only the remainder.
            if wait_interrupted() { break Err(DriverError::Errno(4)); }

            syncobj_park(dl);
            if v3d_fence_done(fence) || sched::monotonic_ns() >= dl || wait_interrupted() {
                sched::block_on_poll_cancel();
                continue;
            }
            sched::block_on_poll_commit();
        };
        drop(sleeper);

        // Decrement the caller's timeout by however long this actually took.
        // Upstream does this on EVERY exit including the error ones, which is
        // why it is here rather than inside the success arm.
        let elapsed = unsafe { arch_monotonic_ns() }.saturating_sub(start_ns);
        let remaining = timeout_ns.saturating_sub(elapsed);
        unsafe { ((arg as *mut u8).add(8) as *mut u64).write_unaligned(remaining) };

        outcome.map(|_| 0usize)
    }

    /// DRM_IOCTL_V3D_SUBMIT_CL — **decode only**.
    ///
    /// Nothing is executed and the command lists are not even read: there is no
    /// V3D core under QEMU and pretending otherwise would be the whole value of
    /// this exercise thrown away. What IS real is everything around the
    /// execution — and that is the half that is expensive to get wrong later:
    ///
    ///   1. every field is validated, in upstream's order, with upstream's errno;
    ///   2. every handle in `bo_handles` must name a BO this open can reach;
    ///   3. `in_sync_bcl` / `in_sync_rcl` resolve through `syncobj_fence`, so a
    ///      stale syncobj handle is ENOENT here rather than a hang later;
    ///   4. a monotonic fence id is allocated and queued for **deferred**
    ///      retirement (see "The stub submit queue"), so the fence is genuinely
    ///      outstanding when this ioctl returns;
    ///   5. `out_sync` gets that fence via `syncobj_attach_fence`, and every BO
    ///      named gets it via `bo_attach_fence`, so WAIT_BO and SYNCOBJ_WAIT
    ///      both see the same one submission.
    ///
    /// DEPENDENCIES ARE SATISFIED BY CONSTRUCTION, not by ignoring them. There
    /// is one queue, ids are monotonic, and retirement is a watermark drained
    /// strictly from the front — so any fence this submission could name as a
    /// dependency is numerically smaller than the one it is about to get, and
    /// therefore retires first. A second queue (TFU, CSD) would break that and
    /// is exactly why neither exists yet.
    fn v3d_handle_submit_cl(&mut self, arg: usize, open_id: u32) -> Result<usize, DriverError> {
        if let Some(v) = crate::v3d_class::ops() {
            return v3d_submit_copied(v, DRM_IOCTL_V3D_SUBMIT_CL, arg, open_id);
        }
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let u32_at = |i: usize| -> u32 { unsafe { ptr::read_unaligned((arg as *const u32).add(i)) } };
        let u64_at = |b: usize| -> u64 { unsafe { ((arg as *const u8).add(b) as *const u64).read_unaligned() } };

        let bcl_start = u32_at(0);
        let bcl_end = u32_at(1);
        let rcl_start = u32_at(2);
        let rcl_end = u32_at(3);
        let in_sync_bcl = u32_at(4);
        let in_sync_rcl = u32_at(5);
        let out_sync = u32_at(6);
        let bo_handles = u64_at(40);
        let bo_handle_count = u32_at(12); // byte offset 48
        let flags = u32_at(13); // byte offset 52
        let perfmon_id = u32_at(14); // byte offset 56
        let pad = u32_at(15); // byte offset 60
        let extensions = u64_at(64);

        if pad != 0 { return Err(DriverError::InvalidParameter); }

        const V3D_SUBMIT_CL_FLUSH_CACHE: u32 = 0x01;
        const V3D_SUBMIT_EXTENSION: u32 = 0x02;
        if flags & !(V3D_SUBMIT_CL_FLUSH_CACHE | V3D_SUBMIT_EXTENSION) != 0 {
            return Err(DriverError::InvalidParameter);
        }
        // We advertise `SUPPORTS_MULTISYNC_EXT = 0`, so no client has any reason
        // to hang an extension chain off this submit and there is no decoder for
        // one. Refusing is what turns "we quietly ignored your wait/signal
        // dependencies" — which would show up as a race, days later — into an
        // error at the call site. Both the flag and a stray pointer are refused,
        // because upstream only walks the chain when the flag is set and a
        // non-zero pointer without it is a caller that thinks otherwise.
        if flags & V3D_SUBMIT_EXTENSION != 0 || extensions != 0 {
            return Err(DriverError::InvalidParameter);
        }
        // `SUPPORTS_PERFMON` is 0, so there are no perfmon ids to find.
        // Upstream answers ENOENT for an id that does not resolve; every id
        // fails to resolve here.
        if perfmon_id != 0 { return Err(DriverError::NotFound); }
        // Upstream validates the CL extents (`v3d_job_init` / the CL bounds
        // checks): an end before its start is a command list of negative length.
        // A zero-length BCL is legal — an RCL-only blit submits exactly that.
        if bcl_end < bcl_start || rcl_end < rcl_start {
            return Err(DriverError::InvalidParameter);
        }

        // USER MEMORY FIRST, LOCKS AFTER — the 82d0cc3 rule. `syncobj_read_handles`
        // is the shared copier and states it; a BO handle array is the same
        // shape as a syncobj handle array and gets the same cap.
        let handles = if bo_handle_count == 0 {
            Vec::new()
        } else {
            syncobj_read_handles(bo_handles, bo_handle_count)?
        };
        // Upstream's `v3d_lookup_bos` fails the whole submit on the first handle
        // that does not resolve, before any of them is fenced. Validate the
        // entire list before attaching anything, so a rejected submit leaves no
        // BO carrying a fence for work that will never run.
        for &h in handles.iter() {
            if !bo_exists(h, open_id) { return Err(DriverError::NotFound); }
        }

        // Dependencies. `Some(0)` is a real answer — the syncobj exists and holds
        // no fence, which is a satisfied dependency — and `None` is "this handle
        // names nothing you can reach", which is ENOENT.
        for h in [in_sync_bcl, in_sync_rcl] {
            if h != 0 && syncobj_fence(h, open_id).is_none() {
                return Err(DriverError::NotFound);
            }
        }
        // Resolve the out-sync BEFORE allocating a fence, so a bad handle costs
        // no fence id and queues no phantom retirement. It is re-resolved by the
        // attach below; the window between is a concurrent DESTROY on another
        // thread, which upstream races the same way and which costs only a fence
        // that retires with nothing listening.
        if out_sync != 0 && syncobj_fence(out_sync, open_id).is_none() {
            return Err(DriverError::NotFound);
        }

        // Everything is valid: take a fence id and queue the deferred retirement.
        let fence = v3d_submit_fence().ok_or(DriverError::Busy)?;

        if out_sync != 0 && !syncobj_attach_fence(out_sync, open_id, fence) {
            return Err(DriverError::NotFound);
        }
        // Upstream attaches the job's fence to every BO the job named, which is
        // what makes WAIT_BO answer about the right work. A handle closed
        // between validation and here returns false, which is benign — a closed
        // BO is one nothing can wait on.
        for &h in handles.iter() {
            bo_attach_fence(h, open_id, fence);
        }

        gdbg("[V3D] SUBMIT_CL fence=");
        gdbg_hex_64(fence);
        gdbg(" bos=");
        gdbg_hex(bo_handle_count);
        gdbg("\n");
        Ok(0)
    }

    /// DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST / _FROM_HOST. These used to ignore
    /// their argument and send a bare TRANSFER header (no box, no resource),
    /// which the host refused, while the ioctl answered 0: Mesa virgl's
    /// `transfer_put`/`transfer_get` (MSAA uploads through a resolve, readbacks
    /// of resources without a staging path) moved no data at all, and the
    /// readback's following WAIT found nothing to wait for. Now, as upstream
    /// (`virtio_gpu_transfer_*_host_ioctl`): resolve the BO, send the 3D
    /// transfer on the caller's context with a fence, and fence the BO so a
    /// later VIRTGPU_WAIT covers the copy.
    fn virtgpu_handle_transfer(&mut self, arg: usize, open_id: u32, to_host: bool) -> Result<usize, DriverError> {
        if arg == 0 { return Err(DriverError::InvalidParameter); }
        let t = unsafe { ::core::ptr::read_volatile(arg as *const drm_virtgpu_3d_transfer) };
        // A virgl RESOURCE_CREATE BO lives in the dumb map (`res_id`), a blob
        // in the blob map (`res_handle`); either may be transferred.
        let res = match blob_lookup(t.bo_handle, open_id) {
            Some(b) => b.res_handle,
            None => dumb_lookup(t.bo_handle, open_id)
                .map(|b| b.res_id)
                .ok_or(DriverError::NotFound)?,
        };
        if res == 0 { return Err(DriverError::InvalidParameter); }
        let ctx = ctx_ensure(open_id);
        if ctx == 0 { return Err(DriverError::InvalidParameter); }
        let fence = {
            let mut guard = crate::vgpu::lock_held();
            let mut gpu = guard.dev().ok_or(DriverError::NotFound)?;
            gpu.transfer_3d(to_host, ctx, res,
                            [t.box_x, t.box_y, t.box_z, t.box_w, t.box_h, t.box_d],
                            t.offset as u64, t.level, t.stride, t.layer_stride)
                .map_err(|_| DriverError::Io)?
        };
        let _ = bo_attach_fence(t.bo_handle, open_id, fence);
        Ok(0)
    }
}

impl Driver for DrmDeviceInterface {
    fn probe(&mut self) -> Result<(), DriverError> {
        self.driver.probe()
    }

    fn handle(&mut self, msg: ipc::Message) -> ipc::Message {
        // Parse DRM ioctl from message
        let cmd = msg.tag as u32;
        let arg = if msg.data.len() >= 8 {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&msg.data[0..8]);
            usize::from_le_bytes(bytes)
        } else {
            0
        };

        // open_id 0: this legacy path is a raw port message with no VFS fd
        // behind it, so it carries no open identity. The 3D arms (CONTEXT_INIT,
        // EXECBUFFER, RESOURCE_CREATE_BLOB) therefore fail here by design.
        // Nothing routes real traffic through it — /dev/dri/card0 goes via
        // VFS_IOCTL in servers/drm.
        match self.handle_ioctl(cmd, arg, 0) {
            Ok(result) => {
                let mut response = ipc::Message::empty();
                response.tag = 0; // Success
                let result_bytes = result.to_le_bytes();
                response.data[0..8].copy_from_slice(&result_bytes);
                response
            },
            Err(_) => {
                let mut response = ipc::Message::empty();
                response.tag = 1; // Error
                response
            },
        }
    }
}

/// DRM-specific dumb buffer structure
#[derive(Debug, Clone)]
pub struct DrmDumbBuffer {
    pub width: u32,
    pub height: u32,
    pub bpp: u32,
    pub pitch: u32,
    pub size: u32,
    pub handle: u32,
    pub mmap_offset: usize,
}

impl DrmDumbBuffer {
    /// Create a dumb buffer for simple framebuffer access
    pub fn create(width: u32, height: u32, bpp: u32, owner: u32) -> Result<Self, DriverError> {
        Self::create_below(width, height, bpp, owner, usize::MAX)
    }

    /// `create` with memory below the physical address `limit` (`usize::MAX` = anywhere).
    pub fn create_below(width: u32, height: u32, bpp: u32, owner: u32, limit: usize) -> Result<Self, DriverError> {
        // Linux `drm_mode_create_dumb`: nothing zero, nothing past 32 bits.
        if width == 0 || height == 0 || bpp == 0 { return Err(DriverError::InvalidParameter); }
        let pitch = width.checked_mul(bpp.div_ceil(8)).ok_or(DriverError::InvalidParameter)?;
        let size = pitch.checked_mul(height).filter(|&s| s <= u32::MAX - 4095).ok_or(DriverError::InvalidParameter)?;

        // Calculate pages and buddy order
        let pages = (size as usize + 4095) / 4096;
        let order = pages.next_power_of_two().trailing_zeros() as usize;

        crate::pci::rdebug("[DRM-IF] Creating dumb buffer ");
        crate::pci::rdebug_hex(width);
        crate::pci::rdebug("x");
        crate::pci::rdebug_hex(height);
        crate::pci::rdebug(" (order ");
        crate::pci::rdebug_hex(order as u32);
        crate::pci::rdebug(")\n");

        // Allocate physical memory for the framebuffer
        // Contiguous, and all of it zero: all of it can be mapped, not only `size` bytes.
        let obj = NEXT_BO_OBJ.fetch_add(1, Ordering::Relaxed);
        let phys_addr = block_alloc(order, limit).map_err(|_| DriverError::Errno(12))?;
        let phys_addr = phys_addr as u64;

        crate::pci::rdebug("[DRM-IF] Allocated at ");
        crate::pci::rdebug_hex_64(phys_addr);
        crate::pci::rdebug("\n");

        let handle = Self::next_handle();
        // `refs: 1` is the gem handle itself; an exported dmabuf fd takes a
        // second (`BO LIFETIME`). `obj` is the lifetime identity the fd
        // remembers — never `handle`, which DESTROY_DUMB retires while the fd
        // is still open.
        DUMB_BUFFERS.lock().insert(
            handle,
            DumbBuf {
                phys: phys_addr as usize,
                order,
                sg: false,
                last_fence: 0,
                obj,
                refs: 1,
                handle_live: true,
                // A dumb buffer's host resource is allocated lazily at ADDFB
                // time (see fb_resource_id), not here.
                res_id: 0,
                owner,
                alias_of: 0,
            },
        );
        
        // mmap_offset for userspace will be the physical address
        // The syscall handler will use this to map the device memory
        let mmap_offset = phys_addr as usize;

        Ok(DrmDumbBuffer {
            width,
            height,
            bpp,
            pitch,
            size,
            handle,
            mmap_offset,
        })
    }

    /// Next gem handle. Drawn from the SAME atomic counter as blob handles:
    /// the two registries are told apart only by which map holds a handle,
    /// and `gem_handle_delete` tries both, so their key spaces must never
    /// meet. The old private counter started at 1 and was a non-atomic
    /// `static mut` read-modify-write (two CPUs could mint one handle twice),
    /// and after 0x4000 dumb/virgl allocations — a virgl client reallocating
    /// per resize gets there — it walked into `NEXT_BLOB_HANDLE`'s range.
    fn next_handle() -> u32 {
        NEXT_BLOB_HANDLE.fetch_add(1, Ordering::Relaxed)
    }
}


/// A registered GPU backend that does its own user access (`user_args`)
/// receives its private-block ioctls with the caller's pointer: the bounce
/// would hand it a kernel address that `sched::uaccess` refuses (the i915
/// iris probe SIGSEGV, lane irisseg). v3d, dispatched ahead of the backend,
/// keeps the bounce.
/// The LeandrOS-private ioctls (0x1001..0x100A, FBIOGET_VSCREENINFO) carry
/// no `_IOC` size/direction, but their handlers read and write a fixed array
/// at `arg` raw: without the bounce that is a SMAP violation (x86_64 panic) /
/// PAN fault. Size in bytes of each one's argument, bounced in and out.
/// 0x1007 (mmap) takes a value, not a pointer.
fn legacy_arg_size(cmd: u32) -> Option<usize> {
    Some(match cmd {
        0x1001 | 0x1003 => 3 * 4, // [width, height, refresh]
        0x1002 => 6 * 4,          // [w, h, format, fb_id, buf, mmap_off]
        0x4600 => 8 * 4,          // first 8 u32 of fb_var_screeninfo
        0x1004 => 4 * 4,          // [fb_id, flags, src_w, src_h]
        0x1005 => 12 * 4,         // plane configuration
        0x1006 => 2 * 4,          // [capability, value_out]
        0x1008 => 8 * 8,          // irq stats
        0x1009 | 0x100A => 8,     // one u64, swapped
        _ => return None,
    })
}

/// Kernel-side `_IOWR` command for each size-tolerant driver ioctl NR, indexed
/// by NR - DRM_COMMAND_BASE: virtgpu, or v3d while its backend is armed (their
/// NRs overlap, `v3d_dispatch` runs first).
const VIRTGPU_CANON: [u32; 12] = [
    0, DRM_IOCTL_VIRTGPU_MAP, DRM_IOCTL_VIRTGPU_EXECBUFFER, DRM_IOCTL_VIRTGPU_GETPARAM,
    DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, DRM_IOCTL_VIRTGPU_RESOURCE_INFO,
    DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST, DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST,
    DRM_IOCTL_VIRTGPU_WAIT, DRM_IOCTL_VIRTGPU_GET_CAPS,
    DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB, DRM_IOCTL_VIRTGPU_CONTEXT_INIT,
];
const V3D_CANON: [u32; 14] = [
    DRM_IOCTL_V3D_SUBMIT_CL, DRM_IOCTL_V3D_WAIT_BO, DRM_IOCTL_V3D_CREATE_BO,
    DRM_IOCTL_V3D_MMAP_BO, DRM_IOCTL_V3D_GET_PARAM, DRM_IOCTL_V3D_GET_BO_OFFSET,
    DRM_IOCTL_V3D_SUBMIT_TFU, DRM_IOCTL_V3D_SUBMIT_CSD, DRM_IOCTL_V3D_PERFMON_CREATE,
    DRM_IOCTL_V3D_PERFMON_DESTROY, DRM_IOCTL_V3D_PERFMON_GET_VALUES,
    DRM_IOCTL_V3D_SUBMIT_CPU, DRM_IOCTL_V3D_PERFMON_GET_COUNTER, DRM_IOCTL_V3D_PERFMON_SET_GLOBAL,
];

/// Pure helper: the canonical cmd for `cmd` out of `table` (NR-indexed from
/// DRM_COMMAND_BASE), only when type, NR and direction match and the size
/// differs. None means "dispatch cmd as is".
fn canon_in(cmd: u32, table: &[u32]) -> Option<u32> {
    let nr = cmd & 0xFF;
    if (cmd >> 8) & 0xFF != 0x64 || nr < DRM_COMMAND_BASE { return None; }
    let c = *table.get((nr - DRM_COMMAND_BASE) as usize)?;
    if c == 0 || c == cmd || (c >> 30) != (cmd >> 30) || (cmd >> 16) & 0x3fff == 0 { return None; }
    Some(c)
}

fn canon_drm_cmd(cmd: u32) -> Option<u32> {
    if v3d_active() { canon_in(cmd, &V3D_CANON) } else if crate::gpu_uapi::backend().is_none() {
        canon_in(cmd, &VIRTGPU_CANON)
    } else { None }
}

fn backend_takes_user_arg(cmd: u32) -> bool {
    let nr = cmd & 0xFF;
    (cmd >> 8) & 0xFF == 0x64
        && (DRM_COMMAND_BASE..0xA0).contains(&nr)
        && !v3d_active()
        && crate::gpu_uapi::backend().map_or(false, |b| b.user_args)
}
