//! Host tests of init's command-line reader, included verbatim: the tests are in the file, and init itself is built
//! without std and has no host test build.
#![cfg(test)]
#![allow(dead_code)]

#[path = "../../src/rootspec.rs"]
mod rootspec;
