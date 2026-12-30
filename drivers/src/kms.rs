//! Kernel Mode Setting (KMS) driver with EDID autodetection
//!
//! This driver implements KMS functionality to automatically detect
//! native display resolution via EDID and configure the framebuffer
//! accordingly. Supports VirtIO-GPU and standard graphics adapters.

use spin::Mutex;
use super::{Driver, DriverError};
use crate::framebuffer::Framebuffer;

// ── EDID Data Structures ─────────────────────────────────────────────────────

/// Display mode extracted from EDID
#[derive(Debug, Clone, Copy)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub pixel_clock: u32,
}

// ── KMS Driver ───────────────────────────────────────────────────────────────

pub struct KmsDriver {
    current_mode: Option<DisplayMode>,
    framebuffer: Framebuffer,
}

static KMS_DRIVER: Mutex<KmsDriver> = Mutex::new(KmsDriver {
    current_mode: None,
    framebuffer: Framebuffer::new(),
});

impl KmsDriver {
    pub fn detect_and_configure(&mut self) -> Result<DisplayMode, DriverError> {
        // 1. Initialize global VirtIO-GPU
        crate::vgpu::init();

        let mut mode = DisplayMode {
            width: 1024,
            height: 768,
            refresh_rate: 60,
            pixel_clock: 65000,
        };

        crate::vgpu::console_bind(&mut mode.width, &mut mode.height);

        // Stage-0 gate for the hardware cursor: prove the cursor queue exists
        // and that the host consumes UPDATE_CURSOR/MOVE_CURSOR.  The lock must
        // already be released — cursor_selftest takes it itself.
        if crate::vgpu::CURSOR_DEBUG {
            crate::vgpu::cursor_selftest();
        }

        self.current_mode = Some(mode);
        crate::pci::rdebug("[KMS] detect_and_configure done\n");
        Ok(mode)
    }
}

impl Driver for KmsDriver {
    fn probe(&mut self) -> Result<(), DriverError> {
        if self.framebuffer.probe().is_ok() {
            self.detect_and_configure().map(|_| ())?;
            Ok(())
        } else {
            self.detect_and_configure().map(|_| ())
        }
    }

    fn handle(&mut self, msg: ipc::Message) -> ipc::Message {
        match msg.tag {
            1 => self.framebuffer.handle(msg),
            2 => {
                if let Some(mode) = self.current_mode {
                    let mut response = ipc::Message::empty();
                    response.data[0..4].copy_from_slice(&mode.width.to_le_bytes());
                    response.data[4..8].copy_from_slice(&mode.height.to_le_bytes());
                    response.data[8..12].copy_from_slice(&mode.refresh_rate.to_le_bytes());
                    response
                } else {
                    ipc::Message::empty()
                }
            }
            _ => self.framebuffer.handle(msg),
        }
    }
}

pub fn init_kms() -> Result<DisplayMode, DriverError> {
    crate::pci::rdebug("[KMS] init_kms starting, locking KMS_DRIVER\n");
    let mut kms = KMS_DRIVER.lock();
    crate::pci::rdebug("[KMS] KMS_DRIVER locked, calling detect_and_configure\n");
    kms.detect_and_configure()
}

