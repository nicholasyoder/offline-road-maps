#!/bin/bash
# Builds the North America pack as it is released: the one place that has the whole command
# (docs/BUILDING.md, 3.3). Any more arguments are given to `build`.
#
#   OMP_WORK=/path/with/space tools/build-north-america.sh [--out <dir>] [build options…]
#
# The inputs are those of:
#   omp-builder fetch --region north-america
# and the newest extract among them is used. The pack goes to $OMP_WORK/packs/north-america,
# the log to north-america.log beside that folder.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
die() { echo "build-north-america.sh: $*" >&2; exit 1; }

case ${1:-} in
    -h | --help) sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
esac
work=${OMP_WORK:-}
[ -n "$work" ] || die "set OMP_WORK to the work directory"
out=$work/packs/north-america
if [ "${1:-}" = --out ]; then
    [ $# -ge 2 ] || die "--out needs a directory"
    out=$2
    shift 2
fi

# YYMMDD sorts by date.
extract=
for f in "$work"/inputs/osm/north-america-[0-9][0-9][0-9][0-9][0-9][0-9].osm.pbf; do
    [ -f "$f" ] && extract=$f
done
[ -n "$extract" ] || die "no extract in $work/inputs/osm; run: omp-builder fetch --region north-america"
# The extract's bounding box is the whole world (the Aleutians cross 180°), so without its
# outline the pack would hold time zones from everywhere. The ocean is kept whole: cut at the
# outline, it would end in steps in the Atlantic and the Caribbean.
outline=$work/inputs/poly/north-america.poly
[ -f "$outline" ] || die "$outline is missing; run: omp-builder fetch --region north-america --sources poly"

(cd "$root" && cargo build --locked --profile release-builder -p omp-builder)
builder=${CARGO_TARGET_DIR:-$root/target}/release-builder/omp-builder

mkdir -p "$out"
log=${out%/}.log
"$builder" --work-dir "$work" build "$extract" --out "$out" --addresses all --deterministic \
    --clip-poly "$outline" --all-ocean "$@" 2>&1 | tee "$log"
"$builder" verify "$out"
echo "Done: $out, from $(basename "$extract"); log in $log"
