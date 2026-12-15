#!/usr/bin/env bash
# Downloads the version of Prometheus that Nova is compared with into a folder, and checks that it is the right file.
# It only runs on Linux with an x86-64 processor, as in CI.
set -euo pipefail

folder="${1:?usage: scripts/get_prometheus.sh <folder>}"
# The same as PROMETHEUS_VERSION in crates/promql. The checksum is in sha256sums.txt of the release.
version=3.17.0
checksum=9a73a05033c76ccec9dba2285eabdd897d347186908fa79417356f915fdb9427

name="prometheus-$version.linux-amd64"
mkdir -p "$folder"
curl --fail --location --silent --show-error --retry 5 --output "$folder/$name.tar.gz" \
  "https://github.com/prometheus/prometheus/releases/download/v$version/$name.tar.gz"
echo "$checksum  $folder/$name.tar.gz" | sha256sum --check --quiet
tar --extract --gzip --file "$folder/$name.tar.gz" --directory "$folder" --strip-components 1 \
  "$name/prometheus" "$name/promtool"
rm "$folder/$name.tar.gz"
