#!/usr/bin/env bash
# Checks that a nova-cli and a server of different versions of Nova work together: the connection, and the commands that
# every version has. It starts a server of its own with an empty database, and needs nothing else.
#
#     scripts/check_cli.sh NOVA_SERVER NOVA_CLI
set -euo pipefail

usage="usage: scripts/check_cli.sh NOVA_SERVER NOVA_CLI"
server=${1:?"$usage"} cli=${2:?"$usage"}
address=127.0.0.1:${PORT:-7431}
data=$(mktemp -d)
"$server" --listen "$address" --data-dir "$data" --no-banner > "$data.log" &
process=$!
trap 'kill "$process" 2>/dev/null; wait "$process" || true; rm -rf "$data" "$data.log"' EXIT

nova() {
  "$cli" --address "$address" --raw "$@"
}

expect() {
  local expected=$1 answer
  shift
  answer=$(nova "$@")
  if [ "$answer" != "$expected" ]; then
    printf '%s answered\n  %s\ninstead of\n  %s\n' "$*" "$answer" "$expected" >&2
    exit 1
  fi
}

for _ in $(seq 100); do
  if [ "$(nova PING 2>/dev/null)" = PONG ]; then break; fi
  sleep 0.1
done
expect PONG PING
expect OK WRITE 'cpu{host="a"}' 1000 0.5
expect OK WRITE 'cpu{host="a"}' 2000 1.5
expect "POINTS 2 1000 0.5;2000 1.5" RANGE 'cpu{host="a"}' 0 9000
expect 'SERIES 1 cpu{host="a"} 1 0 1.5' QUERY cpu 0 9000 MAX
nova DOCTOR
echo "both work together"
