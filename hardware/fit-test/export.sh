#!/bin/sh
# Check the fit-test board and export its fab files, reproducibly, with kicad-cli.
#
#   ./export.sh            ERC + DRC, then Gerbers, drill files and a zip
#   ./export.sh --check    ERC + DRC only
#
# Outputs go to fab/ and sp1der-fit-test-r1-fab.zip, both ignored by git: they are
# build artefacts, regenerated from the KiCad sources. Stops on the first failure,
# including any ERC or DRC violation (warnings count). Needs KiCad 10's kicad-cli.
#
# This script never regenerates the board layout. build_board.py does that, and
# only while the outline is still provisional (see its header).
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
NAME=sp1der-fit-test
SCH="$HERE/$NAME.kicad_sch"
PCB="$HERE/$NAME.kicad_pcb"
FAB="$HERE/fab"
ZIP="$HERE/$NAME-r1-fab.zip"
REPORTS="${TMPDIR:-/tmp}/$NAME-reports"
mkdir -p "$REPORTS"

echo "== ERC"
kicad-cli sch erc --severity-all --exit-code-violations -o "$REPORTS/erc.rpt" "$SCH"

echo "== DRC (zones refilled, schematic parity checked)"
kicad-cli pcb drc --severity-all --schematic-parity --refill-zones --exit-code-violations \
    -o "$REPORTS/drc.rpt" "$PCB"

[ "${1:-}" = "--check" ] && exit 0

echo "== Gerbers"
rm -rf "$FAB"
mkdir -p "$FAB"
# Protel extensions (.GTL, .GBL, ...) are what most fabs expect. Zones are checked
# and refilled first, so a stale fill can never reach the fab.
kicad-cli pcb export gerbers --check-zones --subtract-soldermask \
    --layers F.Cu,B.Cu,F.Mask,B.Mask,F.Paste,B.Paste,F.Silkscreen,B.Silkscreen,Edge.Cuts \
    -o "$FAB/" "$PCB"

echo "== Drill"
kicad-cli pcb export drill --format excellon --excellon-units mm --excellon-separate-th \
    --generate-map --map-format pdf -o "$FAB/" "$PCB"

echo "== Zip"
rm -f "$ZIP"
# Python's zipfile, because a zip binary isn't always installed.
python3 -c 'import sys, zipfile, pathlib
with zipfile.ZipFile(sys.argv[1], "w", zipfile.ZIP_DEFLATED) as z:
    for f in sorted(pathlib.Path(sys.argv[2]).iterdir()):
        z.write(f, f.name)' "$ZIP" "$FAB"
ls -1 "$FAB"
echo "wrote $ZIP"
