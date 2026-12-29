//! Host tests of init's command-line reader and of the decisions of its memory guard and of its session question, included verbatim: the tests are in the files, and init itself is built
//! without std and has no host test build.
#![cfg(test)]
#![allow(dead_code)]

#[path = "../../src/rootspec.rs"]
mod rootspec;
#[path = "../../src/memguard.rs"]
mod memguard;
#[path = "../../src/session.rs"]
mod session;
