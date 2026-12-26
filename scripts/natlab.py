#!/usr/bin/env python3
"""A small internet in network namespaces: two public relays, and a host and a
client each behind their own NAT router. Real processes, real kernel NAT, mock
money.

    python3 scripts/natlab.py [--bin target/debug/fract] [--only NAME]

Needs Linux, iproute2, iptables, bubblewrap, systemd user scopes and either
rootless Podman or unprivileged user namespaces (for the lab's own root).

The "cone" NAT keeps a port mapping whatever the destination, as most home
routers do; "symmetric" picks a new port per destination, as some carrier NATs
do. This is a model: it is not evidence about any real router.
"""

import argparse
import atexit
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

from e2e import PROCS, RESULTS, ROOT, Env, balance, check, cleanup, state_of, stop, until

PUBLIC = {"r1": "11.0.0.10", "r2": "11.0.0.11"}
ROUTERS = {"nata": ("11.0.0.2", "192.168.1", "host"), "natb": ("11.0.0.3", "192.168.2", "client")}


def sh(command, check_it=True):
    p = subprocess.run(command, shell=True, capture_output=True, text=True, timeout=60)
    if check_it and p.returncode != 0:
        raise AssertionError(f"{command}: {p.stderr.strip()}")
    return p


def enter_lab():
    """Start again as root of a private user, mount and network namespace."""
    uid, gid = os.getuid(), os.getgid()
    if shutil.which("podman"):
        prefix = ["podman", "unshare", "unshare", "--mount", "--net", "--fork"]
    else:
        prefix = ["unshare", "--user", "--map-root-user", "--mount", "--net", "--fork"]
    env = {**os.environ, "FRACT_LAB": f"{uid}:{gid}"}
    os.execvpe(prefix[0], [*prefix, sys.executable, *sys.argv], env)


def add(ns):
    sh(f"ip netns add {ns} && ip -n {ns} link set lo up")

def wire(ns, device, address, peer_ns=None):
    """A cable from the public bridge (or from `peer_ns`) to `ns`."""
    sh(f"ip link add {ns}-up type veth peer name {device} netns {ns}")
    if peer_ns:
        sh(f"ip link set {ns}-up netns {peer_ns}")
    else:
        sh(f"ip link set {ns}-up master br0 && ip link set {ns}-up up")
    sh(f"ip -n {ns} addr add {address}/24 dev {device} && ip -n {ns} link set {device} up")


def build_network():
    uid = int(os.environ["FRACT_LAB"].split(":")[0])
    runtime = f"/run/user/{uid}"
    # A private /run for `ip netns`, keeping the systemd user bus reachable.
    sh("mkdir -p /tmp/fract-lab-run && mount --rbind " + runtime + " /tmp/fract-lab-run")
    sh(f"mount -t tmpfs none /run && mkdir -p {runtime} && mount --rbind /tmp/fract-lab-run {runtime}")
    # The resolver settings usually live under /run.
    sh("mkdir -p /run/systemd/resolve && echo 'nameserver 127.0.0.1' >/run/systemd/resolve/stub-resolv.conf")
    sh("ip link set lo up && ip link add br0 type bridge && ip link set br0 up")

    for ns, address in PUBLIC.items():
        add(ns)
        wire(ns, "wan", address)
    for ns in PUBLIC:
        sh(f"ip netns exec {ns} tc qdisc add dev wan root netem delay 8ms", check_it=False)
    add_routers()


def add_routers():
    for router, (public, lan, machine) in ROUTERS.items():
        add(router)
        add(machine)
        wire(router, "wan", public)
        wire(machine, "eth0", f"{lan}.2", peer_ns=router)
        sh(f"ip -n {router} addr add {lan}.1/24 dev {machine}-up && ip -n {router} link set {machine}-up up")
        sh(f"ip -n {machine} route add default via {lan}.1")
        sh(f"ip netns exec {router} sysctl -qw net.ipv4.ip_forward=1")
        # A little distance, where the kernel allows it.
        sh(f"ip netns exec {router} tc qdisc add dev wan root netem delay 8ms", check_it=False)


def set_nat(kind, fresh=False):
    if fresh:
        # New routers, so no connection tracked under the old rules survives.
        for router, (_, _, machine) in ROUTERS.items():
            sh(f"ip netns del {machine} && ip netns del {router}")
        time.sleep(1)
        for router in ROUTERS:
            sh(f"ip link del {router}-up", check_it=False)
        add_routers()
    flag = "--random-fully" if kind == "symmetric" else ""
    for router in ROUTERS:
        ipt = f"ip netns exec {router} iptables"
        sh(f"{ipt} -t nat -F && {ipt} -F")
        sh(f"{ipt} -t nat -A POSTROUTING -o wan -j MASQUERADE {flag}")
        # Nothing unsolicited gets in, and nothing unsolicited creates state.
        sh(f"{ipt} -A INPUT -i wan -m conntrack --ctstate NEW -j DROP")
        sh(f"{ipt} -A FORWARD -i wan -m conntrack ! --ctstate ESTABLISHED,RELATED -j DROP")


class Lab(Env):
    """Each identity lives in one namespace."""

    def __init__(self, args):
        super().__init__(args)
        self.places = {"r1": "r1", "r2": "r2", "host": "host", "client": "client"}
        uid, gid = os.environ["FRACT_LAB"].split(":")
        self.drop = ["unshare", "--user", f"--map-user={uid}", f"--map-group={gid}"]
        self.env["XDG_RUNTIME_DIR"] = f"/run/user/{uid}"
        self.env.setdefault("FRACT_LOG", "warn,fract_net=debug")

    def argv(self, who):
        return ["ip", "netns", "exec", self.places.get(who, who), *self.drop, *super().argv(who)]


class World:
    def __init__(self, env):
        self.env = env
        env.places["chain"] = "r1"
        self.chain_url = f"tcp://{PUBLIC['r1']}:9999"
        env.spawn("chain", "dev", "mockchain", "--listen", f"{PUBLIC['r1']}:9999")
        until("mock chain", lambda: "Mock chain on" in env.log("chain"))
        self.relay_procs, self.relays = {}, {}
        first = self.start_relay("r1")
        self.start_relay("r2", bootstrap=first)

        env.cmd("client", "init", "--bootstrap", self.relays["r1"])
        cfg = env.home("client") / "client.toml"
        cfg.write_text(cfg.read_text().replace("mdns = true", "mdns = false"))
        env.cmd("client", "dev", "mock-wallet", "--rpc", self.chain_url, "--fund", "100")

        env.cmd("host", "init", "--name", "behind-nat", "--bootstrap", self.relays["r1"])
        env.cmd("host", "dev", "mock-wallet", "--rpc", self.chain_url, "--fund", "1")
        env.cmd("host", "host", "configure", "--name", "behind-nat", "--cpu-hourly", "36", "--hourly", "36",
                "--denomination", "MOCK", "--mdns", "false",
                "--listen", "/ip4/0.0.0.0/tcp/4610", "--listen", "/ip4/0.0.0.0/udp/4610/quic-v1",
                "--bootstrap", self.relays["r1"], "--relay", self.relays["r1"], "--relay", self.relays["r2"])
        self.host = None

    def start_relay(self, who, bootstrap=None, extra=()):
        address = PUBLIC[who]
        listen = [f"/ip4/{address}/tcp/4600", f"/ip4/{address}/udp/4600/quic-v1"]
        args = ["relay", "start"]
        for a in listen:
            args += ["--listen", a, "--external", a]
        if bootstrap:
            args += ["--bootstrap", bootstrap]
        log = self.env.base / f"{who}.log"
        log.unlink(missing_ok=True)
        self.relay_procs[who] = self.env.spawn(who, *args, *extra)
        line = until(f"relay {who}", lambda: next(
            (l for l in self.env.log(who).splitlines() if l.startswith(f"/ip4/{address}/tcp")), None))
        self.relays[who] = line.strip()
        return self.relays[who]

    def start_host(self):
        self.stop_host()
        self.host = self.env.spawn("host", "host", "start")

        def reserved():
            assert self.host.poll() is None, f"host exited: {self.env.log('host')[-800:]}"
            s = self.host_status()
            return s if "network" in s and len(s["network"]["relay_reservations"]) == 2 else None

        status = until("two relay reservations", reserved, 90)
        self.host_id = status["peer_id"]
        return status

    def stop_host(self):
        if self.host:
            stop(self.host)
            self.host = None

    def host_status(self):
        return self.env.cmd("host", "host", "status", json_out=True).data

    def circuit(self, relay="r1"):
        return f"{self.relays[relay]}/p2p-circuit/p2p/{self.host_id}"

    def search(self, wait=8):
        p = self.env.cmd("client", "search", "--wait", str(wait), json_out=True, timeout=180)
        with open(self.env.base / "search.log", "a") as log:
            log.write(f"--- {time.strftime('%T')} {p.stdout[:200]}\n{p.stderr}")
        return p.data or []

    def found(self):
        return any(o["ad"]["name"] == "behind-nat" for o in self.search())

    def diagnose(self):
        p = self.env.cmd("client", "network", "diagnostics", "--seconds", "15", "--peer", self.circuit(),
                         json_out=True, timeout=120)
        (self.env.base / "diagnose.log").write_text(p.stderr)
        return p.data

    def run_job(self, *args, timeout=400):
        script = self.env.base / "work.py"
        script.write_text("import os\nopen(os.environ['FRACT_OUTPUT_DIR'] + '/r.txt', 'w').write('42')\n")
        out = self.env.base / f"out-{time.time_ns()}"
        p = self.env.cmd("client", "run", "python", script, "--yes", "--wait", "10", "--out", out, *args,
                         json_out=True, timeout=timeout)
        assert state_of(p.data) == "succeeded", p.data
        assert p.data["settlement_verified"], p.data
        return p.data


@check("a host behind NAT is detected as private and reserves two relays")
def t_reserve(w):
    status = w.start_host()
    nat = until("AutoNAT to decide", lambda: w.host_status()["network"]["nat"] != "unknown" and
                w.host_status()["network"]["nat"], 90)
    assert nat == "private", status["network"]
    return "reachability: private"


@check("cone NAT on both sides: a client finds the host and they connect directly")
def t_punch(w):
    until("the host in search results", w.found, 90)
    seen = w.diagnose()
    path = seen["peers"][0]["path"]
    assert path == "direct", (path, seen["network"])
    punched = w.host_status()["network"]["hole_punch_successes"]
    assert punched > 0, w.host_status()["network"]
    return f"hole punched, {seen['peers'][0]['latency_ms']} ms"


@check("cone NAT: paid job, results returned")
def t_job(w):
    w.run_job()


@check("symmetric NAT on both sides: traffic stays on the relay and jobs still work")
def t_relayed(w):
    w.stop_host()
    set_nat("symmetric", fresh=True)
    w.start_host()
    until("the host in search results", w.found, 90)
    seen = w.diagnose()
    path = seen["peers"][0]["path"]
    assert path == "relayed", (path, seen["network"])
    w.run_job()
    return "relayed, paid and downloaded"


@check("a transfer larger than the relay's limit is cut and resumes")
def t_resume(w):
    big = w.env.base / "big.bin"
    with open(big, "wb") as f:
        for _ in range(90):
            f.write(os.urandom(1 << 20))
    started = time.time()
    w.run_job("--input", big, "--disk", "1GB", "--max-duration", "10m")
    return f"90 MiB sent through 64 MiB circuits in {time.time() - started:.0f}s"


@check("the original bootstrap node can die: cached peers and the other relay suffice")
def t_bootstrap_loss(w):
    w.search()  # The client learns the second node by peer exchange.
    saved = (w.env.home("client") / "client" / "peers.json").read_text()
    assert PUBLIC["r2"] in saved, saved
    stop(w.relay_procs["r1"])
    until("the host through the remaining relay", w.found, 120)
    w.run_job()
    return "found and paid a job with the only configured bootstrap node gone"


@check("a partition heals: the host re-registers after losing the network")
def t_partition(w):
    w.start_relay_again("r1")
    w.start_host()
    sh("ip -n nata link set wan down")
    time.sleep(75)
    sh("ip -n nata link set wan up")
    until("the host to be found again", w.found, 240)
    w.run_job()
    return "found again after a 75 s outage"


@check("a relay restarts and the host takes a reservation on it again")
def t_relay_restart(w):
    stop(w.relay_procs["r2"])
    time.sleep(3)
    w.start_relay("r2", bootstrap=w.relays["r1"])
    until("two reservations again", lambda: len(w.host_status()["network"]["relay_reservations"]) == 2, 180)
    return "reservation restored"


def start_relay_again(w, who):
    if w.relay_procs[who].poll() is not None:
        # Same key and address, so configured entries stay valid.
        w.start_relay(who)


World.start_relay_again = start_relay_again


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", default=str(ROOT / "target/debug/fract"))
    ap.add_argument("--dir", default=None)
    ap.add_argument("--only", default=None)
    args = ap.parse_args()
    if "FRACT_LAB" not in os.environ:
        enter_lab()

    build_network()
    set_nat("cone")
    env = Lab(args)
    atexit.register(cleanup)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    world = World(env)

    scenarios = [t_reserve, t_punch, t_job, t_relayed, t_resume, t_bootstrap_loss, t_partition, t_relay_restart]
    for t, name in zip(scenarios, ["reserve", "punch", "job", "relayed", "resume", "bootstrap_loss", "partition",
                                   "relay_restart"]):
        if not args.only or name in args.only.split(","):
            t(world)
    world.stop_host()
    cleanup()

    failed = [r for r in RESULTS if r[1] == "FAIL"]
    print(f"\n{len(RESULTS) - len(failed)} passed, {len(failed)} failed")
    if failed:
        print(f"state kept in {env.base}")
        # CI keeps nothing of the lab, so say what each side saw.
        for name in ["search.log", "diagnose.log", "host.log", "r1.log", "r2.log"]:
            log = env.base / name
            if log.exists():
                print(f"\n--- {name}\n" + log.read_text(errors="replace")[-3500:])
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
