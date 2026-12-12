#!/usr/bin/env bash
# Records where processor time goes while nova-bench runs. See scripts/README.md.
#
# Usage: scripts/flamegraph.sh [nova-bench options]

set -euo pipefail

fail() {
    echo "error: $*" >&2
    exit 1
}

cd "$(dirname "${BASH_SOURCE[0]}")/.."

command -v cargo >/dev/null || fail "cargo is not installed"
command -v samply >/dev/null ||
    fail "samply is not installed; see https://github.com/mstange/samply or run: cargo install samply --locked"

paranoid=/proc/sys/kernel/perf_event_paranoid
if [[ -r $paranoid && $(id -u) -ne 0 && $(<"$paranoid") -gt 1 ]]; then
    fail "the kernel doesn't let users record profiles ($paranoid is $(<"$paranoid"), and must be 1 or less).
An administrator can allow it until the next reboot with: sysctl kernel.perf_event_paranoid=1"
fi

if [[ $# -eq 0 ]]; then
    set -- --clients 16 --batch-sizes 10 --seconds 10
fi

# Release builds drop the symbols a profile needs, so this one gets a directory of its own.
CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=none \
    cargo build --release --target-dir target/profiling -p nova-bench

mkdir -p target/profiles
output="target/profiles/cpu-$(date +%Y%m%d-%H%M%S).json.gz"
# This also records the server, which nova-bench starts as a separate process.
samply record --save-only --output "$output" -- target/profiling/release/nova-bench "$@"

echo "Saved $output"
echo "Open its flame graph in a browser with: samply load $output"
