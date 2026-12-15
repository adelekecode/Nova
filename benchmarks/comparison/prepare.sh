#!/usr/bin/env bash
# Prepares an empty Debian or Ubuntu machine for the comparison. Run it as root, once on the server and once on the
# machine for the clients, in a copy of this repository:
#
#     benchmarks/comparison/prepare.sh server /mnt/nvme /mnt/ssd
#     benchmarks/comparison/prepare.sh clients
#
# It installs packages, sets two limits of the kernel until the next start, gets the images of all databases, and
# builds Nova or nova-bench. It formats no disk: each must already have a file system, and be mounted at the given path.
set -euo pipefail

role="${1:-}"
if [[ "$role" != server && "$role" != clients ]]; then
    sed -n '2,9p' "$0"
    exit 1
fi
shift
if [[ "$(uname -s)" != Linux || "$(id -u)" != 0 ]]; then
    echo "This needs Linux and root." >&2
    exit 1
fi
cd "$(dirname "$0")/../.."
results="benchmarks/comparison/results"
mkdir -p "$results"

apt-get update
apt-get install --yes curl git openssh-client python3 strace
# Docker's own packages can't be installed next to these.
command -v docker > /dev/null || apt-get install --yes docker.io docker-buildx
python3 -c 'import sys; sys.exit(sys.version_info < (3, 11))' || { echo "Python 3.11 is needed." >&2; exit 1; }

if [[ "$role" == clients ]]; then
    # For redis-benchmark. The server of this package isn't used, and the version of the tool is written down.
    apt-get install --yes redis-tools
    redis-benchmark --version | tee "$results/redis-benchmark.txt"
    # In a container, so that the same compiler builds it as for Nova.
    docker run --rm --volume "$PWD:/src" --workdir /src rust:1.90.0-bookworm \
        cargo build --release --locked -p nova-bench
    install target/release/nova-bench /usr/local/bin/
    nova-bench --version
    exit
fi

if [[ "$(stat --file-system --format %T /sys/fs/cgroup)" != cgroup2fs ]]; then
    echo "This needs control groups version 2." >&2
    exit 1
fi
# What the documentation of QuestDB recommends. It harms none of the others.
sysctl --write vm.max_map_count=1048576 fs.file-max=1048576
# Otherwise, the processor gets slower whenever there is little to do, and short waits look longer.
for governor in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do
    if [[ -e "$governor" ]]; then echo performance > "$governor"; fi
done

docker build --build-arg NOVA_COMMIT="$(git rev-parse HEAD)" --tag nova-nova .
python3 -c 'import tomllib
for database in tomllib.load(open("benchmarks/comparison/databases.toml", "rb")).values(): print(database["image"])' |
    while read -r image; do
        [[ "$image" == nova-nova ]] || docker pull "$image"
        # Names can get a new content later, and this can't.
        docker image inspect --format '{{.RepoTags}} {{.Id}}' "$image" >> "$results/images.txt"
    done
{ uname -srm; lscpu; free -b; lsblk --output NAME,MODEL,SIZE,ROTA,TRAN,SCHED; } > "$results/machine.txt"

for disk in "$@"; do
    python3 benchmarks/comparison/disk.py "$disk/disk-test" --json "$results/disk-$(basename "$disk").json"
done
