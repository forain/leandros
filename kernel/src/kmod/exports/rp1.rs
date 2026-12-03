//! kapi exports: RP1 south-bridge interrupt sources (kmodpi M1). RP1 source `n` (Linux `rp1.h`
//! numbering) is wired through MSI-X -> MIP0 -> GIC by `drivers::rp1`. Boards without an RP1
//! answer -19. Handles are kept here so a module can free its source again.
use super::*;
use kmod_abi::KIrqHandler;

#[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
static HELD: spin::Mutex<alloc::vec::Vec<(u16, u32, drivers::irq::IrqHandle)>> = spin::Mutex::new(alloc::vec::Vec::new());

/// Attach `h(ctx)` to RP1 source `n`; `level` re-arms the source after each run. 0 ok, -16 busy,
/// -19 no RP1, -22 bad arguments, -95 unsupported source.
#[no_mangle]
pub extern "C" fn kapi_rp1_irq_request(owner: KmodId, n: u32, level: bool, h: KIrqHandler, ctx: usize) -> i32 {
    if owner.0 == 0 || n >= 64 { return -22; }
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    {
        return match drivers::rp1::request_irq(n, level, irq_handler(h), ctx) {
            Ok(hd) => {
                HELD.lock().push((owner.0, n, hd));
                crate::kmod::registry::note_registration(owner, RegKind::IRQ, n as u64);
                0
            }
            Err(e) => irq_errno(e) as i32,
        };
    }
    #[allow(unreachable_code)]
    { let _ = (level, h, ctx); -19 }
}

/// Detach source `n` that `owner` attached. 0 ok, -19 when it holds no such source.
#[no_mangle]
pub extern "C" fn kapi_rp1_irq_free(owner: KmodId, n: u32) -> i32 {
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    {
        let mut g = HELD.lock();
        let Some(i) = g.iter().position(|e| e.0 == owner.0 && e.1 == n) else { return -19 };
        let (_, _, hd) = g.remove(i);
        drop(g);
        drivers::rp1::free_irq(n, hd);
        return 0;
    }
    #[allow(unreachable_code)]
    { let _ = (owner, n); -19 }
}

/// GIC SPI `intid` with any-CPU (1-of-N) routing, for the `sdhci` module's completion interrupt (Pi 5 only, not tied to
/// the V3D build like `kapi_irq_request_spi`). The module keeps it for good. Line, -16 busy, -19 off the Pi 5 / owner gone,
/// -22 bad arguments (owner 0, intid outside the SPI range 32..1020).
#[no_mangle]
pub extern "C" fn kapi_irq_request_spi_any(owner: KmodId, intid: u32, h: KIrqHandler, ctx: usize) -> i64 {
    if owner.0 == 0 || !(32..1020).contains(&intid) { return -22; }
    #[cfg(all(target_arch = "aarch64", feature = "rpi5"))]
    {
        let (hf, hc) = match crate::kmod::lower::wrap_irq(owner, h, ctx) { Some(x) => x, None => return -19 };
        return match drivers::irq::request_irq(drivers::irq::IrqSource::Line(intid), hf, hc) {
            Ok(hd) => {
                drivers::irq::line_route_any(intid);
                crate::kmod::lower::hold_irq(owner, intid as u64, hd);
                crate::kmod::registry::note_registration(owner, RegKind::IRQ, intid as u64);
                intid as i64
            }
            Err(e) => irq_errno(e),
        };
    }
    #[allow(unreachable_code)]
    { let _ = (h, ctx); -19 }
}
