# EXI and SP1 facts

The design depends on the facts below. Most are not verified yet. Code must not silently depend on an unverified fact. When a fact is confirmed or refuted, update its row in the same PR and cite the source: a file and line in libogc, Swiss or Dolphin; a datasheet page; or a committed capture.

**Status values:**

| Status | Meaning |
| --- | --- |
| `unverified` | From memory or general knowledge. Treat it as a guess. |
| `secondary` | Stated by a secondary source (wiki, forum, blog). Plausible, not proven. |
| `owner-research` | Found by the maintainer while researching; source not yet recorded here. |
| `verified` | Confirmed against primary source code, a datasheet, or our own captures. Cite it. |

## Bus

| Fact | Status | Source / notes |
| --- | --- | --- |
| EXI signals per channel: CLK, DO (console to device), DI (device to console), one active-low CS per device, plus a device interrupt line. The console is always the master. | `unverified` | SPI-like. Clock edge and idle levels must be confirmed from captures. |
| EXI logic level is 3.3 V. | `secondary` | [Console Artisan reference](https://consoleartisan.com/reference/gamecube/) |
| Software selects a nominal 1, 2, 4, 8, 16 or 32 MHz clock. | `unverified` | Check against the libogc EXI speed constants. |
| The fastest real clock is about 27 MHz, giving about 27 Mbit/s (about 3.4 MB/s) before protocol overhead. | `secondary` | [RetroNAS wiki: FSP](https://github.com/retronas/retronas/wiki/FSP). Measure in M4 with raw timing mode. |
| Transfers are immediate (up to 4 bytes) or DMA (32-byte multiples), inside a CS-low window. | `unverified` | Check against libogc and Dolphin's EXI implementations. |
| Gap between a command phase and the following data phase within one CS window. | **unknown** | Decides how fast a DUT must respond. Measure in M4 from an SP1 device-ID probe (by the IPL, or by Swiss if the IPL doesn't probe SP1). Predict it first from how libogc issues the transfers. |

## Channels and visibility

| Fact | Status | Source / notes |
| --- | --- | --- |
| SP1 is EXI channel 0, device 2. | `unverified` | Widely used in Swiss and libogc BBA code. Cite the line once checked. |
| Channel 0 also carries memory card slot A (device 0) and the boot ROM (MX23L4005), RTC and SRAM (device 1). | `unverified` | |
| From SP1, the CLK, DO and DI lines carry all channel 0 traffic: slot A, the boot ROM, and SP1. | `owner-research` | Confirm by continuity check in M2. Only SP1's own CS reaches the SP1 connector. |
| SP1 cannot see memory card slot B (channel 1) or Serial Port 2 (channel 2). | `owner-research` | So the SD Gecko must go in slot A for captures. |
| The Hi-Speed Port is not on the EXI bus. It is an 8-bit parallel port wired through Audio RAM. | `secondary` | [Copetti: GameCube architecture](https://www.copetti.org/writings/consoles/gamecube/) |

## SP1 connector pinout

`secondary`. The signal set below appears in [Hardwarebook](http://www.hardwarebook.info/GameCube_Serial_Port) and a [gc-forever thread quoting YAGCD](https://www.gc-forever.com/forums/viewtopic.php?t=873), but pin numbering differs between sources. Take the final numbering and connector geometry from the ETH2GC and SD2SP2 board files, and continuity-check it on a console before ordering a PCB.

| Pin | Signal | Use on SP1der |
| --- | --- | --- |
| 1 | EXTIN | Tapped; role to be checked |
| 2 | GND (shield) | Ground |
| 3 | INT | Tapped; driven only by the DUT |
| 4 | CLK | Tapped |
| 5 | 12 V | Not used by v1 (a possible DUT supply later) |
| 6 | DO | Tapped |
| 7, 8 | 3.3 V | DUT supply option, through a jumper and the current monitor |
| 9 | DI | Tapped; driven only by the DUT |
| 10 | CS | Tapped |
| 11, 12 | GND | Ground |

## Open questions

- How much current SP1's 3.3 V pins can supply, which matters for DUT power budgets. SP1der's current monitor will measure what DUTs draw.
- Whether the IPL (the boot ROM's startup code) probes SP1 at boot, or only Swiss and libogc-based software do. This affects whether M4 needs Swiss.
