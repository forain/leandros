//! ONC RPC version 2 (RFC 5531) call and reply headers, record marking and AUTH_SYS.
use crate::env::errno::*;
use crate::xdr::{Dec, Enc};

pub const NFS_PROGRAM: u32 = 100_003;
const NFS_V4: u32 = 4;
const PROC_COMPOUND: u32 = 1;
/// The most supplementary groups AUTH_SYS can carry; Linux drops the rest as well.
pub const MAX_GROUPS: usize = 16;
/// Last-fragment bit of a record mark.
pub const LAST_FRAG: u32 = 1 << 31;

/// Who a request is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Cred { pub uid: u32, pub gid: u32, n: u8, groups: [u32; MAX_GROUPS] }
impl Cred {
    pub const ROOT: Cred = Cred { uid: 0, gid: 0, n: 0, groups: [0; MAX_GROUPS] };
    pub fn new(uid: u32, gid: u32, groups: &[u32]) -> Cred {
        let mut c = Cred { uid, gid, n: groups.len().min(MAX_GROUPS) as u8, groups: [0; MAX_GROUPS] };
        c.groups[..c.n as usize].copy_from_slice(&groups[..c.n as usize]);
        c
    }
    pub fn groups(&self) -> &[u32] { &self.groups[..self.n as usize] }
}

/// Record mark (filled in by `finish`), call header, AUTH_SYS credential and null verifier. Returns nothing: the body follows.
pub fn call_header(e: &mut Enc, xid: u32, cred: &Cred, machine: &[u8]) {
    e.u32(0);
    e.u32(xid);
    for v in [0, 2, NFS_PROGRAM, NFS_V4, PROC_COMPOUND] { e.u32(v); }
    e.u32(1); // AUTH_SYS
    let at = e.len();
    e.u32(0);
    e.u32(0); // stamp
    e.opaque(&machine[..machine.len().min(255)]);
    e.u32(cred.uid);
    e.u32(cred.gid);
    e.u32(cred.groups().len() as u32);
    for g in cred.groups() { e.u32(*g); }
    e.patch(at, (e.len() - at - 4) as u32);
    e.u32(0); // AUTH_NONE verifier
    e.u32(0);
}

/// Close the record (one fragment).
pub fn finish(e: &mut Enc) { let n = e.len().saturating_sub(4) as u32; e.patch(0, n | LAST_FRAG); }

/// Check a reply header; the decoder is left at the procedure's results. The error is an errno.
pub fn reply_header(d: &mut Dec, xid: u32) -> Result<(), i32> {
    fn bad<T>(_: T) -> i32 { EIO }
    if d.u32().map_err(bad)? != xid || d.u32().map_err(bad)? != 1 { return Err(EIO); }
    if d.u32().map_err(bad)? != 0 {
        // MSG_DENIED: AUTH_ERROR (the server refuses AUTH_SYS or this port) or RPC_MISMATCH.
        return Err(if d.u32().map_err(bad)? == 1 { EACCES } else { EPROTONOSUPPORT });
    }
    d.u32().map_err(bad)?;
    d.opaque(400).map_err(bad)?;
    match d.u32().map_err(bad)? {
        0 => Ok(()),
        1..=3 => Err(EPROTONOSUPPORT), // PROG_UNAVAIL, PROG_MISMATCH, PROC_UNAVAIL
        _ => Err(EIO),
    }
}
