//! `Fx16`: a 16.16 fixed-point pixel count, the unit of the KMS `SRC_X/Y/W/H` plane properties.
//!
//! The source rectangle keeps this type from the property value to the driver, so nobody can take it for
//! whole pixels or shift it twice. A driver decides itself what a fraction means: `whole` refuses one,
//! `trunc` drops it. Pure, host-tested (drivers/pikms-tests).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct Fx16(u32);

impl Fx16 {
    pub const ZERO: Fx16 = Fx16(0);
    /// A property value as userspace sends it; `None` beyond 32 bits (the property's range in Linux).
    pub fn from_prop(v: u64) -> Option<Fx16> { u32::try_from(v).ok().map(Fx16) }
    /// `px` whole pixels (below 65536, which every framebuffer dimension is).
    pub const fn px(px: u32) -> Fx16 { Fx16(px << 16) }
    /// The 16.16 value, for a driver with a scaler.
    pub const fn raw(self) -> u32 { self.0 }
    /// The whole pixels, or `None` when there is a fraction.
    pub fn whole(self) -> Option<u32> { if self.0 & 0xffff == 0 { Some(self.0 >> 16) } else { None } }
    /// The whole pixels, a fraction dropped.
    pub const fn trunc(self) -> u32 { self.0 >> 16 }
}
