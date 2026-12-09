//! `FuseTransport`: how requests reach a FUSE server and replies come back. `/dev/fuse`
//! ([`DevTransport`]) is the only implementation today; a virtqueue (virtiofs) is the next.
use alloc::vec::Vec;
use crate::ops::Cr;

/// What INIT negotiated (zeroed until the reply arrived).
#[derive(Clone, Copy, Default)]
pub struct InitInfo {
    pub done: bool,
    pub minor: u32,
    /// Offered flags the server accepted.
    pub flags: u32,
    pub max_write: u32,
    pub max_pages: u32,
    pub time_gran: u32,
}

pub trait FuseTransport: Send + Sync {
    /// Queue a request that wants a reply; returns its unique id.
    fn push(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<u64, i32>;
    /// Park until the reply to `unique` arrived: the body, or `-errno`.
    fn wait(&self, unique: u64, c: &Cr) -> Result<Vec<u8>, i32>;
    /// Queue a request that gets no reply (FORGET, BATCH_FORGET).
    fn post(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]);
    fn init(&self) -> InitInfo;
    fn dead(&self) -> bool;
}

/// The `/dev/fuse` connection `ci` of `CONNS`.
pub struct DevTransport { pub ci: usize }

impl FuseTransport for DevTransport {
    fn push(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<u64, i32> { crate::push(self.ci, op, nodeid, c, parts) }
    fn wait(&self, unique: u64, c: &Cr) -> Result<Vec<u8>, i32> { crate::wait(self.ci, unique, c) }
    fn post(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) { crate::post(self.ci, op, nodeid, c, parts) }
    fn init(&self) -> InitInfo {
        let mut g = crate::CONNS.lock();
        crate::conn_mut(&mut g, self.ci).map_or(InitInfo::default(), |c| c.init)
    }
    fn dead(&self) -> bool {
        let mut g = crate::CONNS.lock();
        crate::conn_mut(&mut g, self.ci).map_or(true, |c| c.dead)
    }
}
