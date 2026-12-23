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

/// How to wait for an answer. Default: to its end or a signal.
#[derive(Clone, Copy, Default)]
pub struct Wait {
    /// Monotonic ns, 0 = none: ETIMEDOUT when the server stays silent.
    pub deadline: u64,
    /// No signal interrupts it (writeback WRITEs): only the deadline or a dead connection ends it.
    pub nosig: bool,
    /// The server gets the request in any case (RELEASE), also when the caller stops waiting before the server read it.
    pub keep: bool,
}

/// A request that failed with `err` (`-errno`). `left`: the caller went away, but the server has the request and works on it;
/// the nodes held for it now belong to the transport, which gives them back with `FuseFs::answered`.
#[derive(Clone, Copy)]
pub struct Fail { pub err: i32, pub left: bool }
impl From<i32> for Fail { fn from(err: i32) -> Fail { Fail { err, left: false } } }

pub trait FuseTransport: Send + Sync {
    /// Queue a request that wants a reply; returns its unique id. `held`: nodes the caller holds for it (0: none), see [`Fail`].
    /// `how`: as in the `wait` that follows. It may wait already here, when its user has left too many requests behind.
    fn push(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]], held: [u64; 2], how: &Wait) -> Result<u64, i32>;
    /// Park until the reply to `unique` arrived: the body, or why there is none.
    fn wait(&self, unique: u64, c: &Cr, how: &Wait) -> Result<Vec<u8>, Fail>;
    /// Queue a request that gets no reply (FORGET, BATCH_FORGET).
    fn post(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]);
    /// Replies received so far (the daemon is alive and answering while this moves).
    fn replies(&self) -> u64 { 0 }
    /// Answer a notify RETRIEVE: a `NOTIFY_REPLY` request carrying the server's `notify_unique`.
    fn reply_notify(&self, _unique: u64, _nodeid: u64, _parts: &[&[u8]]) {}
    fn init(&self) -> InitInfo;
    fn dead(&self) -> bool;
    /// The mount is going away: DESTROY (bounded wait) and release the connection.
    fn destroy(&self) {}
}

/// The `/dev/fuse` connection `ci` of `CONNS`.
/// `open_id`: the connection generation; a transport never talks to a newer connection that reused the slot.
pub struct DevTransport { pub ci: usize, pub open_id: u32 }

impl FuseTransport for DevTransport {
    fn push(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]], held: [u64; 2], how: &Wait) -> Result<u64, i32> { crate::push_g(self.ci, Some(self.open_id), op, nodeid, c, parts, held, how) }
    fn wait(&self, unique: u64, c: &Cr, how: &Wait) -> Result<Vec<u8>, Fail> { crate::wait_g(self.ci, Some(self.open_id), unique, c, how) }
    fn post(&self, op: u32, nodeid: u64, c: &Cr, parts: &[&[u8]]) { crate::post_g(self.ci, Some(self.open_id), op, nodeid, c, parts) }
    fn replies(&self) -> u64 {
        let mut g = crate::CONNS.lock();
        crate::conn_g(&mut g, self.ci, Some(self.open_id)).map_or(0, |c| c.nreplies)
    }
    fn reply_notify(&self, unique: u64, nodeid: u64, parts: &[&[u8]]) { crate::notify_reply_g(self.ci, Some(self.open_id), unique, nodeid, parts) }
    fn init(&self) -> InitInfo {
        let mut g = crate::CONNS.lock();
        crate::conn_g(&mut g, self.ci, Some(self.open_id)).map_or(InitInfo::default(), |c| c.init)
    }
    #[cfg(feature = "module")]
    fn destroy(&self) { crate::conn_destroy(self.ci, self.open_id) }
    fn dead(&self) -> bool {
        let mut g = crate::CONNS.lock();
        crate::conn_g(&mut g, self.ci, Some(self.open_id)).map_or(true, |c| c.dead)
    }
}
