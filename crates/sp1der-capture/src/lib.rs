//! The hardware-independent half of the SP1der analyzer's protocol capture.
//!
//! `no_std` and allocation-free. The firmware (`crates/sp1der-fw`) runs it
//! on the RP2350; keeping it out of the firmware lets `cargo test` check it
//! on the host, and lets the host reproduce the self-test traffic.
//!
//! - [`programs`]: the PIO programs (sampler, CS watcher, generator).
//! - [`parser`]: turns the sampler words and CS watcher events into
//!   capture records.
//! - [`stream`]: the drain loop between the capture's streams and the
//!   parser, which puts every data loss before the records it affects.
//! - [`events`]: the CS watcher event queue, which marks where events were
//!   lost.
//! - [`exi`]: the EXI facts the capture assumes that are not `verified` in
//!   `docs/exi-facts.md`, in one place (AGENTS.md, hard rule 4).
//! - [`pattern`]: the self-test generator's traffic.

#![no_std]

pub mod events;
pub mod exi;
pub mod parser;
pub mod pattern;
pub mod programs;
pub mod stream;
