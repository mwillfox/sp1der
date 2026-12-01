# Decision log

Significant decisions, newest last. To change one, add a new entry that supersedes it rather than editing history.

| # | Date | Decision | Why | Rejected alternatives |
| --- | --- | --- | --- | --- |
| 1 | 2026-11-30 | SP1der is a standalone project. DUT projects that use it live in their own repositories. | The analyzer is useful on its own, and keeping it separate stops it depending on any one DUT. | Bundling SP1der with a specific SP1 device project. |
| 2 | 2026-11-30 | No console modifications for capture. SP1der plugs into Serial Port 1. | Users won't open or solder their consoles for a dev tool, and SP1 is the port that new SP1 devices use anyway. | Fly-wires inside the console; the Hi-Speed Port (not on the EXI bus); a memory card slot interposer (no receptacle source). |
| 3 | 2026-11-30 | The analyzer is powered from USB, not from SP1. | It must be running before the console powers on (to capture boot traffic), and stay connected to the host across console power cycles. It also avoids two supplies and keeps the analyzer off the rail it measures. | Powering from SP1's 3.3 V. |
| 4 | 2026-11-30 | Add a DUT current monitor. | SP1 devices run from the console's power. DUT developers need to know what their board draws, including peaks such as Wi-Fi transmit, before designing for SP1's supply. | Measuring by hand with a meter. |
| 5 | 2026-11-30 | Name: **SP1der**. Lowercase `sp1der` for the crates, CLI and repo. | It sits in SP1 and feels everything on its web (channel 0). | EXIray (dropped: it implies whole-bus visibility, but only channel 0 is visible); Underbelly. |
| 6 | 2026-11-30 | Everything in one Rust Cargo workspace, firmware included (embassy-rp). | One language across the stack, shared crates, single-binary distribution, fast CLI startup for agents, and WASM for the browser GUI. | A Python host (decoders written twice or bindings needed, harder for users to install). C firmware stays the fallback if M1 fails. |
| 7 | 2026-11-30 | The wire format is defined only in `sp1der-proto`, shared by firmware and host. | Firmware and host can't drift apart. | Separate definitions on each side. |
| 8 | 2026-11-30 | SP1der is independent of what runs on the DUT. Device decoders (including one for the original BBA) live in `sp1der-core`. DUT flashing is generic. | DUT developers may use C or Rust, and RP2350 or other chips. | Per-DUT tooling living in each DUT project, which would force Rust on them. |
| 9 | 2026-11-30 | A generic 2x10 DUT port beside the Pico socket, with flashing via probe-rs. JTAG is deferred to v1.1: SWCLK and SWDIO double as TCK and TMS, and 2 reserved pins become TDI and TDO. | It supports non-RP2350 DUTs at the cost of one header. Reserving the pins now keeps the v1.1 pinout compatible. | A Pico-only socket; JTAG in v1. |
| 10 | 2026-11-30 | Agents first (CLI plus MCP), then a browser GUI (WebUSB plus an offline viewer) for users without a coding harness. | Agentic development is the primary use. Users without a coding harness need a no-install GUI. | A desktop GUI app; Pyodide in the browser. |
| 11 | 2026-11-30 | The repository is public from the start. Code is MIT. Hardware and enclosure design files will be CERN-OHL-S-2.0. | Open source. Both licenses let anyone build, modify, and sell boards. | |
| 12 | 2026-11-30 | Use Git's default SHA-1 object format. | GitHub does not yet accept SHA-256 repositories. Revisit when GitHub supports them. | SHA-256. |
