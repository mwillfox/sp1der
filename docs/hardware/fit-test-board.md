# SP1 fit-test and bench breakout board

A small board that plugs into Serial Port 1 (SP1) and does two jobs:

1. **Fit test.** Bare, it checks the tongue, relief slots, thickness and orientation against a real console before the full SP1der board is ordered.
2. **Bench breakout.** With five resistors and a header fitted, it brings SP1's signals out to jumper wires for bench work with a loose Pico 2.

This guide explains what is on the board and why. It assumes you know software well and electronics less well. The sources are in [`hardware/fit-test/`](../../hardware/fit-test/), the order details in [fab-notes.md](../../hardware/fit-test/fab-notes.md), and the pinout and geometry facts in [exi-facts.md](../exi-facts.md#sp1-connector-pinout). Anything not backed by a source is marked as a guess.

![Top (outside) face](img/fit-test-top.png)

![Bottom (GBP-port) face](img/fit-test-bottom.png)

![3D view, no parts fitted](img/fit-test-3d.png)

The renders show the bare board, without parts: rendering the parts needs KiCad's separate 3D model package.

## At a glance

| | |
| --- | --- |
| Size | 34.00 × 19.00 mm overall: a 12.0 mm body above a 7.0 mm tongue |
| Board | 2 layers, 1.2 mm FR-4, 1 oz copper, ENIG, no edge plating |
| Edge connector | 12 fingers, 6 per face, as in [exi-facts](../exi-facts.md#edge-connector-geometry). Odd pins on the face marked FACES GBP PORT, even pins on FACES OUTSIDE. |
| Bench header J2 | 2×6, 2.54 mm, right-angle, on the top edge. Odd pins are signals; every even pin is GND. |
| Series resistors | R1–R5, 0805, one per signal, between the fingers and J2 |
| Test points | TP1 12 V (pin 5), TP2 3.3 V (pin 7), TP4 3.3 V (pin 8), TP3 GND. Plated holes. |
| Solder jumper | JP1, EXTIN to GND, open as shipped |
| Checks | ERC: 0 errors, 0 warnings. DRC: 0 errors, 0 warnings, 0 unconnected, schematic parity clean. |

### Bench header pinout

| J2 pin | Signal | SP1 pin | Path | J2 pin | Signal |
| --- | --- | --- | --- | --- | --- |
| 1 | CS | 10 | R4 | 2 | GND |
| 3 | DI | 9 | R3 | 4 | GND |
| 5 | DO | 6 | R2 | 6 | GND |
| 7 | CLK | 4 | R1 | 8 | GND |
| 9 | INT | 3 | R5 | 10 | GND |
| 11 | EXTIN | 1 | direct, and JP1 to GND | 12 | GND |

12 V and 3.3 V are deliberately not on J2. The SP1 pin names and numbers are `secondary` in exi-facts: published by three open boards, but not yet continuity-checked on a console.

## How big can the board be

This section is where the board's outline comes from. All its numbers sit in one block at the top of [`build_board.py`](../../hardware/fit-test/build_board.py), so they are easy to change as measurements come in.

### The board stands in the bay like a fin

The SP1 connector is a slot in the floor of the bay on the console's underside. The slot's long axis, the row of 12 contacts, runs along the bay. A board's tongue goes straight down into the slot, so the board stands upright: its plane is perpendicular to the bay floor, its width runs along the bay, and its height rises toward the open underside. This matches the published SD2SP1 board, which its README shows installed in a console ([sd2sp1-readme]).

So the outline is limited by two bay dimensions:

- **Bay length limits the board's width.** SD2SP1 is 39.25 mm wide and fits. Its board extends 2.75 mm beyond the pin-1 relief slot and 19.5 mm beyond the pin-12 slot ([sd2sp1-edge]). That suggests the connector is not centred in the bay, which matches photos of the bay.
- **Bay depth limits the board's height.** SD2SP1 is 19.0 mm tall, tongue included, and the stock SP1 cover still closes over it ([sd2sp1-readme]). A Broadband Adapter's shell is reported to be 21.6 mm tall (not verified here), which suggests a bay about 21 to 22 mm deep. That is an inference, not a measurement.

**The bay's width doesn't limit the outline.** Across the bay, the board is only 1.2 mm thick, plus whatever stands off its faces. That direction limits part height on each face, and a 1.2 mm board with 0805 resistors and flush test points is nowhere near it.

This board stays inside SD2SP1's proven envelope: 34.00 mm wide (2.75 mm beyond the pin-1 slot, 14.25 mm beyond the pin-12 slot) and 19.00 mm tall.

### Draft, and why the narrowest section wins

The bay narrows to a neck at the network-jack end, where a Broadband Adapter's RJ45 port sits. The neck measured 26.3 mm across deep inside the bay and 27.6 mm at the underside surface.

The walls taper because the console shell is injection-moulded. A mould wall that is perfectly parallel to the direction the part comes out of the mould drags along it and scars, or sticks. So moulded walls are given **draft**, a small angle that makes the cavity wider at the opening. Here the neck widens by 1.3 mm, 0.65 mm per wall, over roughly 21 to 22 mm of depth: about 1.7° per wall. That is inferred, because the bay depth isn't measured yet.

Draft means a bay has no single width. Anything inserted has to pass the narrowest section it reaches, which is usually the deepest. So design to the smallest measured value, minus a clearance for fab tolerance (a routed outline is typically ±0.2 mm) and for slop.

For this board, the neck limits only what passes through it. For the full board's flat section it matters directly: a Pico 2 is 21 mm wide, which leaves about 2.6 mm per side in a 26.3 mm neck before clearance. The board shouldn't reach the neck (likely, but unverified: the connector's position along the bay isn't measured yet), and with the header on the top edge, the jumper wires leave through the open underside, not through the neck. The neck matters more for the full SP1der board, whose USB connector is planned for the jack position ([architecture](../architecture.md#hardware-the-sp1der-dev-board)).

### Other things in the bay

There are four metal spring clips on the long walls, probably ground or retention springs, and rectangular cover-latch windows in the middle of the walls. A thin fin in the middle of the bay shouldn't touch either, but check during the fit test. A spring clip touching a pad or a header pin would short it to whatever the clip is connected to.

### What to measure next

These are the open questions for the outline. Each one is a number to change in `build_board.py`.

1. **Where the connector sits along the bay:** the distance from each end of the slot (pin-1 end and pin-12 end) to the bay's end wall, and which end is the jack end. This limits `SHOULDER_PIN1` and `SHOULDER_PIN12`.
2. **Bay depth:** from the bay floor around the connector to the underside surface, and to the inside of the closed cover. This limits `BODY_L`.
3. **How far the tongue goes in:** the connector housing's height above the floor, and whether the board's shoulders rest on anything.
4. **Width near the connector, and where the slot sits across it:** the distance from the slot's centre line to each long wall, at the floor and at the surface. This gives the part height allowed on each face.
5. **The neck:** its length along the bay and its distance from the connector. This matters for the full board.
6. **The spring clips:** their position and how far they stand off the walls.
7. **Thickness:** whether 1.2 mm is snug or loose in the slot. If it's loose, try 1.6 mm (see exi-facts).

### A prototype of the full board's joint

The full SP1der board will most likely be an L: a small vertical fin like this one, carrying the fingers, joined at 90° to a flat main board that lies parallel to the bay floor and carries the analyzer Pico 2 ([architecture](../architecture.md#board-blocks); planned, not decided). One candidate for that joint is a right-angle pin header along the fin's top edge, which is exactly what J2 is. So this board also answers some joint questions early: how stiff a soldered right-angle 2×6 header is at the edge of a 1.2 mm fin, how much room it takes above the fin, and whether SP1 signals through 2.54 mm pins and a short hop are clean enough. The other candidates are a soldered tab and slot (rigid) and rigid-flex (expensive, unlikely).

## Edge connectors

### Gold fingers

The SP1 connector has spring contacts that press onto the board's edge pads, the **fingers**. A finger is a plain copper pad with no solder mask, plated so it neither corrodes nor wears through when slid in and out. Gold is used because it doesn't oxidise, so a light spring force still makes a reliable contact.

There are two ways to get gold onto the fingers:

- **ENIG** (electroless nickel, immersion gold) is a whole-board finish: a few micrometres of nickel with a very thin gold layer, about 0.05 to 0.125 µm. It's cheap, flat, and good for soldering.
- **Hard gold** is electroplated onto the fingers only, about 0.8 to 1.3 µm thick, with cobalt or nickel hardeners. It survives hundreds to thousands of insertions. Cartridges and PCIe cards use it.

The figures are general industry values ([fab notes](../../hardware/fit-test/fab-notes.md#gold-fingers-and-bevelling-constraints-found)). A fit-test and bench board sees a few dozen insertions, so ENIG is enough. The full SP1der board stays plugged in, so ENIG is likely enough there too.

### Bevel and finger setback

A board edge straight off the router is square and sharp. Pushed into a connector, it hits the contact springs head-on and can bend or scrape them. A **bevel** (chamfer) grinds the leading edge to an angle, typically 20° to 45°, so it lifts the springs gradually.

The bevel removes material, so the fingers must stop short of the edge or the grinder would cut into them. That is the **setback**: here the fingers end 0.6 mm from the tip, as on the other SP1 boards. For the same reason, nothing else on the tongue may be copper, so the ground pour stops 1 mm above the tongue.

Fabs only bevel boards above a minimum size. This board is too small for any fab we checked: the [fab notes](../../hardware/fit-test/fab-notes.md#gold-fingers-and-bevelling-constraints-found) have the numbers and the workaround: a light edge break by hand with fine wet sandpaper (about 0.15 to 0.2 mm per face) before first insertion. The published SP1 boards are just as small, and their READMEs ask only for 1.2 mm ENIG.

### Side relief

The two 2.0 × 7.0 mm slots beside the tongue make room for the connector housing's walls, so the tongue can go in its full 7 mm. The published boards disagree on the relief ([exi-facts](../exi-facts.md#edge-connector-geometry)). SP1-Breakout and SD2SP1 have both slots 7.0 mm deep, and SP1ETH has one shorter slot and a step. Full-depth slots on both sides remove the most material, so they clear whatever the other variants clear. The fit test tells us whether they're needed.

### No keying, so orientation marks matter

Many card-edge connectors have a key: a notch off-centre in the edge that matches a ridge in the socket, so a reversed card can't go in. SP1 has none. The tongue is symmetric, so the board goes in either way round. Only the silkscreen tells you which way is right:

- **FACES OUTSIDE** (the top layer, F) carries the even pins.
- **FACES GBP PORT** (the bottom layer, B) carries the odd pins. Going by the other boards' wording, it faces the side of the bay nearer the Hi-Speed (Game Boy Player) port. Confirm that in the fit test.

Pin numbers are printed above each finger on its own face.

### What a reversed insertion does

Turning the board round swaps the faces and mirrors the row, so board finger *m* lands on console contact 13 − *m*:

| Board finger (net) | Touches console pin | Result |
| --- | --- | --- |
| 1 (EXTIN) | 12 (GND) | EXTIN net grounded. Harmless. |
| 2, 11, 12 (GND) | 11 (GND), 2 (GND), 1 (EXTIN) | Console EXTIN grounded, as other SP1 boards do anyway. |
| 3, 4, 6, 9, 10 (signals) | 10 CS, 9 DI, 7 3.3 V, 4 CLK, 3 INT | Wrong signals on J2. J2-5 (DO) carries the console's 3.3 V through R2. With a Pico wired up, that back-powers an unpowered Pico through its GPIO's protection diode, at up to about 27 mA (see [Power](#power-why-12-v-and-33-v-stay-off-the-header)). |
| 5 (TP1) | 8 (3.3 V) | TP1 reads 3.3 V. |
| 7 (TP2) | 6 (DO) | TP2 shows DO. |
| 8 (TP4) | 5 (12 V) | **TP4 reads 12 V.** |

Most SP1 boards tie pins 7 and 8 together, because both are 3.3 V. Reversed, that joins console pin 5 (12 V) to pin 6 (DO), driving 12 V into the console's EXI data line. This board keeps pins 7 and 8 on separate test points (TP2 and TP4), so nothing on it joins two console pins except the grounds. Inserted the wrong way, the bare board is harmless, and 12 V still never reaches J2. TP4 reading 12 V is the tell-tale. With a Pico attached it is not harmless (the J2-5 row above), which is why bring-up checks TP1 on every insertion before the Pico is connected.

The shoulders are asymmetric (2.75 mm and 14.25 mm). If the connector turns out to sit near one end wall, the long shoulder may make a reversed insertion physically impossible: a key by accident. The fit test records whether it does.

## Signal integrity: why the series resistors

### A long wire is not a wire

Software intuition says a wire is an instantaneous connection. That holds while a signal's edges are slow compared with the time it takes to travel down the wire. Once they're not, the wire behaves like a **transmission line**: the edge travels along it as a wave, and wherever the impedance changes, part of the wave reflects. Think of it as a message that bounces back from every protocol mismatch along its path.

The numbers for a jumper wire on SP1:

- **Clock.** The EXI clock tops out around 27 MHz, a 37 ns period (`secondary` in [exi-facts](../exi-facts.md#bus)).
- **Edge rate.** What matters is not the clock frequency but how fast each edge switches. A typical 3.3 V CMOS driver switches in about 1 to 3 ns. That is a guess: M4 will measure it. A 2 ns edge contains energy up to its knee frequency, about 0.35 / t<sub>r</sub> = 175 MHz.
- **Delay.** A signal in a loose jumper wire travels at roughly 0.7 *c*, about 5 ns/m. A 15 cm jumper takes 0.75 ns one way and 1.5 ns there and back.
- **Critical length.** A common rule of thumb says a line needs transmission-line treatment once its one-way delay exceeds about a sixth of the rise time. For a 2 ns edge, that is 0.33 ns, or about 7 cm of wire. A 15 cm jumper is twice that. With a 1 ns edge the critical length is about 3 cm.

### A tap is a stub

The bench wire is not in series with the bus; it hangs off it. The console drives CLK, DO and CS to wherever they go inside the console, and the SP1 connector is one branch point. A jumper from there to a Pico input is a **stub**: a branch that ends in a high-impedance input of a few picofarads. For a wave, that is an open end, which reflects almost all of it (reflection coefficient Γ = (Z<sub>L</sub> − Z<sub>0</sub>)/(Z<sub>L</sub> + Z<sub>0</sub>) ≈ +1).

So every edge the console sends runs out along the stub, bounces off the Pico, and comes back 1.5 ns later onto the console's own bus. There it adds a step or a ring to the edge every other device sees. The stub rings at about 1 / (4 × 0.75 ns) ≈ 330 MHz, squarely inside a fast edge's spectrum.

The victims include more than SP1. From SP1, CLK, DO and DI appear to carry all channel-0 traffic: memory card slot A and the boot ROM as well as SP1 (`owner-research` in [exi-facts](../exi-facts.md#channels-and-visibility)). A badly ringing stub on SP1's CLK could corrupt a memory card transfer in slot A, or a boot ROM read.

### What the resistor does

A resistor at the tap, right next to the finger, isolates the stub from the bus:

- **The bus no longer sees the stub's capacitance directly.** At high frequency it sees 100 Ω in series with it, so the console's driver isn't slowed by the jumper's 10 to 15 pF (wire plus input; estimated).
- **Reflections are damped.** A reflection coming back from the Pico end meets the resistor before it reaches the bus, and most of its energy is absorbed there.
- **Only the stub before the resistor is unisolated.** Here that is the 3 to 5 mm of trace from the finger to the resistor pad, about 0.02 ns: electrically negligible. This is why the resistors sit as close to the fingers as the layout allows, and why they can't be on the far end of the wire.

The cost is a slower edge at the Pico end. 100 Ω with about 12 pF is an RC low-pass with τ ≈ 1.2 ns, giving a 10–90% rise of about 2.2 τ ≈ 2.6 ns. Against an 18.5 ns half-period at 27 MHz, that is fine.

**Choosing a value.** Start with 100 Ω. If the Pico's captures look marginal at the top clock speed, drop to 47 or 33 Ω. That is the 33 to 100 Ω range planned for the full board ([architecture](../architecture.md#board-blocks)). Fit 0 Ω (or a solder blob) only to see what happens without isolation. A larger value such as 1 kΩ isolates and limits fault current better, but its τ of about 12 ns is too slow for 27 MHz; it is fine at the 1 MHz device-ID probe speed.

## Return paths: why so many grounds

Every signal is half of a loop. The current that leaves on CLK has to come back to the console through ground. At high frequencies, the return current takes the path of least inductance, which is the one closest to the outgoing wire. If the nearest ground wire is far away, the loop is large. A large loop has three problems:

- **Inductance.** For two parallel round wires, loop inductance is about (µ<sub>0</sub>/π) · *l* · ln(*d*/*r*). For a 15 cm pair 1 cm apart with 0.3 mm conductor radius, that's 0.4 µH/m × 0.15 m × ln(33) ≈ 200 nH. The voltage across it is V = L · di/dt. A 10 mA edge in 2 ns gives di/dt = 5 mA/ns, so 200 nH × 5 mA/ns = 1 V. That is a volt of "ground" bounce on a 3.3 V signal.
- **Crosstalk.** Loops that overlap couple magnetically. If six signals share one ground return, every edge on one shows up on the others.
- **Emission and pickup.** A large loop is an antenna, both ways.

The fix is to keep each signal's return right beside it. J2 is a 2×6 header with every signal on the inner row and a GND directly opposite it on the outer row: GND pin 8 sits beside CLK on pin 7, and the same holds for every signal. With jumpers, run one ground wire beside each signal wire, or twist each signal with a ground. With a 2×6 IDC ribbon cable, the conductors follow the pin order (1, 2, 3, …), so the ribbon alternates signal, ground, signal, ground. Every signal then has a ground on at least one side, which is about the best a flat cable can do.

A single-row header could do the same with 12 pins in the order S G S G…, but it would be twice as wide (30.5 mm) and leave no room for the legend and test points.

On the board itself, the back layer is a continuous ground plane under the signal traces from the resistors to the header, stitched to the front pour and the ground fingers with vias. The front-layer pour is broken up by the signal traces, so the back plane does that work. Between the fingers and the resistors there is no continuous plane: the pour stops 1 mm above the tongue, and the back-layer 12 V and 3.3 V runs cross under the fan-out. That stretch is about 3.6 mm long, short enough not to matter at these edge rates. The ground fingers (pins 2, 11 and 12) join the pour within a millimetre of the tongue.

## Power: why 12 V and 3.3 V stay off the header

Pins 5, 7 and 8 go only to test points, never to J2. J2 carries only signals and grounds, so no single misplaced jumper can do damage.

- **12 V on a GPIO.** A 3.3 V logic pin survives a few hundred millivolts beyond its supply, plus some tolerance on parts that advertise it. 12 V is far beyond that: one jumper one pin over would destroy the input, and probably more of the chip. Possibly also the USB port it is connected to. The 12 V pad sits on its own shoulder, as far from J2 as the board allows, marked "12V!" on both faces.
- **3.3 V and back-powering.** Every logic pin has protection diodes from the pin to its supply rail and to ground, to catch static discharge. If a pin is pulled high while the chip's supply is off, current flows through the upper diode into the supply rail and partly powers the chip, and anything else on that rail. This is **back-powering** (or phantom powering). It leaves chips in undefined states and can push current backwards into regulators that aren't designed for it.

  If the console's 3.3 V were on J2, one jumper to a Pico's 3V3 pin would tie the console's supply to the Pico's USB-powered regulator. Whichever side is off would then be back-powered by the other.

Back-powering can also happen through the signal pins themselves. The resistors help: a powered console driving 3.3 V into an unpowered Pico's input through 100 Ω pushes at most about (3.3 − 0.6) V / 100 Ω ≈ 27 mA through the protection diode. That is an upper bound, and still too much to leave running. So:

- **Power order.** Plug in the Pico's USB first, then switch the console on. Switch the console off first, then unplug the Pico.
- **Inputs only.** The Pico's GPIOs on J2 stay inputs. That is [hard rule 1](../../AGENTS.md#hard-rules), and it also prevents the reverse case: a powered Pico driving a line into an unpowered console.
- **Pull resistors.** Don't rely on the RP2350's internal pull-downs to hold an undriven line (INT, DI) low. Check erratum E9 in the RP2350 datasheet first.

## Solder jumpers and test points

**JP1** is two pads with a small gap between them. Flow a blob of solder across the gap and it's closed; wick the solder away and it's open again. Think of it as a build-time feature flag: a configuration you set once with a soldering iron, not at run time.

JP1 ties EXTIN (SP1 pin 1) to ground. Other SP1 boards do that permanently. SP1ETH and SD2SP1 wire pin 1 to GND, and the SP1-Breakout README says to ground it so the console knows a device is present ([exi-facts](../exi-facts.md#sp1-connector-pinout)). What EXTIN actually does is unknown. So JP1 ships open, and you measure before you bridge it:

1. With JP1 open and the console on, measure EXTIN at J2 pin 11 against GND, and record the reading. Near 0 V is probably harmless to bridge, but a reading of 0 V can't tell a floating or pulled-down input from an output that happens to be driven low right now and could go high later. To tell them apart, hang 10 kΩ from J2 pin 11 to 3.3 V (TP2): a floating or weakly pulled-down input follows it up, while a driven-low output stays near 0 V, so don't bridge in that case. About 3.3 V on its own can't tell a pull-up (an input, safe to ground) from a driven output (unsafe), so do step 2.
2. **Load test.** Still measuring, connect 10 kΩ from J2-11 to GND, then 1 kΩ. If the voltage collapses (a pull-up of tens of kΩ drops to a fraction of a volt under 1 kΩ), EXTIN is pulled up, and grounding it is safe. If it stays near 3.3 V under 1 kΩ, something is driving it: don't bridge JP1, and record the result.
3. Bridge JP1, and compare the console's behaviour. Does Swiss or the IPL do anything differently? Does any status bit change? M2 records the result in exi-facts.

A reversed board grounds EXTIN anyway (board finger 12 meets console pin 1), so a wrong insertion in bring-up step 3 may ground it before it has been measured. That risk is accepted: SP1ETH and SD2SP1 ground it permanently.

**Test points** TP1 to TP4 are plated holes, not bare pads. They sit on the shoulders beside the tongue, so in the console they end up down at the bay floor, out of reach of a probe. Before inserting the board, solder a short insulated wire with a loop at its end into each one, and clip the meter onto the loops. Keep the loops apart, and make sure no bare metal can touch the spring clips. Each test point's label says what it should read. TP2 and TP4 are separate on purpose (see [What a reversed insertion does](#what-a-reversed-insertion-does)).

## The KiCad flow, for a software engineer

| KiCad artefact | What it is | Software analogy |
| --- | --- | --- |
| Schematic (`.kicad_sch`) | Which pins connect to which, by name. No physical geometry. | Source code: the intent. |
| Symbol (`.kicad_sym`) | A part's pins and their electrical types, as drawn in the schematic. The edge connector's symbol is project-local (`sp1der.kicad_sym`). | An interface declaration. |
| Footprint (`.kicad_mod`) | The copper pads, holes and outline a part needs on the board. The edge connector and the edge-mounted header are project-local (`sp1der.pretty/`). | The implementation of that interface. |
| Netlist | The schematic compiled to "pad X of part Y is on net Z". | A linker map. |
| Layout (`.kicad_pcb`) | Footprints placed, and copper routed between them. Here it's generated by `build_board.py`. | Code generated from a spec. |
| ERC | Electrical rules check on the schematic: outputs fighting outputs, unconnected pins, power inputs with no source. | A linter or type checker. |
| DRC | Design rules check on the layout: clearances, widths, holes and edges against the fab's limits. With `--schematic-parity` it also checks that the layout matches the schematic. | Tests, plus a check that generated code matches its source. |
| Gerbers (`.gtl`, `.gbl`, …) | One vector image per physical layer: copper, mask, silkscreen, outline. | Build artefacts. |
| Drill files (`.drl`) | Hole positions and sizes, in Excellon format. | Build artefacts. |
| Gerber job file (`.gbrjob`) | Stackup, finish, thickness and layer list, in machine-readable form. | A build manifest. |

Like build outputs, the Gerbers aren't committed: [`export.sh`](../../hardware/fit-test/export.sh) regenerates them, and refuses to if ERC or DRC finds anything.

What a fab does with them: a CAM engineer loads the Gerbers and drill files and runs their own DFM checks (design for manufacturing: the fab's version of DRC). They then panelise your board with others. The holes are drilled and plated through first. Then the copper pattern is printed onto photoresist and etched. Solder mask, then silkscreen, then the surface finish (here ENIG) go on. Finally the outline and slots are routed out with a milling bit, and the boards are usually electrically tested against the netlist.

**Why the layout is generated.** The bay is only partly measured, so the outline will change. `build_board.py` builds the whole board from one block of outline numbers, so a new measurement is a one-line change followed by `python3 build_board.py && ./export.sh`. The cost is that any edit made in the GUI is lost on the next run. Once the outline is final, delete the script, and from then on the `.kicad_pcb` is the source. The script uses KiCad's `pcbnew` Python module (the SWIG API), which KiCad plans to retire, so it isn't meant to live long.

## Opening the project in KiCad

Install KiCad 10 and run `kicad`. On Windows with WSL2, the Linux KiCad's GUI works under WSLg. Then:

1. **File > Open Project**, and choose `hardware/fit-test/sp1der-fit-test.kicad_pro`. The project's own library tables point at `sp1der.kicad_sym`, `sp1der.pretty` and the stock KiCad libraries, so it opens without any global setup.
2. **Schematic Editor.** Click a wire or label to highlight its net. **Inspect > Electrical Rules Checker** runs ERC. Hover a symbol and press `E` to see its properties, including the footprint it maps to.
3. **PCB Editor.** Use the **Layers** panel to show F.Cu and B.Cu one at a time. Select a track and press `` ` `` (backtick) to highlight its whole net. **Inspect > Design Rules Checker** runs DRC (tick "Test for parity between PCB and schematic"). **File > Board Setup** shows the stackup (1.2 mm, ENIG, an edge connector without a fab bevel) and every rule in [fab-notes](../../hardware/fit-test/fab-notes.md#design-rules-used).
4. **3D Viewer** (`Alt+3`) shows the board. The stock 3D models are a separate package, so the parts appear only if it is installed.
5. **Gerber Viewer** (from the project window) opens the files in `fab/` after `./export.sh`, so you can check them as the fab will see them.

Remember that `build_board.py` overwrites the layout. While it is the source, change the board there.

## Safe bring-up checklist

Use a multimeter: continuity or resistance mode for the power-off steps, DC volts for the power-on steps. Black probe on TP3 (GND) or any even J2 pin unless stated. Record every reading in the M2 notes; several are facts nobody has measured yet.

### 1. Bare board, out of the console, unpowered

Before fitting anything:

| Measure | Expect | If not |
| --- | --- | --- |
| TP3 ↔ J2 pins 2, 4, 6, 8, 10, 12 | Short (< 1 Ω) | Bad plating or open via: reject the board. |
| TP3 ↔ fingers 2, 11, 12 | Short | As above. |
| J2-11 ↔ finger 1 | Short | As above. |
| J2-11 ↔ TP3 | Open (JP1 open as shipped) | A solder or fab bridge on JP1: clear it. |
| TP1 ↔ finger 5, TP2 ↔ finger 7, TP4 ↔ finger 8 | Short | Reject the board. |
| TP1, TP2, TP4 ↔ each other, ↔ TP3, ↔ every J2 pin | Open (> 1 MΩ) | A short to a power pin: reject the board. |
| Each finger ↔ its neighbours (except among 2, 11, 12) | Open | Look for a sliver between fingers under a loupe. |
| J2 signal pins 1, 3, 5, 7, 9 ↔ anything | Open (no resistors yet) | Reject the board. |

Then break the tip edge lightly by hand, since the fab won't bevel it ([fab notes](../../hardware/fit-test/fab-notes.md#gold-fingers-and-bevelling-constraints-found)).

### 2. Fit test: bare board, console off and unplugged

1. Remove the SP1 cover. Hold the board with FACES GBP PORT toward the Hi-Speed port side of the bay (see [orientation](#no-keying-so-orientation-marks-matter)).
2. Lower the tongue into the slot. It should go in straight and seat with gentle pressure. Never force it.
3. Record: does it seat fully? Do the relief slots clear the housing? Does the board stand straight? How far does its top edge sit below the underside surface? Does anything touch the spring clips? Does the cover still close? Does the board go in the reversed way at all, or does the long shoulder stop it?
4. Take it out and look at the fingers. Even scuff marks across all 12 mean every contact touched.

### 3. Powered, bare board

No resistors and no header yet: the only paths to the outside are the test points and the EXTIN pin. Solder insulated wire loops into TP1 to TP4 first (see [test points](#solder-jumpers-and-test-points)).

1. Insert the board with the console off. Switch the console on.
2. Measure against TP3:

| Point | Expect | If not |
| --- | --- | --- |
| TP1 (pin 5) | About 12 V (`secondary`) | About 3.3 V on TP1 together with 12 V on TP4 means the board is **reversed**: switch off now and turn it round. |
| TP2 (pin 7), TP4 (pin 8) | About 3.3 V | 12 V on TP4: reversed, as above. 0 V: no contact, so reseat the board and check the fingers. |
| J2-11 (EXTIN) | Unknown. Record it. | See [JP1](#solder-jumpers-and-test-points) before bridging. |
| The finger-side pad of R1 to R5 (the pad nearer the tongue) | Between 0 and 3.3 V. Record the idle levels; they're unverified in exi-facts. | Anything above 3.6 V: switch off and look for a short. |
| Every J2 pin | Below 3.6 V. The signal pins float without resistors, so their readings mean nothing yet; this step only proves no power pin reaches J2. | 12 V on any J2 pin: switch off, unplug, and inspect for bridges. Don't power the board again until it's found. |

3. Switch off.

### 4. Fit the resistors and the header

1. With the board out of the console, fit R1 to R5 (100 Ω) and J2.
2. Check resistance from each J2 signal pin to its finger: J2-1 to finger 10, J2-3 to 9, J2-5 to 6, J2-7 to 4 and J2-9 to 3 should each read about 100 Ω. The power-pin checks from step 1 must still read open.

### 5. Wire the Pico 2

1. Insert the board with the console off, then switch the console on and check that TP1 reads about 12 V, which confirms the orientation. Switch off again. Do this on every insertion, **before** connecting the Pico: reversed, J2-5 carries 3.3 V into the Pico.
2. Connect J2's signal pins to Pico GPIOs, configured as inputs only.
3. Connect at least three of J2's GND pins to Pico GND pins, one beside CLK (J2-8).
4. Connect nothing to TP1, TP2 or TP4, or to the Pico's VSYS, VBUS or 3V3 pins.
5. With J2 fitted the cover can't close, and the board stands proud of the underside, so the console can't sit on its feet. Stand the console on its side. Strain-relieve the ribbon or jumpers (tape them to the console or the bench): only the connector's springs hold the board.
6. Power the Pico from USB first, then the console. Switch the console off first when done.

## Sources

[sd2sp1-readme]: https://github.com/silverstee1/SD2SP1/blob/442fd9ac55e734f00689459968a0a1eeb7dd8e14/README.md
[sd2sp1-edge]: https://github.com/silverstee1/SD2SP1/blob/442fd9ac55e734f00689459968a0a1eeb7dd8e14/Kicad/SD2SP1/SD2SP1.kicad_pcb#L985-L1126

- SD2SP1 by silverstee1 ([sd2sp1-readme]): a microSD board for SP1, released under the Unlicense. Its outline ([sd2sp1-edge]) is the proven envelope this board stays inside. Its edge-finger footprint matches this board's pad for pad: same pad size, 0.6 mm tip setback, 1.0 mm from each tongue side to the outermost finger centre, odd pins on the back. Thanks to its author.
- Pinout and edge geometry: [exi-facts.md](../exi-facts.md#sp1-connector-pinout), which cites SP1ETH, SP1-Breakout-PCB and SD2SP1.
- Fab constraints: [fab-notes.md](../../hardware/fit-test/fab-notes.md#gold-fingers-and-bevelling-constraints-found).
- Bay measurements: taken on a console during this design (bay neck width), plus photos of the bay. The rest are open questions, listed under [What to measure next](#what-to-measure-next).
