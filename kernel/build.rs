//! Tells cargo about the kernel's inputs that rustc does not see: the linker scripts and the linker wrapper.
//! build-all.sh passes their names and a checksum over their content, so a new time alone links nothing again and an old
//! time hides nothing. Everything else is tracked by cargo itself: sources and `include_str!`/`include_bytes!` files (by
//! content with build-all.sh's CARGO_UNSTABLE_CHECKSUM_FRESHNESS), features, RUSTFLAGS, the target spec, the compiler.
//! The build tag is written after the link and is no input at all.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for var in ["LEANDROS_KERNEL_LD", "LEANDROS_KERNEL_LD2", "LEANDROS_KERNEL_LD_SUM"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
}
