//! Host tests of the wedge reporter, included verbatim: its tests are in the file, and `sched` itself does not link on
//! the host (it needs the arch crates).
#![cfg(test)]
#![allow(dead_code)]

const MAX_CPUS: usize = 64;

#[path = "../../src/wedge.rs"]
mod wedge;
