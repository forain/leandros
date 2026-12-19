#![no_std]
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum MemoryType { Available }
pub struct MemoryRegion { pub base: u64, pub length: u64, pub kind: MemoryType }
