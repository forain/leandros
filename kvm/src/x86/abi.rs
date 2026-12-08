//! x86 KVM UAPI structures (Linux `arch/x86/include/uapi/asm/kvm.h`) used by the svm lanes; sizes
//! asserted at compile time and checked against the system headers by the host test `x86_abi`.
use core::mem::{offset_of, size_of};

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmRegs {
    pub rax: u64, pub rbx: u64, pub rcx: u64, pub rdx: u64,
    pub rsi: u64, pub rdi: u64, pub rsp: u64, pub rbp: u64,
    pub r8: u64, pub r9: u64, pub r10: u64, pub r11: u64,
    pub r12: u64, pub r13: u64, pub r14: u64, pub r15: u64,
    pub rip: u64, pub rflags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmDtable { pub base: u64, pub limit: u16, pub padding: [u16; 3] }

pub const KVM_NR_INTERRUPTS: usize = 256;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmSregs {
    pub cs: KvmSegment, pub ds: KvmSegment, pub es: KvmSegment, pub fs: KvmSegment,
    pub gs: KvmSegment, pub ss: KvmSegment, pub tr: KvmSegment, pub ldt: KvmSegment,
    pub gdt: KvmDtable, pub idt: KvmDtable,
    pub cr0: u64, pub cr2: u64, pub cr3: u64, pub cr4: u64, pub cr8: u64,
    pub efer: u64, pub apic_base: u64,
    pub interrupt_bitmap: [u64; (KVM_NR_INTERRUPTS + 63) / 64],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmFpu {
    pub fpr: [[u8; 16]; 8],
    pub fcw: u16, pub fsw: u16, pub ftwx: u8, pub pad1: u8, pub last_opcode: u16,
    pub last_ip: u64, pub last_dp: u64,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32, pub pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmMsrEntry { pub index: u32, pub reserved: u32, pub data: u64 }

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmCpuidEntry2 {
    pub function: u32, pub index: u32, pub flags: u32,
    pub eax: u32, pub ebx: u32, pub ecx: u32, pub edx: u32,
    pub padding: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmExceptionEv { pub injected: u8, pub nr: u8, pub has_error_code: u8, pub pending: u8, pub error_code: u32 }
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmInterruptEv { pub injected: u8, pub nr: u8, pub soft: u8, pub shadow: u8 }
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmNmiEv { pub injected: u8, pub pending: u8, pub masked: u8, pub pad: u8 }
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmSmiEv { pub smm: u8, pub pending: u8, pub smm_inside_nmi: u8, pub latched_init: u8 }

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmVcpuEvents {
    pub exception: KvmExceptionEv,
    pub interrupt: KvmInterruptEv,
    pub nmi: KvmNmiEv,
    pub sipi_vector: u32,
    pub flags: u32,
    pub smi: KvmSmiEv,
    pub triple_fault_pending: u8,
    pub reserved: [u8; 26],
    pub exception_has_payload: u8,
    pub exception_payload: u64,
}
impl Default for KvmVcpuEvents {
    fn default() -> Self { unsafe { core::mem::zeroed() } }
}

pub const KVM_VCPUEVENT_VALID_NMI_PENDING: u32 = 1 << 0;
pub const KVM_VCPUEVENT_VALID_SIPI_VECTOR: u32 = 1 << 1;
pub const KVM_VCPUEVENT_VALID_SHADOW: u32 = 1 << 2;
pub const KVM_VCPUEVENT_VALID_SMM: u32 = 1 << 3;
pub const KVM_VCPUEVENT_VALID_PAYLOAD: u32 = 1 << 4;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmDebugregs { pub db: [u64; 4], pub dr6: u64, pub dr7: u64, pub flags: u64, pub reserved: [u64; 9] }

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmXcr { pub xcr: u32, pub reserved: u32, pub value: u64 }

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmXcrs { pub nr_xcrs: u32, pub flags: u32, pub xcrs: [KvmXcr; 16], pub padding: [u64; 16] }

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmXsave { pub region: [u32; 1024] }

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmLapicState { pub regs: [u8; 1024] }

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KvmClockData { pub clock: u64, pub flags: u32, pub pad0: u32, pub realtime: u64, pub host_tsc: u64, pub pad: [u32; 4] }

const _: () = {
    assert!(size_of::<KvmRegs>() == 144);
    assert!(size_of::<KvmSegment>() == 24);
    assert!(size_of::<KvmDtable>() == 16);
    assert!(size_of::<KvmSregs>() == 312);
    assert!(offset_of!(KvmSregs, cr0) == 8 * 24 + 32);
    assert!(offset_of!(KvmSregs, interrupt_bitmap) == 280);
    assert!(size_of::<KvmFpu>() == 416);
    assert!(size_of::<KvmMsrEntry>() == 16);
    assert!(size_of::<KvmCpuidEntry2>() == 40);
    assert!(size_of::<KvmVcpuEvents>() == 64);
    assert!(offset_of!(KvmVcpuEvents, sipi_vector) == 16);
    assert!(offset_of!(KvmVcpuEvents, smi) == 24);
    assert!(offset_of!(KvmVcpuEvents, exception_has_payload) == 55);
    assert!(offset_of!(KvmVcpuEvents, exception_payload) == 56);
    assert!(size_of::<KvmDebugregs>() == 128);
    assert!(size_of::<KvmXcrs>() == 392);
    assert!(size_of::<KvmXsave>() == 4096);
    assert!(size_of::<KvmLapicState>() == 1024);
    assert!(size_of::<KvmClockData>() == 48);
};
