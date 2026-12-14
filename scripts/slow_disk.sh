#!/usr/bin/env bash
# Shows what moving points to disk and merging cost writes, on a disk of a given speed.
# See scripts/README.md.
#
# Usage: scripts/slow_disk.sh DIRECTORY [BYTES_PER_SECOND OPERATIONS_PER_SECOND]
# For example: scripts/slow_disk.sh /mnt/data 20M 200

set -euo pipefail

fail() {
    echo "error: $*" >&2
    exit 1
}

[[ $# -eq 1 || $# -eq 3 ]] || fail "usage: $0 DIRECTORY [BYTES_PER_SECOND OPERATIONS_PER_SECOND]"
[[ -d $1 ]] || fail "$1 is not a directory"
directory=$(cd "$1" && pwd)
bandwidth=${2:-}
operations=${3:-}
cd "$(dirname "${BASH_SOURCE[0]}")/.."

requests=${RATE:-500}
# Not the default of nova-bench, whose values never change. Segments would then be almost empty.
dataset=${DATASET:-iot}
clients=${CLIENTS:-64}
points=${BATCH_SIZE:-20}
seconds=${SECONDS_PER_RUN:-600}
repeats=${REPEATS:-3}
segment_points=${SEGMENT_POINTS:-100000}
address=127.0.0.1:${PORT:-17422}
status=127.0.0.1:${STATUS_PORT:-17423}

for command in cargo curl git; do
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
stop_server() {
    if [[ -n $server ]]; then
        kill "$server" 2>/dev/null || true
        while kill -0 "$server" 2>/dev/null; do sleep 0.1; done
        server=
    fi
}
trap 'stop_server; rm -rf -- "$work"' EXIT

cargo build --release -p nova-server -p nova-bench
# The same commit, but with so many segments for one merge that there never is one.
source=target/slow-disk/without-merges
mkdir -p "$source"
git archive HEAD | tar -x -C "$source"
policy=$source/crates/engine/src/merge_policy.rs
sed -i.bak 's/{ 3 } else { 8 };/{ 3 } else { 1_000_000 };/' "$policy"
! cmp -s "$policy" "$policy.bak" || fail "the constant in $policy has changed; update this script"
cargo build --release -p nova-server --manifest-path "$source/Cargo.toml" --target-dir target/slow-disk/build

output=target/slow-disk/$(date +%Y%m%d-%H%M%S)
mkdir -p "$output"
{
    echo "commit: $(git rev-parse HEAD)$([[ -z $(git status --porcelain) ]] || echo ", with changes")"
    echo "system: $(uname -srm)"
    echo "disk: ${bandwidth:-no limit on} bytes/s, ${operations:-no limit on} operations/s"
    echo "load: $requests requests/s with $points points of $dataset from $clients clients for $seconds s"
    echo "segments: $segment_points points"
    df "$directory"
} | tee "$output/README.txt"

# Runs the load on a new server. Takes the name of the run, the server, and its options.
measure() {
    local name=$1 binary=$2
    shift 2
    local data=$work/$name log=$output/$name.log
    # The process ID is that of the server itself, whatever starts it.
    # shellcheck disable=SC2016
    ${limit[@]+"${limit[@]}"} \
        sh -c 'echo $$ >"$0"; RUST_LOG=nova_engine=debug,info NO_COLOR=1 exec "$@"' "$work/pid" "$binary" --data-dir "$data" \
        --listen "$address" --status-listen "$status" "$@" >"$log" 2>&1 &
    for _ in {1..100}; do
        ! curl --silent --fail --output /dev/null "http://$status/ready" || break
        sleep 0.1
    done
    server=$(<"$work/pid")
    curl --silent --fail --output /dev/null "http://$status/ready" || fail "the server didn't start; see $log"

    echo "== $name" | tee -a "$output/results.txt"
    target/release/nova-bench --address "$address" --clients "$clients" --batch-sizes "$points" \
        --dataset "$dataset" --rate "$requests" --seconds "$seconds" --warmup-seconds 5 \
        --json "$output/$name.json" --longest-waits "$output/$name.csv" | tee -a "$output/results.txt"
    curl --silent --fail "http://$status/metrics" >"$output/$name.metrics"
    grep -E '^nova_(checkpoint|merge)_((duration|wait)_seconds_(sum|count)|written_bytes)|^nova_memory_wait' \
        "$output/$name.metrics" | tee -a "$output/results.txt"
    stop_server
    rm -rf -- "$data"
}

count() {
    awk -v metric="nova_$2_duration_seconds_count" '$1 == metric { print $2 }' "$output/$1.metrics"
}

# In turns, so that a disk that gets slower over time affects all three alike.
for ((repeat = 1; repeat <= repeats; repeat++)); do
    # A: nothing in the background. Memory has to hold all points.
    measure "a-nothing-$repeat" target/release/nova-server \
        --max-segment-points 1000000000 --max-segment-bytes 1000000000000
    [[ $(count "a-nothing-$repeat" checkpoint) == 0 ]] || fail "run A moved points to disk; shorten the runs"
    # B: points move to disk.
    measure "b-checkpoints-$repeat" target/slow-disk/build/release/nova-server \
        --max-segment-points "$segment_points"
    # C: points move to disk, and segments are merged.
    measure "c-merges-$repeat" target/release/nova-server --max-segment-points "$segment_points"
    [[ $(count "c-merges-$repeat" merge) != 0 ]] || fail "run C merged nothing; use smaller segments or longer runs"
done

echo "Saved $output"
