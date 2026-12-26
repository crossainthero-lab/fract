#!/usr/bin/env python3
"""FRACT between two machines on separate networks, across the public internet.

The host is a temporary machine (a CI runner, behind its provider's NAT) and
the client is yours, behind your router. Neither opens a port.

The runner also runs two FRACT relay/bootstrap nodes and a mock chain. They are
reached through Cloudflare quick tunnels, which need no account: the client maps
each back to the same local port, so one address works on both machines. Those
nodes therefore see every connection as local and cannot help with hole punching.
That is left to a public IPFS node, which also serves as a third relay.
Mock money only; the host serves one client id and everything stops by itself.

    client:  python3 scripts/internet_test.py id            # prints a client id
    runner:  python3 scripts/internet_test.py host-start --client <id> --cloudflared ./cloudflared
             python3 scripts/internet_test.py host-wait
    client:  python3 scripts/internet_test.py client --net net.json --cloudflared ./cloudflared

Addresses are never printed: CI logs may be public.
"""

import argparse
import atexit
import json
import os
import re
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PUBLIC_RELAY = "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGEUt"
# How long the first relay lives, and how long the host does.
FIRST_RELAY_SECS = int(os.environ.get("FRACT_FIRST_RELAY_SECS", 600))
HOST_SECS = int(os.environ.get("FRACT_HOST_SECS", 1080))


def redact(text):
    text = re.sub(r"\b(?:\d{1,3}\.){3}\d{1,3}\b", "<ip>", text)
    return re.sub(r"\b(?:[0-9a-fA-F]{1,4}:){2,}[0-9a-fA-F:]+\b", "<ip6>", text)


class Home:
    def __init__(self, base, binary):
        self.base = Path(base)
        self.base.mkdir(parents=True, exist_ok=True)
        self.bin = str(Path(binary).resolve())
        passphrase = self.base / "passphrase"
        if not passphrase.exists():
            passphrase.write_text(secrets.token_hex(16))
            passphrase.chmod(0o600)
        self.env = {**os.environ, "FRACT_PASSPHRASE": passphrase.read_text(), "NO_COLOR": "1", "FRACT_LOG": "warn"}

    def argv(self, who, args):
        return [self.bin, "--home", str(self.base / who), *map(str, args)]

    def run(self, who, *args, timeout=240, ok=True):
        p = subprocess.run(self.argv(who, ["--json", *args]), env=self.env, cwd=self.base, capture_output=True,
                           text=True, timeout=timeout, stdin=subprocess.DEVNULL)
        if ok and p.returncode != 0:
            raise AssertionError(redact(f"{who} {args[:3]} failed: {p.stdout[-600:]} {p.stderr[-600:]}"))
        try:
            p.data = json.loads(p.stdout)
        except json.JSONDecodeError:
            p.data = None
        return p

    def spawn(self, name, argv):
        log = open(self.base / f"{name}.log", "w")
        return subprocess.Popen(argv, env=self.env, cwd=self.base, stdin=subprocess.DEVNULL, stdout=log,
                                stderr=subprocess.STDOUT, start_new_session=True)

    def wait_line(self, name, pattern, timeout=60):
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, (self.base / f"{name}.log").read_text(), re.M)
            if m:
                return m.group(m.lastindex or 0)
            time.sleep(0.5)
        raise AssertionError(redact(f"{name} did not start: {(self.base / f'{name}.log').read_text()[-800:]}"))


def host_start(args, home):
    pids = {}

    tunnels = {}

    def tunnel(name, port):
        """Publish a local port. The client maps the same port back to it."""
        if args.cloudflared:
            p = home.spawn(name, [args.cloudflared, "tunnel", "--no-autoupdate", "--url", f"tcp://127.0.0.1:{port}"])
            pids[name] = p.pid
            tunnels[port] = home.wait_line(name, r"https://([\w-]+\.trycloudflare\.com)")
            home.wait_line(name, r"Registered tunnel connection")

    tunnel("tunnel-chain", 9999)
    pids["chain"] = home.spawn("chain", home.argv("chain", ["dev", "mockchain", "--listen", "127.0.0.1:9999"])).pid
    home.wait_line("chain", "Mock chain on")

    relays, local = {}, {}
    for name, port in (("relay-a", 4600), ("relay-b", 4601)):
        tunnel(f"tunnel-{name}", port)
        argv = ["relay", "start", "--listen", f"/ip4/127.0.0.1/tcp/{port}", "--external", f"/ip4/127.0.0.1/tcp/{port}"]
        if local:
            argv += ["--bootstrap", local["relay-a"]]
        pids[name] = home.spawn(name, home.argv(name, argv)).pid
        line = home.wait_line(name, r"^(/ip4/127\.0\.0\.1/tcp/\S+/p2p/\S+)$")
        local[name] = relays[name] = line

    public_args = ["--bootstrap", args.public_relay] if args.public_relay else []
    public_args += [a for r in [*relays.values(), args.public_relay] if r for a in ("--relay", r)]
    wanted = 2 + bool(args.public_relay)
    home.run("host", "init", "--name", "internet-host", "--bootstrap", local["relay-a"])
    home.run("host", "dev", "mock-wallet", "--rpc", "tcp://127.0.0.1:9999", "--fund", "1")
    home.run("host", "host", "configure", "--name", "internet-host", "--hourly", "36", "--cpu-hourly", "36",
             "--denomination", "MOCK", "--mdns", "false", "--auto-relay", "false",
             "--allow-client", args.client, "--min-completed-jobs", "1000000",
             "--listen", "/ip4/0.0.0.0/tcp/4610", "--listen", "/ip4/0.0.0.0/udp/4610/quic-v1",
             "--bootstrap", local["relay-a"], "--bootstrap", local["relay-b"], *public_args,
             "--ram", "2GB", "--disk", "2GB", "--max-jobs", "2")
    pids["host"] = home.spawn("host", home.argv("host", ["host", "start"])).pid

    host_id, held = None, []
    end = time.time() + 150
    while time.time() < end:
        s = home.run("host", "host", "status", ok=False).data or {}
        if "network" in s:
            host_id, held = s["peer_id"], s["network"]["relay_reservations"]
            if len(held) >= wanted or (len(held) >= 2 and time.time() > end - 90):
                break
        time.sleep(3)
    assert host_id and len(held) >= 2, redact((home.base / "host.log").read_text()[-1500:])
    public_reserved = bool(args.public_relay) and args.public_relay.rsplit("/", 1)[1] in held
    started = int(time.time())
    net = {
        "host_id": host_id,
        "chain": "tcp://127.0.0.1:9999",
        "tunnels": tunnels,
        "bootstrap": relays["relay-a"],
        "relay_a": f"{relays['relay-a']}/p2p-circuit/p2p/{host_id}",
        "public_node": args.public_relay,
        "public": f"{args.public_relay}/p2p-circuit/p2p/{host_id}" if public_reserved else None,
        "first_relay_stops_at": started + FIRST_RELAY_SECS,
        "host_stops_at": started + HOST_SECS,
    }
    (home.base / "pids.json").write_text(json.dumps(pids))
    Path(args.net).write_text(json.dumps(net))
    print(f"host ready: {len(held)} relay reservations, public IPFS relay: {'yes' if public_reserved else 'no'}")


def stop(pid):
    try:
        os.killpg(pid, signal.SIGTERM)
    except ProcessLookupError:
        pass


def host_wait(args, home):
    net = json.loads(Path(args.net).read_text())
    pids = json.loads((home.base / "pids.json").read_text())
    try:
        time.sleep(max(0, net["first_relay_stops_at"] - time.time()))
        for name in ("relay-a", "tunnel-relay-a"):
            if name in pids:
                stop(pids[name])
        print("the first relay and bootstrap node is now gone", flush=True)
        time.sleep(max(0, net["host_stops_at"] - time.time()))
        s = home.run("host", "host", "status", ok=False).data or {}
        n = s.get("network", {})
        jobs = (home.run("host", "host", "jobs", ok=False).data or {})
        jobs = jobs.get("jobs", jobs) if isinstance(jobs, dict) else jobs
        print(json.dumps({
            "reachability": n.get("nat"), "relay_reservations": len(n.get("relay_reservations", [])),
            "direct_connections": n.get("direct_connections"), "relayed_connections": n.get("relayed_connections"),
            "hole_punch_successes": n.get("hole_punch_successes"), "hole_punch_failures": n.get("hole_punch_failures"),
            "job_states": [j.get("state") for j in jobs or []],
        }))
    finally:
        for pid in pids.values():
            stop(pid)


def client(args, home):
    net = json.loads(Path(args.net).read_text())
    report = {}

    def step(name, fn):
        started = time.time()
        try:
            report[name] = {"ok": True, "result": fn(), "secs": round(time.time() - started, 1)}
        except Exception as e:  # record every step, whatever fails
            report[name] = {"ok": False, "result": redact(str(e))[:700], "secs": round(time.time() - started, 1)}
        print(name, json.dumps(report[name]), flush=True)

    for port, name in net["tunnels"].items():
        for _ in range(40):  # a new tunnel's name takes a moment to appear
            try:
                socket.getaddrinfo(name, 443)
                break
            except OSError:
                time.sleep(3)
        p = home.spawn(f"access-{port}", [args.cloudflared, "access", "tcp", "--hostname", name,
                                          "--url", f"127.0.0.1:{port}"])
        atexit.register(stop, p.pid)
    time.sleep(5)
    public = [net["public_node"]] if net["public_node"] else []
    home.run("client", "init", "--bootstrap", net["bootstrap"])
    cfg = home.base / "client" / "client.toml"
    text = cfg.read_text().replace("mdns = true", "mdns = false")
    cfg.write_text(re.sub(r"bootstrap = \[.*?\]", f"bootstrap = {json.dumps([net['bootstrap'], *public])}", text, flags=re.S))
    for stale in ("client/client/peers.json",):
        (home.base / stale).unlink(missing_ok=True)
    home.run("client", "dev", "mock-wallet", "--rpc", net["chain"], "--fund", "100")

    def find():
        for _ in range(4):
            offers = home.run("client", "search", "--wait", "8").data or []
            mine = [o for o in offers if o["ad"]["name"] == "internet-host"]
            if mine:
                return {"latency_ms": mine[0].get("latency_ms")}
        raise AssertionError("the host was not found")

    def path(address):
        def run():
            d = home.run("client", "network", "diagnostics", "--redact", "--seconds", "20", "--peer", address).data
            n = d["network"]
            return {"path": d["peers"][0]["path"], "latency_ms": d["peers"][0]["latency_ms"], "reachability": n["nat"],
                    "hole_punch_successes": n["hole_punch_successes"], "hole_punch_failures": n["hole_punch_failures"]}
        return run

    script = home.base / "work.py"
    script.write_text("import os, hashlib, sys\nd = open('in.bin','rb').read() if os.path.exists('in.bin') else b''\n"
                      "open(os.environ['FRACT_OUTPUT_DIR'] + '/out.txt', 'w').write("
                      "hashlib.sha256(d).hexdigest() + ' ' + str(len(d)))\n")

    def job(size=0):
        def run():
            extra, digest = [], None
            if size:
                data = home.base / "in.bin"
                data.write_bytes(os.urandom(size))
                extra = ["--input", data]
                digest = __import__("hashlib").sha256(data.read_bytes()).hexdigest()
            out = home.base / f"out-{time.time_ns()}"
            o = home.run("client", "run", "python", script, "--yes", "--wait", "10", "--out", out, *extra,
                         timeout=600).data
            assert o["state"]["state"] == "succeeded" and o["settlement_verified"], o
            if digest:
                text = next(Path(f) for f in o["files"] if f.endswith("out.txt"))
                assert (text if text.is_absolute() else home.base / text).read_text() == f"{digest} {size}"
            return {"billed_secs": o["billable_secs"], "due_micro_mock": o["due"], "input_bytes": size}
        return run

    def interrupted():
        slow = home.base / "slow.py"
        slow.write_text("import os, time\ntime.sleep(20)\n"
                        "open(os.environ['FRACT_OUTPUT_DIR'] + '/late.txt', 'w').write('finished')\n")
        err = home.base / "interrupted.err"
        with open(err, "w") as log:
            p = subprocess.Popen(
                home.argv("client", ["run", "python", slow, "--yes", "--wait", "10", "--out", home.base / "never"]),
                env=home.env, cwd=home.base, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
            end = time.time() + 120
            while time.time() < end and "Job is running" not in err.read_text():
                assert p.poll() is None, redact(err.read_text()[-500:])
                time.sleep(0.5)
            p.kill()
            p.wait(10)
        job_id = re.search(r"Job ([0-9a-f]{16}) accepted", err.read_text()).group(1)
        time.sleep(5)
        out = home.base / "attached"
        home.run("client", "attach", job_id, "--out", out, timeout=200)
        assert (out / "late.txt").read_text() == "finished" or list(out.rglob("late.txt"))
        return "client killed mid-job; reattached and collected the result"

    step("discovery", find)
    if net["public"]:
        step("path_via_public_relay", path(net["public"]))
    step("path_via_own_relay", path(net["relay_a"]))
    step("job", job())
    step("transfer_8MiB", job(8 << 20))
    step("interrupted_client", interrupted)
    wait = net["first_relay_stops_at"] + 45 - time.time()
    if 0 < wait < 700:
        print(f"waiting {wait:.0f}s for the first relay to stop", flush=True)
        time.sleep(wait)
    step("discovery_without_first_node", find)
    step("job_without_first_node", job())
    Path(args.report).write_text(json.dumps(report, indent=2))
    failed = [k for k, v in report.items() if not v["ok"]]
    print(f"{len(report) - len(failed)} passed, {len(failed)} failed")
    return 1 if failed else 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("role", choices=["id", "host-start", "host-wait", "client"])
    ap.add_argument("--bin", default=str(ROOT / "target/release/fract"))
    ap.add_argument("--dir", default=str(Path(tempfile.gettempdir()) / "fract-internet"))
    ap.add_argument("--net", default="net.json")
    ap.add_argument("--client", help="the only client id the host will serve")
    ap.add_argument("--cloudflared", default="", help="path to cloudflared; empty for a test on one machine")
    ap.add_argument("--public-relay", default=PUBLIC_RELAY, help="an independently run relay; empty for none")
    ap.add_argument("--report", default="internet-report.json")
    args = ap.parse_args()
    home = Home(args.dir, args.bin)
    if args.role == "id":
        print(home.run("client", "init").data["client_id"])
    elif args.role == "host-start":
        host_start(args, home)
    elif args.role == "host-wait":
        host_wait(args, home)
    else:
        sys.exit(client(args, home))


if __name__ == "__main__":
    main()
