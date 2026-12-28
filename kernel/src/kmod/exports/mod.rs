//! Core kapi v1: the symbols a module may import. Each is `#[no_mangle] extern "C"`
//! and listed in `.ksymtab` (kept by the linker scripts, bounded by
//! `__ksymtab_start/_end`). Subsystem exports are appended by their lanes.

use core::alloc::Layout;
use core::sync::atomic::{AtomicU16, AtomicU32, AtomicUsize, Ordering};
use kmod_abi::{sys, KSym, KmodCtx, KmodId, RegKind, KMOD_ABI_VERSION};

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::AtomicU64;
use kmod_abi::{BUS_USB, KIrqHandler, KNetifOps, KSndOps, KPciDev, KUsbDetachFn, KUsbIf, KUsbProbeFn, KmodDevId, KNET_WIFI};

fn log(s: &str) { drivers::pci::serial_debug(s); }

unsafe fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if p.is_null() || n == 0 { &[] } else { core::slice::from_raw_parts(p, n) }
}


mod common;
pub(crate) fn virt_to_phys_for_test(va: usize) -> u64 { common::kapi_virt_to_phys(va) }
mod core_;
mod pci;
mod irq;
mod net;
mod snd;
mod pm;
mod v4l2;
mod usbfn;
mod hci;
mod blk;
mod fs;
mod fsk;
mod input;
mod wifi;
mod thermal;
mod param;
mod powercap;
mod acpi;
mod smn;
mod drm;
mod gfx;
mod plat;
mod dma40;
mod rp1;
mod pi5pins;
mod v3d;
mod nvrm;
mod vgpu;
mod kvm;
mod msr;
mod i2c;

/// Registry hook: forget cached owner ids of a module that is being removed.
pub(crate) fn owner_caches_unbind(id: KmodId) { vgpu::unbind_owner(id); kvm::unbind_owner(id); }

pub use pci::*;
pub use usbfn::{usb_class_teardown, usb_class_reopened};
pub use irq::*;
pub use net::*;
pub use snd::*;
pub use pm::*;
pub use blk::*;
pub use fs::*;
pub use fsk::*;
pub use input::*;
pub use wifi::*;
pub use thermal::*;
pub use acpi::*;
pub use smn::*;
pub use drm::*;
pub use gfx::*;
pub use plat::*;
pub use dma40::*;
pub use rp1::*;
pub use pi5pins::*;
pub use v3d::*;
pub use nvrm::*;
pub use vgpu::*;
pub use v4l2::*;
pub use i2c::*;
pub use usbfn::*;
#[cfg(target_arch = "x86_64")]
pub use msr::*;
pub use param::*;
pub use powercap::*;
pub use hci::*;
pub use core_::*;
pub use common::*;

// Compile-time signature check against kmod_abi::sys.
const _: sys::AbiVersionFn = kapi_abi_version;
const _: sys::LogFn = kapi_log;
const _: sys::PanicFn = kapi_panic;
const _: sys::AllocFn = kapi_alloc;
const _: sys::DeallocFn = kapi_dealloc;
const _: sys::ReallocFn = kapi_realloc;
const _: sys::CmdlineFn = kapi_cmdline;
const _: sys::MonotonicFn = kapi_monotonic_ns;
const _: sys::SleepFn = kapi_msleep;
const _: sys::SleepFn = kapi_udelay;
const _: sys::SpinHeldFn = kapi_spin_held;
const _: sys::SpinHeldCountFn = kapi_spin_held_count;
const _: sys::KthreadSpawnFn = kapi_kthread_spawn;
const _: sys::KtestPingFn = kapi_ktest_ping;
const _: sys::PciFindFn = kapi_pci_find;
const _: sys::PciCfgReadFn = kapi_pci_cfg_read;
const _: sys::PciCfgWriteFn = kapi_pci_cfg_write;
const _: sys::MapDeviceFn = kapi_map_device;
const _: sys::PhysToVirtFn = kapi_phys_to_virt;
const _: sys::PageAllocFn = kapi_page_alloc;
const _: sys::PageFreeFn = kapi_page_free;
const _: sys::HwrngRegisterFn = kapi_hwrng_register;
const _: sys::PciEnableFn = kapi_pci_enable;
const _: sys::PciFindCapFn = kapi_pci_find_cap;
const _: sys::IrqRequestMsiFn = kapi_irq_request_msi;
const _: sys::IrqRequestLineFn = kapi_irq_request_line;
const _: sys::WaitNewFn = kapi_wait_new;
const _: sys::WaitTimeoutFn = kapi_wait_timeout;
const _: sys::WaitNotifyFn = kapi_wait_notify;
const _: sys::NetdevRegisterFn = kapi_netdev_register;
const _: sys::NetdevSetRxAllFn = kapi_netdev_set_rx_all;
const _: sys::NetdevKickFn = kapi_netdev_kick;
const _: sys::SndRegisterFn = kapi_snd_register;
const _: sys::NetdevKickFn = kapi_netdev_kick_from_irq;
const _: sys::PmRegisterFn = kapi_pm_register;
const _: sys::PmRegister2Fn = kapi_pm_register2;
const _: sys::CanSleepFn = kapi_fatal_signal_pending;
const _: sys::VirtToPhysFn = kapi_virt_to_phys;
const _: sys::CanSleepFn = kapi_can_sleep;
const _: sys::YieldFn = kapi_must_finish_begin;
const _: sys::YieldFn = kapi_must_finish_end;
const _: sys::SleepUntilFn = kapi_sleep_until;
const _: sys::YieldFn = kapi_yield;
const _: sys::CanSleepFn = kapi_irqs_masked;
const _: kmod_abi::blk::sys_blk::BlkRegisterFn = kapi_blk_register;
const _: kmod_abi::blk::sys_blk::BlkRemoveFn = kapi_blk_remove;
const _: kmod_fs::abi::FsRegisterFn = kapi_fs_register;
const _: kmod_fs::abi::FsUnregisterFn = kapi_fs_unregister;
const _: kmod_fs::abi::FsAbiFn = kapi_fs_abi;
const _: kmod_fs::abi::BlkRawReadFn = kapi_blk_raw_read;
const _: kmod_fs::abi::BlkInfoFn = kapi_blk_info;
const _: kmod_fs::abi::BlkPathFn = kapi_blk_path;
const _: kmod_fs::abi::FreeBytesFn = kapi_free_bytes;
const _: kmod_fs::abi::BlkFenceOwnFn = kapi_blk_fence_own;
const _: kmod_fs::abi::BlkFenceReleaseFn = kapi_blk_fence_release;
const _: kmod_fs::abi::BlkWriteFn = kapi_blk_write;
const _: kmod_fs::abi::BlkWriteFlagsFn = kapi_blk_write_flags;
const _: kmod_fs::abi::BlkWriteBatchFn = kapi_blk_write_batch;
const _: kmod_fs::abi::BlkCapsFn = kapi_blk_caps;
const _: kmod_fs::abi::BlkDiscardInfoFn = kapi_blk_discard_info;
const _: kmod_fs::abi::BlkDiscardFn = kapi_blk_discard;
const _: kmod_fs::abi::BlkFlushFn = kapi_blk_flush;
const _: kmod_fs::abi::NofailNewFn = kapi_nofail_new;
const _: kmod_fs::abi::NofailFreeFn = kapi_nofail_free;
const _: kmod_fs::abi::NofailRefillFn = kapi_nofail_refill;
const _: kmod_fs::abi::NofailCoalesceFn = kapi_nofail_coalesce;
const _: kmod_fs::abi::NofailStateFn = kapi_nofail_state;
const _: kmod_fs::abi::NofailEnterFn = kapi_nofail_enter;
const _: kmod_fs::abi::NofailFreeFn = kapi_nofail_exit;
const _: kmod_fs::abi::ServeWriteCachedFn = kapi_serve_write_cached;
const _: kmod_fs::abi::ServeResizeCachedFn = kapi_serve_resize_cached;
const _: kmod_fs::abi::KstoreOpsFn = kapi_kstore_ops;
const _: kmod_fs::abi::UserPagesPinFn = kapi_user_pages_pin;
const _: kmod_fs::abi::UserPagesUnpinFn = kapi_user_pages_unpin;
const _: kmod_fs::abi::ShrinkerRegisterFn = kapi_shrinker_register;
const _: kmod_fs::abi::ShrinkerUnregisterFn = kapi_shrinker_unregister;
const _: kmod_fs::abi::IolockNewFn = kapi_iolock_new;
const _: kmod_fs::abi::IolockFreeFn = kapi_iolock_free;
const _: kmod_fs::abi::IolockLockFn = kapi_iolock_lock;
const _: kmod_fs::abi::IolockUnlockFn = kapi_iolock_unlock;
const _: kmod_fs::abi::IolockStatFn = kapi_iolock_stat;
const _: kmod_fs::abi::CopyRawFn = kapi_copy_raw;
const _: kmod_fs::abi::PollWakeFn = kapi_poll_wake;
const _: kmod_fs::abi::PollPrepareFn = kapi_poll_prepare_until;
const _: kmod_fs::abi::PollWakeFn = kapi_poll_commit;
const _: kmod_fs::abi::PollWakeFn = kapi_poll_cancel;
const _: kmod_fs::abi::HasSignalFn = kapi_has_signal;
const _: kmod_fs::abi::FsWaitFn = kapi_fs_wait_killable;
const _: kmod_fs::abi::PollWakeFn = kapi_fs_wait_wake;
const _: kmod_fs::abi::HasSignalFn = kapi_fs_dying;
const _: kmod_fs::abi::CredOfFn = kapi_cred_of;
const _: kmod_fs::abi::ChrdevRegisterFn = kapi_chrdev_register;
const _: kmod_fs::abi::ChrdevUnregisterFn = kapi_chrdev_unregister;
const _: kmod_fs::abi::FdChrdevFn = kapi_fd_chrdev;
const _: kmod_fs::abi::ChrdevHideFn = kapi_chrdev_hide;
const _: kmod_fs::abi::ChrdevWakeFn = kapi_chrdev_wake;
const _: kmod_abi::input::sys_input::InputRegisterFn = kapi_input_register;
const _: kmod_abi::input::sys_input::InputEventFn = kapi_input_event;
const _: kmod_abi::input::sys_input::InputSetCapsFn = kapi_input_set_caps;
const _: kmod_abi::input::sys_input::InputSetCapsFn = kapi_input_set_props;
const _: kmod_abi::blk::sys_blk::BoolFn = kapi_preempt_disabled;
const _: kmod_abi::blk::sys_blk::VoidFn = kapi_preempt_enable_no_resched;
const _: kmod_abi::blk::sys_blk::VoidFn = kapi_softlockup_touch;
const _: kmod_abi::blk::sys_blk::CpuIdFn = kapi_cpu_id;
const _: kmod_abi::blk::sys_blk::KickCpusFn = kapi_kick_cpus;
const _: sys::CurrentPidFn = kapi_current_pid;
const _: sys::IoremapFn = kapi_ioremap;
const _: sys::IounmapFn = kapi_iounmap;
const _: sys::DmaSyncFn = kapi_dma_sync;
const _: sys::CanSleepFn = kapi_dma_coherent;
const _: sys::MutexNewFn = kapi_mutex_new;
const _: sys::WaitNotifyFn = kapi_mutex_lock;
const _: sys::WaitNotifyFn = kapi_mutex_unlock;
const _: sys::MutexTryFn = kapi_mutex_trylock;
const _: sys::MutexTryFn = kapi_mutex_lock_killable;
const _: sys::WaitNotifyFn = kapi_mutex_free;
const _: sys::SemNewFn = kapi_sem_new;
const _: sys::WaitTimeoutFn = kapi_sem_down_timeout;
const _: sys::WaitNotifyFn = kapi_sem_up;
const _: sys::HrtimerNewFn = kapi_hrtimer_new;
const _: sys::HrtimerArmFn = kapi_hrtimer_arm;
const _: sys::WaitNotifyFn = kapi_hrtimer_cancel;
const _: sys::NetdevKickFn = kapi_preempt_disable;
const _: sys::NetdevKickFn = kapi_preempt_enable;
const _: sys::RandomFillFn = kapi_random_fill;
const _: sys::CopyFromUserFn = kapi_copy_from_user;
const _: sys::CopyToUserFn = kapi_copy_to_user;
const _: sys::PciScanFn = kapi_pci_scan;
const _: sys::IrqRequestMsixFn = kapi_irq_request_msix;
const _: sys::CanSleepFn = kapi_fw_root_ready;
const _: sys::FwRequestFn = kapi_fw_request;
const _: sys::WaitNotifyFn = kapi_fw_release;
const _: sys::SecretPeekFn = kapi_secret_peek;
const _: sys::ExtEventStatsFn = kapi_ext_event_stats;
const _: sys::ProcPrimeFn = kapi_proc_prime;
const _: sys::ParamRegisterFn = kapi_param_register;
const _: sys::V4l2RegisterFn = kapi_v4l2_register;
const _: sys::TickRegisterFn = kapi_tick_register;
const _: sys::UsbClassRegisterFn = kapi_usb_class_register;
const _: sys::UsbCtrlFn = kapi_usb_ctrl;
const _: sys::UsbSetAltFn = kapi_usb_set_alt;
const _: sys::UsbCfgFn = kapi_usb_cfg;
const _: sys::UsbIsochOpenFn = kapi_usb_isoch_open;
const _: sys::UsbIsochSubmitFn = kapi_usb_isoch_submit;
const _: sys::UsbIsochReapFn = kapi_usb_isoch_reap;
const _: sys::UsbIsochCloseFn = kapi_usb_isoch_close;
const _: sys::UsbIntrOpenFn = kapi_usb_intr_open;
const _: sys::UsbIntrPollFn = kapi_usb_intr_poll;
const _: sys::UsbIntrOutFn = kapi_usb_intr_out;
const _: sys::UsbIntrCloseFn = kapi_usb_intr_close;
const _: sys::UsbBulkOpenFn = kapi_usb_bulk_open;
const _: sys::UsbBulkFn = kapi_usb_bulk;
const _: sys::UsbBulkCloseFn = kapi_usb_bulk_close;
const _: sys::UsbDevInfoFn = kapi_usb_dev_info;
const _: sys::UsbEpConfigFn = kapi_usb_ep_config;
const _: sys::UsbXferFn = kapi_usb_xfer;
const _: sys::UsbEpClearHaltFn = kapi_usb_ep_clear_halt;
const _: sys::UsbResetFn = kapi_usb_reset;
const _: sys::HciRegisterFn = kapi_hci_register;
const _: sys::HciRxFn = kapi_hci_rx;
const _: sys::HciTxPopFn = kapi_hci_tx_pop;
const _: sys::HciCtlFn = kapi_hci_ctl;
const _: sys::HciUnregisterFn = kapi_hci_unregister;
const _: sys::UsbBtOpenFn = kapi_usb_bt_open;
const _: sys::UsbBtPollFn = kapi_usb_bt_poll;
const _: sys::UsbBtSendFn = kapi_usb_bt_send;
const _: sys::UsbBtCloseFn = kapi_usb_bt_close;
const _: kmod_abi::input::sys_input::InputUnregisterFn = kapi_input_unregister;
const _: kmod_abi::input::sys_input::InputEventConsoleFn = kapi_input_event_console;
const _: kmod_abi::input::sys_input::InputLedsFn = kapi_input_leds;
const _: kmod_abi::input::sys_input::InputRepeatFn = kapi_input_repeat;
const _: kmod_abi::input::sys_input::RelPointerReportFn = kapi_rel_pointer_report;
const _: kmod_abi::input::sys_input::RelPointerAdvertiseFn = kapi_rel_pointer_advertise;
const _: unsafe extern "C" fn(*mut kmod_abi::KBootFb) -> bool = kapi_boot_fb;
const _: unsafe extern "C" fn(KmodId, Option<kmod_abi::KBlGetFn>, Option<kmod_abi::KBlSetFn>, usize) -> i32 = kapi_backlight_register;
const _: unsafe extern "C" fn(*const usize, usize) = kapi_page_ref_many;
const _: unsafe extern "C" fn(u64, u32) -> bool = kapi_page_free_pinned;
const _: unsafe extern "C" fn(u32) -> u64 = kapi_gpu_pages_alloc;
const _: unsafe extern "C" fn(u64, usize) -> bool = kapi_gpu_pages_charge;
const _: unsafe extern "C" fn(u64, usize) = kapi_gpu_pages_zero;
const _: unsafe extern "C" fn(*mut u64) = kapi_mem_info;
const _: unsafe extern "C" fn() -> u64 = kapi_irq_save;
const _: unsafe extern "C" fn(u64) = kapi_irq_restore;
const _: sys::V4l2UnregisterFn = kapi_v4l2_unregister;
const _: unsafe extern "C" fn() -> bool = kapi_msi_supported;
const _: unsafe extern "C" fn(KmodId, u64) -> bool = kapi_irq_free;
const _: unsafe extern "C" fn(u32) -> bool = kapi_msix_disable;
const _: unsafe extern "C" fn() = kapi_masked_poll_point;
const _: unsafe extern "C" fn() = kapi_park_check;
const _: unsafe extern "C" fn() -> bool = kapi_drm_any_master;
const _: kmod_abi::plat::sys_plat::PlatRegisterFn = kapi_plat_register;
const _: kmod_abi::plat::sys_plat::PlatUnregisterFn = kapi_plat_unregister;
const _: kmod_abi::plat::sys_plat::DtbBlobFn = kapi_dtb_blob;
const _: kmod_abi::plat::sys_plat::BoardMacFn = kapi_board_mac;
const _: kmod_abi::plat::sys_plat::SocSteppingFn = kapi_soc_stepping;
const _: kmod_abi::plat::sys_plat::BoardSocFn = kapi_board_soc;
const _: kmod_abi::plat::sys_plat::Pi5PinsFn = kapi_pi5_pins;
const _: kmod_abi::plat::sys_plat::ProcSdRegisterFn = kapi_proc_sd_register;
const _: kmod_abi::plat::sys_plat::SerrorCheckpointFn = kapi_serror_checkpoint;
const _: kmod_abi::plat::sys_plat::VmapFn = kapi_vmap;
const _: kmod_abi::plat::sys_plat::VunmapFn = kapi_vunmap;
const _: kmod_abi::plat::sys_plat::DmaQuiesceRegisterFn = kapi_dma_quiesce_register;
const _: kmod_abi::plat::sys_dma40::Dma40ClaimFn = kapi_dma40_claim;
const _: kmod_abi::plat::sys_dma40::Dma40ReleaseFn = kapi_dma40_release;
const _: kmod_abi::plat::sys_dma40::Dma40StartCyclicFn = kapi_dma40_start_cyclic;
const _: kmod_abi::plat::sys_dma40::Dma40StopFn = kapi_dma40_stop;
const _: kmod_abi::plat::sys_dma40::Dma40PositionFn = kapi_dma40_position;
const _: kmod_abi::plat::sys_dma40::Dma40PeriodsFn = kapi_dma40_periods;
const _: kmod_abi::plat::sys_dma40::Dma40PollFn = kapi_dma40_poll;
const _: kmod_abi::plat::sys_dma40::Dma40PolledFn = kapi_dma40_polled;
const _: kmod_abi::plat::sys_dma40::HdmiSinkInfoFn = kapi_hdmi_sink_info;
const _: kmod_abi::plat::sys_hevc::RegisterFn = kapi_hevc_register;
const _: kmod_abi::plat::sys_v3d::BoHoldFn = kapi_v3d_bo_hold;
const _: kmod_abi::plat::sys_v3d::BoSpanFn = kapi_v3d_bo_span;
const _: kmod_abi::plat::sys_v3d::BoUnrefFn = kapi_v3d_bo_unref;
const _: kmod_abi::plat::sys_v3d::BoFenceFn = kapi_v3d_bo_fence;
const _: kmod_abi::plat::sys_v3d::QueueWaitFn = kapi_v3d_queue_wait;
const _: kmod_abi::plat::sys_v3d::FenceAllocFn = kapi_v3d_fence_alloc;
const _: kmod_abi::plat::sys_v3d::FenceDoneFn = kapi_v3d_fence_done;
const _: kmod_abi::plat::sys_v3d::FenceRetireFn = kapi_v3d_fence_retire;
const _: kmod_abi::plat::sys_v3d::VaAllocFn = kapi_v3d_va_alloc;
const _: kmod_abi::plat::sys_v3d::VaFreeFn = kapi_v3d_va_free;
const _: kmod_abi::plat::sys_v3d::RegisterFn = kapi_v3d_register;
const _: kmod_abi::plat::sys_v3d::ArmFn = kapi_v3d_arm;
const _: kmod_abi::plat::sys_v3d::MboxPropertyFn = kapi_mbox_property;
const _: kmod_abi::plat::sys_v3d::PmBaseFn = kapi_pm_base;
const _: kmod_abi::plat::sys_v3d::IrqRequestSpiFn = kapi_irq_request_spi;
const _: kmod_abi::plat::sys_v3d::IrqLineStateFn = kapi_irq_line_state;
const _: extern "C" fn(u32) = kapi_irq_line_disable;
const _: kmod_abi::plat::sys_plat::Rp1IrqRequestFn = kapi_rp1_irq_request;
const _: kmod_abi::plat::sys_plat::Rp1IrqFreeFn = kapi_rp1_irq_free;
const _: kmod_abi::plat::sys_plat::IrqRequestSpiAnyFn = kapi_irq_request_spi_any;
const _: () = {
    assert!(mm::kmodwin::BASE as u64 == kmod_abi::layout::BASE);
    assert!(mm::kmodwin::SIZE as u64 == kmod_abi::layout::SIZE);
};

macro_rules! sym { ($n:literal, $f:ident) => { KSym { name: concat!($n, "\0").as_ptr(), addr: $f as *const () } }; }

macro_rules! ksymtab {
    (@unit $e:expr) => { () };
    ($($e:expr),* $(,)?) => {
        const NCORE: usize = <[()]>::len(&[$(ksymtab!(@unit $e)),*]);
        /// Number of exports in the linked section: the table below and those of the files that append their own.
        pub const NEXPORTS: usize = NCORE + msr::NKSYMS + kvm::NKSYMS;

        #[used]
        #[link_section = ".ksymtab"]
        static KSYMTAB: [KSym; NCORE] = [$($e),*];
    };
}

ksymtab! {
    sym!("kapi_abi_version", kapi_abi_version),
    sym!("kapi_log", kapi_log),
    sym!("kapi_panic", kapi_panic),
    sym!("kapi_alloc", kapi_alloc),
    sym!("kapi_dealloc", kapi_dealloc),
    sym!("kapi_realloc", kapi_realloc),
    sym!("kapi_cmdline", kapi_cmdline),
    sym!("kapi_monotonic_ns", kapi_monotonic_ns),
    sym!("kapi_msleep", kapi_msleep),
    sym!("kapi_udelay", kapi_udelay),
    sym!("kapi_spin_held", kapi_spin_held),
    sym!("kapi_spin_held_count", kapi_spin_held_count),
    sym!("kapi_kthread_spawn", kapi_kthread_spawn),
    sym!("kapi_kthread_should_stop", kapi_kthread_should_stop),
    sym!("kapi_ktest_ping", kapi_ktest_ping),
    sym!("kapi_pci_find", kapi_pci_find),
    sym!("kapi_pci_cfg_read", kapi_pci_cfg_read),
    sym!("kapi_pci_cfg_write", kapi_pci_cfg_write),
    sym!("kapi_map_device", kapi_map_device),
    sym!("kapi_phys_to_virt", kapi_phys_to_virt),
    sym!("kapi_page_alloc", kapi_page_alloc),
    sym!("kapi_page_free", kapi_page_free),
    sym!("kapi_hwrng_register", kapi_hwrng_register),
    sym!("kapi_pci_enable", kapi_pci_enable),
    sym!("kapi_pci_find_cap", kapi_pci_find_cap),
    sym!("kapi_irq_request_msi", kapi_irq_request_msi),
    sym!("kapi_irq_request_line", kapi_irq_request_line),
    sym!("kapi_wait_new", kapi_wait_new),
    sym!("kapi_wait_timeout", kapi_wait_timeout),
    sym!("kapi_wait_notify", kapi_wait_notify),
    sym!("kapi_netdev_register", kapi_netdev_register),
    sym!("kapi_wifi_register", kapi_wifi_register),
    sym!("kapi_wifi_class_register", kapi_wifi_class_register),
    sym!("kapi_wifi_backend_register", kapi_wifi_backend_register),
    sym!("kapi_wifi_backend_unregister", kapi_wifi_backend_unregister),
    sym!("kapi_wifi_emit", kapi_wifi_emit),
    sym!("kapi_wifi_profiles", kapi_wifi_profiles),
    sym!("kapi_thermal_class_register", kapi_thermal_class_register),
    sym!("kapi_thermal_zone_register", kapi_thermal_zone_register),
    sym!("kapi_powercap_register", kapi_powercap_register),
    sym!("kapi_powercap_unregister", kapi_powercap_unregister),
    sym!("kapi_thermal_zone_unregister", kapi_thermal_zone_unregister),
    sym!("kapi_hwmon_register", kapi_hwmon_register),
    sym!("kapi_hwmon_unregister", kapi_hwmon_unregister),
    sym!("kapi_thermal_update", kapi_thermal_update),
    sym!("kapi_hw_protection_poweroff", kapi_hw_protection_poweroff),
    sym!("kapi_thermal_trips_changed", kapi_thermal_trips_changed),
    sym!("kapi_acpi_find_kind", kapi_acpi_find_kind),
    sym!("kapi_acpi_path", kapi_acpi_path),
    sym!("kapi_acpi_eval_int", kapi_acpi_eval_int),
    sym!("kapi_acpi_notify_register", kapi_acpi_notify_register),
    sym!("kapi_acpi_notify_unregister", kapi_acpi_notify_unregister),
    sym!("kapi_amd_smn_read", kapi_amd_smn_read),
    sym!("kapi_drm_register", kapi_drm_register),
    sym!("kapi_drm_offset_alloc", kapi_drm_offset_alloc),
    sym!("kapi_drm_offset_release", kapi_drm_offset_release),
    sym!("kapi_fence_wait", kapi_fence_wait),
    sym!("kapi_syncobj_install", kapi_syncobj_install),
    sym!("kapi_syncobj_exists", kapi_syncobj_exists),
    sym!("kapi_syncobj_create", kapi_syncobj_create),
    sym!("kapi_uapi_active", kapi_uapi_active),
    sym!("kapi_syncobj_in_fences", kapi_syncobj_in_fences),
    sym!("kapi_fence_irq_hint", kapi_fence_irq_hint),
    sym!("kapi_kms_event_complete", kapi_kms_event_complete),
    sym!("kapi_kms_vblank_handle", kapi_kms_vblank_handle),
    sym!("kapi_kms_register", kapi_kms_register),
    sym!("kapi_kms_set_internal_panel", kapi_kms_set_internal_panel),
    sym!("kapi_kms_register_fake_hpd", kapi_kms_register_fake_hpd),
    sym!("kapi_kms_set_panel_edid", kapi_kms_set_panel_edid),
    sym!("kapi_drm_hotplug", kapi_drm_hotplug),
    sym!("kapi_drm_link_bad", kapi_drm_link_bad),
    sym!("kapi_ext_present_stats", kapi_ext_present_stats),
    sym!("kapi_tmpfs_census", kapi_tmpfs_census),
    sym!("kapi_boot_fb", kapi_boot_fb),
    sym!("kapi_backlight_register", kapi_backlight_register),
    sym!("kapi_page_ref_many", kapi_page_ref_many),
    sym!("kapi_page_free_pinned", kapi_page_free_pinned),
    sym!("kapi_gpu_pages_alloc", kapi_gpu_pages_alloc),
    sym!("kapi_gpu_pages_charge", kapi_gpu_pages_charge),
    sym!("kapi_gpu_pages_zero", kapi_gpu_pages_zero),
    sym!("kapi_mem_info", kapi_mem_info),
    sym!("kapi_irq_save", kapi_irq_save),
    sym!("kapi_irq_restore", kapi_irq_restore),
    sym!("kapi_netdev_set_rx_all", kapi_netdev_set_rx_all),
    sym!("kapi_netdev_kick", kapi_netdev_kick),
    sym!("kapi_snd_register", kapi_snd_register),
    sym!("kapi_netdev_kick_from_irq", kapi_netdev_kick_from_irq),
    sym!("kapi_pm_register", kapi_pm_register),
    sym!("kapi_pm_register2", kapi_pm_register2),
    sym!("kapi_virt_to_phys", kapi_virt_to_phys),
    sym!("kapi_can_sleep", kapi_can_sleep),
    sym!("kapi_sleep_until", kapi_sleep_until),
    sym!("kapi_yield", kapi_yield),
    sym!("kapi_irqs_masked", kapi_irqs_masked),
    sym!("kapi_current_pid", kapi_current_pid),
    sym!("kapi_ioremap", kapi_ioremap),
    sym!("kapi_iounmap", kapi_iounmap),
    sym!("kapi_dma_sync", kapi_dma_sync),
    sym!("kapi_dma_coherent", kapi_dma_coherent),
    sym!("kapi_mutex_new", kapi_mutex_new),
    sym!("kapi_mutex_free", kapi_mutex_free),
    sym!("kapi_mutex_lock", kapi_mutex_lock),
    sym!("kapi_mutex_unlock", kapi_mutex_unlock),
    sym!("kapi_mutex_trylock", kapi_mutex_trylock),
    sym!("kapi_mutex_lock_killable", kapi_mutex_lock_killable),
    sym!("kapi_sem_new", kapi_sem_new),
    sym!("kapi_sem_down_timeout", kapi_sem_down_timeout),
    sym!("kapi_sem_up", kapi_sem_up),
    sym!("kapi_hrtimer_new", kapi_hrtimer_new),
    sym!("kapi_hrtimer_arm", kapi_hrtimer_arm),
    sym!("kapi_hrtimer_cancel", kapi_hrtimer_cancel),
    sym!("kapi_preempt_disable", kapi_preempt_disable),
    sym!("kapi_preempt_enable", kapi_preempt_enable),
    sym!("kapi_random_fill", kapi_random_fill),
    sym!("kapi_copy_from_user", kapi_copy_from_user),
    sym!("kapi_copy_to_user", kapi_copy_to_user),
    sym!("kapi_pci_scan", kapi_pci_scan),
    sym!("kapi_irq_request_msix", kapi_irq_request_msix),
    sym!("kapi_fw_root_ready", kapi_fw_root_ready),
    sym!("kapi_fw_request", kapi_fw_request),
    sym!("kapi_fw_release", kapi_fw_release),
    sym!("kapi_secret_peek", kapi_secret_peek),
    sym!("kapi_ext_event_stats", kapi_ext_event_stats),
    sym!("kapi_proc_prime", kapi_proc_prime),
    sym!("kapi_param_register", kapi_param_register),
    sym!("kapi_wq_create", kapi_wq_create),
    sym!("kapi_wq_queue", kapi_wq_queue),
    sym!("kapi_wq_flush", kapi_wq_flush),
    sym!("kapi_wq_destroy", kapi_wq_destroy),
    sym!("kapi_wq_queue_system", kapi_wq_queue_system),
    sym!("kapi_wq_flush_system", kapi_wq_flush_system),
    sym!("kapi_sleep_ns", kapi_sleep_ns),
    sym!("kapi_cond_resched", kapi_cond_resched),
    sym!("kapi_active_cpu_count", kapi_active_cpu_count),
    sym!("kapi_realtime_ns", kapi_realtime_ns),
    sym!("kapi_tsc_khz", kapi_tsc_khz),
    sym!("kapi_msi_set_masked", kapi_msi_set_masked),
    sym!("kapi_current_tgid", kapi_current_tgid),
    sym!("kapi_current_euid", kapi_current_euid),
    sym!("kapi_fatal_signal_pending", kapi_fatal_signal_pending),
    sym!("kapi_host_capable", kapi_host_capable),
    sym!("kapi_exe_path", kapi_exe_path),
    sym!("kapi_must_finish_begin", kapi_must_finish_begin),
    sym!("kapi_must_finish_end", kapi_must_finish_end),
    sym!("kapi_in_irq", kapi_in_irq),
    sym!("kapi_atomic_depth", kapi_atomic_depth),
    sym!("kapi_sleep_forbidden_reason", kapi_sleep_forbidden_reason),
    sym!("kapi_phys_end", kapi_phys_end),
    sym!("kapi_max_order", kapi_max_order),
    sym!("kapi_page_reclaim_below", kapi_page_reclaim_below),
    sym!("kapi_kva_in_window", kapi_kva_in_window),
    sym!("kapi_kva_stats", kapi_kva_stats),
    sym!("kapi_atomic_alloc", kapi_atomic_alloc),
    sym!("kapi_atomic_free", kapi_atomic_free),
    sym!("kapi_fb_hw_hold", kapi_fb_hw_hold),
    sym!("kapi_nv_bringup", kapi_nv_bringup),
    sym!("kapi_irq_request_spi_any", kapi_irq_request_spi_any),
    sym!("kapi_fb_hw_held", kapi_fb_hw_held),
    sym!("kapi_fb_scanout_claim", kapi_fb_scanout_claim),
    sym!("kapi_fb_scanout_release", kapi_fb_scanout_release),
    sym!("kapi_vgpu_shared", kapi_vgpu_shared),
    sym!("kapi_vgpu_register", kapi_vgpu_register),
    sym!("kapi_vgpu_fence_event", kapi_vgpu_fence_event),
    sym!("kapi_vgpu_ready", kapi_vgpu_ready),
    sym!("kapi_console_fb_info", kapi_console_fb_info),
    sym!("kapi_sched_ticks", kapi_sched_ticks),
    sym!("kapi_in_interrupt", kapi_in_interrupt),
    sym!("kapi_tlb_service_pending", kapi_tlb_service_pending),
    sym!("kapi_console_fb_attach", kapi_console_fb_attach),
    sym!("kapi_irq_alloc_vector", kapi_irq_alloc_vector),
    sym!("kapi_irq_free_vector", kapi_irq_free_vector),
    sym!("kapi_irq_msi_message", kapi_irq_msi_message),
    sym!("kapi_irq_line_masked", kapi_irq_line_masked),
    sym!("kapi_irq_dispatch_line", kapi_irq_dispatch_line),
    sym!("kapi_irq_request_vector", kapi_irq_request_vector),
    sym!("kapi_atomic_owns", kapi_atomic_owns),
    sym!("kapi_lockwatch_note_hold", kapi_lockwatch_note_hold),
    sym!("kapi_lockwatch_note_wait", kapi_lockwatch_note_wait),
    sym!("kapi_lockwatch_note_release", kapi_lockwatch_note_release),
    sym!("kapi_lockwatch_vgpu_id", kapi_lockwatch_vgpu_id),
    sym!("kapi_lockwatch_held_here", kapi_lockwatch_held_here),
    sym!("kapi_nvrm_state_set", kapi_nvrm_state_set),
    sym!("kapi_nvrm_state_finish_probing", kapi_nvrm_state_finish_probing),
    sym!("kapi_late_start_register", kapi_late_start_register),
    sym!("kapi_gpu_kexec_register", kapi_gpu_kexec_register),
    sym!("kapi_rsdp_phys", kapi_rsdp_phys),
    sym!("kapi_klog_flush", kapi_klog_flush),
    sym!("kapi_alloc_bo_obj", kapi_alloc_bo_obj),
    sym!("kapi_fence_wait_stats_take", kapi_fence_wait_stats_take),
    sym!("kapi_ext_frame_stats_take", kapi_ext_frame_stats_take),
    sym!("kapi_sync_file_pending", kapi_sync_file_pending),
    sym!("kapi_v4l2_register", kapi_v4l2_register),
    sym!("kapi_tick_register", kapi_tick_register),
    sym!("kapi_usb_class_register", kapi_usb_class_register),
    sym!("kapi_usb_ctrl", kapi_usb_ctrl),
    sym!("kapi_usb_set_alt", kapi_usb_set_alt),
    sym!("kapi_usb_cfg", kapi_usb_cfg),
    sym!("kapi_usb_isoch_open", kapi_usb_isoch_open),
    sym!("kapi_usb_isoch_submit", kapi_usb_isoch_submit),
    sym!("kapi_usb_isoch_reap", kapi_usb_isoch_reap),
    sym!("kapi_usb_isoch_close", kapi_usb_isoch_close),
    sym!("kapi_v4l2_unregister", kapi_v4l2_unregister),
    sym!("kapi_blk_register", kapi_blk_register),
    sym!("kapi_blk_remove", kapi_blk_remove),
    sym!("kapi_fs_register", kapi_fs_register),
    sym!("kapi_fs_unregister", kapi_fs_unregister),
    sym!("kapi_fs_abi", kapi_fs_abi),
    sym!("kapi_blk_raw_read", kapi_blk_raw_read),
    sym!("kapi_blk_info", kapi_blk_info),
    sym!("kapi_blk_path", kapi_blk_path),
    sym!("kapi_blk_fence_own", kapi_blk_fence_own),
    sym!("kapi_blk_fence_release", kapi_blk_fence_release),
    sym!("kapi_blk_write", kapi_blk_write),
    sym!("kapi_blk_write_flags", kapi_blk_write_flags),
    sym!("kapi_blk_write_batch", kapi_blk_write_batch),
    sym!("kapi_blk_caps", kapi_blk_caps),
    sym!("kapi_blk_discard_info", kapi_blk_discard_info),
    sym!("kapi_blk_discard", kapi_blk_discard),
    sym!("kapi_blk_flush", kapi_blk_flush),
    sym!("kapi_nofail_new", kapi_nofail_new),
    sym!("kapi_nofail_free", kapi_nofail_free),
    sym!("kapi_nofail_refill", kapi_nofail_refill),
    sym!("kapi_nofail_coalesce", kapi_nofail_coalesce),
    sym!("kapi_nofail_state", kapi_nofail_state),
    sym!("kapi_nofail_enter", kapi_nofail_enter),
    sym!("kapi_nofail_exit", kapi_nofail_exit),
    sym!("kapi_serve_write_cached", kapi_serve_write_cached),
    sym!("kapi_serve_resize_cached", kapi_serve_resize_cached),
    sym!("kapi_free_bytes", kapi_free_bytes),
    sym!("kapi_kstore_ops", kapi_kstore_ops),
    sym!("kapi_user_pages_pin", kapi_user_pages_pin),
    sym!("kapi_user_pages_unpin", kapi_user_pages_unpin),
    sym!("kapi_shrinker_register", kapi_shrinker_register),
    sym!("kapi_shrinker_unregister", kapi_shrinker_unregister),
    sym!("kapi_iolock_new", kapi_iolock_new),
    sym!("kapi_iolock_free", kapi_iolock_free),
    sym!("kapi_iolock_lock", kapi_iolock_lock),
    sym!("kapi_iolock_unlock", kapi_iolock_unlock),
    sym!("kapi_iolock_stat", kapi_iolock_stat),
    sym!("kapi_copy_raw", kapi_copy_raw),
    sym!("kapi_poll_wake", kapi_poll_wake),
    sym!("kapi_poll_wake_class", kapi_poll_wake_class),
    sym!("kapi_poll_prepare_until", kapi_poll_prepare_until),
    sym!("kapi_poll_commit", kapi_poll_commit),
    sym!("kapi_poll_cancel", kapi_poll_cancel),
    sym!("kapi_has_signal", kapi_has_signal),
    sym!("kapi_fs_wait_killable", kapi_fs_wait_killable),
    sym!("kapi_fs_wait_wake", kapi_fs_wait_wake),
    sym!("kapi_fs_dying", kapi_fs_dying),
    sym!("kapi_cred_of", kapi_cred_of),
    sym!("kapi_i2c_adapter_register", kapi_i2c_adapter_register),
    sym!("kapi_i2c_adapter_unregister", kapi_i2c_adapter_unregister),
    sym!("kapi_i2c_smbus", kapi_i2c_smbus),
    sym!("kapi_i2c_client_register", kapi_i2c_client_register),
    sym!("kapi_i2c_client_unregister", kapi_i2c_client_unregister),
    sym!("kapi_i2c_claim_io", kapi_i2c_claim_io),
    sym!("kapi_chrdev_register", kapi_chrdev_register),
    sym!("kapi_chrdev_unregister", kapi_chrdev_unregister),
    sym!("kapi_fd_chrdev", kapi_fd_chrdev),
    sym!("kapi_chrdev_hide", kapi_chrdev_hide),
    sym!("kapi_chrdev_wake", kapi_chrdev_wake),
    sym!("kapi_serve_bump_ns_gen", kapi_serve_bump_ns_gen),
    sym!("kapi_serve_inval_entry", kapi_serve_inval_entry),
    sym!("kapi_serve_inval_inode", kapi_serve_inval_inode),
    sym!("kapi_serve_drop_inode", kapi_serve_drop_inode),
    sym!("kapi_serve_inval_inode2", kapi_serve_inval_inode2),
    sym!("kapi_serve_fill_begin", kapi_serve_fill_begin),
    sym!("kapi_serve_seed_fill", kapi_serve_seed_fill),
    sym!("kapi_serve_seed_fill_v", kapi_serve_seed_fill_v),
    sym!("kapi_serve_seed", kapi_serve_seed),
    sym!("kapi_serve_iview", kapi_serve_iview),
    sym!("kapi_serve_iview_peek", kapi_serve_iview_peek),
    sym!("kapi_serve_sbid", kapi_serve_sbid),
    sym!("kapi_serve_set_owner", kapi_serve_set_owner),
    sym!("kapi_serve_layer_root", kapi_serve_layer_root),
    sym!("kapi_serve_pc_inval", kapi_serve_pc_inval),
    sym!("kapi_ovl_stage_info", kapi_ovl_stage_info),
    sym!("kapi_ovl_stage_layer", kapi_ovl_stage_layer),
    sym!("kapi_serve_append_write", kapi_serve_append_write),
    sym!("kapi_serve_kill_priv_at", kapi_serve_kill_priv_at),
    sym!("kapi_serve_kill_priv_at_w", kapi_serve_kill_priv_at_w),
    sym!("kapi_input_register", kapi_input_register),
    sym!("kapi_input_event", kapi_input_event),
    sym!("kapi_input_set_caps", kapi_input_set_caps),
    sym!("kapi_input_set_props", kapi_input_set_props),
    sym!("kapi_usb_intr_open", kapi_usb_intr_open),
    sym!("kapi_usb_intr_poll", kapi_usb_intr_poll),
    sym!("kapi_usb_intr_out", kapi_usb_intr_out),
    sym!("kapi_usb_intr_close", kapi_usb_intr_close),
    sym!("kapi_usb_bulk_open", kapi_usb_bulk_open),
    sym!("kapi_usb_bulk", kapi_usb_bulk),
    sym!("kapi_usb_bulk_close", kapi_usb_bulk_close),
    sym!("kapi_usb_dev_info", kapi_usb_dev_info),
    sym!("kapi_usb_ep_config", kapi_usb_ep_config),
    sym!("kapi_usb_xfer", kapi_usb_xfer),
    sym!("kapi_usb_ep_clear_halt", kapi_usb_ep_clear_halt),
    sym!("kapi_usb_reset", kapi_usb_reset),
    sym!("kapi_hci_register", kapi_hci_register),
    sym!("kapi_hci_rx", kapi_hci_rx),
    sym!("kapi_hci_tx_pop", kapi_hci_tx_pop),
    sym!("kapi_hci_ctl", kapi_hci_ctl),
    sym!("kapi_hci_unregister", kapi_hci_unregister),
    sym!("kapi_usb_bt_open", kapi_usb_bt_open),
    sym!("kapi_usb_bt_poll", kapi_usb_bt_poll),
    sym!("kapi_usb_bt_send", kapi_usb_bt_send),
    sym!("kapi_usb_bt_close", kapi_usb_bt_close),
    sym!("kapi_input_unregister", kapi_input_unregister),
    sym!("kapi_input_event_console", kapi_input_event_console),
    sym!("kapi_input_leds", kapi_input_leds),
    sym!("kapi_input_repeat", kapi_input_repeat),
    sym!("kapi_rel_pointer_report", kapi_rel_pointer_report),
    sym!("kapi_rel_pointer_advertise", kapi_rel_pointer_advertise),
    sym!("kapi_preempt_disabled", kapi_preempt_disabled),
    sym!("kapi_preempt_enable_no_resched", kapi_preempt_enable_no_resched),
    sym!("kapi_softlockup_touch", kapi_softlockup_touch),
    sym!("kapi_cpu_id", kapi_cpu_id),
    sym!("kapi_kick_cpus", kapi_kick_cpus),
    sym!("kapi_plat_register", kapi_plat_register),
    sym!("kapi_plat_unregister", kapi_plat_unregister),
    sym!("kapi_dtb_blob", kapi_dtb_blob),
    sym!("kapi_board_mac", kapi_board_mac),
    sym!("kapi_soc_stepping", kapi_soc_stepping),
    sym!("kapi_board_soc", kapi_board_soc),
    sym!("kapi_serror_checkpoint", kapi_serror_checkpoint),
    sym!("kapi_vmap", kapi_vmap),
    sym!("kapi_vunmap", kapi_vunmap),
    sym!("kapi_dma_quiesce_register", kapi_dma_quiesce_register),
    sym!("kapi_dma40_claim", kapi_dma40_claim),
    sym!("kapi_dma40_release", kapi_dma40_release),
    sym!("kapi_dma40_start_cyclic", kapi_dma40_start_cyclic),
    sym!("kapi_dma40_stop", kapi_dma40_stop),
    sym!("kapi_dma40_position", kapi_dma40_position),
    sym!("kapi_dma40_periods", kapi_dma40_periods),
    sym!("kapi_dma40_poll", kapi_dma40_poll),
    sym!("kapi_dma40_polled", kapi_dma40_polled),
    sym!("kapi_v3d_bo_hold", kapi_v3d_bo_hold),
    sym!("kapi_v3d_bo_span", kapi_v3d_bo_span),
    sym!("kapi_v3d_bo_unref", kapi_v3d_bo_unref),
    sym!("kapi_v3d_bo_fence", kapi_v3d_bo_fence),
    sym!("kapi_v3d_queue_wait", kapi_v3d_queue_wait),
    sym!("kapi_v3d_fence_alloc", kapi_v3d_fence_alloc),
    sym!("kapi_v3d_fence_done", kapi_v3d_fence_done),
    sym!("kapi_v3d_fence_retire", kapi_v3d_fence_retire),
    sym!("kapi_v3d_va_alloc", kapi_v3d_va_alloc),
    sym!("kapi_v3d_va_free", kapi_v3d_va_free),
    sym!("kapi_hevc_register", kapi_hevc_register),
    sym!("kapi_v3d_register", kapi_v3d_register),
    sym!("kapi_v3d_arm", kapi_v3d_arm),
    sym!("kapi_mbox_property", kapi_mbox_property),
    sym!("kapi_pm_base", kapi_pm_base),
    sym!("kapi_irq_request_spi", kapi_irq_request_spi),
    sym!("kapi_irq_line_state", kapi_irq_line_state),
    sym!("kapi_irq_line_disable", kapi_irq_line_disable),
    sym!("kapi_hdmi_sink_info", kapi_hdmi_sink_info),
    sym!("kapi_rp1_irq_request", kapi_rp1_irq_request),
    sym!("kapi_rp1_irq_free", kapi_rp1_irq_free),
    sym!("kapi_pi5_pins", kapi_pi5_pins),
    sym!("kapi_proc_sd_register", kapi_proc_sd_register),
    sym!("kapi_msi_supported", kapi_msi_supported),
    sym!("kapi_irq_free", kapi_irq_free),
    sym!("kapi_msix_disable", kapi_msix_disable),
    sym!("kapi_masked_poll_point", kapi_masked_poll_point),
    sym!("kapi_park_check", kapi_park_check),
    sym!("kapi_drm_any_master", kapi_drm_any_master),
}

extern "C" {
    static __ksymtab_start: KSym;
    static __ksymtab_end: KSym;
}

/// The linked export table, as the linker script delimits it.
pub fn ksymtab() -> &'static [KSym] {
    unsafe {
        let s = core::ptr::addr_of!(__ksymtab_start);
        let e = core::ptr::addr_of!(__ksymtab_end);
        core::slice::from_raw_parts(s, (e as usize - s as usize) / core::mem::size_of::<KSym>())
    }
}

/// Address of an export, found by walking the table.
pub fn lookup(name: &str) -> Option<usize> {
    for k in ksymtab() {
        let mut n = 0;
        while unsafe { *k.name.add(n) } != 0 { n += 1; }
        if unsafe { core::slice::from_raw_parts(k.name, n) } == name.as_bytes() { return Some(k.addr as usize); }
    }
    None
}
