//! EXI bus constants.
//!
//! Every constant here depends on a fact in `docs/exi-facts.md`, and most of
//! those facts are not verified yet (AGENTS.md, hard rule 4). Nothing in the
//! capture format or the generic decoder depends on these values: they are
//! used only for display hints and by the synthetic capture generator. When a
//! fact is confirmed or refuted, update the constant and the doc together.

/// Nominal EXI clock speeds that software can select, in hertz.
///
/// Status: **unverified** (`docs/exi-facts.md`, "Bus": "Software selects a
/// nominal 1, 2, 4, 8, 16 or 32 MHz clock"). Check against the libogc EXI
/// speed constants before relying on it.
pub const UNVERIFIED_NOMINAL_SPEEDS_HZ: [u32; 6] = [
    1_000_000, 2_000_000, 4_000_000, 8_000_000, 16_000_000, 32_000_000,
];

/// Largest immediate (non-DMA) transfer, in bytes.
///
/// Status: **unverified** (`docs/exi-facts.md`, "Bus": "Transfers are
/// immediate (up to 4 bytes) or DMA (32-byte multiples)").
pub const UNVERIFIED_IMMEDIATE_MAX_BYTES: usize = 4;

/// DMA transfer granularity, in bytes.
///
/// Status: **unverified** (`docs/exi-facts.md`, "Bus", same row as
/// [`UNVERIFIED_IMMEDIATE_MAX_BYTES`]).
pub const UNVERIFIED_DMA_BLOCK_BYTES: usize = 32;

/// Operator note: which memory card slot SP1der can see.
///
/// Status: **not verified** (`docs/exi-facts.md`, "Channels and
/// visibility": "From SP1, the CLK, DO and DI lines carry all channel 0
/// traffic" and "SP1 cannot see memory card slot B (channel 1)", both
/// `owner-research`). [`crate::device::OperatorAction`] adds it to every
/// action that waits for console traffic. Confirm by continuity check in
/// M2; if it is refuted, change or drop this note.
pub const UNVERIFIED_SLOT_A_NOTE: &str =
    "SP1der sees only EXI channel 0: a memory card adapter must be in slot A, not slot B.";
