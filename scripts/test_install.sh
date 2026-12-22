#!/usr/bin/env bash
# Tests how scripts/install.sh decides whether a server that votes for automatic failover is the primary, without
# systemd: it asks a small server that answers /ready?role=primary as Nova would, or doesn't answer at all.
#
# Usage: scripts/test_install.sh

set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/install.sh
source "$here/install.sh"
# macOS has no timeout. Only this test needs another way there.
if ! command -v timeout >/dev/null; then
    timeout() { perl -e 'alarm shift; exec @ARGV' "$@"; }
fi

work=$(mktemp -d)
pids=()
cleanup() {
    # Bash 3.2, as on macOS, takes an empty array for an unset one.
    for pid in ${pids[@]+"${pids[@]}"}; do
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    rm -rf "$work"
}
trap cleanup EXIT

# Starts a server that gives every connection the same answer, and sets port to its port. With "close", it closes
# the connection without an answer. With "silent", it keeps it open and says nothing. Not in $(...), which would
# wait for the server's end.
serve() {
    local status=$1 body=$2 port_file
    port_file=$(mktemp "$work/port.XXXXXX")
    # shellcheck disable=SC2016
    python3 -I -c '
import socket, sys, time
status, body, port_file = sys.argv[1:]
server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen()
with open(port_file + ".new", "w") as file:
    file.write(str(server.getsockname()[1]))
import os
os.rename(port_file + ".new", port_file + ".ready")
while True:
    connection, _ = server.accept()
    connection.recv(4096)
    if status == "silent":
        time.sleep(30)
    elif status != "close":
        answer = (body + "\n").encode()
        head = f"HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {len(answer)}\r\n"
        head += "Cache-Control: no-store\r\nConnection: close\r\n\r\n"
        connection.sendall(head.encode() + answer)
    connection.close()
' "$status" "$body" "$port_file" >/dev/null &
    pids+=("$!")
    for _ in $(seq 1 100); do
        if [[ -f $port_file.ready ]]; then
            port=$(cat "$port_file.ready")
            return
        fi
        sleep 0.05
    done
    echo "the test server didn't start" >&2
    exit 1
}

failures=0
check() {
    local expected=$1 status=$2 body=$3 answer
    serve "$status" "$body"
    answer=$(primary_answer 127.0.0.1 "$port")
    if [[ $answer == "$expected" ]]; then
        echo "ok: $status, $body: $answer"
    else
        echo "FAILED: $status, $body: $answer, not $expected"
        failures=$((failures + 1))
    fi
}

unavailable="503 Service Unavailable"
check primary "200 OK" "primary"
check other "$unavailable" "not the primary"
check primary "$unavailable" "the primary holds no lease from the voters"
check unknown "$unavailable" "starting"
check unknown "$unavailable" "stopping"
check unknown "$unavailable" "waiting for the data of the primary"
check unknown "404 Not Found" "try /health, /ready, /metrics, or /status"
check unknown close ""
check unknown silent ""

# Nothing listens on a port that was just free.
port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
answer=$(primary_answer 127.0.0.1 "$port")
if [[ $answer == unknown ]]; then
    echo "ok: nothing listens: $answer"
else
    echo "FAILED: nothing listens: $answer, not unknown"
    failures=$((failures + 1))
fi

if ((failures > 0)); then
    echo "$failures of the checks failed"
    exit 1
fi
echo "every check passed"
