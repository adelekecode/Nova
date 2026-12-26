#!/usr/bin/env bash
# Writes the source of the merge into main before the latest one into a directory, and prints `commit=` with it for
# GitHub Actions. The test of upgrades builds it as the earlier version, so that nothing has to be downloaded. It needs
# the history of the branch, such as a checkout with `fetch-depth: 0`.
#
#     scripts/previous_main.sh DIRECTORY [REVISION]
#
# REVISION is where to look back from, HEAD by default.
set -euo pipefail

directory=${1:?"usage: scripts/previous_main.sh DIRECTORY [REVISION]"}
revision=${2:-HEAD}
if [ -e "$directory" ]; then
  echo "$directory exists already" >&2
  exit 1
fi
cd "$(dirname "$0")/.."
commit=$(git rev-list --first-parent --merges -n 2 "$revision" | sed -n 2p)
if [ -z "$commit" ]; then
  echo "there is no merge before the latest one in the history of $revision" >&2
  exit 1
fi
mkdir -p "$directory"
git archive "$commit" | tar -x -C "$directory"
echo "found $(git log -1 --format='%h %s' "$commit")" >&2
echo "commit=$commit"
