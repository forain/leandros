//! Module registry and owner tags. Entries live as long as the module: an unload, or a failed init whose
//! registrations were all taken back, drops it (and a load can be tried again); any other failed init stays `Failed`.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering};
use kmod_abi::{KmodId, RegKind};
use spin::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State { Coming, Live, Failed, Going, Zombie }

#[derive(Clone, Copy)]
pub struct ModInfo {
    pub id: KmodId,
    pub name: [u8; 32],
    pub base: usize,
    pub size: usize,
    pub state: State,
    pub regs: u32,
    /// Header `exit` VA (0 = none) and whether the image was built unloadable.
    pub exit: usize,
    pub unloadable: bool,
}

static ENTRIES: Mutex<Vec<ModInfo>> = Mutex::new(Vec::new());
static REGS: Mutex<Vec<(KmodId, RegKind, u64)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU16 = AtomicU16::new(1);

fn name_eq(a: &[u8; 32], b: &[u8; 32]) -> bool { a == b }

/// Insert a `Coming` entry. None if the name is taken or the id space is exhausted.
pub fn add(name: [u8; 32], base: usize, size: usize, exit: usize, unloadable: bool) -> Option<KmodId> {
    let mut e = ENTRIES.lock();
    if e.iter().any(|m| name_eq(&m.name, &name)) { return None; }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    if id == 0 || id == u16::MAX { return None; }
    let id = KmodId(id);
    e.push(ModInfo { id, name, base, size, state: State::Coming, regs: 0, exit, unloadable });
    vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::MODULE);
    Some(id)
}

pub fn find_by_name(name: &[u8; 32]) -> Option<ModInfo> { ENTRIES.lock().iter().find(|m| name_eq(&m.name, name)).copied() }

/// Atomically Live -> Going. Err(state) when the module is in any other state.
pub fn begin_unload(id: KmodId) -> Result<(), State> {
    let mut e = ENTRIES.lock();
    match e.iter_mut().find(|m| m.id == id) {
        Some(m) if m.state == State::Live => { m.state = State::Going; Ok(()) }
        Some(m) => Err(m.state),
        None => Err(State::Failed),
    }
}

/// Pages (va, phys) of a loaded image, kept for the slot free.
static PAGES: Mutex<Vec<(KmodId, Vec<(usize, usize)>)>> = Mutex::new(Vec::new());
pub fn set_pages(id: KmodId, p: Vec<(usize, usize)>) { PAGES.lock().push((id, p)); }
pub fn take_pages(id: KmodId) -> Vec<(usize, usize)> {
    let mut g = PAGES.lock();
    match g.iter().position(|x| x.0 == id) { Some(i) => g.remove(i).1, None => Vec::new() }
}

/// Drop one registration record the module released itself (`owner` already normalised by the caller).
pub fn drop_registration(owner: KmodId, kind: RegKind, handle: u64) {
    let mut r = REGS.lock();
    if let Some(i) = r.iter().position(|x| x.0 == owner && x.1 == kind && x.2 == handle) { r.remove(i); }
}

/// Drop every remaining registration record of a generation (their gates are closed for good).
pub fn forget_regs(id: KmodId) { REGS.lock().retain(|r| r.0 != id); }

/// Kinds left behind that are not gated: nothing may be freed while one exists.
pub fn ungated_left(id: KmodId) -> usize {
    REGS.lock().iter().filter(|r| r.0 == id && r.1 != RegKind::KTHREAD && r.1 != RegKind::TICK).count()
}

pub fn set_state(id: KmodId, s: State) {
    vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::MODULE);
    if let Some(m) = ENTRIES.lock().iter_mut().find(|m| m.id == id) { m.state = s; }
}

/// Drop an entry and its (empty) registration set.
pub fn remove(id: KmodId) {
    super::exports::owner_caches_unbind(id);
    vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::MODULE);
    ENTRIES.lock().retain(|m| m.id != id);
    REGS.lock().retain(|r| r.0 != id);
}

pub fn registrations_of_kind(id: KmodId, k: RegKind) -> usize { REGS.lock().iter().filter(|r| r.0 == id && r.1 == k).count() }

/// True when `owner` holds registration `handle` of `kind`.
pub fn owns(owner: KmodId, kind: RegKind, handle: u64) -> bool {
    REGS.lock().iter().any(|r| r.0 == owner && r.1 == kind && r.2 == handle)
}

pub fn reg_count(id: KmodId) -> usize { REGS.lock().iter().filter(|r| r.0 == id).count() }

pub fn name_of(id: KmodId) -> [u8; 32] {
    ENTRIES.lock().iter().find(|m| m.id == id).map_or([0; 32], |m| m.name)
}

/// Lock-free "is this caller module X" check for kapis that run in IRQ / tick context, where `name_of`
/// (a plain `ENTRIES` lock) is not allowed. `bind` runs in process context (name check, once); `is` is one
/// atomic load. `registry::remove` calls `unbind` before the entry goes away; KmodIds are never reused (gate D1),
/// so a cleared cache cannot match a later, different module.
#[cfg(any(feature = "mod-kvm", feature = "mod-virtio-gpu"))]
pub struct OwnerCache { id: AtomicU16, name: &'static str }

#[cfg(any(feature = "mod-kvm", feature = "mod-virtio-gpu"))]
impl OwnerCache {
    pub const fn new(name: &'static str) -> Self { Self { id: AtomicU16::new(0), name } }
    /// Process context only. True when `owner` (normalised through the running generation) is the module `name`.
    pub fn bind(&self, owner: KmodId) -> bool {
        let id = super::gate::owner(owner);
        if id.0 == 0 { return false; }
        if self.id.load(Ordering::Acquire) == id.0 { return true; }
        let nm = name_of(id);
        if super::name_str(&nm) != self.name { return false; }
        let _ = self.id.compare_exchange(0, id.0, Ordering::AcqRel, Ordering::Acquire);
        self.id.load(Ordering::Acquire) == id.0
    }
    /// Lock-free, IRQ-safe: false until `bind` succeeded for this module.
    pub fn is(&self, owner: KmodId) -> bool {
        let c = self.id.load(Ordering::Acquire);
        c != 0 && super::gate::owner(owner).0 == c
    }
    pub fn unbind(&self, id: KmodId) { let _ = self.id.compare_exchange(id.0, 0, Ordering::AcqRel, Ordering::Acquire); }
}

pub fn for_each(f: &mut dyn FnMut(&ModInfo)) {
    let snap: Vec<ModInfo> = {
        let regs = REGS.lock();
        ENTRIES.lock().iter().map(|m| {
            let mut m = *m;
            m.regs = regs.iter().filter(|r| r.0 == m.id).count() as u32;
            m
        }).collect()
    };
    for m in &snap { f(m); }
}

/// Record that `owner` registered `handle` of `kind` (consumer lanes call this).
pub fn note_registration(owner: KmodId, kind: RegKind, handle: u64) {
    let owner = super::gate::owner(owner);
    REGS.lock().push((owner, kind, handle));
}

pub fn registrations(owner: KmodId, f: &mut dyn FnMut(RegKind, u64)) {
    let snap: Vec<(RegKind, u64)> = REGS.lock().iter().filter(|r| r.0 == owner).map(|r| (r.1, r.2)).collect();
    for (k, h) in snap { f(k, h); }
}

/// A thread's body runs inside the Lower gate: tell the module's threads to stop and wait until all of them have left its
/// code. One wait for all, however many there are. A thread that has not started yet finds the gate closed. After an unload
/// the gate is closed and empty already. False = a thread did not stop in time (or there is no gate to tell).
fn stop_threads(owner: KmodId) -> bool {
    let Some(g) = super::gate::get(owner) else { return false };
    g.stopping.store(true, core::sync::atomic::Ordering::SeqCst);
    g.close_and_drain(super::gate::Class::Lower, 5000)
}

/// Release one registration whose callback can be taken back. False = the kind has no unregister
/// path (the permanent tables): the slot must then stay mapped. Threads are ended before, by [`release_all`].
fn release_one(owner: KmodId, kind: RegKind, handle: u64) -> bool {
    match kind {
        RegKind::TICK => {
            // kmod.leaktick=1 (test knob): leave the registration behind as a dead gated stub.
            if super::autoload::opt("kmod.leaktick") == Some("1") { return true; }
            usb::class::tick_unregister_owner(owner); true
        }
        RegKind::PM => { super::exports::pm_unregister_owner(owner); true }
        RegKind::BACKLIGHT => { super::exports::backlight_unregister_owner(owner); true }
        RegKind::PLAT => { super::exports::plat_unregister_owner(owner); true }
        RegKind::DMAQ => { super::exports::dma_quiesce_unregister_owner(owner); true }
        RegKind::V4L2 => { crate::syscall::v4l2::unregister_camera(handle as usize); true }
        RegKind::IRQ => super::lower::release_irq(owner, handle),
        RegKind::KTHREAD => true, // `release_all` has waited for them
        RegKind::HRTIMER => super::lower::release_hrtimer(handle),
        RegKind::HWRNG => super::exports::hwrng_release(handle),
        RegKind::USB_CLASS => true, // torn down by `pre_exit`; the record is leaked (a snapshot may still point at it)
        RegKind::BLK => { drivers::blkdev::remove_disk(handle as usize); true }
        RegKind::INPUT => super::exports::input_release(handle),
        RegKind::SND => super::exports::snd_release(),
        // Idempotent: a normal unload already removed the netif in unbind_upper.
        RegKind::NETDEV => { super::exports::netdev_unregister(handle); true }
        RegKind::V3D => { drivers::v3d_class::unregister(); true }
        RegKind::HEVC => false, // permanent: the table is never withdrawn, so the pages behind it must stay (as KVM)
        RegKind::VIRTIO_GPU => false, // permanent: the ops table is never withdrawn, so the pages behind it must stay (as KVM)
        RegKind::KVM => false, // permanent: never released; the slot is leaked and the module stays Failed
        RegKind::WIFI_STACK => false, // permanent: the class table is never withdrawn, so the pages behind it must stay (as KVM)
        RegKind::THERMAL => super::exports::thermal_release(owner, handle),
        RegKind::THERMAL_CLASS => false, // permanent: the thermal core is never withdrawn, so the pages behind it must stay (as KVM)
        RegKind::ACPI_NOTIFY => super::exports::acpi_notify_release(handle),
        RegKind::POWERCAP => super::exports::powercap_release(handle),
        RegKind::WORKQ => { super::exports::wq_release(handle); true }
        RegKind::FBHOLD => { super::exports::fbhold_release(owner, handle); true }
        RegKind::GPUHOOK => { super::exports::gpuhook_release(owner); true }
        RegKind::BRINGUP => true,
        RegKind::FSTYPE => super::exports::fs_release(handle),
        RegKind::CHRDEV => super::exports::chrdev_release(handle),
        RegKind::PARAM => { super::exports::param_release(handle); true }
        RegKind::SHRINKER => { super::exports::shrinker_release(handle); true }
        RegKind::I2C => { super::exports::i2c_release_owner(owner); true }
        // Reserved (no claim group yet): nothing to take back.
        RegKind::BDEV => true,
        _ => false,
    }
}

/// D6/D9: why `id` cannot unload, evaluated AFTER the Upper gate drained (so no open, probe or I/O
/// of this generation is in flight). Open /dev/video*, mounted block devices and DRM pin the module;
/// netdev, input, hwrng and USB class detach instead.
pub fn busy_reason(id: KmodId) -> Option<&'static str> {
    let recs: Vec<(RegKind, u64)> = REGS.lock().iter().filter(|r| r.0 == id).map(|r| (r.1, r.2)).collect();
    super::log(&alloc::format!("[kmod] busy_reason id {} regs {}\n", id.0, recs.len()));
    for (k, h) in recs {
        match k {
            RegKind::V4L2 => { if crate::syscall::v4l2::open_by(id) { return Some("camera open"); } }
            RegKind::BLK => {
                let paths = drivers::blkdev::family_paths(h as usize);
                let r = vfs_server::block_family_busy(&paths);
                super::log(&alloc::format!("[kmod] busy check blk handle {} paths {:?} -> {:?}\n", h, paths, r));
                if let Some(why) = r { return Some(why); }
                // A mount that left the mount table still writes: a detached one until its last file goes, any other until its
                // unmount is through.
                if drivers::blkdev::family_ids(h as usize).into_iter().any(|d| crate::f2fsfs::dev_mounted(d) || crate::fstype::dev_mounted(d)) {
                    return Some("detached mount");
                }
            }
            RegKind::SND => { if super::exports::snd_busy() { return Some("sound open"); } }
            RegKind::DRM | RegKind::KMS => return Some("display in use"),
            RegKind::V3D => return Some("gpu in use"),
            RegKind::HEVC => return Some("video decoder registered"),
            RegKind::WIFI_STACK => return Some("wifi stack registered"),
            RegKind::THERMAL_CLASS => return Some("thermal core registered"),
            RegKind::VIRTIO_GPU => return Some("virtio-gpu in use"),
            RegKind::KVM => return Some("kvm in use"),
            RegKind::BRINGUP => return Some("gpu bring-up in progress"),
            RegKind::FSTYPE => { if super::exports::fs_busy(id, h) { return Some("filesystem in use"); } }
            RegKind::CHRDEV => { if super::exports::chrdev_busy(h) { return Some("device in use"); } }
            _ => {}
        }
    }
    None
}

/// Runs on the exit thread right before the module's `exit()`: take back what needs the module's own code.
pub fn pre_exit(id: KmodId) {
    let recs: Vec<(RegKind, u64)> = REGS.lock().iter().filter(|r| r.0 == id).map(|r| (r.1, r.2)).collect();
    for (k, h) in recs {
        if k == RegKind::USB_CLASS { super::exports::usb_class_teardown(h); }
        // The sound backend must be unreachable before exit() frees its DMA (pipewire's tick would write into it).
        if k == RegKind::SND { super::exports::snd_release(); }
    }
}

/// A refused unload reopened the Upper gate: replay what arrived while it was closed.
pub fn reopened(id: KmodId) {
    let recs: Vec<(RegKind, u64)> = REGS.lock().iter().filter(|r| r.0 == id).map(|r| (r.1, r.2)).collect();
    for (k, h) in recs { if k == RegKind::USB_CLASS { super::exports::usb_class_reopened(h); } }
}

/// Unload step 2: the module's netifs are removed (the net daemon tears their stacks down before this returns).
pub fn unbind_upper(owner: KmodId) {
    let recs: Vec<(RegKind, u64)> = REGS.lock().iter().filter(|r| r.0 == owner).map(|r| (r.1, r.2)).collect();
    for (k, h) in recs { if k == RegKind::NETDEV { super::exports::netdev_unregister(h); } }
}

/// Failed init, and the rest of an unload: unregister every registration that can be taken back, dropping its record.
/// Threads go first, as in `sys_delete_module`: an object a thread uses must not be taken from under it. When a thread does
/// not stop, everything it may use stays; only the module's devices are silenced and its interrupts given back.
/// True when no record is left, i.e. nothing can call into the module and its slot may be freed.
pub fn release_all(owner: KmodId) -> bool {
    if registrations_of_kind(owner, RegKind::KTHREAD) != 0 {
        unbind_upper(owner);
        if !stop_threads(owner) {
            super::lower::quiesce_pci(owner);
            release_kinds(owner, |k| k == RegKind::IRQ);
            return false;
        }
        REGS.lock().retain(|r| !(r.0 == owner && r.1 == RegKind::KTHREAD));
    }
    release_kinds(owner, |_| true);
    reg_count(owner) == 0
}

/// Release the registrations of the kinds `wanted`, in the order they were made.
fn release_kinds(owner: KmodId, wanted: impl Fn(RegKind) -> bool) {
    let recs: Vec<(RegKind, u64)> = REGS.lock().iter().filter(|r| r.0 == owner && wanted(r.1)).map(|r| (r.1, r.2)).collect();
    for (k, h) in recs {
        if release_one(owner, k, h) {
            let mut r = REGS.lock();
            if let Some(i) = r.iter().position(|x| x.0 == owner && x.1 == k && x.2 == h) { r.remove(i); }
        }
    }
}

/// D9 last gate for file-system types: a lookup bypasses the Upper gate and could pin a type between the busy check and the
/// module's `exit()`. All types of the module are hidden from lookups, or none and the answer is false (busy).
pub fn seal_types(id: KmodId) -> bool {
    let ok = types_of(id).into_iter().all(super::exports::fs_seal);
    if !ok { unseal_types(id); }
    ok
}
pub fn unseal_types(id: KmodId) { for h in types_of(id) { super::exports::fs_unseal(h); } }
fn types_of(id: KmodId) -> Vec<u64> { REGS.lock().iter().filter(|r| r.0 == id && r.1 == RegKind::FSTYPE).map(|r| r.2).collect() }

/// D9 last gate: after the Upper drain, stop new /dev/pipewire opens and re-check that none slipped in.
/// False = busy (the caller backs out as for busy_reason). Sound opens bypass the Upper gate, so this is
/// the sound equivalent of the closed-gate re-check.
pub fn seal_sound(id: KmodId) -> bool {
    let has = REGS.lock().iter().any(|r| r.0 == id && r.1 == RegKind::SND);
    !has || super::exports::snd_seal()
}
pub fn unseal_sound() { super::exports::snd_unseal(); }
