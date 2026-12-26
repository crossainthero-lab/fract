#!/usr/bin/env python3
"""Paid jobs through the Docker or Podman sandbox.

    docker pull alpine:3.22 && docker pull python:3.13-alpine
    python3 scripts/e2e_container.py [--engine docker|podman]

FRACT never pulls images, so both must be present first. Mock money only.

A rootless runtime is tested as a public `restricted` host. A runtime that runs
as root is only acceptable to FRACT under the `trusted` profile, so there the
host is private and lists the one client.
"""

import argparse
import atexit
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

from e2e import PROCS, RESULTS, ROOT, Env, Net, balance, check, cleanup, state_of, until

SHELL_IMAGE = "alpine:3.22"
PYTHON_IMAGE = "python:3.13-alpine"


def rootless(engine):
    fmt = "{{.Host.Security.Rootless}}" if engine == "podman" else "{{.SecurityOptions}}"
    p = subprocess.run([engine, "info", "--format", fmt], capture_output=True, text=True, timeout=60)
    return "true" in p.stdout if engine == "podman" else "name=rootless" in p.stdout


def output(net, outcome, name):
    f = next(Path(f) for f in outcome["files"] if f.endswith(name))
    return (f if f.is_absolute() else net.env.base / f).read_text()


def containers(engine):
    """Names of containers FRACT has left, running or not."""
    p = subprocess.run([engine, "ps", "-a", "--format", "{{.Names}}"], capture_output=True, text=True, timeout=30)
    return [n for n in p.stdout.split() if "fract" in n]


@check("Python job in a container")
def t_python(net):
    script = net.env.base / "work.py"
    script.write_text(
        "import os\n"
        "open(os.environ['FRACT_OUTPUT_DIR'] + '/answer.txt', 'w').write(str(sum(range(1_000_000))))\n"
    )
    p, spent = net.spent_matches_earned("host", lambda: net.run("python", script, "--out", net.env.base / "out-py"))
    assert state_of(p.data) == "succeeded", p.data
    assert output(net, p.data, "answer.txt") == str(sum(range(1_000_000)))
    assert spent == int(p.data["due"]) > 0, (spent, p.data)


@check("batch job with input files in a container")
def t_batch(net):
    data = net.env.base / "data"
    data.mkdir(exist_ok=True)
    (data / "a.txt").write_text("alpha\n")
    o = net.run("batch", "--input", data, "--out", net.env.base / "out-batch", "--",
                "sh", "-c", "cp data/a.txt $FRACT_OUTPUT_DIR/copy.txt").data
    assert state_of(o) == "succeeded", o
    assert output(net, o, "copy.txt") == "alpha\n"


@check("container is unprivileged, offline and capped")
def t_isolation(net):
    probe = (
        "exec > $FRACT_OUTPUT_DIR/seen.txt; "
        "echo uid=$(id -u); "
        "echo caps=$(awk '/^CapEff/ {print $2}' /proc/self/status); "
        "echo nonewprivs=$(awk '/^NoNewPrivs/ {print $2}' /proc/self/status); "
        "echo eth=$(ls /sys/class/net | grep -c '^eth'); "
        "echo root=$(touch /probe 2>/dev/null && echo writable || echo readonly); "
        "echo socket=$(test -e /var/run/docker.sock && echo yes || echo no); "
        f"echo hostfile=$(test -e {net.env.home('host')}/keystore.json && echo yes || echo no); "
        "echo memory=$(cat /sys/fs/cgroup/memory.max 2>/dev/null)"
    )
    o = net.run("container", SHELL_IMAGE, "--out", net.env.base / "out-probe", "--", "sh", "-c", probe).data
    assert state_of(o) == "succeeded", o
    seen = dict(line.split("=", 1) for line in output(net, o, "seen.txt").split())
    memory = seen.pop("memory", "")
    uid = seen["uid"]
    assert uid != "0" or rootless(net.args.engine), "root in the container is root on the host"
    assert seen == {"uid": uid, "caps": "0000000000000000", "nonewprivs": "1", "eth": "0",
                    "root": "readonly", "socket": "no", "hostfile": "no"}, seen
    assert memory.isdigit(), f"no memory limit: {memory!r}"
    return f"memory limited to {int(memory) >> 20} MB"


@check("an image the host does not allow is refused")
def t_refused(net):
    before = balance(net.env, "client")
    p = net.run("container", "busybox:latest", "--", "true", ok=False)
    assert p.returncode != 0, p.stdout
    assert balance(net.env, "client") == before


@check("cancel removes the container")
def t_cancel(net):
    e = net.env
    p = subprocess.Popen(
        [e.bin, "--home", str(e.home("client")), "--json", "run", "batch", "--yes", "--wait", "3",
         *net.peer_args(), "--max-duration", "10m", "--out", str(e.base / "out-cancel"), "--", "sleep", "300"],
        env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    PROCS.append(p)

    def running():
        for j in e.cmd("client", "jobs", json_out=True).data:
            if j.get("status") and state_of(j["status"]) == "running" and containers(net.args.engine):
                return j["job"]

    job = until("the container to run", running, 90)
    time.sleep(2)
    e.cmd("client", "cancel", job)
    p.wait(90)
    assert p.returncode != 0
    until("the container to be removed", lambda: not containers(net.args.engine), 30)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bin", default=str(ROOT / "target/debug/fract"))
    ap.add_argument("--dir", default=None, help="where to create the scratch directory")
    ap.add_argument("--engine", default="docker", choices=["docker", "podman"])
    args = ap.parse_args()

    env = Env(args)
    atexit.register(cleanup)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    Net.HOST_ARGS = ("--sandbox", args.engine, "--python-image", PYTHON_IMAGE,
                     "--batch-image", SHELL_IMAGE, "--allow-image", SHELL_IMAGE)
    if not rootless(args.engine):
        Net.HOST_ARGS += ("--security", "trusted", "--public", "false", "--allow-client", "{client}")
        Net.RUN_ARGS = ("--peer", "{dial}")
    net = Net(env, args)
    for scenario in (t_python, t_batch, t_isolation, t_refused, t_cancel):
        scenario(net)
    cleanup()

    failed = [r for r in RESULTS if r[1] == "FAIL"]
    print(f"\n{len(RESULTS) - len(failed)} passed, {len(failed)} failed")
    if failed:
        print(f"state kept in {env.base}")
        print(env.log("host")[-3000:])
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
