"""Tries deploy/kubernetes the way its README says to use it.

    python3 scripts/kubernetes_check.py chart     # needs helm, and no cluster
    python3 scripts/kubernetes_check.py cluster   # needs docker, openssl, kubectl, helm, and a cluster to throw away

The second one works in the current namespace of the current cluster, which has to have the image nova:dev, and deletes
what it made there. It has the commands of the README, so change both together.
"""

import argparse
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILES = ROOT / "deploy" / "kubernetes"
CHART = str(FILES / "chart")
IMAGE = "nova:dev"
SERIES = "kubernetes.test"
START = 1_700_000_000_000
# How long anything here may take, such as a pod that starts on a slow machine.
PATIENCE = 300


def run(*command: str, text: str | None = None, may_fail: bool = False) -> subprocess.CompletedProcess:
    """Shows a command and runs it. What it prints is only shown if it fails, since it can be a password."""
    print("$", " ".join(command), flush=True)
    result = subprocess.run(command, input=text, capture_output=True, text=True, timeout=2 * PATIENCE)
    if result.returncode and not may_fail:
        raise SystemExit(f"{command[0]} failed with {result.returncode}:\n{result.stdout}{result.stderr}")
    return result


def kubectl(*arguments: str, **options) -> str:
    return run("kubectl", *arguments, **options).stdout.strip()


def nova(pod: str, *arguments: str, **options) -> str:
    """Runs nova-cli in a pod, where it finds the password by itself."""
    return kubectl("exec", pod, "--", "nova-cli", "--raw", *arguments, **options)


def expect(what: str, found: object, expected: object) -> None:
    if found != expected:
        raise SystemExit(f"{what}: expected {expected!r}, got {found!r}")
    print(f"  {what}: {found}", flush=True)


def wait_until(what: str, is_done) -> None:
    end = time.monotonic() + PATIENCE
    while not is_done():
        if time.monotonic() > end:
            raise SystemExit(f"waited for {PATIENCE} seconds: {what}")
        time.sleep(2)
    print(f"  {what}", flush=True)


def chapter(title: str) -> None:
    print(f"\n== {title}", flush=True)


# The chart without a cluster.

SECRET = ["existingSecret=nova"]
UNENCRYPTED = [*SECRET, "replicas=2", "replication.allowUnencrypted=true"]
ENCRYPTED = [*SECRET, "replicas=2", "tls.secretName=nova-tls"]


def template(values: list[str], **options) -> subprocess.CompletedProcess:
    settings = [word for value in values for word in ("--set", value)]
    return run("helm", "template", "nova", CHART, *settings, **options)


def check_chart() -> None:
    chapter("The chart")
    for values, servers in ((SECRET, 1), (UNENCRYPTED, 2), (ENCRYPTED, 2)):
        settings = [word for value in values for word in ("--set", value)]
        run("helm", "lint", "--strict", CHART, *settings)
        text = template(values).stdout
        expect("StatefulSets", text.count("\nkind: StatefulSet\n"), servers)
        # Only then does it differ from the plain files.
        expect("encrypted", "NOVA_TLS_LISTEN" in text, values is ENCRYPTED)
        expect("allows unencrypted replicas", "NOVA_PRIMARY_ALLOW_UNENCRYPTED" in text, values is UNENCRYPTED)
    for values, reason in (
        ([], "set existingSecret"),
        ([*SECRET, "replicas=1"], "Set tls.secretName"),
        ([*UNENCRYPTED, "replicas=9"], "at most 8 replicas"),
        ([*SECRET, "settings.failover=on"], "doesn't support automatic failover"),
        ([*SECRET, "settings.witness=true"], "doesn't support automatic failover"),
    ):
        refused = template(values, may_fail=True)
        expect(f"refuses {values}", refused.returncode != 0 and reason in refused.stderr, True)


# The plain files on a cluster.


def roll_out(*names: str) -> None:
    for name in names:
        kubectl("rollout", "status", f"statefulset/{name}", f"--timeout={PATIENCE}s")


def write(pod: str, number: int, *options: str, **how) -> str:
    return nova(pod, *options, "WRITE", SERIES, str(START + number), str(number), **how)


def write_through_service(pod: str, number: int, *options: str) -> None:
    """Writes until it works: a node needs a moment after a pod is ready until its address leads there."""
    wait_until(
        f"a write through the Service, {options[0]}",
        lambda: write(pod, number, "--address", *options, may_fail=True) == "OK",
    )


def points(pod: str, *options: str, **how) -> str:
    return nova(pod, *options, "RANGE", SERIES, str(START), str(START + 1000), **how)


def expected(count: int) -> str:
    return f"POINTS {count} " + ";".join(f"{START + number} {number}" for number in range(count))


def wait_for_points(pods: list[str], count: int) -> None:
    for pod in pods:
        wait_until(f"{pod} has {count} points", lambda: points(pod, may_fail=True) == expected(count))


def role(pod: str, *options: str, **how) -> dict[str, str]:
    words = nova(pod, *options, "REPLICA", **how).split()
    return dict(word.split("=", 1) for word in words if "=" in word)


def password(*options: str) -> str:
    return run("docker", "run", "--rm", IMAGE, "password", *options).stdout


def one_server(files: Path) -> None:
    chapter("One server")
    (files / "password").write_text(password())
    kubectl("create", "secret", "generic", "nova", f"--from-file={files}/password")
    kubectl("apply", "-f", str(FILES / "single.yaml"))
    roll_out("nova")
    expect("write", write("nova-0", 0), "OK")
    write_through_service("nova-0", 1, "nova:7422")


def add_replicas(files: Path) -> None:
    chapter("From one server to replicas")
    lines = password("--user", "replica", "--rights", "replicate").splitlines()
    (files / "replica-password").write_text(lines[1].removeprefix("# ") + "\n")
    (files / "users.toml").write_text("".join(f"{line}\n" for line in lines if not line.startswith("#")))
    secret = kubectl(
        "create", "secret", "generic", "nova", f"--from-file={files}/users.toml",
        f"--from-file={files}/replica-password", "--dry-run=client", "--output=yaml",
    )  # fmt: skip
    kubectl("apply", "--server-side", "-f", "-", text=secret)
    secret = json.loads(kubectl("get", "secret", "nova", "--output=json"))
    expect("keys", sorted(secret["data"]), ["password", "replica-password", "users.toml"])
    kubectl("apply", "-f", str(FILES / "primary-and-replicas.yaml"))
    roll_out("nova", "nova-replica")
    expect("write", write("nova-0", 2), "OK")
    wait_for_points(["nova-0", "nova-replica-0", "nova-replica-1"], 3)
    expect("a write to a replica", "READ_ONLY" in write("nova-replica-0", 3, may_fail=True), True)
    roles = set()

    def all_answered() -> bool:
        roles.add(role("nova-0", "--address", "nova-read:7422", may_fail=True).get("role"))
        return roles >= {"primary", "replica"}

    wait_until("nova-read leads to the primary and to replicas", all_answered)
    expect("read through nova-read", points("nova-0", "--address", "nova-read:7422"), expected(3))


def restart() -> None:
    chapter("The pod of the primary is gone")
    before = kubectl("get", "pod", "nova-0", "--output=jsonpath={.metadata.uid}")
    kubectl("delete", "pod", "nova-0")

    def is_back() -> bool:
        pod = kubectl("get", "pod", "nova-0", "--ignore-not-found", "--output=json")
        if not pod or json.loads(pod)["metadata"]["uid"] == before:
            return False
        conditions = json.loads(pod)["status"].get("conditions", [])
        return any(it["type"] == "Ready" and it["status"] == "True" for it in conditions)

    wait_until("another pod nova-0 is ready", is_back)
    expect("points", points("nova-0"), expected(3))
    expect("write", write("nova-0", 3), "OK")
    wait_for_points(["nova-replica-0", "nova-replica-1"], 4)


def replace(text: str, old: str, new: str) -> str:
    if text.count(old) != 1:
        raise SystemExit(f"expected this once in primary-and-replicas.yaml: {old!r}")
    return text.replace(old, new)


def after_promotion(text: str, pod: str) -> str:
    """Names the new primary in the files, as step 5 says."""
    text = replace(text, "value: nova-0.nova-pods:7422", f"value: {pod}.nova-pods:7422")
    text = replace(text, "pod-name: nova-0\n", f"pod-name: {pod}\n")
    primary, separator, rest = text.partition("\n---\n")
    setting = '            - name: NOVA_FAILOVER\n              value: "off"\n'
    follow = f"            - name: NOVA_REPLICA_OF\n              value: {pod}.nova-pods:7422\n"
    return replace(primary, setting, setting + follow) + separator + rest


def promote(files: Path) -> None:
    chapter("When the primary is gone")
    kubectl("scale", "statefulset/nova", "--replicas=0")
    wait_until(
        "nova-0 is off",
        lambda: "NotFound" in run("kubectl", "get", "pod", "nova-0", may_fail=True).stderr,
    )
    positions = {pod: role(pod)["position"] for pod in ("nova-replica-0", "nova-replica-1")}
    expect("the replicas are equally far", len(set(positions.values())), 1)
    nova("nova-replica-0", "REPLICA", "PROMOTE", "FORCE")
    expect("role", role("nova-replica-0")["role"], "primary")
    expect("write to the new primary", write("nova-replica-0", 4), "OK")
    selector = {"spec": {"selector": {"statefulset.kubernetes.io/pod-name": "nova-replica-0"}}}
    kubectl("patch", "service", "nova", "--patch", json.dumps(selector))
    nova("nova-replica-1", "REPLICA", "OF", "nova-replica-0.nova-pods:7422")
    write_through_service("nova-replica-1", 5, "nova:7422")
    wait_for_points(["nova-replica-0", "nova-replica-1"], 6)

    chapter("The old primary comes back as a replica")
    changed = files / "primary-and-replicas.yaml"
    changed.write_text(after_promotion((FILES / "primary-and-replicas.yaml").read_text(), "nova-replica-0"))
    kubectl("apply", "-f", str(changed))
    roll_out("nova", "nova-replica")
    nova("nova-0", "REPLICA", "OF", "nova-replica-0.nova-pods:7422")
    wait_until(
        "nova-0 is a replica", lambda: role("nova-0", may_fail=True).get("role") == "replica"
    )
    write_through_service("nova-0", 6, "nova:7422")
    wait_for_points(["nova-0", "nova-replica-0", "nova-replica-1"], 7)
    expect("the new primary keeps its role", role("nova-replica-0")["role"], "primary")

    chapter("Removing it")
    kubectl("delete", "-f", str(changed))
    remove_disks()


def remove_disks() -> None:
    label = "app.kubernetes.io/name=nova"
    wait_until(
        "all pods are gone", lambda: not kubectl("get", "pod", "-l", label, "--output=name")
    )
    kubectl("delete", "pvc", "-l", label)
    expect("disks that are left", kubectl("get", "pvc", "--output=name"), "")


# The chart on a cluster.


def make_certificate(files: Path) -> None:
    """Makes an issuer, and a certificate from it for the names that the README lists."""
    pods = ["nova-0", "nova-replica-0", "nova-replica-1"]
    names = ["nova", "nova-read", *(f"{pod}.nova-pods" for pod in pods)]
    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    path = lambda name: str(files / name)
    run(
        "openssl", "req", "-x509", *key, "-keyout", path("ca.key"), "-out", path("ca.crt"), "-days", "2",
        "-subj", "/CN=Test of Nova", "-addext", "keyUsage=critical,keyCertSign",
    )  # fmt: skip
    run(
        "openssl", "req", "-x509", *key, "-keyout", path("tls.key"), "-out", path("tls.crt"), "-days", "2",
        "-CA", path("ca.crt"), "-CAkey", path("ca.key"), "-subj", "/CN=nova",
        "-addext", "basicConstraints=critical,CA:FALSE", "-addext", "extendedKeyUsage=serverAuth",
        "-addext", "subjectAltName=" + ",".join(f"DNS:{name}" for name in names),
    )  # fmt: skip


def encrypted(files: Path) -> None:
    chapter("The chart with a certificate")
    make_certificate(files)
    parts = [f"--from-file={files / name}" for name in ("tls.crt", "tls.key", "ca.crt")]
    kubectl("create", "secret", "generic", "nova-tls", "--type=kubernetes.io/tls", *parts)
    settings = [word for value in ENCRYPTED for word in ("--set", value)]
    run("helm", "install", "nova", CHART, *settings)
    roll_out("nova", "nova-replica")
    trusting = ("--tls-ca", "/etc/nova-tls/ca.crt")
    write_through_service("nova-replica-0", 0, "nova:7425", *trusting)
    wait_for_points(["nova-0", "nova-replica-0", "nova-replica-1"], 1)
    reading = ("--address", "nova-read:7425", *trusting)
    wait_until(
        "a read through nova-read", lambda: points("nova-replica-0", *reading, may_fail=True) == expected(1)
    )
    # Neither without encryption, nor from somebody who doesn't trust this issuer.
    for address in (("--address", "nova-0.nova-pods:7422"), ("--address", "nova:7425", "--tls")):
        refused = run(
            "kubectl", "exec", "nova-replica-0", "--", "nova-cli", "--raw", *address, "PING", may_fail=True
        )  # fmt: skip
        expect(f"{' '.join(address)} is refused", refused.returncode != 0, True)
    run("helm", "uninstall", "nova")
    remove_disks()
    kubectl("delete", "secret", "nova", "nova-tls")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("part", choices=["chart", "cluster"])
    if parser.parse_args().part == "chart":
        check_chart()
        return
    # Only for this user, like the files in the README.
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as directory:
        files = Path(directory)
        one_server(files)
        add_replicas(files)
        restart()
        promote(files)
        encrypted(files)
    print("\nEverything in deploy/kubernetes works.")


if __name__ == "__main__":
    main()
