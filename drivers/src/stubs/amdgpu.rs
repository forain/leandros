//! Stand-in for `drivers::amdgpu` when the `amdgpu` feature is off (CONFIG_AMDGPU=n, or =m where
//! modules/amdgpu registers the fake backend itself).

pub fn run() {}
