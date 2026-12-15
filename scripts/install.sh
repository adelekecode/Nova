#!/usr/bin/env bash
# Installs Nova as a service of systemd, and starts it. Running it again changes only what differs, and restarts Nova
# only if its program or its unit changed. It downloads nothing: give it the programs of a release, or of a build.
# See docs/OPERATIONS.md#as-a-service.
#
# Usage: sudo scripts/install.sh NOVA_SERVER [NOVA_CLI]
# For example: sudo ./install.sh ./nova-server ./nova-cli

set -euo pipefail

fail() {
    echo "error: $*" >&2
    exit 1
}

say() {
    echo "install.sh: $*"
}

[[ $# -eq 1 || $# -eq 2 ]] || fail "usage: $0 NOVA_SERVER [NOVA_CLI]"
[[ $(uname -s) == Linux ]] || fail "this installs a service of systemd, which only Linux has"
[[ $EUID -eq 0 ]] || fail "this needs root, to add a user and a service: sudo $0 $*"
[[ -d /run/systemd/system ]] || fail "systemd isn't running on this machine"
for command in install systemctl useradd runuser cmp timeout; do
    command -v "$command" >/dev/null || fail "$command is not installed"
done

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# Next to this script in a release, and in deploy/ in the repository.
unit=$here/nova-server.service
[[ -f $unit ]] || unit=$here/../deploy/nova-server.service
[[ -f $unit ]] || fail "nova-server.service is neither next to this script nor in ../deploy"

server=$1
cli=${2:-}
[[ -f $server && -x $server ]] || fail "$server is not a program"
version=$("$server" --version) || fail "$server doesn't run on this machine"
[[ $version == nova-server* ]] || fail "$server is not nova-server: it says $version"
if [[ -n $cli ]]; then
    [[ -f $cli && -x $cli ]] || fail "$cli is not a program"
    "$cli" --version >/dev/null || fail "$cli doesn't run on this machine"
fi

bin=/usr/local/bin
config_directory=/etc/nova
config=$config_directory/nova.toml
unit_path=/etc/systemd/system/nova-server.service
restart=false

# Puts a file in place if it differs, through a new file and a rename, so that a running program is never changed.
place() {
    local source=$1 target=$2 mode=$3
    if [[ -f $target ]] && cmp -s "$source" "$target"; then
        return 1
    fi
    install -m "$mode" "$source" "$target.new"
    mv -f "$target.new" "$target"
    return 0
}

if ! id -u nova >/dev/null 2>&1; then
    useradd --system --user-group --home-dir /var/lib/nova --no-create-home --shell /usr/sbin/nologin nova
    say "added the user nova"
fi

if place "$server" "$bin/nova-server" 0755; then
    say "put $version in $bin/nova-server"
    restart=true
fi
if [[ -n $cli ]] && place "$cli" "$bin/nova-cli" 0755; then
    say "put $("$cli" --version) in $bin/nova-cli"
fi

# The settings belong to whoever runs Nova. They are written once, and never again.
install -d -m 0750 -o root -g nova "$config_directory"
if [[ ! -e $config ]]; then
    printf '%s\n' \
        '# Settings of Nova. See docs/OPERATIONS.md#configuration-file, and restart with `systemctl restart nova-server`.' \
        '# Only /var/lib/nova can be written, so data_dir has to be in it.' \
        'listen = "127.0.0.1:7422"' \
        'data_dir = "/var/lib/nova"' >"$config.new"
    chown root:nova "$config.new"
    chmod 0640 "$config.new"
    mv "$config.new" "$config"
    say "wrote $config"
fi

# systemd makes it too, as StateDirectory, but the check of the settings below needs it first.
install -d -m 0700 -o nova -g nova /var/lib/nova

# As the service would, with its user and environment, so that a mistake doesn't stop a Nova that runs.
if ! (cd / && runuser -u nova -- env -i PATH=/usr/bin:/bin MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=1048576 \
    "$bin/nova-server" --no-banner --config "$config" check-config); then
    fail "the settings in $config are not valid, so Nova wasn't restarted"
fi

if place "$unit" "$unit_path" 0644; then
    systemctl daemon-reload
    say "put the unit in $unit_path"
    restart=true
fi

systemctl enable --quiet nova-server
if ! systemctl is-active --quiet nova-server; then
    systemctl reset-failed nova-server 2>/dev/null || true
    systemctl start nova-server
    say "started Nova"
elif $restart; then
    systemctl restart nova-server
    say "restarted Nova"
else
    say "nothing changed, and Nova runs"
fi

# Reading a large log can take a while, and Nova only answers after that. A service that stops again is a failure.
address=$(sed -n 's/^[[:space:]]*listen[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$config" | head -n 1)
address=${address:-127.0.0.1:7422}
if [[ $address == off ]]; then
    say "Nova has no address without encryption, so this doesn't wait for an answer"
    exit 0
fi
host=${address%:*}
port=${address##*:}
[[ $host == 0.0.0.0 || $host == '[::]' ]] && host=127.0.0.1
host=${host#[}
host=${host%]}
for _ in $(seq 1 120); do
    systemctl is-active --quiet nova-server || fail "Nova stopped. See: journalctl -u nova-server"
    # Any answer will do, also one that asks for a password. In a shell of its own, so that a refused connection
    # doesn't end this one.
    # shellcheck disable=SC2016
    answer=$(timeout 5 bash -c 'exec 3<>"/dev/tcp/$0/$1" && printf "PING\n" >&3 && read -r line <&3 && echo "$line"' \
        "$host" "$port" 2>/dev/null) || true
    if [[ -n $answer ]]; then
        say "Nova answers on $address"
        exit 0
    fi
    sleep 1
done
fail "Nova didn't answer on $address within 2 minutes. See: journalctl -u nova-server"
