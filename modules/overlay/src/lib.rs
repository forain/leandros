//! Overlay as a loadable module (`CONFIG_OVERLAY_FS=m`): the same `overlay-server` crate as the built-in
//! type. The kernel keeps `mount(2)` option parsing and the path resolution of every layer (it needs the
//! VFS), and stages the resolved layers; `get_tree` takes them over the `kapi_ovl_stage_*` group, wraps
//! each kernel file system in a `ModFs` (the module-side view of the shim table) and builds the `OvlFs`.
//! The overlay's own page cache is invalidated through `kapi_serve_pc_inval` once the mount is bound.
//! docs/design/fs-module-abi.md.
#![no_std]
extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use fscore::stack::{Layer, NotifyFn, ReadFn, RealFn, RealTarget, RunAs};
use fscore::*;
use kmod_fs::abi::{sys_fsk, KLayer, KOvlStage, KRealTarget, KSb, KRT_INO, OVL_F_LAYER_READ, OVL_F_METACOPY, OVL_F_VOLATILE};
use kmod_fs::kstore::ModKStore;
use kmod_fs::{shim, ModFs};
use kmod_rt::{kerr, kinfo};

kmod_rt::module! { name: "overlay", init: init, exit: exit, alias: ["fs overlay"] }

/// The kernel's sleep and wake-up for the overlay's locks.
struct KernelWaits(ModKStore);
impl overlay_server::Waits for KernelWaits {
    fn critical(&self, on: bool) { filemap::PageStore::critical(&self.0, on) }
    fn wait(&self, cond: &mut dyn FnMut() -> bool) -> bool {
        extern "C" fn ask(c: usize) -> u32 {
            // SAFETY: `c` is the reference below, alive and used by this thread alone until the kernel returns.
            let cond = unsafe { &mut *(c as *mut &mut dyn FnMut() -> bool) };
            cond() as u32
        }
        let mut cond = cond;
        unsafe { sys_fsk::kapi_fs_wait_killable(Some(ask), &mut cond as *mut &mut dyn FnMut() -> bool as usize) != 0 }
    }
    fn killed(&self) -> bool { unsafe { sys_fsk::kapi_fs_dying() != 0 } }
    fn wake(&self) { unsafe { sys_fsk::kapi_fs_wait_wake() } }
}

struct OvlType;
static TYPE: OvlType = OvlType;

/// Frees the kernel's layer context (its read/notify closures) when the last closure over it drops.
struct Ctx(usize, extern "C" fn(usize));
impl Drop for Ctx { fn drop(&mut self) { (self.1)(self.0); } }

fn import(token: u64, idx: u32, seen: &mut Vec<(usize, Arc<dyn Fs>)>) -> R<Layer> {
    let mut k: KLayer = unsafe { core::mem::zeroed() };
    k.size = core::mem::size_of::<KLayer>() as u32;
    let r = unsafe { sys_fsk::kapi_ovl_stage_layer(token, idx, &mut k) };
    if r != 0 { return Err(Errno(-r)); }
    let rel = k.release.ok_or(EIO)?;
    let ctx = Arc::new(Ctx(k.ctx, rel));
    let fs: Arc<dyn Fs> = if k.sb != 0 {
        let f: Arc<dyn Fs> = Arc::new(ModFs::new("layer", KSb { ops: k.ops, sb: k.sb }, None)?);
        seen.push((k.fs_id, f.clone()));
        f
    } else {
        seen.iter().find(|s| s.0 == k.fs_id).map(|s| s.1.clone()).ok_or(EIO)?
    };
    let (rd, nt) = (k.read.ok_or(EIO)?, k.notify.ok_or(EIO)?);
    let c1 = ctx.clone();
    let read: ReadFn = Arc::new(move |i, off, dst, len| {
        let r = rd(c1.0, i.0, off, dst, len);
        if r < 0 { Err(Errno(-r as i32)) } else { Ok(r as usize) }
    });
    let c3 = ctx.clone();
    let c4 = ctx.clone();
    let c2 = ctx;
    let notify: NotifyFn = Arc::new(move |i, n| match n {
        Some(n) => nt(c2.0, i, n.as_ptr(), n.len(), 1),
        None => nt(c2.0, i, core::ptr::null(), 0, 0),
    });
    // `real` exists only when the kernel's KLayer reaches it (size handshake) and offers it for this layer.
    let has_real = k.size as usize >= core::mem::offset_of!(KLayer, real) + core::mem::size_of::<usize>();
    let real: Option<RealFn> = match k.real {
        Some(rl) if has_real => Some(Arc::new(move |i, fh| {
            let mut t = KRealTarget { size: core::mem::size_of::<KRealTarget>() as u32, ..Default::default() };
            (rl(c3.0, i.0, fh.0, &mut t) == 0 && t.kind == KRT_INO).then(|| RealTarget::Ino { port: t.port, sb: SbId(t.sb), ino: t.ino })
        })),
        _ => None,
    };
    // Likewise `run_as`. The closure crosses as a thin pointer to its fat one; the kernel calls it before `ra` returns.
    extern "C" fn tramp(p: usize) { let f = unsafe { &mut *(p as *mut &mut dyn FnMut()) }; f() }
    let has_run = k.size as usize >= core::mem::offset_of!(KLayer, by_path) + core::mem::size_of::<u32>();
    let run_as = match k.run_as {
        Some(ra) if has_run => Some(RunAs { run: Arc::new(move |mut f: &mut dyn FnMut()| ra(c4.0, tramp, &mut f as *mut &mut dyn FnMut() as usize)), always: k.run_always != 0 }),
        _ => None,
    };
    Ok(Layer { fs, root: Ino(k.root), read: Some(read), port: k.port, notify: Some(notify), real, run_as, by_path: has_run && k.by_path != 0 })
}

impl FsType for OvlType {
    fn name(&self) -> &'static str { "overlay" }
    fn flags(&self) -> FsTypeFlags { FsTypeFlags(FsTypeFlags::USERNS_MOUNT) }
    fn params(&self) -> &'static [FsParam] { mountapi::OVERLAY }
    fn get_tree(&self, ctx: &FsContext) -> R<Arc<dyn Fs>> {
        let token: u64 = ctx.params.iter().find(|(k, _)| k == "ovl.stage").and_then(|(_, v)| v.as_deref()).and_then(|v| v.parse().ok()).ok_or(EINVAL)?;
        let mut st: KOvlStage = unsafe { core::mem::zeroed() };
        st.size = core::mem::size_of::<KOvlStage>() as u32;
        let r = unsafe { sys_fsk::kapi_ovl_stage_info(token, &mut st) };
        if r != 0 { return Err(Errno(-r)); }
        let mut seen = Vec::new();
        let mut layers = Vec::new();
        for i in 0..st.nlayers { layers.push(import(token, i, &mut seen)?); }
        let work = if st.has_work != 0 { Some(import(token, st.nlayers, &mut seen)?) } else { None };
        let built = overlay_server::OvlFs::new_for(layers, st.has_upper != 0, st.userxattr != 0, st.cx, work, st.want_ro != 0)?;
        // `st.redir` is 0 from an older kernel (its shorter struct never writes it): default follow, never create. See KOvlStage.
        if st.redir & 8 != 0 { built.set_redirect(st.redir & 1 != 0, st.redir & 2 != 0); }
        built.set_waits(Arc::new(KernelWaits(ModKStore::from_kernel())));
        if st.flags & OVL_F_METACOPY != 0 { built.set_metacopy(true); }
        if st.flags & OVL_F_LAYER_READ != 0 { built.set_layer_read(true); }
        if st.flags & OVL_F_VOLATILE != 0 { built.set_volatile()?; }
        built.set_inval_sb(Arc::new(|sb, ino, off, len| { unsafe { sys_fsk::kapi_serve_pc_inval(sb, ino, off, len); } }));
        built.set_forgot_sb(Arc::new(|sb| { unsafe { sys_fsk::kapi_serve_bump_ns_gen(sb); } }));
        Ok(built)
    }
}

static REG: spin::Mutex<Option<shim::Registration>> = spin::Mutex::new(None);

fn init() -> i32 {
    match shim::register(kmod_rt::owner(), &TYPE) {
        Ok(r) => { *REG.lock() = Some(r); kinfo!("overlay: type registered"); 0 }
        Err(e) => { kerr!("overlay: register failed {}", e); e }
    }
}

fn exit() {
    if let Some(r) = REG.lock().take() {
        match shim::unregister(r) {
            Ok(()) => kinfo!("overlay: type unregistered"),
            Err((e, _)) => kerr!("overlay: unregister failed {}", e),
        }
    }
}
