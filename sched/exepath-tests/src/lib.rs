//! Host tests of the table of program paths, included verbatim: its tests are in the file, and `sched` itself does not
//! link on the host (it needs the arch crates).
#![cfg(test)]
#![allow(dead_code)]

#[path = "../../src/exepath.rs"]
mod exepath;
