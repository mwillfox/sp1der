# EXI and SP1 facts

The design depends on the facts below. Some are verified; the rest are not. Code must not silently depend on an unverified fact. When a fact is confirmed or refuted, update its row in the same PR and cite the source: a file and line in libogc, Swiss or Dolphin; a datasheet page; or a committed capture.

**Status values:**

| Status | Meaning |
| --- | --- |
| `unverified` | From memory or general knowledge. Treat it as a guess. |
| `secondary` | Stated by a secondary source (wiki, forum, blog). Plausible, not proven. |
| `owner-research` | Found by the maintainer while researching; source not yet recorded here. |
| `verified` | Confirmed against primary source code, a datasheet, or our own captures. Cite it. |

Citations use short labels such as [ogc-exi-select]. Each label links to a file (and line where useful) at a fixed commit, listed under [Sources](#sources). "Source code" here includes matching decompilations of Nintendo's SDK and IPL. A matched unit rebuilds the original binary code byte for byte, so it shows what the shipped code does. The IPL decompilation is not complete: some of its code is still only assembly, and the rows that rely on it say so.

Source code shows what software asks the EXI controller to do. It does not show electrical behaviour: signal levels, clock edges, timing, or what the controller does between transfers. Those facts stay `unverified` or `secondary` until M4 captures them.

## Bus

| Fact | Status | Source / notes |
| --- | --- | --- |
| Each channel has its own CLK, DO (console to device) and DI (device to console). The console is always the master. | `unverified` | Software only starts transfers; no device-initiated transfer exists in the EXI register set ([dolphin-exi-regs]). The wire names, clock edge and idle levels need captures. |
| Channel 0 has three chip selects (devices 0, 1, 2). Channels 1 and 2 have one each (device 0). | `verified` | Dolphin: "CS1 and CS2 are Channel 0 only" ([dolphin-exi-regs]). libogc sets CS bit `0x80 << dev` in the channel's status register ([ogc-exi-select]). |
| Chip selects are active low. | `secondary` | [Hardwarebook](http://www.hardwarebook.info/GameCube_Serial_Port). Source code sets a register bit and can't show the pin level. Confirm with captures. Assumed by the analyzer firmware (`crates/sp1der-capture/src/exi.rs`) and, only to tell which transaction a CS edge record belongs to under `decode --cs`, by `crates/sp1der-core/src/exi.rs`. |
| DO and DI change on the falling edge of CLK and are sampled on the rising edge. CLK idles low. | `unverified` | Not stated by any source checked. The analyzer firmware assumes it in one place (`crates/sp1der-capture/src/exi.rs`, applied by pad inversion) so it is easy to change. M1 checks only that capture and generator agree; M4 captures check it against a console. |
| Bytes travel most significant bit first on DO and DI. | `unverified` | Not stated by any source checked. Assumed in `crates/sp1der-capture/src/exi.rs`, like the clock edge. |
| A device signals the console through a separate interrupt line. SP1's interrupt raises the **channel 2** EXI interrupt, not channel 0's. | `verified` | Dolphin: "Channel 0 Device 2 generates interrupt on channel 2" ([dolphin-exi-int]). libogc's BBA driver registers its interrupt handler on channel 2 ([ogc-bba-defs], [ogc-bba-irq]). Polarity is `unverified`. |
| EXI logic level is 3.3 V. | `secondary` | [Console Artisan reference](https://consoleartisan.com/reference/gamecube/). The open SP1 board in [sp1eth-readme] powers its Ethernet module from SP1's 3.3 V pins and wires it straight to the bus, which is consistent but not proof. |
| Software selects one of six nominal clocks, named 1, 2, 4, 8, 16 and 32 MHz. | `verified` | 3-bit `CLK` field, bits 4 to 6 of the channel status register ([dolphin-exi-regs], [ogc-exi-select]). libogc names values 0 to 5 as 1 to 32 MHz ([ogc-exi-h-speed]). These are names only; the real frequencies are the next row. |
| The fastest real clock is about 27 MHz, giving about 27 Mbit/s (about 3.4 MB/s) before protocol overhead. | `secondary` | [RetroNAS wiki: FSP](https://github.com/retronas/retronas/wiki/FSP). No source code states real frequencies; Dolphin doesn't model EXI timing. Measure in M4 with raw timing mode. |
| An immediate transfer moves 1 to 4 bytes through one 32-bit data register. | `verified` | 2-bit `TLEN` field holds length minus 1 ([dolphin-exi-regs], [dolphin-exi-xfer]; [ogc-exi-imm]). libogc's `EXI_ImmEx` splits longer buffers into 4-byte immediate transfers, waiting for each to finish ([ogc-exi-immex]). |
| Nintendo's SDK and libogc always pass a 32-byte-aligned DMA address: they clear the low 5 bits. | `verified` | libogc masks the address with `~0x1F` ([ogc-exi-dma]); the SDK masks it with `0x3FFFFE0` ([sdk-exi-dma]). |
| The hardware requires a 32-byte-aligned DMA address. | `unverified` | Inferred from the masking above, not shown. Dolphin stores the address unmasked ([dolphin-exi-dma-regs]), and Swiss's in-game BBA driver writes it unmasked ([swiss-bba-dma]). |
| DMA length must be a multiple of 32 bytes. | `unverified` | Swiss's in-game BBA driver rounds DMA lengths up to 32 bytes ([swiss-bba-dma]). libogc and the SDK pass the length through unchanged. Neither proves the hardware rule. |
| Several transfers can share one chip-select window. Software asserts CS, runs a command transfer and then data transfers, and deasserts CS. | `verified` | libogc's BBA driver: select, 2- or 4-byte command, data, deselect ([ogc-bba-xfer]). Dolphin's BBA model resets its command latch when CS is asserted ([dolphin-eth-cs], called from [dolphin-exi-cs]). It then treats the first write as the command and later transfers as data, until the next chip select ([dolphin-eth-immwrite]). |
| Gap between a command phase and the following data phase within one CS window. | **unknown** | Decides how fast a DUT must respond. Measure in M4. A prediction from source code is below, under [Predicted command-to-data gap](#predicted-command-to-data-gap). |

### Predicted command-to-data gap

**This is a prediction, not a measurement. M4 measures it.**

Software runs the command and data phases as separate immediate transfers, so the gap between them is CPU time, not a bus feature. It depends on which driver issues the transfers:

- **libogc and libogc2** (homebrew, including the Swiss menu). Each phase is an `EXI_Imm` followed by `EXI_Sync` ([ogc-exi-immex], [ogc-exi-imm], [ogc-exi-sync]). Between phases the CPU polls the control register until `TSTART` clears, finishes the transfer in software (copying the read data out), disables and restores interrupts, checks driver flags, then writes the data and control registers for the next phase. That is a few hundred instructions and several uncached register accesses. **Estimate: about 0.5 to 2 µs** of idle clock between phases. The device-ID probe uses this path at the 1 MHz setting ([ogc-exi-getid]).
- **Swiss's in-game BBA driver** (runs under Swiss's hypervisor while a game plays). It writes the hardware registers directly and spins on `TSTART` ([swiss-bba-exi]). For BBA command registers it puts the command and the data in **one** 4-byte read-write immediate transfer, so there is no CPU gap at all; the data byte is the last byte of the same word ([swiss-bba-cmd]). For the larger register space it sends a 4-byte command, then a separate 1-byte transfer or a DMA ([swiss-bba-mx]). **Estimate: about 0.1 to 0.5 µs** between those phases.
- **Dolphin** applies each transfer instantly and has no notion of inter-phase time ([dolphin-exi-xfer]). It gives no timing evidence.

What this means for a DUT, as a prediction: the worst case is not the gap between transfers but the single-word case. When command and data share one 32-bit transfer, the device sees only continuous clock cycles between the command byte and the data byte: 16 clocks, about 0.6 µs at a 27 MHz clock. A DUT that needs CPU time to decode a command should be designed for that case.

The estimates assume a 486 MHz CPU and roughly 50 to 100 ns per uncached EXI register access. Neither number comes from a cited source. Both are assumptions to check against M4 captures.

### Device-ID probe and BBA detection

| Fact | Status | Source / notes |
| --- | --- | --- |
| The device-ID probe asserts CS at the 1 MHz setting, writes 2 bytes of `0x00`, then reads 4 bytes as the ID, in one CS window. | `verified` | libogc `EXI_GetID` ([ogc-exi-getid]), libogc2 ([ogc2-exi-getidex]), and Nintendo's SDK `EXIGetID` ([sdk-exi-getid]) all do this. |
| The Broadband Adapter replies `0x04020200`. | `verified` | libogc `BBA_EXI_CID` and its check in `BBA_Init` ([ogc-bba-defs], [ogc-bba-init]); Swiss `EXI_MX98730EC_ID` ([swiss-exi-ids]); Dolphin `EXI_DEVTYPE_ETHER`, returned for register 0, the ID register ([dolphin-eth-id], [dolphin-eth-immread]). |
| Swiss also accepts these IDs on SP1 as network adapters: `0x03000000` (W5500), `0xFA050000` (ENC28J60), `0xFF800000` (W6300). | `verified` | [swiss-exi-ids], checked in [swiss-bba-exists]. |
| Every libogc and libogc2 program probes SP1 at startup. | `verified` | `__exi_init` calls `EXI_GetID(EXI_CHANNEL_0, EXI_DEVICE_2, …)` ([ogc-exi-init], [ogc2-exi-init]); system init calls `__exi_init` ([ogc-sys-init], [ogc2-sys-init]). Swiss builds against libogc2 ([swiss-makefile]), so Swiss probes SP1 when it starts. |
| devkitPro libogc sends one probe (one CS window). | `verified` | One select, write, read, deselect in `EXI_GetID` ([ogc-exi-getid-xfer]). |
| libogc2, and so Swiss, sends 2 to 4 probes back to back, each in its own CS window. It stops when two consecutive reads return the same ID, or after 4 reads. | `verified` | `EXI_GetID` loops over `EXI_GetIDEx` starting from `0xFFFFFFFF` ([ogc2-exi-getid-loop]). A DUT must return the same ID on consecutive probes. A device that reads as `0xFFFFFFFF` ends the loop after 1 probe. |
| A non-zero SP1 ID is cached. Later `EXI_GetID(0, 2)` calls return it without touching the bus. If the probe reads `0x00000000` (for example, nothing answers and DI reads low), later calls probe the bus again. If an empty port reads high (`0xFFFFFFFF`), that value is cached like any other. | `verified` | The cache is used only when the stored ID is non-zero: libogc ([ogc-exi-getid-cache]), libogc2 ([ogc2-exi-getid-cache]), and the April 2003 SDK ([sdk-exi-getid-cache]). |
| Games built with the April 2003 SDK EXI library probe SP1 in `EXIInit`. The September 2002 build doesn't. | `verified` | Matching SDK decompilation ([sdk-exi-init]); the probe is compiled out of the older build (`IS_MQ`). Other SDK versions are not checked. |
| The PAL 1.0 IPL's `EXIInit` and its boot stub (BS1) do not probe SP1. | `verified` | Both are matched units in a decompilation of PAL 1.0 ([ipl-readme], [ipl-matched]). `EXIInit` has no SP1 probe ([ipl-exi-init]). BS1 selects only the ROM on channel 0 (CSR `0x150`: CS1, 32 MHz) and the AD16 on channel 2 ([ipl-bs1-ad16], [ipl-bs1-rom]). |
| Nothing else in the PAL 1.0 IPL probes SP1 either. | `secondary` | The decompilation's EXI caller map lists only `__OSGetRTC`, `__OSReadROM`, `AD16*` and `CARDProbe` ([ipl-exi-callers]), and every decompiled `EXIGetID` call uses device 0. But 26 of 2039 functions are still only assembly ([ipl-progress]), so a direct SP1 access can't be ruled out. Other IPL versions are `unverified`. |

## Channels and visibility

| Fact | Status | Source / notes |
| --- | --- | --- |
| SP1 is EXI channel 0, device 2. | `verified` | libogc `BBA_EXI_CH`/`BBA_EXI_DEVICE` ([ogc-bba-defs]); Dolphin slot mapping ([dolphin-exi-slots]); Nintendo SDK `EXIGetID(0, 2, &IDSerialPort1)` ([sdk-exi-init]). Note: libogc's `exi.h` comments channel 2 as "e.g. BBA" ([ogc-exi-h-chan]). That refers to the BBA's interrupt, which arrives on channel 2; the data path is channel 0. |
| Memory card slot A is channel 0, device 0. | `verified` | Dolphin slot mapping ([dolphin-exi-slots]); libogc `exi.h` ([ogc-exi-h-chan]). |
| The boot ROM, RTC and SRAM are channel 0, device 1. | `verified` | Dolphin attaches its mask-ROM/RTC/SRAM device there ([dolphin-exi-maskrom]). libogc reads the ROM, RTC and SRAM on channel 0, device 1 ([ogc-sys-rom]). |
| The boot ROM chip is an MX23L4005. | `unverified` | No source code names the part. Check the board or a datasheet. |
| From SP1, the CLK, DO and DI lines carry all channel 0 traffic: slot A, the boot ROM, and SP1. | `owner-research` | Consistent with source code: each channel has one data register and one set of control registers shared by its chip selects ([dolphin-exi-regs]). That doesn't prove the wires are shared. Confirm by continuity check in M2. Only SP1's own CS reaches the SP1 connector. |
| SP1 cannot see memory card slot B (channel 1) or Serial Port 2 (channel 2). | `owner-research` | Consistent with source code: slot B and SP2 are separate channels ([dolphin-exi-slots]). So the SD Gecko must go in slot A for captures. |
| The Hi-Speed Port is not on the EXI bus. It is an 8-bit parallel port wired through Audio RAM. | `secondary` | [Copetti: GameCube architecture](https://www.copetti.org/writings/consoles/gamecube/). Dolphin's EXI code has no Hi-Speed Port device, which is consistent. |

## SP1 connector pinout

`secondary`. The pin table below agrees with [Hardwarebook](http://www.hardwarebook.info/GameCube_Serial_Port), a [gc-forever thread quoting YAGCD](https://www.gc-forever.com/forums/viewtopic.php?t=873), and the net lists of two open SP1 boards, SP1ETH ([sp1eth-pads], [sp1eth-silk]) and SD2SP1 ([sd2sp1-pads]). Continuity-check it on a console before ordering a PCB.

**ETH2GC and SD2SP2 are Serial Port 2 boards, not SP1 boards.** Their footprints have 8 contacts, not 12 ([eth2gc-sp2-fp], [sd2sp2-pads]). They can't give SP1's pinout or outline. The SP1 data below comes from three open SP1 boards instead: SP1ETH ([sp1eth-readme]), SP1-Breakout-PCB ([sp1brk-readme]) and SD2SP1 ([sd2sp1-readme]).

| Pin | Signal | Use on SP1der |
| --- | --- | --- |
| 1 | EXTIN | Tapped; role to be checked. SP1ETH ties it to GND ([sp1eth-pads]), and the SP1-Breakout README says to ground it "to let the gamecube know a device is in" ([sp1brk-readme]). |
| 2 | GND (shield) | Ground |
| 3 | INT | Tapped; driven only by the DUT |
| 4 | CLK | Tapped |
| 5 | 12 V | Not used by v1 (a possible DUT supply later) |
| 6 | DO | Tapped |
| 7, 8 | 3.3 V | DUT supply option, through a jumper and the current monitor |
| 9 | DI | Tapped; driven only by the DUT |
| 10 | CS | Tapped |
| 11, 12 | GND | Ground |

Numbering in SP1ETH: odd pins (1, 3, …, 11) sit on the face marked "THIS SIDE FACES GBP PORT". Even pins (2, 4, …, 12) sit on the face marked "THIS SIDE FACES OUTSIDE" ([sp1eth-silk]). The silkscreen labels pin 1 "EXTIN" although its net is GND.

### Edge connector geometry

From the SP1ETH KiCad board ([sp1eth-pads], [sp1eth-edge]), the SP1-Breakout Gerbers ([sp1brk-edge], [sp1brk-cu]) and the SD2SP1 KiCad board ([sd2sp1-pads], [sd2sp1-edge]). All three agree on every number below unless noted. SD2SP1's README shows it installed in a console under the stock SP1 cover ([sd2sp1-readme]). Not yet fit-tested by this project.

| Property | Value | Source / notes |
| --- | --- | --- |
| Contacts | 12 gold fingers, 6 per face | All three boards |
| Finger size | 1.5 mm wide, 7.0 mm long | All three boards; same pad size as the SP2 footprints |
| Pitch | 2.0 mm on each face. The two faces are offset by 1.0 mm, so pin *n* and pin *n*+1 are 1.0 mm apart. | All three boards |
| Tongue | 13.0 mm wide, 7.0 mm long, 0.6 mm radius on the two tip corners | All three boards |
| Finger position | Fingers end about 0.6 mm short of the tip. The outermost fingers are 0.25 mm from the tongue's side edges. | All three boards |
| Side relief | 2.0 mm wide slots beside the tongue. SP1-Breakout and SD2SP1: both sides, 7.0 mm deep. SP1ETH: one side, 4.0 mm deep, with a step on the other. | **Disagreement.** The tongue matches; the relief beyond it doesn't. Take the larger relief until a fit test says otherwise. |
| Board thickness | 1.2 mm | SP1ETH and SP1-Breakout READMEs ([sp1eth-readme], [sp1brk-readme]); the SP2 boards also use 1.2 mm ([eth2gc-sp2-fp], [sd2sp2-thickness]). **Disagreement:** SP1ETH's and SD2SP1's KiCad files say 1.6 mm ([sp1eth-stackup], [sd2sp1-stackup]), probably unchanged defaults, since both READMEs say to order 1.2 mm. |
| Keying | None in the outline. The tongue is symmetric. | All three boards. Orientation is set only by silkscreen. A reversed board swaps the two rows and mirrors them, so board finger *n* meets console pin 13 − *n* (derived from the geometry above). A board that joins pins 7 and 8 then connects 12 V (pin 5) to DO (pin 6). SP1der needs a clear orientation mark, a fit test, and pins 7 and 8 kept apart ([decision 19](decisions.md)). |

## Open questions

- How much current SP1's 3.3 V pins can supply, which matters for DUT power budgets. SP1der's current monitor will measure what DUTs draw.
- What EXTIN (pin 1) does. Open SP1 boards ground it as a presence signal. Which status bit it drives, if any, is not known. Check on a console in M2.
- The real command-to-data gap and the real clock frequencies. Measure both in M4. See the prediction above.
- Whether IPL versions other than PAL 1.0 probe SP1. The PAL 1.0 IPL's startup code doesn't, so M4 should capture the SP1 device-ID probe from Swiss (or any libogc program) at startup. Swiss (libogc2) sends 2 to 4 probes in a row at startup; devkitPro libogc sends one. If the probe reads `0x00000000`, later ID requests probe again. What an empty SP1 reads as (low or high DI) is still to be captured.
- Why the BBA command-register data byte sits in different places: after a 2-byte command in libogc ([ogc-bba-xfer]), but in the 4th byte of a 4-byte word in Swiss ([swiss-bba-cmd]). A BBA capture in M4 can settle it. Only BBA-emulating DUTs care.
- SP1's side relief, keying and contact positions relative to the console's connector. Fit-test a blank board before the full order.

## Sources

Commits used: devkitPro/libogc `d42482259d45`, extremscorner/libogc2 `da2f9460ebde`, emukidid/swiss-gc `651f83e44797`, dolphin-emu/dolphin `c241bf33a3fc`, zeldaret/oot-gc `6e449e1748a0` (matching decompilation of Nintendo's SDK), Bubbagum88/GameCoob-Bios `2ae5914a1acb` (matching decompilation of the PAL 1.0 IPL), silverstee1/SP1ETH `8e2eb3a2a655`, silverstee1/SP1-Breakout-PCB `00c5dade3f69`, silverstee1/SD2SP1 `442fd9ac55e7`, webhdx/ETH2GC `73ccf95d9643`, citrus3000psi/SD2SP2 `55e818e0f839`.

[ogc-exi-h-chan]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/gc/ogc/exi.h#L62-L79
[ogc-exi-h-speed]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/gc/ogc/exi.h#L92-L97
[ogc-exi-select]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L384-L386
[ogc-exi-sync]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L478-L500
[ogc-exi-imm]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L502-L540
[ogc-exi-immex]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L542-L563
[ogc-exi-dma]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L594-L596
[ogc-exi-getid]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L678-L750
[ogc-exi-init]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L888
[ogc-sys-init]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/system.c#L1086
[ogc-sys-rom]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/system.c#L572-L640
[ogc-bba-defs]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/bba.c#L16-L20
[ogc-bba-xfer]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/bba.c#L190-L267
[ogc-bba-init]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/bba.c#L338-L341
[ogc-bba-irq]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/bba.c#L671
[ogc2-exi-getidex]: https://github.com/extremscorner/libogc2/blob/da2f9460ebde66141ae2885b9bd18606b035955b/libogc/exi.c#L769-L790
[ogc2-exi-init]: https://github.com/extremscorner/libogc2/blob/da2f9460ebde66141ae2885b9bd18606b035955b/libogc/exi.c#L1012
[ogc2-sys-init]: https://github.com/extremscorner/libogc2/blob/da2f9460ebde66141ae2885b9bd18606b035955b/libogc/system.c#L1012
[swiss-makefile]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/Makefile#L63
[swiss-exi-ids]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/cube/swiss/include/exi.h#L5-L9
[swiss-bba-exists]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/cube/swiss/source/bba.c#L139-L147
[swiss-bba-exi]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/cube/patches/bba/bba.c#L59-L89
[swiss-bba-dma]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/cube/patches/bba/bba.c#L101-L115
[swiss-bba-cmd]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/cube/patches/bba/bba.c#L117-L133
[swiss-bba-mx]: https://github.com/emukidid/swiss-gc/blob/651f83e4479735db52839a3261c7a0eacf2ee4f4/cube/patches/bba/bba.c#L135-L191
[dolphin-exi-slots]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI.cpp#L69-L102
[dolphin-exi-maskrom]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI.cpp#L147
[dolphin-exi-int]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI.cpp#L240-L246
[dolphin-exi-regs]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_Channel.h#L52-L111
[dolphin-exi-xfer]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_Channel.cpp#L101-L153
[dolphin-eth-cs]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_DeviceEthernet.cpp#L110-L117
[dolphin-eth-immwrite]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_DeviceEthernet.cpp#L129-L156
[dolphin-eth-immread]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_DeviceEthernet.cpp#L190-L200
[dolphin-eth-id]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_DeviceEthernet.h#L178-L181
[ogc-exi-getid-cache]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L689-L693
[ogc-exi-getid-xfer]: https://github.com/devkitPro/libogc/blob/d42482259d452f9e0743224fa4776bd6a24d4d5e/libogc/exi.c#L721-L730
[ogc2-exi-getid-cache]: https://github.com/extremscorner/libogc2/blob/da2f9460ebde66141ae2885b9bd18606b035955b/libogc/exi.c#L704-L708
[ogc2-exi-getid-loop]: https://github.com/extremscorner/libogc2/blob/da2f9460ebde66141ae2885b9bd18606b035955b/libogc/exi.c#L739-L749
[sdk-exi-getid-cache]: https://github.com/zeldaret/oot-gc/blob/6e449e1748a02c12b4cb218453c529175b85364a/src/dolphin/exi/EXIBios.c#L630-L637
[dolphin-exi-cs]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_Channel.cpp#L90-L93
[dolphin-exi-dma-regs]: https://github.com/dolphin-emu/dolphin/blob/c241bf33a3fcb8d675e05b45fca3cf0293fe373a/Source/Core/Core/HW/EXI/EXI_Channel.cpp#L98-L101
[sdk-exi-dma]: https://github.com/zeldaret/oot-gc/blob/6e449e1748a02c12b4cb218453c529175b85364a/src/dolphin/exi/EXIBios.c#L164-L166
[sdk-exi-init]: https://github.com/zeldaret/oot-gc/blob/6e449e1748a02c12b4cb218453c529175b85364a/src/dolphin/exi/EXIBios.c#L501-L545
[sdk-exi-getid]: https://github.com/zeldaret/oot-gc/blob/6e449e1748a02c12b4cb218453c529175b85364a/src/dolphin/exi/EXIBios.c#L623-L670
[ipl-exi-init]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/src/dolphin/os/OSExi.c#L463-L484
[ipl-bs1-ad16]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/src/bs1/bs1.s#L191-L266
[ipl-bs1-rom]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/src/bs1/bs1.s#L459-L525
[ipl-readme]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/README.md
[ipl-matched]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/docs/sdk_libs.md#L39-L60
[ipl-exi-callers]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/docs/sdk_libs.md#L92-L93
[ipl-progress]: https://github.com/Bubbagum88/GameCoob-Bios/blob/2ae5914a1acba59633b6291f1d00b82e5c422689/decomp/progress/history.csv
[sp1eth-readme]: https://github.com/silverstee1/SP1ETH/blob/8e2eb3a2a6553af56c73777f9a911655087d366f/README.md
[sp1eth-stackup]: https://github.com/silverstee1/SP1ETH/blob/8e2eb3a2a6553af56c73777f9a911655087d366f/Kicad/ConnSP1.kicad_pcb#L4
[sp1eth-pads]: https://github.com/silverstee1/SP1ETH/blob/8e2eb3a2a6553af56c73777f9a911655087d366f/Kicad/ConnSP1.kicad_pcb#L173-L213
[sp1eth-edge]: https://github.com/silverstee1/SP1ETH/blob/8e2eb3a2a6553af56c73777f9a911655087d366f/Kicad/ConnSP1.kicad_pcb#L216-L239
[sp1eth-silk]: https://github.com/silverstee1/SP1ETH/blob/8e2eb3a2a6553af56c73777f9a911655087d366f/Kicad/ConnSP1.kicad_pcb#L240-L251
[sp1brk-readme]: https://github.com/silverstee1/SP1-Breakout-PCB/blob/00c5dade3f696cabdcb9ae86b9d6d871b6e7365e/README.md
[sp1brk-edge]: https://github.com/silverstee1/SP1-Breakout-PCB/blob/00c5dade3f696cabdcb9ae86b9d6d871b6e7365e/SP1_BRKOUT_PCB/Gamecube_SP1-Edge_Cuts.gm1
[sp1brk-cu]: https://github.com/silverstee1/SP1-Breakout-PCB/blob/00c5dade3f696cabdcb9ae86b9d6d871b6e7365e/SP1_BRKOUT_PCB/Gamecube_SP1-F_Cu.gtl
[sd2sp1-readme]: https://github.com/silverstee1/SD2SP1/blob/442fd9ac55e734f00689459968a0a1eeb7dd8e14/README.md
[sd2sp1-stackup]: https://github.com/silverstee1/SD2SP1/blob/442fd9ac55e734f00689459968a0a1eeb7dd8e14/Kicad/SD2SP1/SD2SP1.kicad_pcb#L6
[sd2sp1-pads]: https://github.com/silverstee1/SD2SP1/blob/442fd9ac55e734f00689459968a0a1eeb7dd8e14/Kicad/SD2SP1/SD2SP1.kicad_pcb#L94-L273
[sd2sp1-edge]: https://github.com/silverstee1/SD2SP1/blob/442fd9ac55e734f00689459968a0a1eeb7dd8e14/Kicad/SD2SP1/SD2SP1.kicad_pcb#L985-L1126
[eth2gc-sp2-fp]: https://github.com/webhdx/ETH2GC/blob/73ccf95d9643b96449de3cca51309950b3f63b9d/hardware/library/GameCube_SerialPort2_Male.kicad_mod#L12-L33
[sd2sp2-thickness]: https://github.com/citrus3000psi/SD2SP2/blob/55e818e0f83950d8c1108acba02d504710094a70/V1.2a/gc_sp2.kicad_pcb#L4
[sd2sp2-pads]: https://github.com/citrus3000psi/SD2SP2/blob/55e818e0f83950d8c1108acba02d504710094a70/V1.2a/gc_sp2.kicad_pcb#L131-L146
