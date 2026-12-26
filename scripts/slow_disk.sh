#!/usr/bin/env bash
# Shows what merging large segments costs writes, on a disk of a given speed.
# See scripts/README.md.
#
# Usage: scripts/slow_disk.sh DIRECTORY [BYTES_PER_SECOND OPERATIONS_PER_SECOND]
# For example: scripts/slow_disk.sh /mnt/data 20M 200

set -euo pipefail

output=
fail() {
    echo "error: $*" >&2
    # Once there are results, they say why there are no more.
    [[ -z $output ]] || echo "error: $*" >>"$output/README.txt"
    exit 1
}

[[ $# -eq 1 || $# -eq 3 ]] || fail "usage: $0 DIRECTORY [BYTES_PER_SECOND OPERATIONS_PER_SECOND]"
[[ -d $1 ]] || fail "$1 is not a directory"
directory=$(cd "$1" && pwd)
bandwidth=${2:-}
operations=${3:-}
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# The database that every run starts with: with 64 segments of about 19 MiB, the server has eight merges of
# 150 MiB to do, and then one of 1.2 GiB.
prepared_segments=${PREPARED_SEGMENTS:-64}
prepared_points=${PREPARED_POINTS:-10000000}
prepare_seconds=${PREPARE_SECONDS:-1800}
requests=${RATE:-500}
# With a synchronization for every write, which a disk with 200 operations per second can take.
always_requests=${ALWAYS_RATE:-100}
# With group, writes that wait share a synchronization, so it gets the whole load.
group_requests=${GROUP_RATE:-$requests}
# A client that reads the latest points of one series after another while the others write, in every run. It
# waits for nothing but its answers, so more would take processors from the server.
readers=${READERS:-1}
# A client that reads older points of a random prepared series at a random time, from the disk.
disk_readers=${DISK_READERS:-1}
# Not the default of nova-bench, whose values never change. Segments would then be almost empty.
dataset=${DATASET:-iot}
clients=${CLIENTS:-64}
points=${BATCH_SIZE:-20}
seconds=${SECONDS_PER_RUN:-300}
repeats=${REPEATS:-3}
segment_points=${SEGMENT_POINTS:-100000}
address=127.0.0.1:${PORT:-17422}
status=127.0.0.1:${STATUS_PORT:-17423}

((prepared_segments >= 8)) || fail "PREPARED_SEGMENTS has to be at least 8, or there is nothing to merge"
for command in cargo curl git python3; do
    command -v "$command" >/dev/null || fail "$command is not installed"
done
limit=()
if [[ -n $bandwidth ]]; then
    [[ $(uname) == Linux ]] || fail "only Linux can limit the disk of one process; leave out the speed"
    command -v systemd-run >/dev/null || fail "systemd-run is not installed"
    [[ -f /sys/fs/cgroup/cgroup.controllers ]] || fail "this system doesn't use version 2 of control groups"
    limit=(sudo systemd-run --quiet --scope "--uid=$(id -u)"
        -p "IOWriteBandwidthMax=$directory $bandwidth"
        -p "IOWriteIOPSMax=$directory $operations")
    # So that it doesn't ask for a password during a measurement.
    sudo true
fi
! curl --silent --output /dev/null "http://$status/" || fail "something already listens on $status"

work=$(mktemp -d "$directory/nova-slow-disk.XXXXXX")
server=
writer=
sampler=
stop_sampler() {
    if [[ -n $sampler ]]; then
        kill "$sampler" 2>/dev/null || true
        wait "$sampler" 2>/dev/null || true
        sampler=
    fi
}
stop_writer() {
    if [[ -n $writer ]]; then
        kill "$writer" 2>/dev/null || true
        wait "$writer" 2>/dev/null || true
        writer=
    fi
}
stop_server() {
    if [[ -n $server ]]; then
        kill "$server" 2>/dev/null || true
        while kill -0 "$server" 2>/dev/null; do sleep 0.1; done
        server=
    fi
}
trap 'stop_sampler; stop_writer; stop_server; rm -rf -- "$work"' EXIT

cargo build --release -p nova-server -p nova-bench
# The same commit, but with so many segments for one merge that there never is one.
source=target/slow-disk/without-merges
mkdir -p "$source"
git archive HEAD | tar -x -C "$source"
policy=$source/crates/engine/src/merge_policy.rs
sed -i.bak 's/{ 3 } else { 8 };/{ 3 } else { 1_000_000 };/' "$policy"
! cmp -s "$policy" "$policy.bak" || fail "the constant in $policy has changed; update this script"
cargo build --release -p nova-server --manifest-path "$source/Cargo.toml" --target-dir target/slow-disk/build
without_merges=target/slow-disk/build/release/nova-server

output=target/slow-disk/$(date +%Y%m%d-%H%M%S)
mkdir -p "$output"
{
    echo "commit: $(git rev-parse HEAD)$([[ -z $(git status --porcelain) ]] || echo ", with changes")"
    echo "system: $(uname -srm)"
    echo "disk: ${bandwidth:-no limit on} bytes/s, ${operations:-no limit on} operations/s"
    echo "load: $requests requests/s with $points points of $dataset from $clients clients for $seconds s," \
        "$readers clients that read the latest points and $disk_readers older ones;" \
        "$always_requests requests/s with durability always, and $group_requests with group"
    echo "segments: $segment_points points"
    df "$directory"
} | tee "$output/README.txt"

# Runs a command with the limit on the disk, and prints how many milliseconds it took.
time_limited() {
    local started
    started=$(date +%s%N)
    "${limit[@]}" "$@" 2>/dev/null || fail "this command failed with a limit on the disk: $*"
    echo $((($(date +%s%N) - started) / 1000000))
}

# Stops if three seconds of writing took so long that the numbers wouldn't be those of a disk with this speed.
check_speed() {
    (($2 <= 6000)) || fail "THIS MACHINE IS TOO SLOW, so nothing was measured: with the limit on $1, three seconds of" \
        "writing took $2 ms. Either its disk is slower than the limit, or the disk divides writes into such small ones" \
        "that they reach the limit on operations first"
}

# Stops if the limit has no effect, so that nobody compares numbers from a disk without one, or if the machine can't
# reach it. Both tests write as much as the limit allows in three seconds.
check_limit() {
    if ((${#limit[@]} == 0)); then
        echo "limit on the disk: NONE, these numbers are for the disk as it is"
        return
    fi
    local bytes took file=$work/limit
    bytes=$(numfmt --from=si "$bandwidth")
    # Delayed writes, synchronized at the end, as the server writes segments.
    took=$(time_limited dd if=/dev/zero of="$file" bs=1M count=$((3 * bytes / 1048576)) conv=fsync)
    ((took >= 2000)) || fail "the limit on bytes doesn't work: three seconds of writing took $took ms"
    check_speed bytes "$took"
    echo "limit on bytes: WORKS, three seconds of writing took $took ms"
    # Each one waits for the disk, as the log does.
    took=$(time_limited dd if=/dev/zero of="$file" bs=4k count=$((3 * operations)) oflag=dsync)
    ((took >= 2000)) || fail "the limit on operations doesn't work: three seconds of writing took $took ms"
    check_speed operations "$took"
    echo "limit on operations: WORKS, three seconds of writing took $took ms"
    rm -f "$file"
}

# Starts a server, with a limit on its disk if there is one. Takes a name for its log, the directory of the database,
# and the server with its options.
start_server() {
    local log=$output/$1.log data=$2 binary=$3
    shift 3
    rm -f "$work/pid"
    # The process ID is that of the server itself, whatever starts it.
    # shellcheck disable=SC2016
    ${limit[@]+"${limit[@]}"} \
        sh -c 'echo $$ >"$0"; RUST_LOG=nova_engine=debug,info NO_COLOR=1 exec "$@"' "$work/pid" "$binary" --data-dir "$data" \
        --listen "$address" --status-listen "$status" "$@" >"$log" 2>&1 &
    # It may have to read a large log first.
    for _ in {1..3000}; do
        [[ ! -s $work/pid ]] || server=$(<"$work/pid")
        ! curl --silent --fail --output /dev/null "http://$status/ready" || return 0
        sleep 0.1
    done
    fail "the server didn't start; see $log"
}

# Prints the value of a metric of the running server.
metric() {
    curl --silent --fail "http://$status/metrics" | awk -v metric="$1" '$1 == metric { print $2 }'
}

# The prepared database has 50 series for each client, with a point every 250 ms on average. Clients write at different
# speeds, so the readers from the disk stay within half of what the average one wrote.
prepare_clients=16
disk_span_ms=$((prepared_segments * prepared_points / (prepare_clients * 50) * 250 / 2))

# Writes the database that all runs start with, as fast as the disk can. Nothing is merged yet.
prepare() {
    # Also for the functions that this calls.
    local limit=() moved=0
    echo "Preparing $prepared_segments segments of $prepared_points points"
    start_server prepare "$work/prepared" "$without_merges" --durability fast \
        --max-segment-points "$prepared_points" --max-segment-bytes 1000000000
    # All in one run, because another one would write the same timestamps again. These are other series than those of
    # the load. Stopped below.
    target/release/nova-bench --address "$address" --clients "$prepare_clients" --batch-sizes 20 --dataset financial \
        --seconds "$prepare_seconds" --warmup-seconds 0 >"$output/prepare.txt" 2>&1 &
    writer=$!
    while ((moved < prepared_segments)); do
        sleep 0.2
        kill -0 "$writer" 2>/dev/null || fail "the database wasn't complete in time; see $output/prepare.txt"
        moved=$(metric nova_checkpoint_duration_seconds_count)
    done
    stop_writer
    stop_server
    echo "prepared: $moved segments, $(size_of "$work/prepared/segments") MiB" | tee -a "$output/README.txt"
}

size_of() {
    du -sk "$1" | awk '{ print int($1 / 1024) }'
}

# Runs the load on a copy of the prepared database. Takes the name of the run, the server, and its options. The
# variable rate can set another number of requests per second.
# Writes a line once a second: the time, the KiB in the folder of segments, and how many sectors the disk has read and
# written in all ("- -" where /proc/diskstats can't tell). The summary uses them to find the seconds right after large
# files were removed, and those in which the disk read more than it wrote.
sample_disk() {
    local segments=$1 file=$2 device kib sectors
    device=$(findmnt --noheadings --output MAJ:MIN --target "$directory" 2>/dev/null | tr -d ' ') || device=
    while true; do
        kib=$(du -sk "$segments" 2>/dev/null | cut -f1) || kib=
        sectors=
        if [[ -n $device && -r /proc/diskstats ]]; then
            sectors=$(awk -v device="$device" '$1 ":" $2 == device { print $6, $10 }' /proc/diskstats) || sectors=
        fi
        echo "$(date +%s) ${kib:--} ${sectors:-- -}" >>"$file"
        sleep 1
    done
}

measure() {
    local name=$1 binary=$2
    shift 2
    local data=$work/$name
    cp -R "$work/prepared" "$data"
    # What the copy left in memory must not count for the server.
    sync
    start_server "$name" "$data" "$binary" "$@"

    echo "== $name" | tee -a "$output/results.txt"
    sample_disk "$data/segments" "$output/$name.disk" &
    sampler=$!
    target/release/nova-bench --address "$address" --clients "$clients" --batch-sizes "$points" \
        --dataset "$dataset" --rate "${rate:-$requests}" --readers "$readers" \
        --disk-readers "$disk_readers" --disk-dataset financial --disk-clients "$prepare_clients" \
        --disk-span-ms "$disk_span_ms" --seconds "$seconds" --warmup-seconds 5 \
        --json "$output/$name.json" --longest-waits "$output/$name.csv" | tee -a "$output/results.txt"
    stop_sampler
    curl --silent --fail "http://$status/metrics" >"$output/$name.metrics"
    grep -E '^nova_(checkpoint|merge)_((duration|wait)_seconds_(sum|count)|written_bytes)|^nova_memory_wait' \
        "$output/$name.metrics" | tee -a "$output/results.txt"
    stop_server
    rm -rf -- "$data"
}

count() {
    awk -v metric="nova_$2_duration_seconds_count" '$1 == metric { print $2 }' "$output/$1.metrics"
}

# Prints the size of the largest merged file in MiB.
largest_merge() {
    awk '/ merged segments / && match($0, / bytes=[0-9]+/) {
            bytes = substr($0, RSTART + 7, RLENGTH - 7)
            if (bytes + 0 > most) most = bytes + 0
        }
        END { print int(most / 1048576) }' "$output/$1.log"
}

# Prints the middle one of the runs for each server.
summarize() {
    python3 - "$output" <<'PYTHON'
import json, pathlib, re, statistics, sys

output = pathlib.Path(sys.argv[1])
print(f"{'middle of all runs':20} {'p50 ms':>9} {'p99 ms':>9} {'p99.9 ms':>9} {'longest ms':>11} {'reads p99 ms':>13} {'longest read ms':>16} {'disk p99 ms':>12} {'longest disk ms':>16} {'memory wait s':>14} {'checkpoint wait s':>18}")
for server in ["b-checkpoints", "c-merges", "b-always", "b-alone-always", "c-always", "b-group", "c-group"]:
    rows = []
    for path in sorted(output.glob(f"{server}-*.json")):
        result = json.loads(path.read_text())["results"][0]
        none = {"p99_ms": float("nan"), "max_ms": float("nan")}
        reads = result.get("reads") or none
        disk = result.get("disk_reads") or none
        metrics = dict(re.findall(r"^(\w+) (\S+)$", path.with_suffix(".metrics").read_text(), re.M))
        moved = float(metrics["nova_checkpoint_wait_seconds_count"])
        rows.append([
            *(result[name] for name in ["p50_ms", "p99_ms", "p999_ms", "max_ms"]),
            reads["p99_ms"],
            reads["max_ms"],
            disk["p99_ms"],
            disk["max_ms"],
            float(metrics["nova_memory_wait_seconds_total"]),
            float(metrics["nova_checkpoint_wait_seconds_sum"]) / max(moved, 1),
        ])
    if not rows:
        continue
    middle = [statistics.median(column) for column in zip(*rows)]
    print("{:20} {:9.2f} {:9.2f} {:9.2f} {:11.1f} {:13.2f} {:16.1f} {:12.2f} {:16.1f} {:14.1f} {:18.2f}".format(server, *middle))

# The longest write in the second in which more than 64 MiB left the folder of segments and in the second after it,
# and in the seconds in which the disk read more than it wrote (at least 1 MiB), each next to the longest in the
# other seconds. A merge removes its inputs only after its output is complete, so the folder shrinks by about as much
# as they held. Reading takes /proc/diskstats.
def longest(waits, seconds):
    chosen = [wait for second, wait in waits.items() if second in seconds]
    return max(chosen, default=float("nan"))

print()
print(f"{'middle of all runs':20} {'removals':>9} {'after removal ms':>17} {'other s ms':>11} {'reading s':>10} {'while reading ms':>17} {'other s ms':>11}")
for server in ["b-checkpoints", "c-merges", "b-always", "c-always", "b-group", "c-group"]:
    rows = []
    for path in sorted(output.glob(f"{server}-*.json")):
        waits = {}
        for line in path.with_suffix(".csv").read_text().splitlines()[1:]:
            *_, second, wait = line.split(",")
            waits[int(float(second))] = float(wait)
        samples = [line.split() for line in path.with_suffix(".disk").read_text().splitlines()]
        removed, reading, removals = set(), set(), 0
        for before, after in zip(samples, samples[1:]):
            if before[1] != "-" and after[1] != "-" and int(before[1]) - int(after[1]) > 64 * 1024:
                removed.update(range(int(before[0]), int(after[0]) + 1))
                removals += 1
            if "-" not in before[2:] + after[2:]:
                read = int(after[2]) - int(before[2])
                written = int(after[3]) - int(before[3])
                if read > written and read * 512 >= 1 << 20:
                    reading.add(int(before[0]))
        rows.append([
            removals,
            longest(waits, removed),
            longest(waits, set(waits) - removed),
            len(reading & set(waits)),
            longest(waits, reading),
            longest(waits, set(waits) - reading),
        ])
    if not rows:
        continue
    middle = [statistics.median(column) for column in zip(*rows)]
    print("{:20} {:9.0f} {:17.1f} {:11.1f} {:10.0f} {:17.1f} {:11.1f}".format(server, *middle))
PYTHON
}

check_limit | tee -a "$output/README.txt"
prepare
size=$(size_of "$work/prepared/segments")

# In turns, so that a disk that gets slower over time affects both alike.
for ((repeat = 1; repeat <= repeats; repeat++)); do
    # B: points move to disk.
    measure "b-checkpoints-$repeat" "$without_merges" --max-segment-points "$segment_points"
    [[ $(count "b-checkpoints-$repeat" merge) == 0 ]] || fail "run B merged segments"
    # C: points move to disk, and segments are merged.
    measure "c-merges-$repeat" target/release/nova-server --max-segment-points "$segment_points"
    merged=$(largest_merge "c-merges-$repeat")
    echo "largest merged file: $merged MiB" | tee -a "$output/results.txt"
    ((merged * 2 >= size)) || fail "run C didn't get to the largest merge; use longer runs"
done
# Once each, with every write synchronized before it is confirmed.
rate=$always_requests measure b-always-1 "$without_merges" --max-segment-points "$segment_points" --durability always
[[ $(count b-always-1 merge) == 0 ]] || fail "run B merged segments"
# The same without the client that reads from the disk, to tell how much of the wait for syncs comes from it.
disk_readers=0 rate=$always_requests measure b-alone-always-1 "$without_merges" --max-segment-points \
    "$segment_points" --durability always
rate=$always_requests measure c-always-1 target/release/nova-server --max-segment-points "$segment_points" \
    --durability always
echo "largest merged file: $(largest_merge c-always-1) MiB" | tee -a "$output/results.txt"
# And with writes that share a synchronization.
rate=$group_requests measure b-group-1 "$without_merges" --max-segment-points "$segment_points" --durability group
[[ $(count b-group-1 merge) == 0 ]] || fail "run B merged segments"
rate=$group_requests measure c-group-1 target/release/nova-server --max-segment-points "$segment_points" \
    --durability group
echo "largest merged file: $(largest_merge c-group-1) MiB" | tee -a "$output/results.txt"

summarize | tee -a "$output/results.txt"
echo "Saved $output"
