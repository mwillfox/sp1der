# sp1der-fw

Analyzer firmware for the RP2350 on a Raspberry Pi Pico 2, on [embassy-rp](https://crates.io/crates/embassy-rp).

**Status: compile-only skeleton.** It builds, and its parts are wired together, but none of it has run on hardware. M1 validates it on a bare Pico 2 with the self-test jumpers ([architecture.md](../../docs/architecture.md#milestones)).

## Build

This directory is its own Cargo workspace ([decision 13](../../docs/decisions.md)). Build from here; `.cargo/config.toml` sets the `thumbv8m.main-none-eabihf` target.

```sh
rustup target add thumbv8m.main-none-eabihf
cd crates/sp1der-fw
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo build --locked             # and --release
cargo run --release              # flash over a debug probe with probe-rs, stream the defmt log
```

`cargo run` needs [probe-rs](https://probe.rs) and a debug probe on the Pico 2's SWD pins. Without a probe, convert the ELF to UF2 (for example with `picotool uf2 convert`) and copy it to the Pico 2 in BOOTSEL mode. Logs then go nowhere: they use defmt over RTT.

Stack overflow faults instead of corrupting memory: `main` sets the Cortex-M33 stack limit register (MSPLIM) to the end of the statics, so no `flip-link` is needed.

## Pins

The same assignment works on the SP1der board and on a loose Pico 2. It is defined once, in [`src/pins.rs`](src/pins.rs), and reported in `DeviceInfo` as the pin map.

| GPIO | Use | Direction |
| --- | --- | --- |
| 2 | CLK | Input only |
| 3 | DO | Input only |
| 4 | DI | Input only |
| 5 | CS | Input only |
| 6 | INT | Input only |
| 7 | EXTIN | Input only |
| 8 | SPARE0 | Input only |
| 9 | SPARE1 | Input only |
| 10 | Self-test generator CLK | High impedance except during a self-test |
| 11 | Self-test generator DO | High impedance except during a self-test |
| 12 | Self-test generator DI | High impedance except during a self-test |
| 13 | Self-test generator CS | High impedance except during a self-test |

- Signal `n` sits on GPIO `2 + n`, using the signal ids of `sp1der-proto` (`Signal`). One `in pins, 4` reads CLK, DO, DI and CS; one `in pins, 8` reads a raw sample whose bit `n` is signal `n`.
- **Hard rule 1.** The capture GPIOs are claimed as plain SIO inputs, with output disabled, and never handed to a PIO block or any other function. Nothing in the RP2350 can drive them. The PIO still reads them: `IN`, `WAIT` and `JMP PIN` see every GPIO's input whatever its function.
- **Bench loopback.** Wire GPIO 10 to 2, 11 to 3, 12 to 4 and 13 to 5, each through a series resistor (about 100 Ω). These are the self-test jumpers. Never fit them while the board is in a console, or while a DUT is fitted and not held in reset.

## Design

### Protocol capture (PIO0)

Two state machines watch the inputs; neither drives a pin.

- **Sampler (SM0).** Waits for each sampling edge of CLK and shifts in a 4-bit sample: CLK, DO, DI, CS. CLK was just seen high, so bit 0 marks a real sample. 8 samples fill a word, and DMA moves each word into the ring buffer. That is 4 bits per edge: about 13.5 MB/s during bursts at 27 MHz, nothing while the bus is idle.
- **CS watcher (SM1).** Counts a 30-bit timestamp (one count per 3 system clocks, 20 ns at 150 MHz) and pushes one event word per CS edge. At each assert it raises a PIO IRQ flag. The sampler checks the flag after each sample and, when set, clears it and inserts a marker nibble, so each CS window is marked inside the sample stream itself.
- **Parser** ([`src/parser.rs`](src/parser.rs)). Pairs marked windows with assert events, builds the transaction's DO and DI bytes, and emits transaction records (timestamped at the assert edge) and edge records for each CS edge. A window that ends with no later activity is closed by flushing the sampler's partial word (`push noblock`). The parser has no hardware dependencies, so it can move into a host-testable crate.

Polarity assumptions (CS active low, sampling on the rising edge, MSB first) are not `verified` in [exi-facts.md](../../docs/exi-facts.md). They live in [`src/exi.rs`](src/exi.rs) and are applied through pad input and output inversion and the byte assembler's bit order, so the PIO programs themselves never depend on them (hard rule 4).

Known limits of the draft, for M1 and M4:

- A sample taken after CLK has already fallen (the timing margin at high clock rates) reads as padding and is lost; the parser counts such nibbles where it can.
- A window whose first clock edge comes within about 4 system clocks of its CS assert gets its marker one sample late.
- Clock edges with CS deasserted (other devices on the shared lines) are counted and dropped; transactions framed by clock gaps are not produced yet.
- The clock frequency field of transaction records is 0 (unknown).

### DMA ring buffer

DMA channel 0 copies sampler words into a 384 KiB ring and chains to channel 1, which writes the ring's start address back into channel 0's write-address trigger register, so the next lap starts at once. The DMA's own address wrapping only covers rings up to 32 KiB. Each lap raises `DMA_IRQ_1`, which counts laps, so the writer's position is exact however far the reader falls behind. The DMA never waits for the reader. When the writer gets more than a ring ahead, the capture loop sends an overflow record and resynchronizes at the next CS window. A CS watcher event queue that fills, or a state machine stalled on a full FIFO, is reported the same way. Loss is never silent.

CS watcher events reach the CPU through `PIO0_IRQ_1`, which stamps each with the device clock. The stamp resolves the 30-bit counter's wraps (every 21.5 s at 150 MHz).

### Self-test (PIO1)

- **Safety checks first** ([`src/selftest.rs`](src/selftest.rs)). The firmware watches CLK for 100 ms (`SELF_TEST_WATCH_MS`) and refuses with `ClockActivity` on any edge. A bare Pico 2 cannot sense SP1's 3.3 V (`ConsolePowered` stays reserved) or the DUT supply, and cannot hold a DUT in reset, so "hold the DUT in reset" is refused with `DutResetUnavailable`. The host must have the operator confirm the board is out of a console.
- **Generator.** One state machine drives CLK (side-set), CS (`SET`) and DO and DI (`OUT`) on the generator GPIOs, so it plays both the master and the device. Data changes while CLK is low and is steady across the sampling edge. The generator clock is half the state machine clock, from about 1.1 kHz to 75 MHz at 150 MHz. Its GPIOs are high impedance before and after the test.
- **Traffic.** Transactions of 1 to 8 bytes with random DO and DI bytes, from a xorshift32 seeded by the command. This pattern is provisional: the host must reproduce it, so it moves into a crate the host shares when the host side of the self-test is written.
- The self-test arms a protocol capture with an immediate trigger, feeds the generator and finishes with `SelfTestDone` once every transaction has arrived.

### USB

One vendor-bulk interface, found by the class triple from `sp1der_proto::usb` (`FF`/`53`/`01`, interface string `SP1der capture`), with 64-byte bulk endpoints. Every byte comes from `sp1der-proto` (hard rule 2):

- Messages are encoded with `encode_frame_in_place` into the one frame buffer.
- Records are sent with `RecordFrames`, the step-by-step form of `send_record_frames`, so the async USB write can wait between frames. It checks `MAX_RECORD_BODY`, and splits large records into parts in consecutive frames.
- Each frame is one USB transfer, ended by a zero-length packet when it fills whole packets.

Commands: `GetInfo`, `GetStatus`, `Abort`, `Arm` (protocol mode; immediate or CS falling trigger) and `SelfTest`. Raw timing mode and the byte pattern and INT edge triggers are not written yet, and their capability bits are clear. `SetPower` replies `Unsupported`. The USB vendor and product IDs are provisional (a pid.codes test ID, `sp1der_proto::usb`). WebUSB and Microsoft OS 2.0 descriptors, CMSIS-DAP, the CDC UART bridge and the current monitor are later work.

### Versions

The pre-1.0 embassy crates are pinned to exact versions in `Cargo.toml`: embassy-rp 0.10.0, embassy-executor 0.10.0, embassy-usb 0.6.0, embassy-time 0.5.1, embassy-sync 0.8.0, embassy-futures 0.1.2, and pio 0.3.0 (the version embassy-rp 0.10 loads). embassy-rp 0.10.0 has [embassy#6015](https://github.com/embassy-rs/embassy/issues/6015): the executor stalls when several `Pio` instances are dropped after `main` returns. The fix is on embassy's main branch, not in a release yet. The firmware moves every PIO object into a task that never ends, and `main` never returns.

## Testing the PIO programs off hardware

Checked in December 2026; nothing found runs these programs unmodified.

- [picoem](https://github.com/0x4D44/picoem) (`rp2350-emu` 0.2.6, `picoem-common` 0.2.2 on crates.io, MIT or Apache-2.0) is a cycle-level RP2040/RP2350 emulator whose `PioBlock` can be stepped on its own with GPIO input values. It is the closest fit, but it treats `wait jmppin` as a no-op and implements `mov x, status` only for FIFO levels, not the RP2350's IRQ flag status. The sampler and the CS watcher depend on both. Its README calls it a personal research project with no maintenance commitment.
- [rp2040-pio-emulator](https://github.com/NathanY3G/rp2040-pio-emulator) (`pioemu`, Python) emulates one state machine, not a whole PIO block, and does not implement the `IRQ` instruction or `WAIT IRQ`. The sampler and the CS watcher run together and talk through an IRQ flag.
- The official `pioasm` assembles programs but does not simulate them.

So M1 tests the programs on hardware, with the loopback self-test. If off-hardware tests become worth it, the options are adding `wait jmppin` and IRQ status to picoem's `PioBlock` upstream, or a small instruction-level model of the subset these programs use, driven by recorded or synthetic pin traces.
