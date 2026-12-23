//! The SD card and its host: `devices/platform/mmc0/mmc0:<rca>/` with the card's registers, `class/mmc_host/mmc0` and
//! `bus/mmc/devices/mmc0:<rca>`, which are links to it. The disks of the card are below its directory (`devtree.rs`).
//! The kernel registers where the card's registers are read ([`set_source`]); without a card the folders are empty.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Spec, Synth};
use crate::devtree::{uevent, up, Disks};
use crate::tree::provide;

/// The registers of an SD card as the card sends them (the checksum in the lowest byte is 0: the host drops it), and its
/// place below /sys/devices.
#[derive(Clone, Copy)]
pub struct Card { pub place: &'static str, pub cid: u128, pub csd: u128, pub rca: u16 }

static SOURCE: spin::Once<fn() -> Option<Card>> = spin::Once::new();
pub fn set_source(f: fn() -> Option<Card>) { SOURCE.call_once(|| f); }
pub fn card() -> Option<Card> { SOURCE.get().and_then(|f| f()) }

impl Card {
    /// `mmc0:aaaa`: the name of the device.
    fn name(&self) -> &'static str { self.place.rsplit('/').next().unwrap_or("") }
    fn path(&self) -> String { format!("devices/{}", self.place) }
    /// Bits `lo + n - 1 ..= lo` of the CID.
    fn bits(&self, lo: u32, n: u32) -> u32 { (self.cid >> lo) as u32 & (((1u64 << n) - 1) as u32) }
    /// The product name: five characters.
    fn product(&self) -> String {
        (0..5).rev().map(|i| self.bits(64 + 8 * i, 8) as u8 as char).filter(|c| c.is_ascii_graphic()).collect()
    }
    fn items(&self) -> Vec<(&'static str, Spec)> {
        let props = alloc::vec![("DRIVER", "mmcblk".into()), ("MMC_TYPE", "SD".into()), ("MMC_NAME", self.product()), ("MODALIAS", "mmc:block".into())];
        alloc::vec![
            ("cid", Spec::text(&format!("{:032x}\n", self.cid))),
            ("csd", Spec::text(&format!("{:032x}\n", self.csd))),
            ("date", Spec::text(&format!("{:02}/{}\n", self.bits(8, 4), 2000 + self.bits(12, 8)))),
            ("fwrev", Spec::text(&format!("{:#x}\n", self.bits(56, 4)))),
            ("hwrev", Spec::text(&format!("{:#x}\n", self.bits(60, 4)))),
            ("manfid", Spec::text(&format!("{:#08x}\n", self.bits(120, 8)))),
            ("name", Spec::text(&format!("{}\n", self.product()))),
            ("oemid", Spec::text(&format!("{:#06x}\n", self.bits(104, 16)))),
            ("rca", Spec::text(&format!("{:#06x}\n", self.rca))),
            ("serial", Spec::text(&format!("{:#010x}\n", self.bits(24, 32)))),
            ("type", Spec::text("SD\n")),
            ("uevent", uevent("mmc", self.path(), Arc::new(move || Some(props.clone())))),
            ("subsystem", up(self.path().split('/').count(), "bus/mmc")),
            ("block", Spec::dir_with(Arc::new(Disks { dir: self.path() }))),
        ]
    }
}

impl DirProvider for Card {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { self.items().into_iter().find(|i| i.0.as_bytes() == name).map(|i| i.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> { self.items().into_iter().nth(idx).map(|(n, sp)| (n.as_bytes().to_vec(), sp)) }
}

/// `devices/platform/mmc0`: the host.
struct Host;
impl DirProvider for Host {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { (0..).map_while(|i| self.entry(i)).find(|e| e.0 == name).map(|e| e.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let c = card()?;
        match idx {
            0 => Some((c.name().as_bytes().to_vec(), Spec::dir_with(Arc::new(c)))),
            1 => Some((b"subsystem".to_vec(), up(3, "class/mmc_host"))),
            2 => Some((b"uevent".to_vec(), uevent("mmc_host", "devices/platform/mmc0".into(), Arc::new(|| Some(Vec::new()))))),
            _ => None,
        }
    }
    /// Another card is another directory.
    fn token(&self, name: &[u8]) -> u64 { card().filter(|c| c.name().as_bytes() == name).map_or(0, |c| c.bits(24, 32) as u64 | 1 << 32) }
}
/// The host's entry of `devices/platform`.
pub fn host() -> Option<(&'static str, Spec)> { card().map(|_| ("mmc0", Spec::dir_with(Arc::new(Host)))) }

/// One link, there while the card is.
struct Link { class: bool }
impl DirProvider for Link {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { self.entry(0).filter(|e| e.0 == name).map(|e| e.1) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let c = card().filter(|_| idx == 0)?;
        Some(if self.class { (b"mmc0".to_vec(), up(2, "devices/platform/mmc0")) } else { (c.name().as_bytes().to_vec(), up(3, &c.path())) })
    }
}

pub fn build(t: &Arc<Synth>) {
    provide(t, "class/mmc_host", Arc::new(Link { class: true }));
    let _ = t.add_path("bus/mmc/drivers/mmcblk", Spec::dir(0o755));
    provide(t, "bus/mmc/devices", Arc::new(Link { class: false }));
}
