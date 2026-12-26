#!/bin/sh
# Runs a command, then prints the size of the file system that holds a directory and the most that was used on it while
# the command ran, measured every second. Exits as the command did.
#
# Usage: scripts/peak_use.sh DIRECTORY COMMAND [ARGUMENT...]
set -u
directory=$1
shift
used() { df -Pk "$directory" | awk 'NR == 2 { print $3 }'; }
log=$(mktemp)
used > "$log"
(while sleep 1; do used; done >> "$log") &
watch=$!
status=0
"$@" || status=$?
kill "$watch" 2> /dev/null
wait "$watch" 2> /dev/null
most=$(sort -n "$log" | tail -n 1)
size=$(df -Pk "$directory" | awk 'NR == 2 { print $2 }')
echo "$directory: at most $((most / 1024)) MiB of $((size / 1024)) MiB were used"
rm -f "$log"
exit "$status"
