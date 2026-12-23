//! x86 (AMD SVM) pure logic: VMCB layout, intercepts, exit codes, event injection codecs, segment
//! conversion, XSAVE UABI, SVM feature parsing. No hardware access; host-tested.
//! Source of truth: AMD APM Vol. 2 ch. 15 and appendix B "Layout of VMCB".
pub mod abi;
pub mod caps;
pub mod cpuid;
pub mod emul;
pub mod events;
pub mod flush;
pub mod msr;
pub mod pvclock;
pub mod ioapic;
pub mod lapic;
pub mod pic;
pub mod pit;
pub mod seg;
pub mod smm;
pub mod svmabi;
pub mod vmcb;
pub mod walk;
pub mod xsave;
