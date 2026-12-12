#!/usr/bin/env bash
# Records which code allocates the server's memory under load. See scripts/README.md.
#
# Usage: scripts/allocations.sh [nova-bench options]

set -euo pipefail

fail() {
    echo "error: $*" >&2
    exit 1
}

cd "$(dirname "${BASH_SOURCE[0]}")/.."

command -v cargo >/dev/null || fail "cargo is not installed"
system=$(uname -s)
case $system in
    Darwin)
        command -v malloc_history >/dev/null || fail "malloc_history is missing; it is part of macOS"
        ;;
    Linux)
        command -v heaptrack >/dev/null ||
            fail "heaptrack is not installed; most distributions have a package with that name"
        ;;
    *) fail "only macOS and Linux are supported, not $system" ;;
esac

if [[ $# -eq 0 ]]; then
    set -- --clients 16 --batch-sizes 10 --seconds 10
fi

# Release builds drop the symbols a profile needs, so this one gets a directory of its own.
CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=none \
    cargo build --release --target-dir target/profiling -p nova-bench -p nova-server

mkdir -p target/profiles target/nova-bench
output="target/profiles/allocations-$(date +%Y%m%d-%H%M%S)"
work=$(mktemp -d target/nova-bench/allocations.XXXXXX)
server_pid=
cleanup() {
    if [[ -n $server_pid ]]; then
        kill "$server_pid" 2>/dev/null || true
    fi
    wait
    rm -rf "$work"
}
trap cleanup EXIT

export NO_COLOR=1 NOVA_NO_BANNER=false RUST_LOG=nova=info
server=(target/profiling/release/nova-server --listen 127.0.0.1:0 --data-dir "$work/data")
if [[ $system == Darwin ]]; then
    MallocStackLogging=1 "${server[@]}" >"$work/log" 2>&1 &
else
    heaptrack --output "$output" "${server[@]}" >"$work/log" 2>&1 &
fi
launched=$!

# The server's own messages give its process ID, which heaptrack hides, and its port.
address=
for _ in $(seq 100); do
    server_pid=$(sed -n 's/^.*PID  *\([0-9][0-9]*\).*$/\1/p' "$work/log" | head -n 1)
    address=$(sed -n 's/^.*Nova is ready.* address=\([^ ]*\).*$/\1/p' "$work/log" | head -n 1)
    if [[ -n $address ]] || ! kill -0 "$launched" 2>/dev/null; then
        break
    fi
    sleep 0.1
done
if [[ -z $address || -z $server_pid ]]; then
    server_pid=${server_pid:-$launched}
    cat "$work/log" >&2
    fail "the server did not start"
fi

target/profiling/release/nova-bench --address "$address" "$@"

if [[ $system == Darwin ]]; then
    output=$output.txt
    malloc_history "$server_pid" -allBySize >"$output"
    echo "Saved $output, which lists the memory in use after the load, largest first"
else
    kill "$server_pid"
    wait "$launched"
    server_pid=
    echo "Saved $output.*, which heaptrack_print or heaptrack_gui can open"
fi
