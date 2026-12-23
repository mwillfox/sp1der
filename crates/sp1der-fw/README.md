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

The hardware-independent half of the capture lives in [`crates/sp1der-capture`](../sp1der-capture): the PIO programs, the stream parser, the EXI assumptions and the self-test traffic. It is a member of the root workspace, so `cargo test` at the repository root tests it on the host, and the host can reproduce the self-test traffic from it.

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

Two state machines watch the inputs; neither drives a pin. Their programs are in [`sp1der_capture::programs`](../sp1der-capture/src/programs.rs).

- **Sampler (SM0).** Waits for each sampling edge of CLK and shifts in a 4-bit sample: CLK, DO, DI, CS. CLK was just seen high, so bit 0 marks a real sample. 8 samples fill a word, and DMA moves each word into the ring buffer. That is 4 bits per edge: about 13.5 MB/s during bursts at 27 MHz, nothing while the bus is idle.
- **CS watcher (SM1).** Counts a 30-bit timestamp (one count per 3 system clocks, 20 ns at 150 MHz) and pushes one event word per CS edge. At each assert it raises a PIO IRQ flag.
- **Window markers.** The sampler checks the flag after each sample. When it is set, the next loop takes its sample, then inserts a marker nibble and clears the flag. Each CS window is therefore marked inside the sample stream itself, after its second sample.
- **Timing.** The marker work is split across two loops, so no path runs more than 3 instructions between a sampling edge and the next `wait 0`. At 150 MHz that `wait 0` always issues while CLK is still low, for clocks up to about 30 MHz: at 27 MHz the low half lasts from 2.8 to 5.6 system clocks after the edge, and the `wait 0` issues 4 to 5 clocks after it. No overclock is needed. That leaves about half a cycle of slack, so nothing else may take a sampler cycle during a burst: an instruction the CPU executes on the sampler (`push noblock`, below) takes one, and can make it miss an edge. The firmware only does that between windows.
- **Parser** ([`sp1der_capture::parser`](../sp1der-capture/src/parser.rs)). Pairs marked windows with assert events, builds the transaction's DO and DI bytes, and emits transaction records (timestamped at the assert edge) and edge records for each CS edge. Timestamps use 128-bit arithmetic, so they stay exact for any capture length.
- **Settle points.** When a drain pass catches up between windows, with a window or events pending, the engine flushes the sampler twice (`push noblock`) and reads its program counter in between. "Between windows" means the open window's deassert has arrived and CS reads deasserted on its input right before each flush. If the second flush pushed an empty word and no event arrived meanwhile, no sample came between the two flushes, and the program counter says whether the sampler owes a marker. With that the parser closes the open window at its deassert, emits windows with no clock edges, and gives a window with a single clock edge its one bit, all without waiting for the next marker. Runs of clockless windows never pile up in the event queue. The last windows of a capture are emitted too, unless the sampler was halted part way through a sample (program counter offsets 3 to 5 or 9); then `Parser::finish` closes the open window, and clockless windows after it are not emitted.

**Consistency checks.** The parser checks every marker-to-event pairing and reports a desync when one cannot be right:

- a marker with no assert event before it;
- an assert event later than the word that holds its marker;
- a marker whose second held sample has CS deasserted;
- a window opened after an empty-flagged window that gets no sample of its own before the next marker (see below).

The engine then restarts both streams together and sends an overflow record.

**Ambiguous windows.** The watcher marks a window empty when the sampler has not cleared the window flag by the deassert. A window with a single clock edge looks the same: the sampler took one sample and puts the marker after the next, which belongs to the next window. A settle point between the two windows tells them apart. Without one, the parser reports a loss (an overflow record) before either window's records and drops both transactions, keeping their edge records, whose times are exact. A two-edge window whose deassert beats the sampler clearing the flag is also flagged empty, but has its own marker, so the parser would pair every later window one off. The fourth check above catches that before any shifted record goes out.

Polarity assumptions (CS active low, sampling on the rising edge, MSB first) are not `verified` in [exi-facts.md](../../docs/exi-facts.md). They live in [`sp1der_capture::exi`](../sp1der-capture/src/exi.rs) and are applied through pad input and output inversion and the byte assembler's bit order, so the PIO programs themselves never depend on them (hard rule 4).

Known limits of the draft, for M1 and M4:

- A sample taken after CLK has already fallen reads as padding and is lost; the parser counts such nibbles where it can. Above about 30 MHz the sampler cannot keep up at 150 MHz.
- A window whose first clock edge comes within about 4 system clocks of its CS assert gets its marker one sample late, and its first bit lands in the previous window.
- A window with no clock edges, or with one, directly followed by another window with no settle point between them is reported as a loss (see above), even when it really was clockless. Back-to-back windows a few microseconds apart never get a settle point between them.
- The shift check reports a desync, and so a restart, when the window after an empty-flagged one really has only one or two clock edges.
- A settle-point flush runs only when CS reads deasserted. The CS read and the write that executes the `push noblock` run with interrupts masked. In the release build there are 5 instructions between the load and the store (`ldr` from SIO `GPIO_IN`; `lsls`, `bmi`, `movs`, `mov.w`, `movt`; `str` to `SM0_INSTR`), about 7 to 10 system clocks (47 to 67 ns at 150 MHz) once the bus write lands. This is estimated from the instruction count, not measured. A window whose CS assert reaches the input in that gap, and whose first clock edges follow within a few system clocks, can still lose a sample edge, unreported. M1 should measure this on the bench (27 MHz loopback traffic, with drains forced between windows).
- Clock edges with CS deasserted (other devices on the shared lines) are counted and dropped; transactions framed by clock gaps are not produced yet. A settle-point flush during such traffic can make the sampler miss one of those edges, which is dropped anyway.
- The clock frequency field of transaction records is 0 (unknown).

### Buffers and data loss

- **Ring.** DMA channel 0 copies sampler words into a 256 KiB ring and chains to channel 1, which writes the ring's start address back into channel 0's write-address trigger register, so the next lap starts at once. (The DMA's own address wrapping only covers rings up to 32 KiB.)
- **Laps.** Each lap raises `DMA_IRQ_1`, which counts laps, so the writer's position is exact however far the reader falls behind. The DMA never waits for the reader. `Capture::next_word` refuses a word the writer has lapped, checking before and after the read. The position is read so that it can only fall short, never overshoot, and a lap that ends during the read is retried, so the estimate is never a lap behind.
- **Events.** CS watcher events reach the CPU through `PIO0_IRQ_1`, which moves them, stamped with the device clock, into a 16,384-event queue (128 KiB, [`sp1der_capture::events`](../sp1der-capture/src/events.rs)). The stamp resolves the 30-bit counter's wraps (every 21.5 s at 150 MHz). The parser takes events only when it needs them, so they wait in that queue in step with the sampler words in the ring.
- **Loss.** A ring overrun, a full event queue, a state machine stalled on a full FIFO, or a parser desync is data loss. Each is reported where it happened in the streams, before any record built from data after it ([`sp1der_capture::stream`](../sp1der-capture/src/stream.rs)):
  - a ring overrun at the overwritten word;
  - a sampler stall at the first word after the last clean stall check (the writer position is read before each check);
  - a full event queue or a watcher stall at the first missing event: the queue records the gap, and the event interrupt checks the watcher's stall flag before every word it moves.

  The engine then stops both state machines, drops every unread word and event, restarts both streams at the same moment, and sends one overflow record. The parser continues with a time offset, at the next complete window. Once the capture has stopped, a loss drops what is left instead, so it is reported once. An ambiguous window (above) is reported the same way, but needs no restart: the streams are still in step. Loss is never silent.
- **Counts.** `overflows` in `Status` and `Finished` counts overflow records sent and every send (a message, or a record with all its parts) the device failed to send whole, once per send however many frames it had. One loss whose overflow record is also dropped counts twice. It is 0 only when nothing was lost.

### Bounded waits (hard rule 6)

- The capture loop wakes every 100 µs and runs one drain pass. A pass ends at a 5 ms budget or the capture's deadline. Both are checked every time the parser loop returns: after every send, and at least every 256 parser steps. 256 steps should take a fraction of a millisecond with no await (M1 measures it), and after each such run the engine yields the executor, so command replies and USB run during a long backlog. So a pass overruns by at most one send.
- A send is one message, or one record with all its parts, and gets at most 250 ms in all, its leading `0x00` included. What is left then is dropped, the send counts as one overflow, and the link is marked stalled. The frames already written used their `seq`s and the cut one used its own, so the host sees a gap.
- With the host reading, a full 2 KiB frame leaves in about 2 ms, and the largest record (two 16 KiB directions, 17 frames) in about 30 ms. So a pass lasts a few ms, about 35 ms with the largest record.
- While the link is stalled, every capture send is dropped at once, without encoding, until a probe gets through. Each dropped send, even a multi-part record, counts as one overflow and uses one `seq`, so the host sees a gap when it reads again. The probe is one lone `0x00`, with a 2 ms timeout, every 10 ms. So with a host that stops reading, the first pass lasts at most 5 ms + 250 ms, and every later pass at most about 7 ms. `Triggered` and `Finished`, command replies, and `Armed` (a new capture also forgets the stall) are always tried with the full 250 ms. Parsing goes on while frames are dropped; the ring overruns only if the parser itself falls behind the bus.
- After a frame that failed part way, the next frame is preceded by a lone `0x00` (the protocol allows one at any time), so the host loses only the cut frame, not the next one too.
- A host `Abort` waits for the engine's current send at most: the engine steps aside for the command task between sends. That is up to 250 ms, about 30 ms for the largest record with the host reading, and 2 ms or less while the link is stalled. The pass then ends at the next return of the parser loop.
- After the capture stops, the engine sends what is left with a 2 s budget, checked the same way, then reports the rest as lost, once (not at all if nothing was left).

### Self-test (PIO1)

- **Safety checks first** ([`src/selftest.rs`](src/selftest.rs)). The firmware watches CLK for 100 ms (`SELF_TEST_WATCH_MS`) and refuses with `ClockActivity` on any edge. A bare Pico 2 cannot sense SP1's 3.3 V (`ConsolePowered` stays reserved) or the DUT supply, and cannot hold a DUT in reset, so "hold the DUT in reset" is refused with `DutResetUnavailable`. The host must have the operator confirm the board is out of a console.
- **Last check before driving.** Right before the generator is enabled, with no await in between, the engine checks for a pending abort and watches CLK again for 2 ms in a busy loop. This closes the gap after the first watch.
- **Generator.** One state machine drives CLK (side-set), CS (`SET`) and DO and DI (`OUT`) on the generator GPIOs, so it plays both the master and the device. Data changes while CLK is low and is steady across the sampling edge. The first clock edge comes 9 state machine cycles after CS asserts. The generator clock is half the state machine clock, from about 1.1 kHz to 75 MHz at 150 MHz.
- **Generator pins at rest.** The GPIOs are high impedance before and after the test. While high impedance, CLK is pulled to its idle level and CS to deasserted. With the jumpers fitted, the capture inputs then stay quiet during the clock check instead of floating.
- **Traffic** ([`sp1der_capture::pattern`](../sp1der-capture/src/pattern.rs)). Transactions of 1 to 8 bytes with random DO and DI bytes, from a xorshift32 seeded by the command. Provisional, and shared, so the host can reproduce it.
- **Run.** The self-test arms a protocol capture with an immediate trigger, feeds the generator's 8-word TX FIFO every 100 µs, and finishes with `SelfTestDone` once every transaction has arrived.
- **Panics and faults** ([`src/fault.rs`](src/fault.rs)). They first stop PIO1, force the generator GPIOs' output enable off, and stop the ring DMA, then log and halt. This also works after a stack overflow: `HardFault` is an assembly entry that clears MSPLIM and switches to a 1 KiB fault stack of its own before it runs any Rust, so it cannot fault again on the overflowed stack. Every other exception and every interrupt without a handler (`DefaultHandler`) goes to the same entry.

### USB

One vendor-bulk interface, found by the class triple from `sp1der_proto::usb` (`FF`/`53`/`01`, interface string `SP1der capture`), with 64-byte bulk endpoints. Every byte comes from `sp1der-proto` (hard rule 2):

- Messages are encoded with `encode_frame_in_place` into the one frame buffer.
- Records are sent with `RecordFrames`, the step-by-step form of `send_record_frames`, so the async USB write can wait between frames. It checks `MAX_RECORD_BODY`, and splits large records into parts in consecutive frames.
- Each frame is one USB transfer, ended by a zero-length packet when it fills whole packets.

Commands: `GetInfo`, `GetStatus`, `Abort`, `Arm` (protocol mode; immediate or CS falling trigger) and `SelfTest`. Raw timing mode and the byte pattern and INT edge triggers are not written yet, and their capability bits are clear. `SetPower` replies `Unsupported`. The USB vendor and product IDs are provisional (a pid.codes test ID, `sp1der_proto::usb`). WebUSB and Microsoft OS 2.0 descriptors, CMSIS-DAP, the CDC UART bridge and the current monitor are later work.

### Versions

The pre-1.0 embassy crates are pinned to exact versions in `Cargo.toml`: embassy-rp 0.10.0, embassy-executor 0.10.0, embassy-usb 0.6.0, embassy-time 0.5.1, embassy-sync 0.8.0, embassy-futures 0.1.2. `sp1der-capture` pins pio 0.3.0, the version embassy-rp 0.10 loads. embassy-rp 0.10.0 has [embassy#6015](https://github.com/embassy-rs/embassy/issues/6015): the executor stalls when several `Pio` instances are dropped after `main` returns. The fix is on embassy's main branch, not in a release yet. The firmware moves every PIO object into a task that never ends, and `main` never returns.

## Testing the PIO programs off hardware

Checked in December 2026; nothing found runs these programs unmodified.

- [picoem](https://github.com/0x4D44/picoem) (`rp2350-emu` 0.2.6, `picoem-common` 0.2.2 on crates.io, MIT or Apache-2.0) is a cycle-level RP2040/RP2350 emulator whose `PioBlock` can be stepped on its own with GPIO input values. It is the closest fit, but it treats `wait jmppin` as a no-op and implements `mov x, status` only for FIFO levels, not the RP2350's IRQ flag status. The sampler and the CS watcher depend on both. Its README calls it a personal research project with no maintenance commitment.
- [rp2040-pio-emulator](https://github.com/NathanY3G/rp2040-pio-emulator) (`pioemu`, Python) emulates one state machine, not a whole PIO block, and does not implement the `IRQ` instruction or `WAIT IRQ`. The sampler and the CS watcher run together and talk through an IRQ flag.
- The official `pioasm` assembles programs but does not simulate them.

So M1 tests the programs on hardware, with the loopback self-test. What can be tested without the PIO is tested on the host: `sp1der-capture`'s unit tests cover the parser (pairing, empty and single-edge windows, settle points, padding, desync detection, timestamps over long captures), the drain loop against a model of the sampler and the watcher (every loss reported once, before any record it affects, no record one window off, no settle point during an open window, drains at random points), the event queue's gaps, the generator's word encoding, and the programs' sizes and wrap points. The drain-loop tests run the shared pump and parser against that model's `Streams`, not the firmware's: the firmware's own ordering (the stall check against the writer position read before it, `Capture::recover`, the settle-point guards in `Capture::settle_point`) is checked by review and, in M1, on the bench. If off-hardware tests become worth it, the options are adding `wait jmppin` and IRQ status to picoem's `PioBlock` upstream, or a small instruction-level model of the subset these programs use, driven by recorded or synthetic pin traces.
