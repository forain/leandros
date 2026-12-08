//! x86_64 KVM host side (AMD SVM). `svm` holds the world switch and its host-state rules, `vmrun.s`
//! the VMRUN path itself. The pure VMCB layout and checks live in the `kvm` crate (`kvm::x86`).
pub mod svm;
