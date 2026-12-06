//! What the firmware assumes about the EXI bus's electrical behaviour.
//!
//! None of these is `verified` in `docs/exi-facts.md` (AGENTS.md, hard rule
//! 4): source code shows what software asks the EXI controller to do, not
//! the levels and edges on the wire. Each assumption lives here, once, and
//! is applied through pad settings (input and output inversion) and the
//! bit order of the byte assembler, so the PIO programs themselves never
//! depend on it. M1 (loopback) checks that capture and generator agree;
//! M4 (real captures) checks the assumptions against a console.

use sp1der_proto::{ChipSelect, Edge};

/// The chip select SP1 carries: EXI channel 0, device 2.
///
/// `docs/exi-facts.md`, Channels and visibility: "SP1 is EXI channel 0,
/// device 2" (`verified`). The analyzer sees only SP1's chip select, so
/// every CS-framed transaction it records is device 2.
pub const SP1_CS: ChipSelect = ChipSelect(2);

/// Chip select is asserted low.
///
/// `docs/exi-facts.md`, Bus: "Chip selects are active low" (`secondary`).
/// Applied by inverting the CS capture input and the generator's CS
/// output, so the PIO programs see "asserted" as 1.
pub const CS_ACTIVE_LOW: bool = true;

/// The edge of CLK on which DO and DI are sampled. The other edge is
/// where they change.
///
/// `docs/exi-facts.md`, Bus: "DO and DI change on the falling edge of CLK
/// and are sampled on the rising edge. CLK idles low." (`unverified`).
/// Applied by inverting the CLK capture input and the generator's CLK
/// output when it is [`Edge::Falling`], so the PIO programs always see a
/// rising sampling edge. The generator idles CLK at the level before the
/// sampling edge.
pub const SAMPLE_EDGE: Edge = Edge::Rising;

/// Bytes travel most significant bit first on DO and DI.
///
/// `docs/exi-facts.md`, Bus: "Bytes travel most significant bit first on DO
/// and DI." (`unverified`). Used by the capture's byte assembler and the
/// self-test generator.
pub const MSB_FIRST: bool = true;

/// The CS edge that starts a transaction, as recorded in edge records.
pub const CS_ASSERT_EDGE: Edge = if CS_ACTIVE_LOW {
    Edge::Falling
} else {
    Edge::Rising
};

/// The CS edge that ends a transaction, as recorded in edge records.
pub const CS_DEASSERT_EDGE: Edge = if CS_ACTIVE_LOW {
    Edge::Rising
} else {
    Edge::Falling
};

/// Whether the CLK input and the generator's CLK output are inverted, so
/// that the sampling edge is a rising edge inside the PIO.
pub const INVERT_CLK: bool = matches!(SAMPLE_EDGE, Edge::Falling);

/// Whether the CS input and the generator's CS output are inverted, so that
/// "asserted" reads as 1 inside the PIO.
pub const INVERT_CS: bool = CS_ACTIVE_LOW;

/// Bit `i` (0 = first on the wire) of a byte, in wire order.
pub const fn wire_bit(byte: u8, i: u32) -> bool {
    let shift = if MSB_FIRST { 7 - i } else { i };
    (byte >> shift) & 1 != 0
}

/// Append one received bit to a partly assembled byte, in wire order.
/// `i` is the bit's position in the byte (0 = first on the wire).
pub const fn put_wire_bit(byte: u8, i: u32, bit: bool) -> u8 {
    let shift = if MSB_FIRST { 7 - i } else { i };
    byte | ((bit as u8) << shift)
}
