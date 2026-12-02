//! SP1der capture file format and EXI decoders.
//!
//! This crate has no OS dependencies: it never opens files, spawns threads or
//! reads the clock. Callers pass in [`std::io::Read`] / [`std::io::Write`]
//! values or byte slices, so the same code runs in the CLI, the MCP server and
//! the browser (`wasm32-unknown-unknown`).
//!
//! - [`sp1cap`]: the `.sp1cap` capture file reader and writer.
//! - [`model`]: the generic EXI transaction model.
//! - [`decode`]: the one-line-per-transaction decoder with repeat collapsing.
//! - [`synth`]: deterministic synthetic captures and traffic for tests.
//! - [`device`]: the capture device interface and a simulated device.
//! - [`exi`]: EXI constants, each tied to its entry in `docs/exi-facts.md`.

pub mod decode;
pub mod device;
pub mod exi;
pub mod model;
pub mod sp1cap;
pub mod synth;
mod text;

pub use sp1der_proto as proto;
