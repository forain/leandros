//! LeandrOS installer library. See README.md for the CLI and the progress
//! line format.
#![allow(dead_code)]

pub mod mkhome;
pub mod ntfs;
pub mod windows;

// Shared with userland/espctl (no fork): block cache, partition scan, limine.conf.
#[path = "../../espctl/src/conf.rs"]
pub mod conf;
#[path = "../../espctl/src/dev.rs"]
pub mod dev;
#[path = "../../espctl/src/disks.rs"]
pub mod disks;

pub mod contents;
pub mod copy;
pub mod dualboot;
pub mod esp;
pub mod gpt;
pub mod identity;
pub mod install;
pub mod plan;
pub mod progress;
pub mod rpi;
pub mod setup;
pub mod sbguard;
pub mod secureboot;
pub mod shrink;
