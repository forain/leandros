//! Host tests for the kernel's amdgpu fake backend data: the module files are included verbatim.

#[path = "../../src/amdgpu/abi.rs"]
pub mod abi;

#[path = "../../src/amdgpu/table.rs"]
pub mod table;

#[path = "../../src/amdgpu/softcp.rs"]
pub mod softcp;
