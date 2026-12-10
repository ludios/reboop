//! Primitives for carefully rebooting NixOS machines: see doc/spec.md.

pub mod boot;
pub mod bounce;
pub mod btrfs;
pub mod check;
pub mod child;
pub mod config;
pub mod cpu;
pub mod deadline;
pub mod edac;
pub mod facts;
pub mod human;
pub mod initrd;
pub mod luks_password;
pub mod passwords;
pub mod preflight;
pub mod printer;
pub mod processes;
pub mod ram;
pub mod reboot;
pub mod resume;
pub mod smart;
pub mod ssh;
pub mod tmux;
