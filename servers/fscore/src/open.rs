//! Typed result of an open, and the decoder for the legacy reply encodings.
use crate::errno::Errno;
use crate::proto::{DEVNODE_BASE, FIFO_BASE};
use crate::types::{Gen, ObjKey, SbId};

/// Kind of a special (non-regular) object an open resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialKind { Fifo, Sock, Chr, Blk }

/// What an open produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    /// An ordinary open file on mount `mnt` (mount-local file id).
    File { mnt: SbId, fid: u64 },
    /// FIFO/SOCK/CHR/BLK: the VFS owns the object, keyed by `key`; `rdev` for devices.
    Special { kind: SpecialKind, key: ObjKey, rdev: u64 },
    /// Stacking fs (overlay): the open is backed by an inode of another mount.
    Backing { mnt: SbId, ino: u64, gen: Gen },
}

/// Decode a legacy mount-server open reply (`raw`, as returned in data[0..8])
/// for mount `mnt`.
///
/// * `raw >= 0`: a file id.
/// * `raw <= -FIFO_BASE`: FIFO; payload = `gen24 << 32 | ino` (lane/svcfix).
/// * `raw <= -DEVNODE_BASE`: device node; payload = `is_blk << 32 | rdev`.
/// * otherwise a plain `-errno`.
pub fn decode_open_reply(mnt: SbId, raw: i64) -> Result<Opened, Errno> {
    if raw >= 0 {
        return Ok(Opened::File { mnt, fid: raw as u64 });
    }
    if raw <= -FIFO_BASE {
        let v = (-raw - FIFO_BASE) as u64;
        let ino = v & 0xFFFF_FFFF;
        let gen = (v >> 32) as u32;
        return Ok(Opened::Special {
            kind: SpecialKind::Fifo,
            key: ObjKey { sb: mnt, ino: crate::types::Ino(ino), gen: Gen(gen) },
            rdev: 0,
        });
    }
    if raw <= -DEVNODE_BASE {
        let v = (-raw - DEVNODE_BASE) as u64;
        let is_blk = (v >> 32) & 1 != 0;
        return Ok(Opened::Special {
            kind: if is_blk { SpecialKind::Blk } else { SpecialKind::Chr },
            key: ObjKey { sb: mnt, ino: crate::types::Ino(0), gen: Gen(0) },
            rdev: v & 0xFFFF_FFFF,
        });
    }
    Err(Errno::from_neg(raw))
}
