#!/usr/bin/env bash
# Installs Nova as a service of systemd, and starts it. Running it again changes only what differs, and restarts Nova
# only if its program or its unit changed. It doesn't restart a primary that votes for automatic failover, or a server
# of which it can't tell. It downloads nothing: give it the programs of a release, or of a build.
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

# The text of a setting in the file, such as an address. Values set elsewhere, such as in the environment, aren't seen.
setting() {
    sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$config" | head -n 1
}

# Where to connect to an address on which Nova listens.
local_host() {
    local host=${1%:*}
    [[ $host == 0.0.0.0 || $host == '[::]' ]] && host=127.0.0.1
    host=${host#[}
    echo "${host%]}"
}

# Asks the status address at host $1 and port $2 for /ready?role=primary, and prints the status line and the first
# line of the body.
ask_ready() {
    local status line body=""
    exec 3<>"/dev/tcp/$1/$2" || return 1
    printf 'GET /ready?role=primary HTTP/1.0\r\n\r\n' >&3
    IFS= read -r status <&3 || return 1
    while IFS= read -r line <&3 && [[ -n ${line%$'\r'} ]]; do :; done
    IFS= read -r body <&3 || true
    printf '%s\n%s\n' "${status%$'\r'}" "${body%$'\r'}"
}

# Whether the server with this status address is the primary: primary, other, or unknown. A primary that is starting,
# stopping, or fails a check answers 503 too, with another reason, so only "not the primary" means another role.
# crates/server/src/replication/report.rs has these reasons.
primary_answer() {
    local answer status body
    answer=$(timeout 5 bash -c "$(declare -f ask_ready)"'; ask_ready "$@"' _ "$1" "$2" 2>/dev/null) || true
    status=${answer%%$'\n'*}
    body=${answer#*$'\n'}
    case $status in
        HTTP/1.?" 200 "*) echo primary ;;
        HTTP/1.?" 503 "*)
            case $body in
                "not the primary") echo other ;;
                "the primary holds no lease from the voters") echo primary ;;
                *) echo unknown ;;
            esac
            ;;
        *) echo unknown ;;
    esac
}

# scripts/test_install.sh reads the functions above, and needs nothing below.
if [[ ${BASH_SOURCE[0]} != "$0" ]]; then
    return 0
fi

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
is_primary=false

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
if ! (cd / && runuser -u nova -- env -i PATH=/usr/bin:/bin \
    "$bin/nova-server" --no-banner --config "$config" check-config); then
    fail "the settings in $config are not valid, so Nova wasn't restarted"
fi

if place "$unit" "$unit_path" 0644; then
    systemctl daemon-reload
    say "put the unit in $unit_path"
    restart=true
fi

# Whether a restart leaves the other servers of a replication without a primary. Only one that votes for automatic
# failover and is the primary does that: it hands nothing over when it stops, so the others wait for its lease to end,
# and then choose another. Its data directory says whether it votes, and /ready on its status address whether it is the
# primary, both without a password. Sets why if the restart isn't safe, or if this can't tell.
restart_is_safe() {
    local pid target directory="" status
    pid=$(systemctl show --property MainPID --value nova-server)
    # A running Nova keeps the file nova.lock of its data directory open.
    for fd in /proc/"$pid"/fd/*; do
        target=$(readlink "$fd" 2>/dev/null) || continue
        if [[ $target == */nova.lock ]]; then
            directory=${target%/nova.lock}
            break
        fi
    done
    if [[ -z $directory ]]; then
        why="it isn't clear which data directory the running Nova has, so this can't tell whether it is a primary"
        return 1
    fi
    # VOTES exists once failover was on, and FAILOVER_OFF after REPLICA PROMOTE ALONE turned it off.
    if [[ ! -e $directory/VOTES || -e $directory/FAILOVER_OFF ]]; then
        return 0
    fi
    status=$(setting status_listen)
    if [[ -z $status ]]; then
        why="it votes for automatic failover, and without status_listen in $config this can't tell whether it is the \
primary"
        return 1
    fi
    case $(primary_answer "$(local_host "$status")" "${status##*:}") in
        other) return 0 ;;
        primary)
            why="it is the primary, and votes for automatic failover"
            is_primary=true
            return 1
            ;;
        *)
            why="it votes for automatic failover, and $status didn't say whether it is the primary"
            return 1
            ;;
    esac
}

pid=$(systemctl show --property MainPID --value nova-server)
# The program of a Nova that runs was replaced, such as by an earlier run that didn't restart it.
if [[ $pid != 0 && $(readlink "/proc/$pid/exe" 2>/dev/null) == *" (deleted)" ]]; then
    restart=true
fi

systemctl enable --quiet nova-server
if ! systemctl is-active --quiet nova-server; then
    systemctl reset-failed nova-server 2>/dev/null || true
    systemctl start nova-server
    say "started Nova"
elif $restart && ! restart_is_safe; then
    say "the new version is in place, but Nova wasn't restarted: $why"
    if $is_primary; then
        say "a restart would make the other servers choose a new primary. So make a replica the primary first, with"
    else
        say "on a replica or a witness, restart it now. On the primary, make a replica the primary first, with"
    fi
    say "REPLICA PROMOTE on that replica. Then restart this server with:"
    say "  sudo systemctl restart nova-server"
    say "until then, the old version runs, and a crash or a reboot starts the new one"
    exit 0
elif $restart; then
    systemctl restart nova-server
    say "restarted Nova"
else
    say "nothing changed, and Nova runs"
fi

# Reading a large log can take a while, and Nova only answers after that. A service that stops again is a failure.
address=$(setting listen)
address=${address:-127.0.0.1:7422}
if [[ $address == off ]]; then
    say "Nova has no address without encryption, so this doesn't wait for an answer"
    exit 0
fi
host=$(local_host "$address")
port=${address##*:}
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
