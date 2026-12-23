//! EXI bus constants.
//!
//! Every constant here depends on a fact in [`docs/exi-facts.md`], and each
//! doc comment links the table section that holds its row and quotes the
//! row's status. Following AGENTS.md, hard rule 4, a constant whose fact is
//! not `verified` keeps the `UNVERIFIED_` prefix, so code that depends on a
//! guess says so at the use site. When a fact is confirmed or refuted,
//! update the constant, its name and the doc together.
//!
//! Nothing in the capture format depends on these values. They are used
//! for display hints, operator notes and by the synthetic capture
//! generator. The generic decoder uses one, [`UNVERIFIED_CS_ASSERT_EDGE`],
//! only to tell which transaction a chip select edge record belongs to
//! when filtering by chip select.
//!
//! [`docs/exi-facts.md`]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md

use sp1der_proto::Edge;

/// Nominal EXI clock speeds that software can select, in hertz, in the
/// order of their 3-bit `CLK` field values 0 to 5.
///
/// Status: **verified** ([exi-facts, "Bus"]: "Software selects one of six
/// nominal clocks, named 1, 2, 4, 8, 16 and 32 MHz"). These are names only:
/// the real frequencies are a separate, `secondary` fact.
///
/// [exi-facts, "Bus"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#bus
pub const NOMINAL_SPEEDS_HZ: [u32; 6] = [
    1_000_000, 2_000_000, 4_000_000, 8_000_000, 16_000_000, 32_000_000,
];

/// Largest immediate (non-DMA) transfer, in bytes.
///
/// Status: **verified** ([exi-facts, "Bus"]: "An immediate transfer moves 1
/// to 4 bytes through one 32-bit data register").
///
/// [exi-facts, "Bus"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#bus
pub const IMMEDIATE_MAX_BYTES: usize = 4;

/// Alignment of the DMA address that software passes, in bytes.
///
/// Status: **verified** ([exi-facts, "Bus"]: "Nintendo's SDK and libogc
/// always pass a 32-byte-aligned DMA address"). This is what software does,
/// not a hardware rule: see [`UNVERIFIED_HW_DMA_ADDRESS_ALIGN_BYTES`].
///
/// [exi-facts, "Bus"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#bus
pub const DMA_ADDRESS_ALIGN_BYTES: usize = 32;

/// Alignment of the DMA address that the hardware requires, in bytes.
///
/// Status: **unverified** ([exi-facts, "Bus"]: "The hardware requires a
/// 32-byte-aligned DMA address"). Inferred from what software does
/// ([`DMA_ADDRESS_ALIGN_BYTES`]), not shown.
///
/// [exi-facts, "Bus"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#bus
pub const UNVERIFIED_HW_DMA_ADDRESS_ALIGN_BYTES: usize = 32;

/// DMA transfer lengths are a multiple of this many bytes.
///
/// Status: **unverified** ([exi-facts, "Bus"]: "DMA length must be a
/// multiple of 32 bytes").
///
/// [exi-facts, "Bus"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#bus
pub const UNVERIFIED_DMA_LENGTH_MULTIPLE_BYTES: usize = 32;

/// The EXI channel that Serial Port 1 is on.
///
/// Status: **verified** ([exi-facts, "Channels and visibility"]: "SP1 is
/// EXI channel 0, device 2").
///
/// [exi-facts, "Channels and visibility"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#channels-and-visibility
pub const SP1_CHANNEL: u8 = 0;

/// SP1's device number (chip select) on [`SP1_CHANNEL`].
///
/// Status: **verified** ([exi-facts, "Channels and visibility"]: "SP1 is
/// EXI channel 0, device 2").
///
/// [exi-facts, "Channels and visibility"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#channels-and-visibility
pub const SP1_DEVICE: u8 = 2;

/// Memory card slot A's device number on channel 0, the same channel as
/// SP1 ([`SP1_CHANNEL`]).
///
/// Status: **verified** ([exi-facts, "Channels and visibility"]: "Memory
/// card slot A is channel 0, device 0"). Whether SP1der can see slot A's
/// traffic is a separate fact: see [`UNVERIFIED_SLOT_A_NOTE`].
///
/// [exi-facts, "Channels and visibility"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#channels-and-visibility
pub const SLOT_A_DEVICE: u8 = 0;

/// The boot ROM, RTC and SRAM device number on channel 0, the same channel
/// as SP1 ([`SP1_CHANNEL`]).
///
/// Status: **verified** ([exi-facts, "Channels and visibility"]: "The boot
/// ROM, RTC and SRAM are channel 0, device 1").
///
/// [exi-facts, "Channels and visibility"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#channels-and-visibility
pub const ROM_RTC_SRAM_DEVICE: u8 = 1;

/// The EXI device ID that the Broadband Adapter replies to the device-ID
/// probe.
///
/// Status: **verified** ([exi-facts, "Device-ID probe and BBA detection"]:
/// "The Broadband Adapter replies `0x04020200`"). On the wire it is the 4
/// bytes of [`u32::to_be_bytes`].
///
/// [exi-facts, "Device-ID probe and BBA detection"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#device-id-probe-and-bba-detection
pub const BBA_ID: u32 = 0x0402_0200;

/// Operator note: which memory card slot SP1der can see.
///
/// Status: **owner-research** ([exi-facts, "Channels and visibility"]: "From
/// SP1, the CLK, DO and DI lines carry all channel 0 traffic" and "SP1
/// cannot see memory card slot B (channel 1)", both `owner-research`).
/// [`crate::device::OperatorAction`] adds it to every action that waits for
/// console traffic. Confirm by continuity check in M2; if it is refuted,
/// change or drop this note.
///
/// [exi-facts, "Channels and visibility"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#channels-and-visibility
pub const UNVERIFIED_SLOT_A_NOTE: &str =
    "SP1der sees only EXI channel 0: a memory card adapter must be in slot A, not slot B.";

/// The chip select edge that asserts CS, starting a transaction window.
/// The other edge deasserts it.
///
/// Status: **secondary** ([exi-facts, "Bus"]: "Chip selects are active
/// low"). The analyzer firmware makes the same assumption in
/// `sp1der-capture`'s `exi::CS_ACTIVE_LOW`. [`crate::decode`] uses this
/// only for `--cs` filtering of edge records: an assert edge belongs to the
/// transaction after it, a deassert edge to the one before it. If the fact
/// is refuted, CS edges are attributed to the wrong neighbour under a chip
/// select filter, and [`crate::synth::generate_with_edges`] (and so
/// `fixtures/synthetic-edges.sp1cap`) writes its CS edges with the wrong
/// polarity; nothing else changes.
///
/// [exi-facts, "Bus"]: https://github.com/mwillfox/sp1der/blob/main/docs/exi-facts.md#bus
pub const UNVERIFIED_CS_ASSERT_EDGE: Edge = Edge::Falling;
