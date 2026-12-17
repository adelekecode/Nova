#!/usr/bin/env python3
"""Starts the databases of the comparison in the same way, one at a time, and says what they use.

    python3 benchmarks/comparison/servers.py start redis after --data /mnt/nvme/bench --cpus 0-7 --memory-gb 32
    python3 benchmarks/comparison/servers.py usage redis
    python3 benchmarks/comparison/servers.py settle redis
    python3 benchmarks/comparison/servers.py restart redis [--kill]
    python3 benchmarks/comparison/servers.py stop redis [--delete-data]

Every database runs in a container with the network of the machine, its data on the disk to measure, and the same limits
for memory and cores. databases.toml has the settings. `start` refuses a directory that isn't empty, and `--delete-data`
only deletes what `start` created. It needs Linux, root, Docker, control groups version 2, and Python 3.11.

There is no password, so nobody else may reach these ports. Use a network that only the two machines share.
"""

import argparse
import json
import pathlib
import shutil
import socket
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request

DATABASES = tomllib.loads((pathlib.Path(__file__).parent / "databases.toml").read_text())
SETUPS = ("after", "before", "default")
PATIENCE = 600


def cores(cpus):
    """Counts the cores in a list such as 0-7,16."""
    count = 0
    for part in cpus.split(","):
        first, _, last = part.partition("-")
        count += int(last or first) - int(first) + 1
    return count


def docker(*arguments, check=True):
    done = subprocess.run(["docker", *arguments], capture_output=True, text=True, check=False)
    if check and done.returncode:
        sys.exit(f"docker {' '.join(arguments)}\n{done.stderr.strip()}")
    return done.stdout.strip()


def container(name):
    return f"bench-{name}"


def start_command(name, setup, data, cpus, memory_gb):
    """The arguments for Docker."""
    database = DATABASES[name]
    if setup not in database:
        sys.exit(f"{name} has no setup '{setup}'. It has: {', '.join(s for s in SETUPS if s in database)}")
    values = {"memory_gb": memory_gb, "half_memory_gb": memory_gb // 2, "cpus": cores(cpus)}

    def fill(text):
        for key, value in values.items():
            text = text.replace("{" + key + "}", str(value))
        return text

    command = ["run", "--detach", "--name", container(name), "--network", "host", "--cpuset-cpus", cpus]
    # Without swap, a database that needs more memory fails instead of getting slow.
    command += ["--memory", f"{memory_gb}g", "--memory-swap", f"{memory_gb}g", "--shm-size", "1g"]
    command += ["--ulimit", "nofile=1048576:1048576", "--volume", f"{data}:{database['data']}"]
    if config := database.get("config"):
        command += ["--volume", f"{data}.config:{config['path']}:ro"]
    environment = database.get("environment", {}) | database[setup].get("environment", {})
    for key, value in environment.items():
        command += ["--env", f"{key}={fill(value)}"]
    arguments = database.get("command", []) + database[setup].get("arguments", [])
    return [*command, database["image"], *map(fill, arguments)]


def is_ready(name):
    kind, _, where = DATABASES[name]["ready"].partition(":")
    if kind == "exec":
        done = subprocess.run(["docker", "exec", container(name), *where.split()], capture_output=True, check=False)
        return done.returncode == 0
    try:
        if kind == "http":
            with urllib.request.urlopen(f"http://127.0.0.1:{where}", timeout=2) as answer:
                return answer.status < 300
        port, _, request = where.partition(":")
        with socket.create_connection(("127.0.0.1", int(port)), timeout=2) as connection:
            connection.sendall(request.encode() + b"\r\n")
            return b"PONG" in connection.recv(64)
    except (OSError, urllib.error.URLError):
        return False


def wait_until_ready(name, started):
    """Returns the seconds since the start."""
    while not is_ready(name):
        if time.monotonic() - started > PATIENCE:
            sys.exit(f"{name} isn't ready. See: docker logs {container(name)}")
        if docker("inspect", "--format", "{{.State.Running}}", container(name)) != "true":
            sys.exit(f"{name} has ended:\n{docker('logs', '--tail', '30', container(name))}")
        time.sleep(0.01)
    return time.monotonic() - started


def start(options):
    data = options.data.resolve() / f"{options.database}-{options.setup}"
    command = start_command(options.database, options.setup, data, options.cpus, options.memory_gb)
    if options.dry_run:
        print("docker", *(json.dumps(part) if " " in part or not part else part for part in command))
        return
    data.mkdir(parents=True, exist_ok=True)
    if any(data.iterdir()):
        sys.exit(f"{data} isn't empty. Remove it yourself, or use another --data")
    # Every image has another user. Nobody else uses this machine.
    data.chmod(0o777)
    # Next to it and not in it, because some databases only start with an empty directory.
    pathlib.Path(f"{data}.created-for-comparison").touch()
    if config := DATABASES[options.database].get("config"):
        pathlib.Path(f"{data}.config").write_text(config["text"])
    started = time.monotonic()
    docker(*command)
    seconds = wait_until_ready(options.database, started)
    print(json.dumps({"ready_seconds": round(seconds, 3)}))


def restart(options):
    """Stops cleanly or kills, and measures until the database answers again."""
    name = options.database
    docker("kill", container(name)) if options.kill else docker("stop", "--time", "300", container(name))
    started = time.monotonic()
    docker("start", container(name))
    print(json.dumps({"killed": options.kill, "ready_seconds": round(wait_until_ready(name, started), 3)}))


def data_directory(found, name):
    """Where the data of a container is, on the server."""
    return next(mount["Source"] for mount in found["Mounts"] if mount["Destination"] == DATABASES[name]["data"])


def control_group(found):
    """The directory of the container's control group, in which the kernel counts what it uses.

    With control groups version 1, each controller has a directory of its own, so this is a dictionary of them.
    """
    lines = pathlib.Path(f"/proc/{found['State']['Pid']}/cgroup").read_text().splitlines()
    root = pathlib.Path("/sys/fs/cgroup")
    if (root / "cgroup.controllers").exists():
        group = next(line for line in lines if line.startswith("0::")).partition("::")[2]
        return root / group.lstrip("/")
    groups = {}
    for line in lines:
        _, controllers, group = line.split(":", 2)
        for controller in controllers.split(","):
            groups[controller] = root / controller / group.lstrip("/")
    return groups


def processor_seconds(group):
    if isinstance(group, dict):
        return int((group["cpuacct"] / "cpuacct.usage").read_text()) / 1e9
    processor = dict(line.split() for line in (group / "cpu.stat").read_text().splitlines())
    return int(processor["usage_usec"]) / 1e6


def memory_stat(group):
    """What the program asked for, and the cache of the system, in bytes."""
    where = group["memory"] if isinstance(group, dict) else group
    memory = dict(line.split() for line in (where / "memory.stat").read_text().splitlines())
    if isinstance(group, dict):
        return int(memory["total_rss"]), int(memory["total_cache"])
    return int(memory["anon"]), int(memory["file"])


def usage(options):
    """Memory and processor time from the kernel, and the size on disk."""
    found = json.loads(docker("inspect", container(options.database)))[0]
    group = control_group(found)
    asked, cached = memory_stat(group)
    data = data_directory(found, options.database)
    # Files can belong to other users, so this needs root if they aren't readable.
    command = ["du", "--summarize", "--block-size=1", data]
    size = subprocess.run(command, capture_output=True, text=True, check=False)
    result = {
        # `anon` is what the program asked for. `file` is the cache of the system, which can take it back at any time.
        "memory_bytes": asked,
        "cached_bytes": cached,
        "processor_seconds": processor_seconds(group),
        "disk_bytes": int(size.stdout.split()[0]) if size.returncode == 0 else None,
    }
    print(json.dumps(result))


def metrics(url):
    """The values of a page for Prometheus, by name, without labels."""
    with urllib.request.urlopen(url, timeout=5) as answer:
        lines = answer.read().decode().splitlines()
    values = (line.split() for line in lines if line and not line.startswith("#"))
    return {parts[0]: float(parts[1]) for parts in values if len(parts) >= 2 and "{" not in parts[0]}


def settle(options):
    """Waits until the database has done what it does by itself after writes, so that reads measure only themselves.

    Some databases move points from memory to disk, merge files, or write their log again in the background. This waits
    until a metric that `settled` in databases.toml names is 0, if there is one, and until the container has used less
    than 5% of a core for 3 seconds in a row. It says how long that took, and the metrics that `settled` lists.
    """
    name = options.database
    group = control_group(json.loads(docker("inspect", container(name)))[0])
    wanted = DATABASES[name].get("settled", {})
    started = time.monotonic()
    found, quiet = {}, 0
    previous = processor_seconds(group)
    while quiet < 3:
        if time.monotonic() - started > PATIENCE:
            sys.exit(f"{name} is still busy after {PATIENCE} seconds: {found}")
        time.sleep(1)
        used = processor_seconds(group) - previous
        previous += used
        if "url" in wanted:
            try:
                found = metrics(wanted["url"])
            except (OSError, urllib.error.URLError) as error:
                sys.exit(f"{wanted['url']} doesn't answer: {error}")
            if wanted["zero"] not in found:
                sys.exit(f"{wanted['url']} has no {wanted['zero']}")
        is_done = found.get(wanted.get("zero"), 0) == 0
        quiet = quiet + 1 if is_done and used < 0.05 else 0
    shown = {metric: found.get(metric) for metric in (wanted.get("zero"), *wanted.get("shown", [])) if metric}
    print(json.dumps({"settled_seconds": round(time.monotonic() - started, 3), "metrics": shown}))


def stop(options):
    """Ends the container. Its data stays, unless --delete-data is given."""
    name = options.database
    found = json.loads(docker("inspect", container(name)))[0]
    data = data_directory(found, name)
    docker("stop", "--time", "300", container(name))
    docker("rm", container(name))
    marker = pathlib.Path(f"{data}.created-for-comparison")
    if options.delete_data and marker.exists():
        shutil.rmtree(data)
        marker.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(required=True)
    for action in (start, restart, usage, settle, stop):
        command = actions.add_parser(action.__name__, help=action.__doc__)
        command.set_defaults(run=action)
        command.add_argument("database", choices=DATABASES)
        if action is start:
            command.add_argument("setup", choices=SETUPS)
            command.add_argument("--data", type=pathlib.Path, required=True, help="on the disk to measure")
            command.add_argument("--cpus", default="0-7", help="cores that the database may use")
            command.add_argument("--memory-gb", type=int, default=32)
            command.add_argument("--dry-run", action="store_true", help="only print the command")
        if action is restart:
            command.add_argument("--kill", action="store_true", help="like a crash, and not a clean stop")
        if action is stop:
            command.add_argument("--delete-data", action="store_true", help="also delete the data that `start` created")
    options = parser.parse_args()
    options.run(options)


if __name__ == "__main__":
    main()
