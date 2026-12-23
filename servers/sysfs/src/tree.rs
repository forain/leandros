//! The static part of /sys: what `scripts/mkfs-f2fs-populated.py` used to stage on the disk image.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

use alloc::vec::Vec;
use fscore::synth::{DirProvider, Show, Spec, Synth};

use crate::legacy::provider;

const DRM_MAJOR: u32 = 226;
// The virtio-gpu PCI identity QEMU gives every modern virtio-gpu-pci / virtio-gpu-gl-pci. A GPU backend's
// own identity overrides these attributes through the VFS `drm_sysfs_attr` hook (still path-intercepted).
const PCI_VENDOR: u16 = 0x1af4;
const PCI_DEVICE: u16 = 0x1050;
const PCI_REVISION: u8 = 0x01;
const PCI_SUBVENDOR: u16 = 0x1af4;
const PCI_SUBDEVICE: u16 = 0x1100;
const PCI_CLASS: u32 = 0x038000;
/// The slot QEMU assigns the GPU (4th -device on the bus); only its consistency between both DRM nodes matters.
pub const PCI_SLOT: &str = "0000:00:04.0";

const RPI5_V3D_UEVENT: &str = "DRIVER=v3d\nOF_NAME=v3d\nOF_FULLNAME=/axi/v3d@2000000\nOF_COMPATIBLE_0=brcm,2712-v3d\nOF_COMPATIBLE_N=1\nMODALIAS=of:Nv3dT(null)Cbrcm,2712-v3d\n";

/// 64 bytes of PCI config space at the offsets libdrm's `parse_config_sysfs_file` reads.
fn pci_config() -> [u8; 64] {
    let mut c = [0u8; 64];
    c[0..2].copy_from_slice(&PCI_VENDOR.to_le_bytes());
    c[2..4].copy_from_slice(&PCI_DEVICE.to_le_bytes());
    c[0x08] = PCI_REVISION;
    c[0x09] = PCI_CLASS as u8;
    c[0x0a] = (PCI_CLASS >> 8) as u8;
    c[0x0b] = (PCI_CLASS >> 16) as u8;
    c[0x2c..0x2e].copy_from_slice(&PCI_SUBVENDOR.to_le_bytes());
    c[0x2e..0x30].copy_from_slice(&PCI_SUBDEVICE.to_le_bytes());
    c
}

fn pci_uevent() -> String {
    format!("DRIVER=virtio-pci\nPCI_CLASS={:X}\nPCI_ID={:04X}:{:04X}\nPCI_SUBSYS_ID={:04X}:{:04X}\nPCI_SLOT_NAME={}\n\
             MODALIAS=pci:v{:08X}d{:08X}sv{:08X}sd{:08X}bc{:02X}sc{:02X}i{:02X}\n",
        PCI_CLASS, PCI_VENDOR, PCI_DEVICE, PCI_SUBVENDOR, PCI_SUBDEVICE, PCI_SLOT,
        PCI_VENDOR, PCI_DEVICE, PCI_SUBVENDOR, PCI_SUBDEVICE, (PCI_CLASS >> 16) & 0xff, (PCI_CLASS >> 8) & 0xff, PCI_CLASS & 0xff)
}

fn dirs(s: &Synth, list: &[&str]) { for d in list { let _ = s.add_path(d, Spec::dir(0o755)); } }
fn link(s: &Synth, path: &str, target: &str) { let _ = s.add_path(path, Spec::link(target.as_bytes())); }
fn text(s: &Synth, path: &str, v: &str) { let _ = s.add_path(path, Spec::text(v)); }

/// What the registered GPU backend says about attribute `name` of the DRM PCI device (its real vendor/device/...),
/// at the spelling `drm_sysfs_attr` knows.
fn backend_attr(name: &[u8]) -> Option<Vec<u8>> {
    let mut path = Vec::from(&b"/sys/devices/pci0000:00/"[..]);
    path.extend_from_slice(PCI_SLOT.as_bytes());
    path.push(b'/');
    path.extend_from_slice(name);
    let mut buf = [0u8; 512];
    let n = vfs_server::drm_sysfs_attr(&path, &mut buf)?;
    Some(buf[..n.min(512)].to_vec())
}

/// A device attribute: the backend's answer while one is registered, the virtio-gpu default otherwise.
fn pci_attr(s: &Synth, devdir: &str, name: &str, default: &str) {
    let (n, d) = (name.as_bytes().to_vec(), default.as_bytes().to_vec());
    let show: Show = Arc::new(move |out: &mut Vec<u8>| match backend_attr(&n) { Some(v) => out.extend_from_slice(&v), None => out.extend_from_slice(&d) });
    let _ = s.add_path(&format!("{devdir}/{name}"), Spec::attr(show));
}

/// Attribute names only a backend knows (not in the static list): looked up on demand.
struct BackendAttrs;
impl DirProvider for BackendAttrs {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        backend_attr(name)?;
        let n = name.to_vec();
        let show: Show = Arc::new(move |out: &mut Vec<u8>| { if let Some(v) = backend_attr(&n) { out.extend_from_slice(&v); } });
        Some(Spec::attr(show))
    }
    fn entry(&self, _idx: usize) -> Option<(Vec<u8>, Spec)> { None }
}

pub fn build(s: &Arc<Synth>, rpi5: bool) {
    dirs(s, &["bus/pci/devices", "bus/pci/drivers", "bus/platform/devices", "bus/platform/drivers", "class", "firmware", "fs", "kernel",
              "devices/system"]);
    // The device that owns the DRM nodes; `dev_to_sys` is its path back to /sys.
    let (devdir, to_sys) = if rpi5 { ("devices/platform/axi/2000000.v3d".into(), "../../../..") }
                           else { (format!("devices/pci0000:00/{PCI_SLOT}"), "../../..") };
    dirs(s, &[&devdir, &format!("{devdir}/drm")]);
    if rpi5 {
        link(s, &format!("{devdir}/subsystem"), &format!("{to_sys}/bus/platform"));
        text(s, &format!("{devdir}/uevent"), RPI5_V3D_UEVENT);
        link(s, &format!("{devdir}/driver"), &format!("{to_sys}/bus/platform/drivers/v3d"));
        link(s, "bus/platform/devices/2000000.v3d", "../../../devices/platform/axi/2000000.v3d");
        dirs(s, &["bus/platform/drivers/v3d"]);
    } else {
        link(s, &format!("{devdir}/subsystem"), &format!("{to_sys}/bus/pci"));
        pci_attr(s, &devdir, "uevent", &pci_uevent());
        pci_attr(s, &devdir, "vendor", &format!("0x{PCI_VENDOR:04x}\n"));
        pci_attr(s, &devdir, "device", &format!("0x{PCI_DEVICE:04x}\n"));
        pci_attr(s, &devdir, "subsystem_vendor", &format!("0x{PCI_SUBVENDOR:04x}\n"));
        pci_attr(s, &devdir, "subsystem_device", &format!("0x{PCI_SUBDEVICE:04x}\n"));
        pci_attr(s, &devdir, "revision", &format!("0x{PCI_REVISION:02x}\n"));
        pci_attr(s, &devdir, "class", &format!("0x{PCI_CLASS:06x}\n"));
        {
            let (n, d) = (b"config".to_vec(), pci_config());
            let show: Show = Arc::new(move |out: &mut Vec<u8>| match backend_attr(&n) { Some(v) => out.extend_from_slice(&v), None => out.extend_from_slice(&d) });
            let _ = s.add_path(&format!("{devdir}/config"), Spec::attr(show));
        }
        provide(s, &devdir, Arc::new(BackendAttrs));
        // Firefox's RDD broker policy is built from the files that exist here; Intel iHD reads
        // `driver` (readlink), `irq` and `resource`.
        link(s, &format!("{devdir}/driver"), &format!("{to_sys}/bus/pci/drivers/virtio-pci"));
        text(s, &format!("{devdir}/irq"), "0\n");
        text(s, &format!("{devdir}/resource"), "");
        text(s, &format!("{devdir}/modalias"), &format!("pci:v{:08X}d{:08X}sv{:08X}sd{:08X}bc03sc00i00\n", PCI_VENDOR, PCI_DEVICE, PCI_SUBVENDOR, PCI_SUBDEVICE));
        text(s, &format!("{devdir}/numa_node"), "-1\n");
        text(s, &format!("{devdir}/enable"), "1\n");
        dirs(s, &["bus/pci/drivers/virtio-pci"]);
        link(s, &format!("bus/pci/devices/{PCI_SLOT}"), &format!("../../../{devdir}"));
    }
    // `class/drm/<node>` and `dev/char/226:N` are links to the real nodes below the device.
    dirs(s, &["dev/block", "dev/char", "class/drm"]);
    for (minor, node) in [(0u32, "card0"), (128, "renderD128")] {
        let nd = format!("{devdir}/drm/{node}");
        dirs(s, &[&nd]);
        text(s, &format!("{nd}/uevent"), &format!("MAJOR={DRM_MAJOR}\nMINOR={minor}\nDEVNAME=dri/{node}\nDEVTYPE=drm_minor\n"));
        text(s, &format!("{nd}/dev"), &format!("{DRM_MAJOR}:{minor}\n"));
        link(s, &format!("{nd}/device"), "../..");
        link(s, &format!("{nd}/subsystem"), &format!("../../{to_sys}/class/drm"));
        link(s, &format!("class/drm/{node}"), &format!("../../{devdir}/drm/{node}"));
        link(s, &format!("dev/char/{DRM_MAJOR}:{minor}"), &format!("../../{devdir}/drm/{node}"));
    }
    vfs_server::sysdrm::set_card_target(&format!("../../{devdir}/drm/card0"));
    // /sys/block is the whole-disk view (libflatpak's bwrap setup binds it).
    link(s, "block", "class/block");
    dirs(s, &["class/input", "class/power_supply", "class/backlight", "firmware/acpi", "fs/cgroup"]);

    crate::powercap::build(s); // class/powercap (RAPL provider registry; x86_64)
    // Hook-backed directories: the VFS synthesisers answer below these (legacy.rs).
    let card = format!("{devdir}/drm/card0");
    crate::devtree::build(s); // disks and USB devices
    attach(s, "class/drm", "/sys/class/drm", &["card0", "renderD128"]);
    attach(s, "class/input", "/sys/class/input", &[]);
    attach(s, "class/power_supply", "/sys/class/power_supply", &[]);
    attach(s, "class/backlight", "/sys/class/backlight", &[]);
    for c in ["rtc", "leds", "video4linux", "media"] { attach(s, &format!("class/{c}"), &format!("/sys/class/{c}"), &[]); }
    attach(s, "power", "/sys/power", &[]);
    attach(s, "devices/cpu", "/sys/devices/cpu", &[]);
    attach(s, "dev/char", "/sys/dev/char", &["226:0", "226:128"]);
    attach(s, "dev/block", "/sys/dev/block", &[]);
    attach(s, "devices/system/cpu", "/sys/devices/system/cpu", &[]);
    attach(s, "firmware/acpi/tables", "/sys/firmware/acpi/tables", &[]);
    attach(s, &card, &format!("/sys/{card}"), &["uevent", "dev", "device", "subsystem"]);
    crate::thermal::build(s); // class/{thermal,hwmon}, devices/virtual/{thermal,hwmon} (thermal core registry)
}

/// Make directory `rel` a provider directory (replacing the plain one `build` may have made).
fn attach(s: &Arc<Synth>, rel: &str, abs: &str, skip: &'static [&'static str]) {
    provide(s, rel, provider(abs, skip));
}

/// Let `p` make the entries of directory `path`; it is created when missing, and fixed entries stay. Every directory has one
/// provider. Which ones there are is the same at every boot, so a second one for a directory stops the boot instead of hiding
/// the entries of one of them: let one provider answer for both, as `devtree` does for `devices/platform`.
pub(crate) fn provide(s: &Arc<Synth>, path: &str, p: Arc<dyn DirProvider>) {
    let r = match s.resolve(path) {
        Some(ino) => s.set_provider(ino, p),
        None => s.add_path(path, Spec::dir_with(p)).map(|_| ()),
    };
    if let Err(e) = r { panic!("sysfs: no provider for /sys/{path}: {e:?}"); }
}

