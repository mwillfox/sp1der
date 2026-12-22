#!/usr/bin/env python3
"""Build sp1der-fit-test.kicad_pcb from scratch with KiCad's pcbnew Python module.

The board outline is provisional: the SP1 bay has only been partly measured.
Until it is fully measured, this script is the source of the layout, and the
outline dimensions live in ONE place, the "Outline" block below. To change
the outline, edit that block, re-run this script, then re-run DRC. export.sh
does both, plus the fab outputs:

    ./export.sh

Running this script overwrites sp1der-fit-test.kicad_pcb, so any edit made in
the KiCad GUI is lost. Once the outline is final, delete this script and edit
the board in the GUI from then on. See docs/hardware/fit-test-board.md.

The nets here must match sp1der-fit-test.kicad_sch; the --schematic-parity DRC
flag checks that. Needs KiCad 10's pcbnew module (the SWIG API, which KiCad
plans to retire, so this script is meant to be short-lived).
"""

import os
import re

import pcbnew

HERE = os.path.dirname(os.path.abspath(__file__))
BOARD = os.path.join(HERE, 'sp1der-fit-test.kicad_pcb')
SCH = 'sp1der-fit-test.kicad_sch'

# ---------------------------------------------------------------------------
# Outline. All in mm. THE numbers to revisit as bay measurements come in.
#
# The SP1 connector is a slot in the bay floor, its finger row along the bay. The
# board stands in it like a fin: tongue down into the floor, height rising toward
# the open underside, width running along the bay. So the outline is limited by
# the bay's LENGTH (board width) and DEPTH (board height). The bay's width,
# including the 26.3 mm neck at the jack end, only limits what stands off the
# board's faces. SD2SP1 (39.25 mm wide, 19.0 mm tall) is proven to fit, so this
# board stays inside that envelope. Reasoning and sources:
# docs/hardware/fit-test-board.md#how-big-can-the-board-be.
#
# "Pin-1 side" is the right-hand side when you look at the outside face (F.Cu),
# with the tongue pointing down.
# ---------------------------------------------------------------------------
BODY_L = 12.0          # board height above the tongue root (along the bay depth).
                       # Tongue + body = 19.0 mm, the same as SD2SP1.
SHOULDER_PIN1 = 2.75   # board beyond the pin-1 relief slot (along the bay); SD2SP1's
                       # value. Don't grow it until the connector's position along
                       # the bay is measured.
SHOULDER_PIN12 = 14.25 # board beyond the pin-12 relief slot; SD2SP1 has 19.5.

# Edge connector: from docs/exi-facts.md#edge-connector-geometry. Change only if a
# fit test says so.
TONGUE_W = 13.0
TONGUE_L = 7.0
TIP_R = 0.6            # tip corner radius
SLOT_W = 2.0           # side relief slot width, both sides
SLOT_D = 7.0           # side relief slot depth (= tongue length)
FINGER_TOP = 7.6       # finger top edge, measured from the tip (0.6 gap + 7.0 finger)

# Placement origin: the centre of the tongue tip. Everything hangs off it, TOP or
# the side edges.
X0, Y0 = 116.0, 130.0
LEFT = X0 - TONGUE_W / 2 - SLOT_W - SHOULDER_PIN12
RIGHT = X0 + TONGUE_W / 2 + SLOT_W + SHOULDER_PIN1
TOP = Y0 - TONGUE_L - BODY_L
BODY_W = RIGHT - LEFT
assert SHOULDER_PIN1 >= 2.5, 'pin-1 shoulder too narrow for the 12 V test point'
assert SHOULDER_PIN12 >= 13.5, 'pin-12 shoulder too narrow for the 3.3 V and GND test points'

mm = pcbnew.FromMM


def P(x, y):
    return pcbnew.VECTOR2I(mm(x), mm(y))


def finger_x(n):
    """Centre of finger n. Pin 1 is nearest the pin-1 side; faces are offset 1.0 mm."""
    return X0 + TONGUE_W / 2 - 1.0 - (n - 1) * 1.0


board = pcbnew.NewBoard(BOARD)
ds = board.GetDesignSettings()
tb = board.GetTitleBlock()
tb.SetTitle('SP1der fit-test')
tb.SetRevision('r1')
tb.SetCompany('SP1der project')
tb.SetComment(0, 'Licence: CERN-OHL-S-2.0 (hardware/LICENSE)')

# ---------------------------------------------------------------- rules
# Cheap 2-layer fab minimums with margin (fab-notes.md lists them with sources).
ds.SetBoardThickness(mm(1.2))
ds.SetCopperLayerCount(2)
ds.m_MinClearance = mm(0.15)
ds.m_TrackMinWidth = mm(0.15)
ds.m_ViasMinAnnularWidth = mm(0.15)
ds.m_ViasMinSize = mm(0.5)
ds.m_MinThroughDrill = mm(0.3)
ds.m_CopperEdgeClearance = mm(0.2)
ds.m_HoleClearance = mm(0.3)
ds.m_HoleToHoleMin = mm(0.5)
ds.m_SilkClearance = mm(0.15)
ds.m_SolderMaskToCopperClearance = mm(0.05)
ds.m_MinSilkTextHeight = mm(1.0)
ds.m_MinSilkTextThickness = mm(0.15)

# ---------------------------------------------------------------- outline
edge_w = mm(0.05)


def edge_line(x1, y1, x2, y2):
    s = pcbnew.PCB_SHAPE(board)
    s.SetShape(pcbnew.SHAPE_T_SEGMENT)
    s.SetStart(P(x1, y1))
    s.SetEnd(P(x2, y2))
    s.SetLayer(pcbnew.Edge_Cuts)
    s.SetWidth(edge_w)
    board.Add(s)


def edge_arc(sx, sy, mx, my, ex, ey):
    s = pcbnew.PCB_SHAPE(board)
    s.SetShape(pcbnew.SHAPE_T_ARC)
    s.SetArcGeometry(P(sx, sy), P(mx, my), P(ex, ey))
    s.SetLayer(pcbnew.Edge_Cuts)
    s.SetWidth(edge_w)
    board.Add(s)


tl, tr = X0 - TONGUE_W / 2, X0 + TONGUE_W / 2
root = Y0 - SLOT_D
c45 = TIP_R * (1 - 0.70710678)
for seg in [
    (LEFT, TOP, RIGHT, TOP),
    (RIGHT, TOP, RIGHT, Y0),
    (RIGHT, Y0, tr + SLOT_W, Y0),            # pin-1 shoulder, bottom
    (tr + SLOT_W, Y0, tr + SLOT_W, root),    # pin-1 slot, outer wall
    (tr + SLOT_W, root, tr, root),           # pin-1 slot, top
    (tr, root, tr, Y0 - TIP_R),              # tongue, pin-1 side
    (tr - TIP_R, Y0, tl + TIP_R, Y0),        # tongue tip
    (tl, Y0 - TIP_R, tl, root),              # tongue, pin-12 side
    (tl, root, tl - SLOT_W, root),           # pin-12 slot, top
    (tl - SLOT_W, root, tl - SLOT_W, Y0),    # pin-12 slot, outer wall
    (tl - SLOT_W, Y0, LEFT, Y0),             # pin-12 shoulder, bottom
    (LEFT, Y0, LEFT, TOP),
]:
    edge_line(*seg)
edge_arc(tr, Y0 - TIP_R, tr - c45, Y0 - c45, tr - TIP_R, Y0)
edge_arc(tl + TIP_R, Y0, tl + c45, Y0 - c45, tl, Y0 - TIP_R)

# ---------------------------------------------------------------- nets
nets = {}
for name in ['GND', '12V', '3V3_P7', '3V3_P8', 'EXTIN', 'CLK', 'DO', 'DI', 'CS', 'INT',
             'CLK_HDR', 'DO_HDR', 'DI_HDR', 'CS_HDR', 'INT_HDR']:
    # Schematic local labels become sheet-scoped nets ("/CLK"); the GND power symbol is global.
    sch_name = {'12V': 'SP1_12V', '3V3_P7': 'SP1_3V3_P7', '3V3_P8': 'SP1_3V3_P8'}.get(name, name)
    ni = pcbnew.NETINFO_ITEM(board, 'GND' if name == 'GND' else '/' + sch_name)
    board.Add(ni)
    nets[name] = ni


def load_symbol_uuids():
    """Map reference -> schematic symbol UUID, so each footprint links to its symbol."""
    text = open(os.path.join(HERE, SCH)).read()
    out = {}
    for m in re.finditer(r'\(symbol\s+\(lib_id "[^"]+"\)(.*?)\(instances', text, re.S):
        body = m.group(1)
        u = re.search(r'\(uuid "([^"]+)"\)', body)
        r = re.search(r'\(property "Reference" "([^"]+)"', body)
        if u and r and not r.group(1).startswith('#'):
            out[r.group(1)] = u.group(1)
    return out


SYM_UUID = load_symbol_uuids()
STOCK = os.environ.get('KICAD10_FOOTPRINT_DIR', '/usr/share/kicad/footprints')


def place(ref, lib, name, value, x, y, rot=0, pad_nets=None, show_ref=False, back=False):
    path = os.path.join(HERE, 'sp1der.pretty') if lib == 'sp1der' else os.path.join(STOCK, lib + '.pretty')
    fp = pcbnew.FootprintLoad(path, name)
    fp.SetFPID(pcbnew.LIB_ID(lib, name))
    fp.SetReference(ref)
    fp.SetValue(value)
    fp.SetPosition(P(x, y))
    fp.SetOrientationDegrees(rot)
    fp.SetPath(pcbnew.KIID_PATH('/' + SYM_UUID[ref]))
    fp.SetSheetfile(SCH)
    fp.SetSheetname('')
    # No room for reference designators on this board; the silkscreen legend and
    # the guide name the parts instead.
    fp.Reference().SetVisible(show_ref)
    fp.Value().SetVisible(False)
    board.Add(fp)
    if back:
        fp.Flip(P(x, y), pcbnew.FLIP_DIRECTION_LEFT_RIGHT)
    for pad in fp.Pads():
        if pad_nets and pad.GetNumber() in pad_nets:
            pad.SetNet(nets[pad_nets[pad.GetNumber()]])
    return fp


# ---------------------------------------------------------------- parts
J1_NETS = {'1': 'EXTIN', '2': 'GND', '3': 'INT', '4': 'CLK', '5': '12V', '6': 'DO',
           '7': '3V3_P7', '8': '3V3_P8', '9': 'DI', '10': 'CS', '11': 'GND', '12': 'GND'}
place('J1', 'sp1der', 'SP1_EdgeConnector_12P', 'SP1_EdgeConnector', X0, Y0, pad_nets=J1_NETS)

# Bench header: 2x6, 2.54 mm, right-angle, at the edge that faces the bay opening.
# Pin 1 at the left, odd pins (signals) on the inner row, even pins (all GND) on
# the outer row; the plastic and the pins overhang the top edge.
HDR_ROW = TOP + 3.94           # signal row; the GND row is 2.54 mm nearer the edge
HDR_X1 = X0 - 5.1
HDR = {'1': 'CS_HDR', '3': 'DI_HDR', '5': 'DO_HDR', '7': 'CLK_HDR', '9': 'INT_HDR', '11': 'EXTIN'}
place('J2', 'sp1der', 'PinHeader_2x06_P2.54mm_EdgeRA', 'Bench header 2x06 right-angle',
      HDR_X1, HDR_ROW, pad_nets={str(n): HDR.get(str(n), 'GND') for n in range(1, 13)})


def hdr_x(pin):
    return HDR_X1 + (int(pin) - 1) // 2 * 2.54


# Series resistors: one row between the header and the fingers, each under its
# header pin. Rotated 90 degrees: pad 1 (SP1 side) is the lower pad.
R_Y = TOP + 6.85
R_PAD_LO = R_Y + 0.9125
R_PAD_HI = R_Y - 0.9125
assert R_PAD_LO + 0.5125 < Y0 - 10.6, 'body too short: no room to fan out under the resistors'
RES = [  # ref, SP1 net, header pin, x
    ('R1', 'CLK', '7', finger_x(4)),
    ('R2', 'DO', '5', hdr_x('5')),
    ('R3', 'DI', '3', finger_x(9)),
    ('R4', 'CS', '1', hdr_x('1')),
    ('R5', 'INT', '9', hdr_x('9')),
]
for ref, net, pin, x in RES:
    place(ref, 'Resistor_SMD', 'R_0805_2012Metric', '100', x, R_Y, rot=90,
          pad_nets={'1': net, '2': net + '_HDR'})

# EXTIN solder jumper, open by default, beside header pins 11 and 12. On the back
# face, so it doesn't crowd the header's front-face courtyard.
JP_X, JP_Y = RIGHT - 1.4, TOP + 2.6
place('JP1', 'Jumper', 'SolderJumper-2_P1.3mm_Open_RoundedPad1.0x1.5mm', 'EXTIN to GND',
      JP_X, JP_Y, rot=90, pad_nets={'1': 'EXTIN', '2': 'GND'}, back=True)
JP_PAD1_Y, JP_PAD2_Y = JP_Y + 0.65, JP_Y - 0.65

# Test points: through-hole, so a probe or a soldered wire reaches them from either
# face. 12 V sits alone on the pin-1 shoulder, as far from the header as the board
# allows; the two 3.3 V pins and GND share the pin-12 shoulder. Pins 7 and 8 get a
# pad each and are NOT joined: if the board is inserted reversed, the console's
# 12 V lands on pin 8 and its DO on pin 7, so joining them would short 12 V into DO.
TP12_X, TP12_Y = RIGHT - SHOULDER_PIN1 / 2, Y0 - 2.3
TP8_X, TP8_Y = tl - SLOT_W - 2.5, Y0 - 3.5
TP7_X, TP7_Y = tl - SLOT_W - 7.0, Y0 - 3.5
TPG_X, TPG_Y = tl - SLOT_W - 11.5, Y0 - 3.5
for ref, name, net, value, x, y in [
        ('TP1', 'TestPoint_THTPad_D1.5mm_Drill0.7mm', '12V', '12V pin 5', TP12_X, TP12_Y),
        ('TP2', 'TestPoint_THTPad_D2.0mm_Drill1.0mm', '3V3_P7', '3V3 pin 7', TP7_X, TP7_Y),
        ('TP4', 'TestPoint_THTPad_D2.0mm_Drill1.0mm', '3V3_P8', '3V3 pin 8', TP8_X, TP8_Y),
        ('TP3', 'TestPoint_THTPad_2.0x2.0mm_Drill1.0mm', 'GND', 'GND', TPG_X, TPG_Y)]:
    place(ref, 'TestPoint', name, value, x, y, pad_nets={'1': net})

# ---------------------------------------------------------------- copper
SIG_W, PWR_W = 0.25, 0.4
VIA_D, VIA_DRILL = 0.6, 0.3


def track(pts, net, layer=pcbnew.F_Cu, w=SIG_W):
    for (x1, y1), (x2, y2) in zip(pts, pts[1:]):
        t = pcbnew.PCB_TRACK(board)
        t.SetStart(P(x1, y1))
        t.SetEnd(P(x2, y2))
        t.SetWidth(mm(w))
        t.SetLayer(layer)
        t.SetNet(nets[net])
        board.Add(t)


def via(x, y, net):
    v = pcbnew.PCB_VIA(board)
    v.SetPosition(P(x, y))
    v.SetWidth(mm(VIA_D))
    v.SetDrill(mm(VIA_DRILL))
    v.SetNet(nets[net])
    board.Add(v)


def fan(sx, sy, tx, ty, turn_y):
    """Up from (sx, sy) to turn_y, a 45-degree jog to tx, then up to (tx, ty)."""
    dx = abs(tx - sx)
    if dx < 1e-6:
        return [(sx, sy), (tx, ty)]
    return [(sx, sy), (sx, turn_y), (tx, turn_y - dx), (tx, ty)]


FT = Y0 - FINGER_TOP          # finger top edge (y)
VIA_Y = Y0 - 8.1              # vias for back-face fingers, in the gap above the front fingers
P7_Y = Y0 - 9.7               # B.Cu runs for 12 V and 3.3 V pin 7
P8_Y = Y0 - 8.9               # B.Cu run for 3.3 V pin 8, below the pin-7 run

# Back-face (odd) signal and ground fingers: a short B.Cu stub, then a via to F.Cu.
for pin, net in [('9', 'DI'), ('3', 'INT'), ('1', 'EXTIN'), ('11', 'GND')]:
    x = finger_x(int(pin))
    track([(x, FT), (x, VIA_Y)], net, pcbnew.B_Cu)
    via(x, VIA_Y, net)

# Fingers to resistor pad 1, on F.Cu, as short as the fan-out allows.
track(fan(finger_x(10), FT, hdr_x('1'), R_PAD_LO, Y0 - 8.8), 'CS')
track([(finger_x(9), VIA_Y), (finger_x(9), R_PAD_LO)], 'DI')
track(fan(finger_x(6), FT, hdr_x('5'), R_PAD_LO, Y0 - 10.0), 'DO')
track([(finger_x(4), FT), (finger_x(4), R_PAD_LO)], 'CLK')
track(fan(finger_x(3), VIA_Y, hdr_x('9'), R_PAD_LO, Y0 - 9.4), 'INT')

# Resistor pad 2 up to the header.
for ref, net, pin, x in RES:
    track([(x, R_PAD_HI), (hdr_x(pin), HDR_ROW)], net + '_HDR')

# EXTIN: its own column to header pin 11, with a branch (on B.Cu) to JP1.
ex = hdr_x('11')
track(fan(finger_x(1), VIA_Y, ex, HDR_ROW, Y0 - 9.4), 'EXTIN')
track([(ex, HDR_ROW), (ex + (HDR_ROW - JP_PAD1_Y), JP_PAD1_Y), (JP_X, JP_PAD1_Y)], 'EXTIN', pcbnew.B_Cu)
track([(hdr_x('12'), HDR_ROW - 2.54), (JP_X, HDR_ROW - 2.54), (JP_X, JP_PAD2_Y)], 'GND', pcbnew.B_Cu, PWR_W)

# Power: B.Cu, out to the shoulder test points. Never toward the header.
x5, x7, x8 = finger_x(5), finger_x(7), finger_x(8)
track([(x5, FT), (x5, P7_Y), (TP12_X, P7_Y), (TP12_X, TP12_Y)], '12V', pcbnew.B_Cu, PWR_W)
track([(x7, FT), (x7, P7_Y), (TP7_X, P7_Y), (TP7_X, TP7_Y)], '3V3_P7', pcbnew.B_Cu, PWR_W)
track([(x8, FT), (x8, P8_Y)], '3V3_P8', pcbnew.F_Cu, PWR_W)
via(x8, P8_Y, '3V3_P8')
track([(x8, P8_Y), (TP8_X, P8_Y), (TP8_X, TP8_Y)], '3V3_P8', pcbnew.B_Cu, PWR_W)

# Front-face ground fingers: short stubs into the pour; pin 2 also gets a via.
track([(finger_x(12), FT), (finger_x(12), FT - 1.0)], 'GND', pcbnew.F_Cu, PWR_W)
track([(finger_x(2), FT), (finger_x(2), FT - 1.2)], 'GND', pcbnew.F_Cu, PWR_W)
via(finger_x(2), FT - 1.2, 'GND')
# Pin 2's patch of pour is boxed in by INT, EXTIN and the 12 V run; this via joins
# its back-face patch to the front-face pour on the pin-1 side.
via(finger_x(1) + 1.5, FT - 0.8, 'GND')
track([(TPG_X, TPG_Y), (TPG_X, Y0 - 8.6)], 'GND', pcbnew.F_Cu, PWR_W)

# ---------------------------------------------------------------- ground pour
POUR_BOTTOM = Y0 - 8.0   # stops 1 mm above the tongue root; the tongue and shoulders stay bare
INSET = 0.5              # and 0.5 mm back from every routed edge
for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
    z = pcbnew.ZONE(board)
    z.SetLayer(layer)
    z.SetNet(nets['GND'])
    o = z.Outline()
    o.NewOutline()
    for x, y in [(LEFT + INSET, TOP + INSET), (RIGHT - INSET, TOP + INSET),
                 (RIGHT - INSET, POUR_BOTTOM), (LEFT + INSET, POUR_BOTTOM)]:
        o.Append(mm(x), mm(y))
    z.SetLocalClearance(mm(0.3))
    z.SetMinThickness(mm(0.25))
    z.SetPadConnection(pcbnew.ZONE_CONNECTION_THERMAL)
    z.SetThermalReliefGap(mm(0.3))
    z.SetThermalReliefSpokeWidth(mm(0.4))
    z.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_ALWAYS)
    z.SetZoneName('GND pour')
    board.Add(z)


# Stitching vias on a 2.5 mm grid, kept only where they are well clear of every
# other net's copper and every pad.
def seg_dist(px, py, ax, ay, bx, by):
    vx, vy = bx - ax, by - ay
    L2 = vx * vx + vy * vy
    t = 0 if L2 == 0 else max(0, min(1, ((px - ax) * vx + (py - ay) * vy) / L2))
    return ((px - ax - t * vx) ** 2 + (py - ay - t * vy) ** 2) ** 0.5


def clear_of_copper(x, y, need):
    for t in board.GetTracks():
        if isinstance(t, pcbnew.PCB_VIA):
            c = t.GetPosition()
            d = ((pcbnew.ToMM(c.x) - x) ** 2 + (pcbnew.ToMM(c.y) - y) ** 2) ** 0.5 - VIA_D / 2
            if d < need + 0.2:   # keep stitching vias apart from all vias, any net
                return False
        elif t.GetNetname() != 'GND':
            s, e = t.GetStart(), t.GetEnd()
            d = seg_dist(x, y, pcbnew.ToMM(s.x), pcbnew.ToMM(s.y), pcbnew.ToMM(e.x), pcbnew.ToMM(e.y)) \
                - pcbnew.ToMM(t.GetWidth()) / 2
            if d < need:
                return False
    for fp in board.GetFootprints():
        for pad in fp.Pads():
            b = pad.GetBoundingBox()
            if (pcbnew.ToMM(b.GetLeft()) - need < x < pcbnew.ToMM(b.GetRight()) + need and
                    pcbnew.ToMM(b.GetTop()) - need < y < pcbnew.ToMM(b.GetBottom()) + need):
                return False
    return True


gx = LEFT + 1.5
while gx < RIGHT - 1.0:
    gy = TOP + 1.5
    while gy < POUR_BOTTOM - 0.8:
        if clear_of_copper(gx, gy, VIA_D / 2 + 0.45):
            via(gx, gy, 'GND')
        gy += 2.5
    gx += 2.5

# ---------------------------------------------------------------- silkscreen
FS, BS = pcbnew.F_SilkS, pcbnew.B_SilkS


def silk(text, x, y, layer=FS, size=1.0, bold=False, rot=0, width=None):
    t = pcbnew.PCB_TEXT(board)
    t.SetText(text)
    t.SetPosition(P(x, y))
    t.SetLayer(layer)
    t.SetTextSize(pcbnew.VECTOR2I(mm(width or size), mm(size)))
    t.SetTextThickness(mm(0.2 if bold else 0.15))
    t.SetBold(bold)
    t.SetTextAngleDegrees(rot)
    t.SetMirrored(layer == BS)
    board.Add(t)


# Name, orientation and a legend for the parts, in the free corner on both faces.
LX = (LEFT + hdr_x('1') - 1.0) / 2
for layer, face in [(FS, 'FACES OUTSIDE'), (BS, 'FACES GBP PORT')]:
    silk('SP1der fit-test r1', LX, TOP + 1.2, layer, 1.0, width=0.9)
    silk(face, LX + (0.3 if layer == BS else 0.0), TOP + 3.1, layer, 1.2, bold=True)
    silk('J2 1:CS 3:DI 5:DO', LX, TOP + 5.0, layer, 1.0, width=0.9)
    silk('7:CLK 9:INT 11:EXT', LX, TOP + 6.5, layer, 1.0, width=0.9)
    silk('J2 even pins: GND', LX, TOP + 8.0, layer, 1.0, width=0.9)
    silk('JP1: EXTIN-GND', LX, TOP + 9.7, layer, 1.0, width=0.9)
    silk('P7 P8: 3V3 pins', LX, TOP + 11.2, layer, 1.0, width=0.9)
    # Loud 12 V marking on the shoulder right above its pad, labels under the other pads.
    silk('12V!', TP12_X, Y0 - 5.0, layer, 1.0, bold=True, rot=90)
    silk('P7', TP7_X, TP7_Y + 2.1, layer, 1.0)
    silk('P8', TP8_X, TP8_Y + 2.1, layer, 1.0)
    silk('GND', TPG_X, TPG_Y + 2.1, layer, 1.0)

# Outline note on the user drawing layer (not fabricated): the numbers to revisit.
note = pcbnew.PCB_TEXT(board)
note.SetText('Outline %.2f x %.1f mm overall (body %.1f mm + %.1f mm tongue). '
             'Provisional: set in build_board.py.' % (BODY_W, BODY_L + TONGUE_L, BODY_L, TONGUE_L))
note.SetPosition(P(LEFT, TOP - 6.0))
note.SetLayer(pcbnew.Dwgs_User)
note.SetTextSize(pcbnew.VECTOR2I(mm(1.0), mm(1.0)))
note.SetTextThickness(mm(0.15))
note.SetHorizJustify(pcbnew.GR_TEXT_H_ALIGN_LEFT)
board.Add(note)


def dimension(x1, y1, x2, y2, height):
    d = pcbnew.PCB_DIM_ALIGNED(board, pcbnew.PCB_DIM_ALIGNED_T)
    d.SetStart(P(x1, y1))
    d.SetEnd(P(x2, y2))
    d.SetHeight(mm(height))
    d.SetLayer(pcbnew.Dwgs_User)
    d.SetUnits(pcbnew.EDA_UNITS_MM)
    d.SetPrecision(pcbnew.DIM_PRECISION_X_XX)
    board.Add(d)


dimension(LEFT, TOP, RIGHT, TOP, -3.0)
dimension(RIGHT, TOP, RIGHT, root, -2.5)
dimension(RIGHT, TOP, RIGHT, Y0, -5.5)

# ---------------------------------------------------------------- fill and save
pcbnew.ZONE_FILLER(board).Fill(board.Zones())
pcbnew.SaveBoard(BOARD, board)

# The SWIG API can't edit the physical stackup, so write it into the saved file:
# 1.2 mm FR4, 1 oz (35 um) copper, ENIG, an edge connector (not fab-bevelled: too small; see fab-notes.md), no edge plating.
STACKUP = """(stackup
\t\t\t(layer "F.SilkS" (type "Top Silk Screen"))
\t\t\t(layer "F.Paste" (type "Top Solder Paste"))
\t\t\t(layer "F.Mask" (type "Top Solder Mask") (thickness 0.01))
\t\t\t(layer "F.Cu" (type "copper") (thickness 0.035))
\t\t\t(layer "dielectric 1" (type "core") (thickness 1.11) (material "FR4") (epsilon_r 4.5) (loss_tangent 0.02))
\t\t\t(layer "B.Cu" (type "copper") (thickness 0.035))
\t\t\t(layer "B.Mask" (type "Bottom Solder Mask") (thickness 0.01))
\t\t\t(layer "B.Paste" (type "Bottom Solder Paste"))
\t\t\t(layer "B.SilkS" (type "Bottom Silk Screen"))
\t\t\t(copper_finish "ENIG")
\t\t\t(dielectric_constraints no)
\t\t\t(edge_connector yes)
\t\t)"""
text = open(BOARD).read()
text = re.sub(r'\(stackup.*?\n\t\t\)', '', text, flags=re.S)
text = text.replace('(setup', '(setup\n\t\t' + STACKUP, 1)
open(BOARD, 'w').write(text)
print('wrote %s: %.2f x %.1f mm overall (body %.1f mm + %.1f mm tongue)'
      % (os.path.relpath(BOARD), BODY_W, BODY_L + TONGUE_L, BODY_L, TONGUE_L))
