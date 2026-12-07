# sp1der

An agentic Nintendo GameCube SP1 development harness.

SP1der is an open-source, agentic development toolkit for the GameCube's **Serial Port 1** (SP1). It plugs into SP1 with no console modifications, and is built for two jobs:

- **Logic analysis of anything on EXI channel 0** (memory card slot A, the boot ROM, and SP1 itself), driven by a coding agent, the command line, or a browser.
- **Developing new SP1 devices.** It has a socket for your board under test, plus built-in flashing, debug logs, and power measurement.

> **Status:** M0 (tooling skeleton) in progress: capture format, EXI decoder, `sp1der decode`, and `sp1der info` / `sp1der capture` against a simulated device, tested against synthetic captures. No firmware or hardware yet. See [docs/architecture.md](docs/architecture.md#milestones).

## What it does

- **Is designed to capture EXI traffic with bit accuracy.** An RP2350 samples on the console's own EXI clock using PIO, aiming at every EXI speed up to the top nominal 32 MHz. From SP1 it is expected to see all of EXI channel 0: memory card slot A, the boot ROM, and SP1 itself. Both are design goals that are not yet proven; see [EXI facts](docs/exi-facts.md).
- **Is driven by agents.** A single `sp1der` binary is both a CLI and an MCP server. Claude Code, OpenCode, or any MCP client can arm a capture, ask the human to power on the console, wait, decode, and compare against a reference.
- **Has a GUI for everyone else.** A static web page shows live captures over WebUSB in Chrome or Edge, and opens saved `.sp1cap` files in any modern browser.
- **Hosts a device under test.** A socket for a Pico 2 W, plus a generic DUT port for any other 3.3 V board, sits on the same SP1 lines. The analyzer doubles as the DUT's debug probe (SWD flashing via probe-rs, plus a UART bridge) and measures its supply current, all over one USB cable.

```mermaid
flowchart LR
    GC["GameCube SP1<br/>(EXI channel 0)"] --> TAP["Tap buffer"] --> AN["RP2350 analyzer"]
    GC <--> DUT["DUT<br/>(Pico 2 W or generic port)"]
    AN -- "SWD + UART + power monitor" --> DUT
    AN -- "USB" --> HOST["sp1der CLI / MCP server"]
    AN -- "WebUSB" --> WEB["Browser GUI"]
    HOST <--> AGENT["Claude Code / OpenCode"]
    AGENT -. "operator prompts" .-> HUMAN["Human: power, discs, cards"]
```

## Project parts

| Part | What | Language / tools |
| --- | --- | --- |
| Hardware | SP1 edge-connector board: Raspberry Pi Pico 2 analyzer (micro-USB), 74LVC244A tap buffer, Pico 2 W socket, generic DUT port, current monitor | KiCad |
| Firmware | Clock-synchronous PIO capture, raw timing mode, self-test generator, CMSIS-DAP debug probe, UART bridge | Rust (embassy-rp) |
| Host software | Shared protocol and decoder crates, CLI and MCP server, browser GUI | Rust (one Cargo workspace; WASM for the browser) |
| Enclosure | 3D-printable case for the part of the board outside the console | Parametric CAD, STL/STEP exports |

## Documentation

- [Architecture and milestones](docs/architecture.md)
- [EXI facts and verification status](docs/exi-facts.md)
- [Decision log](docs/decisions.md)
- [Development environment (including WSL2)](docs/dev-environment.md)
- [Contributing](CONTRIBUTING.md) and [agent instructions](AGENTS.md)

## License

- **Code:** MIT. See [LICENSE](LICENSE).
- **Hardware design files** (`hardware/`): CERN-OHL-S-2.0. See [hardware/LICENSE](hardware/LICENSE).
- **Enclosure design files** (`enclosure/`): CERN-OHL-S-2.0 is planned, with the license text added alongside the first files.

## Disclaimer

SP1der is an independent hobby project. It is not affiliated with, endorsed by, or sponsored by Nintendo. Nintendo and GameCube are trademarks of Nintendo.
