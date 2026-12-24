#!/usr/bin/env bash
# Writes the source of the last release into a directory, and prints `tag=` with its tag for GitHub Actions. Without a
# release, the tag is empty and nothing is written. The checks that old and new versions of Nova work together use this.
#
#     scripts/last_release.sh DIRECTORY
set -euo pipefail

directory=${1:?"usage: scripts/last_release.sh DIRECTORY"}
if [ -e "$directory" ]; then
  echo "$directory exists already" >&2
  exit 1
fi
cd "$(dirname "$0")/.."
tag=$(git tag --list 'v[0-9]*' --sort=-version:refname | head -n 1)
if [ -n "$tag" ]; then
  mkdir -p "$directory"
  git archive "$tag" | tar -x -C "$directory"
  echo "found $tag" >&2
else
  echo "there is no release yet, so there is nothing to compare with" >&2
fi
echo "tag=$tag"
