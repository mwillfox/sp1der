# SP1der fit-test r1: fab notes

What to order, which options to pick, and what to check before paying. Why the board looks the way it does is in the [design guide](../../docs/hardware/fit-test-board.md).

## Make the files

```sh
cd hardware/fit-test
./export.sh
```

`export.sh` runs ERC and DRC first and stops on any violation. It then writes Gerbers and Excellon drill files to `fab/` and zips them into `sp1der-fit-test-r1-fab.zip`. Both are build artefacts and are ignored by git. Upload the zip.

## Order options

| Option | Value | Why |
| --- | --- | --- |
| Layers | 2 | |
| Size | 34.00 × 19.00 mm | The fab reads it from the outline. |
| Material | FR-4 | |
| Thickness | **1.2 mm** | Matches the open SP1 boards ([exi-facts](../../docs/exi-facts.md#edge-connector-geometry)). 1.6 mm is the usual default, so change it. |
| Outer copper | 1 oz (35 µm) | |
| Surface finish | **ENIG** | Gold on the fingers. HASL leaves lumpy tin on the contacts. |
| Gold fingers | **No** | ENIG already plates the fingers with gold. JLCPCB's gold-finger option wants a board or panel at least 50 mm in length and width, so ticking it on a 34 × 19 mm board risks a CAM rejection or a forced panel. |
| Bevel (chamfer) | **None from the fab; break the edge by hand** (see below) | The board is below every fab minimum for bevelling that we found. |
| Edge plating | No | |
| Castellated holes | No | |
| Solder mask | Any colour | |
| Silkscreen | White | |
| Order number | Remove it, or let the fab place it | There's little free space. |
| Quantity | The minimum, usually 5 | Check the quote page. Spares are useful: one stays bare for fit tests. |

The Gerber job file (`sp1der-fit-test-job.gbrjob` in the zip) also records 1.2 mm, ENIG, and an edge connector without a bevel. Fabs don't all read it, so set the options by hand too.

## Gold fingers and bevelling: constraints found

Looked up on 2026-12-06. Fab rules change, so re-check the quote page before ordering.

| Fab | Rule | Source |
| --- | --- | --- |
| JLCPCB | Fingers are gold only with ENIG; HASL tins them. | [JLCPCB: gold fingers][jlc-gf] |
| JLCPCB | Bevel angles 30° or 45°; 30° recommended. | [JLCPCB: gold fingers][jlc-gf] |
| JLCPCB | No bevel on boards smaller than 50 × 50 mm. A board or panel with gold fingers should be at least 50 mm in length and width. | [JLCPCB: gold fingers][jlc-gf] |
| JLCPCB | Fingers on a V-cut panel can't be bevelled, because they sit inside the panel. | [JLCPCB: gold fingers][jlc-gf] |
| JLCPCB | No copper in the bevel zone. With a 30° bevel on a 1.6 mm board, keep pads 0.6 mm from the edge. | [JLCPCB: card-edge connectors][jlc-edge] |
| JLCPCB | Copper to routed edge ≥ 0.2 mm. 1.2 mm is a standard thickness. | [JLCPCB: capabilities][jlc-cap] |
| PCBWay | Bevel needs a board wider than 45 mm, a finger area at least 30 mm long, a thickness of at least 1.2 mm, and fingers at least 1 mm from the edge. (Page dated 2019.) | [PCBWay: bevelling requirements][pcbway-bevel] |

**This board misses the bevel minimums, and so do the published SP1 boards** (SP1ETH, SP1-Breakout and SD2SP1 are all under 45 mm wide); their READMEs ask only for 1.2 mm ENIG. It is 34 × 19 mm, below JLCPCB's 50 × 50 mm and PCBWay's 45 mm. Its finger area is 12 mm long, against PCBWay's 30 mm. And its fingers end 0.6 mm from the tip, against PCBWay's 1 mm. The 0.6 mm setback is fixed: it comes from the console's connector ([exi-facts](../../docs/exi-facts.md#edge-connector-geometry)), and the published SP1 boards use it.

Options, best first:

1. **Order without a bevel and break the edge by hand (recommended for r1).** All that's needed is a light edge break, not a full bevel, so the square corner doesn't catch the console's contact springs.
   - **How much.** Take off about 0.15 to 0.2 mm on each face. At 30° that runs back about 0.26 to 0.35 mm from the tip (run-back = depth / tan 30°). The fingers start about 0.6 mm from the tip, which leaves at least 0.25 mm of margin.
   - **How.** Wet a sheet of 600 grit paper on a flat surface. Hold the board at about 30° to it, tip down. Stroke so the grit moves from the fingers toward the tip and off the edge, never into the finger ends. A few light strokes per face, then round the two tip corners slightly.
   - **Dust.** FR-4 dust is glass fibre and epoxy. Sand wet, or wear a dust mask, and wipe the board with isopropyl alcohol afterwards.
   - **Check.** Under a loupe, the strip of bare board or solder mask between the tip and the finger ends must still be intact on both faces. If the chamfer reaches a finger, it strips the gold and nickel off the finger's end and can lift a copper burr that snags or shorts in the connector.
   - Do it before the first insertion.
2. **Panel with breakaway rails.** Ask the fab to add rails to the top and sides, joined by mouse bites (not V-cuts), so the panel is at least 50 × 50 mm and the finger edge stays an outer edge of the panel. The bevel then runs along that edge. Confirm with the fab before ordering; this repo doesn't include a panel layout.
3. **A larger board.** Not possible: the outline is already limited by what fits in the bay (see the guide).

**Bevel arithmetic, for reference.** Two numbers describe a chamfer: its *depth*, how much thickness it removes from each face, and its *run-back*, how far it reaches back from the tip along the board. With the angle θ measured from the board face, run-back = depth / tan θ. On a 1.2 mm board that keeps a 0.5 mm flat at the tip, the depth is 0.35 mm per face. The run-back is then 0.35 / tan(30°) ≈ 0.61 mm at 30°, and 0.35 / tan(45°) = 0.35 mm at 45°. So a full fab bevel at 30° would just reach the finger ends at 0.6 mm, while 45° clears them. The hand edge break above is shallower: a depth of 0.15 to 0.2 mm at 30° runs back 0.26 to 0.35 mm. Fabs don't all measure the angle the same way, so ask which convention a fab uses before relying on these numbers.

**ENIG or hard gold.** ENIG is a thin immersion gold, typically 0.05 to 0.125 µm (2 to 5 µin). Hard gold is electroplated, typically 0.76 to 1.27 µm (30 to 50 µin), and lasts for hundreds of insertions. These are general industry figures, quoted in [JLCPCB: card-edge connectors][jlc-edge]. A fit-test and bench board is inserted a few dozen times at most, so ENIG is enough.

## Design rules used

The DRC rules are a cheap 2-layer fab's limits with margin. They live in the board setup (`sp1der-fit-test.kicad_pro` and the `setup` section of the `.kicad_pcb`) and are set by `build_board.py`.

| Rule | This board | Fab limit (JLCPCB, 1 oz, 2 layers) |
| --- | --- | --- |
| Track width | 0.25 mm signals, 0.4 mm power and ground stubs (minimum allowed 0.15) | 0.10 mm |
| Clearance | 0.2 mm (net class), 0.15 mm absolute | 0.10 mm |
| Pour clearance | 0.3 mm, minimum pour width 0.25 mm | |
| Via | 0.6 mm pad, 0.3 mm drill (annular ring 0.15 mm) | 0.25 mm pad, 0.15 mm drill |
| Hole to hole | 0.5 mm | |
| Hole to copper | 0.3 mm (closest actual: 0.45 mm) | 0.28 mm PTH to track (min), 0.35 recommended |
| Copper to board edge | 0.2 mm. The fingers sit 0.25 mm from the tongue's sides; the ground pour stays 0.5 mm back from every edge and 1 mm above the tongue. | 0.2 mm |
| Silkscreen text | 1.0 mm high, 0.15 mm stroke | 1.0 mm, 0.15 mm |
| Silkscreen to pad | 0.15 mm | 0.15 mm |
| Solder mask | Openings 1:1 with pads, no expansion; the fab adds its own. | 1:1 |

DRC passes with zero errors and zero warnings, and checks schematic parity: every footprint and net matches the schematic.

## Check on the fab's preview

1. **Outline.** A 13.0 mm tongue with 0.6 mm tip radii, between two 2.0 × 7.0 mm slots. The overall size is 34.00 × 19.00 mm. The slots must be milled, not dropped or turned into a straight edge. Their inside corners come back slightly rounded by the milling bit; that's normal (SD2SP1's are the same, and it fits).
2. **Fingers.** Six on each face, 1.5 × 7.0 mm, fully exposed gold with no solder mask or silkscreen on them. The rows are offset: each face's fingers sit between the other face's.
3. **Silkscreen.** The top face reads "FACES OUTSIDE" and the bottom face "FACES GBP PORT" (viewers often show the bottom mirrored). Pin numbers sit above the fingers, and "12V!" sits on the narrow shoulder.
4. **Drills.** 12 header holes (1.0 mm), 3 test-point holes (1.0 mm) and 1 (0.7 mm), and 0.3 mm vias. No holes in the tongue.
5. **Options.** 1.2 mm, ENIG, gold fingers No, no edge plating, and no fab bevel (or the panel option, if you arranged one).
6. **The fab's DFM report.** Expect a warning about gold fingers close to the edge or a board too small to bevel. Both are expected: see above.

## Parts

| Ref | Part | Notes |
| --- | --- | --- |
| R1–R5 | 0805 resistor, 100 Ω to start | Fit 0 Ω (or a solder blob) if the series resistor isn't wanted. The guide explains how to choose. |
| J2 | 2×6 right-angle pin header, 2.54 mm | Its pins and plastic overhang the top edge. A straight 2×6 header fits the same holes. |
| JP1 | Solder jumper | Open as shipped. Bridge it to tie EXTIN to GND. |
| TP1–TP4 | Plated holes | Nothing to fit. Optionally solder in a wire loop to clip a probe onto. |

[jlc-gf]: https://jlcpcb.com/help/article/jlcpcb-gold-fingers
[jlc-edge]: https://jlcpcb.com/blog/pcb-card-edge-connectors-design-gold-fingers-manufacturing
[jlc-cap]: https://jlcpcb.com/capabilities/pcb-capabilities
[pcbway-bevel]: https://www.pcbway.com/helpcenter/Engineering_Questions/The_requirement_of_beveling_on_gold_finger_area.html
