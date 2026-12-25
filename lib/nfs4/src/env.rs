//! What the client needs from the system around it.
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Errno values the engine produces itself.
pub mod errno {
    pub const EPERM: i32 = 1;
    pub const EINTR: i32 = 4;
    pub const EIO: i32 = 5;
    pub const ENOMEM: i32 = 12;
    pub const EACCES: i32 = 13;
    pub const EINVAL: i32 = 22;
    pub const EPROTONOSUPPORT: i32 = 93;
    pub const ETIMEDOUT: i32 = 110;
    pub const ENOTCONN: i32 = 107;
}

/// A byte stream to the server. Any error (or `Ok(0)` from `recv`) makes the connection unusable.
pub trait Conn: Send + Sync {
    /// Send all of `b`. May sleep, at most until `deadline` (monotonic ns).
    fn send(&self, b: &[u8], deadline: u64) -> Result<(), i32>;
    /// Receive at least one byte; 0 = end of the stream. Sleeps until data arrives or `shutdown`.
    fn recv(&self, b: &mut [u8]) -> Result<usize, i32>;
    /// End the connection; a sleeping `send` or `recv` returns. Callable more than once.
    fn shutdown(&self);
}

/// Something to sleep on: `seq` moves whenever the condition may have changed.
pub struct Event { seq: AtomicU64, id: u32 }
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
impl Event {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Event { Event { seq: AtomicU64::new(0), id: NEXT_ID.fetch_add(1, Ordering::Relaxed) } }
    /// Names the event in the system's wake-up table (a reused number only means an extra wake-up).
    pub fn id(&self) -> u32 { self.id }
    /// Read this BEFORE checking the condition, and pass it to `Env::wait`.
    pub fn seq(&self) -> u64 { self.seq.load(Ordering::Acquire) }
    pub fn bump(&self) { self.seq.fetch_add(1, Ordering::AcqRel); }
}

pub trait Env: Send + Sync {
    fn now_ns(&self) -> u64;
    /// Connect to the server. May sleep; bounded by the implementation.
    fn connect(&self) -> Result<Arc<dyn Conn>, i32>;
    /// Sleep until `ev.seq() != seen` or `deadline`; early returns are allowed.
    fn wait(&self, ev: &Event, seen: u64, deadline: u64);
    /// Wake the sleepers of `ev` (the caller bumped it). Called with no lock held.
    fn wake(&self, ev: &Event);
    /// The calling task has been killed: stop waiting. Always false in a service thread.
    fn killed(&self) -> bool;
    /// The calling task is in the exit of a killed process and closes its files: it waits for a server that answers, but not for ever
    /// (`Config::leave_ns`). `killed` is false there. Always false in a service thread.
    fn leaving(&self) -> bool;
    fn spawn(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool;
    fn log(&self, msg: &str);
}

/// Bump and wake.
pub fn signal(env: &dyn Env, ev: &Event) { ev.bump(); env.wake(ev); }
