//! `FuseTransport`: how requests reach a FUSE server and replies come back. `/dev/fuse`
//! ([`DevTransport`]) is the only implementation today; a virtqueue (virtiofs) is the next.
use alloc::vec::Vec;
use crate::Cr;

/// What INIT negotiated (zeroed until the reply arrived).
#[derive(Clone, Copy, Default)]
pub struct InitInfo {
    pub done: bool,
    pub minor: u32,
    /// Offered flags the server accepted.
    pub flags: u32,
    /// Offered flags2 bits the server accepted (only with INIT_EXT).
    pub flags2: u32,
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
    /// `wait` with a deadline (monotonic ns, 0 = none): ETIMEDOUT when the server stays silent.
    fn wait_until(&self, unique: u64, c: &Cr, deadline_ns: u64) -> Result<Vec<u8>, i32> { let _ = deadline_ns; self.wait(unique, c) }
    /// `wait_until` that no signal interrupts (writeback WRITEs): only the deadline or a dead connection ends it.
    fn wait_uninterruptible(&self, unique: u64, c: &Cr, deadline_ns: u64) -> Result<Vec<u8>, i32> { self.wait_until(unique, c, deadline_ns) }
    /// Replies received so far (the daemon is alive and answering while this moves).
    fn replies(&self) -> u64 { 0 }
    /// Answer a notify RETRIEVE: a `NOTIFY_REPLY` request carrying the server's `notify_unique`.
    fn reply_notify(&self, _unique: u64, _nodeid: u64, _parts: &[&[u8]]) {}
    fn init(&self) -> InitInfo;
    fn dead(&self) -> bool;
    /// End the connection now (umount with MNT_FORCE): every waiting call and every later one fails, the daemon reads ENODEV.
    fn abort(&self) {}
    /// The mount is going away: DESTROY (bounded wait) and release the connection.
    fn destroy(&self) {}
}

/// The `/dev/fuse` connection `ci` of `CONNS`.
/// `open_id`: the connection generation; a transport never talks to a newer connection that reused the slot.
pub struct DevTransport { pub ci: usize, pub open_id: u32 }

impl FuseTransport for DevTransport {
    fn push(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) -> Result<u64, i32> { crate::push_g(self.ci, Some(self.open_id), op, nodeid, c, parts) }
    fn wait(&self, unique: u64, c: &Cr) -> Result<Vec<u8>, i32> { crate::wait_g(self.ci, Some(self.open_id), unique, c) }
    fn post(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) { crate::post_g(self.ci, Some(self.open_id), op, nodeid, c, parts) }
    fn wait_until(&self, unique: u64, c: &Cr, deadline_ns: u64) -> Result<Vec<u8>, i32> { crate::wait_dl(self.ci, Some(self.open_id), unique, c, deadline_ns, false) }
    fn wait_uninterruptible(&self, unique: u64, c: &Cr, deadline_ns: u64) -> Result<Vec<u8>, i32> { crate::wait_dl(self.ci, Some(self.open_id), unique, c, deadline_ns, true) }
    fn replies(&self) -> u64 {
        let mut g = crate::CONNS.lock();
        crate::conn_g(&mut g, self.ci, Some(self.open_id)).map_or(0, |c| c.nreplies)
    }
    fn reply_notify(&self, unique: u64, nodeid: u64, parts: &[&[u8]]) { crate::notify_reply_g(self.ci, Some(self.open_id), unique, nodeid, parts) }
    fn init(&self) -> InitInfo {
        let mut g = crate::CONNS.lock();
        crate::conn_g(&mut g, self.ci, Some(self.open_id)).map_or(InitInfo::default(), |c| c.init)
    }
    fn abort(&self) { crate::abort_g(self.ci, self.open_id) }
    #[cfg(feature = "module")]
    fn destroy(&self) { crate::conn_destroy(self.ci, self.open_id) }
    fn dead(&self) -> bool {
        let mut g = crate::CONNS.lock();
        crate::conn_g(&mut g, self.ci, Some(self.open_id)).map_or(true, |c| c.dead)
    }
}
