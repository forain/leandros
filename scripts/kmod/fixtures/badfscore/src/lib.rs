#![no_std]
kmod_rt::module! { name: "hello", init: init }
/// Asks the module's own copy of the table of stacked mounts, which the kernel never fills.
fn init() -> i32 {
    fscore::stack::pinned(1) as i32
}
