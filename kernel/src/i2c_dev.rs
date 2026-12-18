//! `/dev/i2c-N` (char 89:N): the Linux i2c-dev ABI over `drivers::i2c`. One IPC port serves every node (dev_id = N);
//! per-open state (I2C_SLAVE address, PEC, ...) is keyed by the VFS open id. User memory is copied here, the
//! adapter only sees kernel buffers. Lane i2ccore.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use drivers::i2c::{bus, dev};
use ipc::Message;
use sched::uaccess as ua;
use spin::Mutex;

const MAJOR: u32 = 89;
static PORT: AtomicU32 = AtomicU32::new(0);
static OPENS: Mutex<Vec<(u32, u32, dev::OpenState)>> = Mutex::new(Vec::new()); // (open_id, nr, state)

struct Mem;
impl dev::UserMem for Mem {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool { buf.is_empty() || unsafe { ua::copy_from_user(buf.as_mut_ptr(), addr, buf.len()) } == 0 }
    fn write(&self, addr: usize, buf: &[u8]) -> bool { buf.is_empty() || unsafe { ua::copy_to_user(addr, buf.as_ptr(), buf.len()) } == 0 }
}

pub(crate) fn port() -> u32 { PORT.load(Ordering::Acquire) }

fn arg(m: &Message, n: usize) -> u64 { u64::from_le_bytes(m.data[n * 8..n * 8 + 8].try_into().unwrap_or([0; 8])) }
fn reply(v: i64) -> Message { let mut m = Message::empty(); m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes()); m }

fn handle(msg: &Message, _caller: u32, _target: u32) -> Message {
    let nr = arg(msg, 0) as u32;
    let tag = msg.tag;
    if tag == vfs_server::VFS_CLOSE as u64 {
        let oid = arg(msg, 1) as u32;
        OPENS.lock().retain(|o| o.0 != oid);
        return reply(0);
    }
    let oid = arg(msg, 4) as u32;
    if tag == vfs_server::VFS_OPEN as u64 {
        if bus::get(nr).is_none() { return reply(bus::ENODEV as i64); }
        OPENS.lock().push((oid, nr, dev::OpenState::default()));
        return reply(0);
    }
    if tag == vfs_server::VFS_POLL as u64 {
        let mut m = Message::empty();
        m.data[0..8].copy_from_slice(&5u64.to_le_bytes()); // POLLIN | POLLOUT
        return m;
    }
    // The adapter may be gone (module unloaded): the fd stays valid and answers ENODEV.
    let Some(a) = bus::get(nr) else { return reply(bus::ENODEV as i64) };
    let mut st = match OPENS.lock().iter().find(|o| o.0 == oid) { Some(o) => o.2, None => return reply(bus::ENODEV as i64) };
    let r = if tag == vfs_server::VFS_IOCTL as u64 {
        let r = dev::ioctl(&a, &mut st, arg(msg, 1) as u32, arg(msg, 2) as usize, &Mem);
        if let Some(o) = OPENS.lock().iter_mut().find(|o| o.0 == oid) { o.2 = st; }
        r
    } else if tag == vfs_server::VFS_READ as u64 {
        dev::read(&a, &st, arg(msg, 1) as usize, arg(msg, 2) as usize, &Mem)
    } else if tag == vfs_server::VFS_WRITE as u64 {
        dev::write(&a, &st, arg(msg, 1) as usize, arg(msg, 2) as usize, &Mem)
    } else { bus::EINVAL as i64 };
    reply(r)
}

fn node_hook(nr: u32, _name: &str, added: bool) {
    let port = PORT.load(Ordering::Acquire);
    if port == 0 { return; }
    if added {
        let path: &'static str = Box::leak(alloc::format!("/dev/i2c-{}", nr).into_boxed_str());
        vfs_server::register_device_notify_open(path, port, nr, MAJOR, nr);
    } else {
        vfs_server::unregister_device(port, nr);
        OPENS.lock().retain(|o| o.1 != nr);
    }
}

/// Boot: the `/dev/i2c-N` port, `i2c.dev_write`, and (`i2c.stub=1`) the fake SMBus host used by the QEMU test.
pub(crate) fn init() {
    let cmd = crate::boot_cmdline().unwrap_or("");
    let has = |w: &str| cmd.split_ascii_whitespace().any(|t| t == w);
    bus::DEV_WRITE.store(has("i2c.dev_write=1"), Ordering::Relaxed);
    let Some(port) = ipc::port::create(0) else { return };
    if !ipc::port::register_kernel_handler(port, handle) { return; }
    PORT.store(port, Ordering::Release);
    bus::set_node_hook(node_hook);
    if has("i2c.stub=1") {
        match bus::register("SMBus stub adapter", true, 0, Box::new(drivers::i2c::stub::Stub::new())) {
            Ok(nr) => {
                // A kernel-owned address for i2ctest's EBUSY cases (owner 0 = built-in).
                if let Some(a) = bus::get(nr) { let _ = a.client_register(0x21, 0, "stub-client", None); }
                crate::serial_print_str(&alloc::format!("[I2C] stub adapter is i2c-{}\n", nr))
            }
            Err(e) => crate::serial_print_str(&alloc::format!("[I2C] stub adapter failed {}\n", e)),
        }
    }
}
