# SP1der architecture

SP1der has three parts that are usable on their own:
- a **dev board** that plugs into Serial Port 1;
- **Rust firmware** for its RP2350 analyzer;
- a **Rust host workspace**: CLI, MCP server, and browser GUI, all sharing one decoder core.

Facts about the EXI bus that this design depends on are tracked separately, with their verification status, in [exi-facts.md](exi-facts.md).

## Hardware: the SP1der dev board

The board plugs into SP1 with no console modification. A single micro-USB cable runs from the analyzer's Pico 2 to the host. It carries captures, DUT flashing and debugging, and DUT logs.

The first hardware is a small **fit-test and bench breakout board** in `hardware/fit-test/` ([guide](hardware/fit-test-board.md)). Bare, it checks the SP1 tongue, relief, thickness and orientation on a real console. With resistors and a header fitted, it brings SP1's signals out for M1 and M2 bench work. Its outline stays inside the envelope of a published board known to fit the bay, and its guide lists the bay measurements still needed before this board's outline can be drawn.

### Board blocks

- **SP1 edge connector and outline.** Board thickness, outline, gold fingers and orientation marking come from open SP1 board designs (see [exi-facts.md](exi-facts.md#edge-connector-geometry)), then get checked on a real console. The open designs have no keying notch and give no bevel data.
- **Mechanical envelope.** SP1 is the longest port on the underside of the console, under its front right. Nothing may protrude from the back or the sides of the console.
  - **Analyzer section:** must fit entirely within the SP1 bay's footprint and height allowance, with its USB connector where a Broadband Adapter's network jack sits. The bay dimensions are still to be measured.
  - **Planned shape for M3 (not decided): an L.** A small vertical connector fin carries the fingers and the SP1 lines. It stands in the floor slot, as every SP1 board does ([fit-test guide](hardware/fit-test-board.md#how-big-can-the-board-be)). It joins at 90° a flat main board that lies parallel to the bay floor. The flat board carries the analyzer Pico 2 lying flat, with its micro-USB at the jack-end neck: the Pico 2 is 21 mm wide and the neck 26.3 mm (narrowest, deep inside). It also carries standard DUT header footprints (Pico or Arduino style) on its outward face. Candidate joints between fin and main board: a right-angle pin header (cheap, reworkable), a soldered tab and slot (rigid), or rigid-flex (expensive, unlikely). The fit-test board's top-edge header is a first prototype of the header joint.
  - **DUT section:** a socketed DUT is expected to be taller than the bay allows, so it may stand proud of the console's underside. With a DUT fitted, the console is used standing on its side. Without a DUT, the console sits flat as normal.
- **Analyzer.** A standard Raspberry Pi Pico 2 (RP2350, micro-USB), soldered down by its castellated edges (socketing it is an open question, below), with its micro-USB port at the network-jack position. A standard Pico 2 is the easiest RP2350 board to source. The RP2350's USB is full-speed (12 Mbit/s) whatever the connector, so a USB-C module would add cost and sourcing trouble without more bandwidth. The analyzer is powered from USB only, so it runs while the console is off, can capture from the moment the console powers on, and never loads the console's 3.3 V rail. A bare RP2350 is a possible v2.
- **Tap buffer.** A 74LVC244A with power-off isolation (Ioff), powered from the analyzer's 3.3 V. Series resistors (about 33 to 100 Ω, tuned on the bench) sit next to the edge connector to keep stubs short.
  - **Channels:** CLK, DO, DI, CS, INT, EXTIN, plus two spares.
- **DUT socket.** A 2x20 socket for a Pico 2 W, wired directly to SP1's CLK, DO, DI, CS and INT. A jumper selects whether the DUT is powered from the console's 3.3 V or from the analyzer side.
- **Generic DUT port.** A 2x10 2.54 mm header on the same nets, for any other 3.3 V board.
  - **Pins:** CLK, DO, DI, CS, INT; DUT 3.3 V (×2, through the current monitor); SWDIO, SWCLK, UART TX/RX, RESET, BOOT; 2 reserved; 5 GND, one next to CLK.
  - **Reserved pins:** unconnected in v1. In v1.1 they become JTAG's TDI and TDO, while SWCLK and SWDIO double as TCK and TMS, so the pinout doesn't change.
  - **Usage:** use the socket or the port, never both.
- **Debug probe.** The DUT's SWD and UART go to the analyzer, which exposes CMSIS-DAP and a UART bridge over the same USB cable.
- **DUT power monitor.** The DUT's supply runs through a shunt read by an INA219-class monitor at about 1 to 2 kHz. Readings are timestamped into the capture stream, so current lines up with EXI traffic. The monitor averages out short spikes, so its peaks are lower bounds; test points across the shunt allow a scope.
- **Self-test header.** Jumpers link spare generator GPIOs to the buffer inputs, with series resistors as in the bench setup. Never fit them while the board is in a console, or while a DUT is fitted and not held in reset, because the DUT drives DI and INT on the same nets.
- **Test points** on every buffered signal, plus ground.

Rough parts cost is $30 to $35 per board, before the DUT. Verify at layout time.

**Rejected:**
- fly-wires inside the console (requires modifying it);
- the Hi-Speed Port (not on the EXI bus);
- a memory-card-slot passthrough board (no source for the receptacle);
- modules hanging out of the back or sides of the console (see the mechanical envelope above).

**Planned for v1.1:** 4-wire JTAG on the DUT port (SWCLK/TCK, SWDIO/TMS, and the 2 reserved pins as TDI/TDO), to flash and debug ESP32 and FPGA DUTs.

## Firmware: `sp1der-fw`

Rust on embassy-rp, with PIO programs written using the `pio` crate. The wire format comes from `sp1der-proto`, the same crate the host uses. If the Rust bench milestone (M1) fails, C with the Pico SDK is the fallback.

A compile-only skeleton exists in `crates/sp1der-fw`: pin assignment, draft PIO programs (protocol capture and the self-test generator), the DMA ring buffer, the self-test safety checks, and the capture interface answering every command. Its hardware-independent half (PIO programs, parser, EXI assumptions, self-test traffic) is the `sp1der-capture` crate, unit-tested on the host. The firmware [README](../crates/sp1der-fw/README.md) describes the design, the pins, the known limits, and why the PIO programs are tested on hardware: no PIO simulator found supports the RP2350 features they use. M1 validates it.

The core idea is **capturing in step with the EXI clock** instead of oversampling it. A PIO state machine waits for each active CLK edge and shifts in the data lines. The goal is bit-exact capture at every nominal EXI speed without a very high sample rate. The fastest setting is named 32 MHz, but its real clock is about 27 MHz ([exi-facts.md](exi-facts.md#bus), `secondary`, measured in M4). At the stock 150 MHz system clock the sampler keeps up to about 30 MHz, so M1 targets the real maximum, not 32 MHz ([decision 21](decisions.md)). An optional overclock for a true 32 MHz clock is deferred ([#21](https://github.com/mwillfox/sp1der/issues/21)).

| Mode | How it samples | For | Limits |
| --- | --- | --- | --- |
| Protocol (default) | On each active CLK edge: DO, DI and SP1's CS, via PIO into a DMA ring buffer | Long transaction captures | No sub-bit timing. About 10 MB/s during bursts at 27 MHz (3 bits per edge); nothing while the bus is idle. |
| Raw timing | All pins at a fixed rate, up to the system clock | Measuring the real clock, CS-to-first-edge time, setup and hold, INT latency | Short bursts only; pre-trigger supported |

### Design points

- **Sampling edge.** Which clock edge to sample on, and whether input-synchronizer bypass is needed at the real maximum of about 27 MHz, gets settled by the self-test (M1).
- **Framing.**
  - Each window with SP1's CS low is one transaction.
  - Slot A and boot ROM traffic is expected to be visible on the shared lines, but their chip selects are expected not to reach SP1 (both `owner-research` in [exi-facts.md](exi-facts.md#channels-and-visibility), confirmed in M2). If so, that traffic is framed by gaps in the clock instead, and SP1's CS being high tells it apart.
- **Triggers.**
  - **Types:** CS falling edge; a byte pattern in the first N bytes; an INT edge; or immediately.
  - **Timeout:** every arm has one.
- **Buffering.**
  - **Buffer:** a roughly 400 KB ring buffer in SRAM, drained over USB full speed (about 1 MB/s in practice).
  - **Overflow:** always reported in the stream, never silent.
- **USB interfaces.** A vendor-bulk capture interface (with WebUSB and Microsoft OS 2.0 descriptors, so Windows needs no driver), CMSIS-DAP v2, and a CDC UART bridge.
- **Self-test.**
  - **What it is:** spare PIO state machines act as a fake EXI master and device, at each nominal speed. The host checks that the capture is bit-exact.
  - **Safety:** the firmware refuses to run the generator if it sees EXI clock activity. Running it is also only safe with no DUT fitted, or with the DUT held in reset.

## Host software: one Rust workspace

The host and WASM crates share the root Cargo workspace. The firmware is a separate workspace in the same repository ([decision 13](decisions.md)).

| Crate | What it is |
| --- | --- |
| `sp1der-proto` | Wire format shared by firmware and host: USB packets, capture records, command set. `no_std`. |
| `sp1der-capture` | Hardware-independent half of the firmware's capture: PIO programs, stream parser, EXI assumptions, self-test traffic. `no_std`, tested on the host. |
| `sp1der-fw` | Analyzer firmware (above). |
| `sp1der-core` | `.sp1cap` file format, generic EXI decoder, and device decoders (SD-in-SPI, boot ROM, RTC/SRAM, BBA). No OS dependencies, so it also builds for WASM. |
| `sp1der` | One binary: the CLI, plus `sp1der mcp` (an MCP server over stdio, using the official Rust SDK `rmcp`). USB access through `nusb`. |
| `sp1der-web` | Browser GUI: `sp1der-core` compiled to WASM, as a static site. |
| `sp1der-py` (later, optional) | PyO3 bindings, only if users ask. |

### CLI

`decode`, `info`, `capture` and `selftest` exist. `info` and `capture` use the USB analyzer (found by its capture interface's class triple; `--device SERIAL` picks one when several are attached), or a simulated device with `--sim` (synthetic traffic) or `--sim-replay FILE`. The other commands are planned.

```
sp1der info                                   # firmware, pin map, clock, buffer size
sp1der selftest --confirm-safe                # loopback test at each nominal EXI speed, up to about 27 MHz
sp1der capture --trigger cs2 --timeout 30s --max-tx 500 -o boot.sp1cap
sp1der decode boot.sp1cap --cs 2 --limit 50   # one line per transaction
sp1der timing --trigger cs2 --ms 2            # raw mode: real clock, CS setup, INT latency
sp1der diff boot.sp1cap expected.txt          # compare against a reference trace
sp1der factory-test --serial 0007             # per-unit test after assembly
sp1der mcp                                    # run as an MCP server over stdio
```

Example decoded output (an illustrative format, not real data):

```
#0012  +1.204ms  cs2  27.0MHz  out 00 00 00 00 | in 04 02 02 00
#0013  +1.209ms  cs2  27.0MHz  out 80 00 00 00 | in -- -- -- --
#0014  +1.215ms  cs2  x37 identical, next at +3.410ms
```

The analyzer also records two chip select edge records per transaction. `decode` hides them by default and counts them in a footer line; `--edges` shows them, one `edge CS falling` style line each. Edges never break the collapsing of identical transactions ([decision 22](decisions.md)).

`sp1der capture` prints the operator action, progress lines, and a bounded summary with a 10-line decoded preview. Progress lines appear on each state change and at most 8 more per phase (waiting, capturing), so a run prints at most 19 whatever its duration. It exits with 0 when complete with no data lost, 3 on trigger timeout (no file written), 4 when the stream breaks off (the file keeps what arrived), and 5 when the capture completed but lost data to overflow (the file keeps everything received, including the overflow records). Overflow fails loudly so a lossy capture is never mistaken for a clean one; a stream that breaks off reports 4 even if it also overflowed. Any other failure, including stdout closing, exits with 1. A failure during the capture aborts the device and removes the unfinished file; if stdout closes during the summary, the finished file is kept. `-o` must not be a directory or the `--sim-replay` input (exit 2). An existing `-o` file is removed once the device is armed, so after a run the file exists only if that run wrote it.

`sp1der selftest` runs the firmware's loopback generator at each clock in `--clock` (default 1, 2, 4, 8, 16, 25 and 27 MHz) and compares the capture bit for bit with the traffic the host regenerates from the seed (`sp1der_capture::pattern`). The generator drives the capture lines, so the command first prints an operator action (fit the self-test jumpers; the board must not be in a console, and no DUT may be fitted unless the analyzer holds it in reset) and does nothing more until it is run with `--confirm-safe` (exit 5 without it). It prints one PASS or FAIL line per clock, with at most `--mismatches` (default 5) of the first mismatched transactions. A firmware refusal (`ClockActivity`, `DutResetUnavailable`, ...) is printed verbatim and exits 4; any failed clock exits 3. At 27 MHz the generator's clock divider is fractional (150 / (2 x 27) = 2.78), so the PIO dithers and some CLK low phases last only 2 system clocks. A console's clock does not do that. Check a 27 MHz FAIL against that dither before treating it as a sampler limit; 25 MHz (divider 3) is the clean check near the top speed.

`--max-duration` (default 60 s) bounds the capture after the trigger, so the whole run is bounded by `--timeout` plus `--max-duration`. The host enforces that on the wall clock too: if the device has not finished 10 s after that, the host aborts it (3 attempts, 5 s each) and reports a device that will not stop as an error.

### Device interface

`sp1der_core::device` defines the host-side interface every capture backend implements ([decision 16](decisions.md)):

- **`Device`**: `info`, `arm(CaptureRequest)`, `wait(timeout)` returning `Progress`, `take_records(max)`, `capture_header`, `abort(timeout)`. No call blocks past its timeout. `wait` is where capture data is read, so stream errors surface there. `arm` (and the USB backend's self-test start) first sends `GetStatus` to re-map the device clock, then reads only until its own reply arrives; without one it may send `GetStatus` again to learn whether the command arrived. `abort` reads until the device's `Finished`. Both are bounded, and keep anything else that arrives meanwhile for `wait` and `take_records`. `take_records` only drains what was received. `info` cannot fail: a USB backend reads the device info once when it opens the device and caches it.
- **`CaptureRequest`**: mode, trigger (`now`, `cs`, `csN`, `pattern:HEX[@N]`, `int`), trigger timeout (required), limits (max transactions, max duration), and an optional operator prompt.
- **`OperatorAction`**: returned by `arm`. Kind, whether a human is required, a one-sentence instruction, notes, and the deadline. The MCP `arm_capture` tool returns it verbatim as `operator_action`.
- **Results**: records are the `.sp1cap` `Record`s (transactions and overflow records). A capture ends as complete (limit or end of data), trigger timeout, aborted, or truncated (stream broke off).
- **Backends**: `device::sim::SimDevice` replays a capture or generates synthetic traffic on a virtual clock, with injectable faults. Each `wait` handles at most 65,536 records, so dense traffic can't make one call run long. The USB backend (`crates/sp1der/src/usb`, in the binary because it needs `nusb` and the system clock) translates the `sp1der-proto` protocol into the same types. Its protocol logic runs on a small `Transport` trait (two byte streams and a monotonic clock), so it is tested against a mock firmware on virtual time.
- **Poll the USB backend continuously.** The firmware drops a frame the host doesn't take within 250 ms. The backend keeps 32 bulk IN transfers queued with the OS (32 frames), so short gaps between `wait` calls cost nothing, but a caller that pauses for longer than about 250 ms while the device streams loses data. The loss is reported as overflow, never silent. The CLI calls `wait` again as soon as it has written the records. The MCP server (M5) is planned to run a background reader thread, so an agent's pauses between tool calls lose nothing.
- **Host-native only.** The trait is synchronous, so it fits the CLI and the MCP server (on a blocking thread) but cannot be implemented over WebUSB, where every transfer is a promise and the page must never block. The browser GUI will drive a sans-IO capture state machine instead: the page awaits WebUSB transfers and feeds the bytes in, and the same domain types come out. The CLI's USB backend could then wrap that state machine around its blocking `nusb` transport. This split is planned, not built.

### Other host pieces

- **Capture file (`.sp1cap`).** A versioned header (pin map, speeds, firmware version), then binary transaction records. Specified in [sp1cap-format.md](sp1cap-format.md). It can be exported to VCD/sigrok for PulseView. Committed sample captures let everything be tested without hardware.
- **Decoders.**
  - **Structure:** a generic EXI layer, plus one decoder per device in `sp1der-core`.
  - **BBA:** a decoder for the original Broadband Adapter's register traffic lives here as well. DUT projects that work with BBA-style devices then don't need Rust tooling of their own.
  - **Runtime-loaded decoders:** wait until someone needs them.
- **Reference traces.** A converter turns Dolphin's EXI logging into the same one-line format, for diffing hardware against emulation. First check what Dolphin actually logs.
- **DUT flashing.**
  - **How:** the probe-rs library, over the built-in CMSIS-DAP probe, so any SWD target probe-rs supports works.
  - **RESET and BOOT:** mapped per target (BOOTSEL on an RP2350, EN and IO0 on an ESP32).
  - **No SWD:** such DUTs flash over their own USB until JTAG arrives in v1.1.
- **Distribution.** Prebuilt binaries for Windows, macOS and Linux on GitHub releases, plus `cargo install sp1der`. Linux needs a udev rule.

### MCP server

- **Tools:** `device_info`, `selftest`, `arm_capture`, `wait_capture` (with a timeout; maps to `Device::wait`), `decode` (filters and paging), `measure_timing`, `diff_trace`, `flash_dut`, `dut_log`, `dut_power`.
- **Physical steps.** `arm_capture` returns a structured `operator_action`, for example "Power on the console with the SD Gecko in slot A". The agent shows it to the human, then calls `wait_capture`.

### Browser GUI (`sp1der-web`)

- **No install, no server.** Captures never leave the user's machine.
- **Live view:** WebUSB in Chrome and Edge. Firefox and Safari can't do live capture: capture with the CLI and open the file.
- **Offline viewer:** opens `.sp1cap` files in any modern browser.
- **Views:**
  - a transaction list filtered by device, with search and a hex dump;
  - a waveform view for raw timing captures;
  - the DUT current graph, aligned with EXI traffic;
  - decoders applied in place;
  - arm and trigger controls;
  - save to `.sp1cap` and export to VCD.

## Milestones

M0 and M1 need no console. M2 can run alongside them.

| # | Milestone | Passes when |
| --- | --- | --- |
| M0 | Tooling skeleton: Cargo workspace, capture format, generic EXI decoder, CLI, CI (native and WASM) | `sp1der decode` on a committed sample prints the expected lines |
| M1 | Rust firmware (`sp1der-fw`) on a bare Pico 2: protocol capture plus self-test generator, looped back with jumpers | Bit-exact captures at every nominal speed up to the real maximum (about 27 MHz), checked with `sp1der selftest` (25 MHz is the clean check; a 27 MHz FAIL is checked against generator dither first); repeated runs; zero unreported loss ([decision 21](decisions.md)) |
| M2 | Console prep: confirm the model; get Swiss booting with the SD Gecko in slot A; check continuity between SP1 and slot A's CLK, DO and DI | Shared channel 0 lines confirmed |
| M3 | SP1der board v1: design, order, assemble | Self-test passes on the board. The analyzer flashes a DUT and reads its logs over one cable. The current monitor reads a known resistor load to within a few percent. A Pico wired through the generic DUT port also flashes and runs. |
| M4 | First real captures, with no DUT fitted | A device-ID probe of SP1 is captured from Swiss at startup (the PAL 1.0 IPL's startup code doesn't probe SP1; Swiss, built on libogc2, sends 2 to 4 probes; see [exi-facts.md](exi-facts.md#device-id-probe-and-bba-detection)), and the real EXI clock is measured. Boot ROM and SD Gecko (slot A) reads are captured, and the SD reads match a known file. |
| M5 | Agent loop and release: MCP server, a Claude Code skill, and `AGENTS.md` updated with MCP and hardware-in-the-loop usage | Claude Code runs flash DUT, arm, operator prompt, wait, decode and compare, with no help beyond the power switch. Tag v0.1. |
| M5b | Browser GUI | With only Chrome, a live capture of the SP1 device-ID probe is visible, and Firefox opens the saved file |
| M6 | Enclosure and repeatable assembly, after M3 confirms the board outline | Every assembled unit passes `factory-test`. The printed enclosure fits a console without sanding, nothing protrudes from the back or sides, and the console sits flat with no DUT fitted. |

## Risks and open questions

- **Sampling at the top speed.** PIO input latency may leave too little margin at the real maximum of about 27 MHz. Fallbacks: input-synchronizer bypass, or splitting DO and DI across state machines. M1 answers this. Overclocking, for a true 32 MHz clock, is a later optional setting ([decision 21](decisions.md), [#21](https://github.com/mwillfox/sp1der/issues/21)).
- **Rust firmware maturity.**
  - **Executor stall:** [embassy#6015](https://github.com/embassy-rs/embassy/issues/6015) (several `Pio` instances combined with `main` returning) reproduces on the embassy-rp 0.10 release and is reported fixed on git main. No release has the fix yet, so the firmware pins embassy-rp 0.10.0 and keeps `main` alive. Move to a release with the fix when one comes out.
  - **Debug probe:** there's no drop-in Rust debugprobe firmware. Build CMSIS-DAP and SWD on [probe-rs/dap-rs](https://github.com/probe-rs/dap-rs) together with embassy-usb's CMSIS-DAP v2 class.
  - **Stability:** the APIs are pre-1.0.
  - **Fallback:** M1 is the checkpoint, and C is the fallback.
- **Mixed-target workspace.** Settled in M0 ([decision 13](decisions.md)): `sp1der-fw` gets its own Cargo workspace, excluded from the root one, so root `cargo` commands only build host and WASM crates.
- **SP1 pinout and mechanics.** Published pin tables disagree on numbering. Copy the geometry from the open SP1 board files listed in [exi-facts.md](exi-facts.md#edge-connector-geometry), continuity-check it, and fit-test a blank board before the full order. The [fit-test board](hardware/fit-test-board.md) does that, and its guide lists the bay measurements still open.
- **Reversed insertion.** SP1 has no keying. Boards that join the two 3.3 V pins (7 and 8) short the console's 12 V into DO when inserted backwards. The fit-test board keeps them apart ([decision 19](decisions.md)); the full board must do the same, or otherwise make a reversed insertion harmless.
- **Soldered or socketed analyzer.** If the DUT headers can sit flush with the console's underside, the bay may have room for the analyzer Pico 2 on headers instead of soldered down, which would make it removable. Decide in M3, when the bay is measured and the board outline and enclosure are designed.
- **Probe loading and back-powering.** Short stubs, the Ioff buffer, series resistors, and the DUT power jumper protect against this. Check that Swiss still boots and reads SD with the board fitted.
- **Burst rate versus USB.** Long DMA bursts can exceed about 1 MB/s. Fallbacks: on-device compaction, narrower triggers, or a module with PSRAM.
- **Timestamp correlation.** The scheme that ties CS-edge timestamps to data words isn't designed yet.
- **Channel 0 only.** The board can't see slot B or SP2. An SD Gecko in slot B produces no captures, so docs and operator prompts must say "slot A".
