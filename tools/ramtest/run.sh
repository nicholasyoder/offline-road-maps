#!/bin/bash
# Runs a command under a hard memory limit that includes the file cache, without swap, and
# logs its memory every second (docs/dev/builder-memory-plan.md). Linux with systemd only.
#
#   run.sh name limit command…
#
# `limit` is systemd's: 13G means 13 GiB. Writes to the current folder:
#   name.log  the command's output, each line after the seconds since the start
#   name.mem  a line a second: seconds, then MiB of the command's own memory, of file cache,
#             of the mapped part of that cache, and the highest total so far
# Then `stages.py name` prints each stage's time and peak. Any .pbf file named in the command
# is dropped from the file cache first, and with it all of the `inputs` folder it is in, so
# every run starts cold. (What another program has read into the cache also does not count
# towards the limit.) `exit 137` at the end of the
# log means the command was killed, almost always for going over the limit.
set -euo pipefail

if [ $# -lt 3 ]; then
    echo "usage: run.sh name limit command…" >&2
    exit 2
fi
name=$1 limit=$2
shift 2

for f in "$@"; do
    if [[ $f == *.pbf && -f $f ]]; then
        inputs=$f
        [[ $f == */inputs/* ]] && inputs=${f%/inputs/*}/inputs
        find "$inputs" -type f -exec sh -c \
            'for f; do dd if="$f" iflag=nocache count=0 status=none; done' sh {} +
    fi
done

unit=ramtest-$name-$$
start=${EPOCHREALTIME/./}
seconds() {
    local t=$(((${EPOCHREALTIME/./} - start) / 100000))
    printf -v now '%d.%d' $((t / 10)) $((t % 10))
}
stamp() {
    local line
    while IFS= read -r line || [ -n "$line" ]; do
        seconds
        printf '%s %s\n' "$now" "$line"
    done
}

echo "$name: limit $limit, log in $PWD/$name.log"
{
    code=0
    systemd-run --user --scope --quiet --collect --unit="$unit" \
        -p MemoryMax="$limit" -p MemorySwapMax=0 "$@" || code=$?
    echo "exit $code"
} 2>&1 | stamp > "$name.log" &
run=$!

: > "$name.mem"
cgroup=
while kill -0 $run 2>/dev/null; do
    if [ -z "$cgroup" ]; then
        cgroup=$(systemctl --user show -P ControlGroup "$unit.scope" 2>/dev/null || true)
    fi
    if [ -n "$cgroup" ]; then
        seconds
        # The files vanish when the command ends, perhaps halfway through.
        awk -v t="$now" '
            FILENAME ~ /stat$/ { m[$1] = $2 }
            FILENAME ~ /peak$/ { peak = $1 }
            function mib(b) { return int(b / 1048576) }
            END {
                if (peak != "")
                    print t, mib(m["anon"]), mib(m["file"]), mib(m["file_mapped"]), mib(peak)
            }' "/sys/fs/cgroup$cgroup"/memory.{stat,peak} >> "$name.mem" 2>/dev/null || true
    fi
    sleep 1
done
wait $run || true

last=$(tail -n 1 "$name.log")
echo "$name: ${last#* } after ${last%% *} s"
exit "${last##* }"
