#!/usr/bin/env python3
"""End-to-end test: a bootstrap node, a mock chain, two hosts and a client, each
a separate process with its own state directory. No FRACT server, no real money.

    python3 scripts/e2e.py [--bin target/debug/fract] [--keep] [--only NAME]

Optional parts run when their tools exist:
  Blender    a tiny CPU render (needs `blender`)
  inference  needs --ollama-url pointing at an Ollama with --model pulled
Hosts use simulated GPUs, so no graphics card is touched.
"""

import argparse
import atexit
import http.client
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PROCS = []
RESULTS = []


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Env:
    def __init__(self, args):
        self.bin = str(Path(args.bin).resolve())
        self.base = Path(tempfile.mkdtemp(prefix="fract-e2e-", dir=args.dir))
        self.env = dict(os.environ)
        self.env.update(FRACT_PASSPHRASE="e2e-passphrase", NO_COLOR="1", FRACT_LOG=os.environ.get("FRACT_LOG", "warn"))
        self.env.pop("FRACT_HOME", None)

    def home(self, name):
        return self.base / name

    def argv(self, who):
        return [self.bin, "--home", str(self.home(who))]

    def cmd(self, who, *args, ok=True, timeout=120, json_out=False, env=None):
        argv = self.argv(who)
        if json_out:
            argv.append("--json")
        argv += [str(a) for a in args]
        p = subprocess.run(
            argv, env=env or self.env, cwd=self.base, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=timeout,
        )
        if ok and p.returncode != 0:
            raise AssertionError(f"{who}: {' '.join(map(str, args))} failed ({p.returncode})\n{p.stdout}\n{p.stderr}")
        if json_out and p.stdout.strip():
            p.data = json.loads(p.stdout)
        return p

    def spawn(self, who, *args, extra_env=None, json_out=False):
        log = open(self.base / f"{who}.log", "a")
        argv = self.argv(who)
        if json_out:
            argv.append("--json")
        argv += [str(a) for a in args]
        p = subprocess.Popen(
            argv, env={**self.env, **(extra_env or {})}, cwd=self.base,
            stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
        )
        PROCS.append(p)
        return p

    def log(self, who):
        path = self.base / f"{who}.log"
        return path.read_text() if path.exists() else ""


def stop(p, timeout=20):
    if p.poll() is None:
        p.send_signal(signal.SIGTERM)
        try:
            p.wait(timeout)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait(5)
            return False
    return True


def cleanup():
    for p in PROCS:
        stop(p, 5)


def until(what, fn, timeout=30):
    end = time.time() + timeout
    last = None
    while time.time() < end:
        try:
            v = fn()
            if v:
                return v
        except (AssertionError, json.JSONDecodeError, subprocess.TimeoutExpired, OSError) as e:
            last = e
        time.sleep(0.25)
    raise AssertionError(f"timed out waiting for {what}: {last}")


def check(name):
    def wrap(fn):
        def run(*a):
            started = time.time()
            try:
                note = fn(*a) or ""
                status = "skip" if note.startswith("skipped") else "pass"
                RESULTS.append((name, status, note, time.time() - started))
                print(f"{status}  {name}  {note}", flush=True)
            except Exception as e:  # report every scenario, then fail at the end
                RESULTS.append((name, "FAIL", str(e), time.time() - started))
                print(f"FAIL  {name}\n      {e}", flush=True)
        return run
    return wrap


def balance(env, who):
    rows = env.cmd(who, "wallet", "balance", json_out=True).data
    return int(rows[0]["balance"])


def state_of(outcome):
    s = outcome["state"]
    return s if isinstance(s, str) else (s.get("state") or next(iter(s)))


class Net:
    """The processes every scenario shares."""

    HOST_ARGS = ()
    # Extra arguments every `run` needs, such as --peer for a private host.
    RUN_ARGS = ()

    def __init__(self, env, args):
        self.env, self.args = env, args
        self.chain_port = free_port()
        self.chain_url = f"tcp://127.0.0.1:{self.chain_port}"
        env.spawn("chain", "dev", "mockchain", "--listen", f"127.0.0.1:{self.chain_port}")
        until("mock chain", lambda: "Mock chain on" in env.log("chain"))

        port = free_port()
        self.boot = env.spawn("boot", "node", "run", "--listen", f"/ip4/127.0.0.1/tcp/{port}", "--relay")
        self.boot_addr = until("bootstrap node", lambda: next(
            (l for l in env.log("boot").splitlines() if l.startswith("/ip4/127.0.0.1/")), None))

        self.client_id = self.make_client("client")
        self.host = self.make_host("host", "rig", hourly="36", gpus="RTX 5090:32768x4", extra=self.HOST_ARGS)
        self.host2 = None

    def make_host(self, who, name, hourly, gpus, extra=(), denomination="MOCK"):
        env = self.env
        port = free_port()
        env.cmd(who, "init", "--name", name, "--bootstrap", self.boot_addr)
        env.cmd(who, "dev", "mock-wallet", "--rpc", self.chain_url, "--fund", "1")
        env.cmd(who, "host", "configure", "--name", name, "--hourly", hourly, "--denomination", denomination,
                "--cpu-hourly", hourly, "--listen", f"/ip4/127.0.0.1/tcp/{port}", "--mdns", "false",
                # The GPUs are simulated; lets an unlisted client be offered them.
                "--public-gpu", "true",
                *(a.replace("{client}", getattr(self, "client_id", "")).replace("{boot}", self.boot_addr) for a in extra))
        sim = {"FRACT_SIMULATE_GPUS": gpus}
        self.env.env.update(sim)
        addr = f"/ip4/127.0.0.1/tcp/{port}"
        h = {"who": who, "name": name, "sim": sim, "addr": addr}
        self.start_host(h)
        return h

    def start_host(self, h):
        h["proc"] = self.env.spawn(h["who"], "host", "start", extra_env=h["sim"])
        def ready():
            assert h["proc"].poll() is None, f"host exited: {self.env.log(h['who'])[-800:]}"
            s = self.env.cmd(h["who"], "host", "status", json_out=True).data
            return s if "peer_id" in s else None
        h["id"] = until(f"{h['who']} to start", ready)["peer_id"]
        h["dial"] = f"{h['addr']}/p2p/{h['id']}"

    def make_client(self, who):
        env = self.env
        ids = env.cmd(who, "init", "--bootstrap", self.boot_addr, json_out=True).data
        cfg = env.home(who) / "client.toml"
        cfg.write_text(cfg.read_text().replace("mdns = true", "mdns = false"))
        env.cmd(who, "dev", "mock-wallet", "--rpc", self.chain_url, "--fund", "100")
        return ids["client_id"]

    def run(self, *args, who="client", ok=True, timeout=240, wait="3"):
        verb, *rest = args
        return self.env.cmd(who, "run", verb, "--yes", "--wait", wait, *self.peer_args(), *rest,
                            json_out=True, ok=ok, timeout=timeout)

    def peer_args(self):
        return [a.format(dial=self.host["dial"]) for a in self.RUN_ARGS]

    def spent_matches_earned(self, host_who, fn):
        """Run `fn` and require that what left the client arrived at the host."""
        c0, h0 = balance(self.env, "client"), balance(self.env, host_who)
        out = fn()
        def settled():
            c1, h1 = balance(self.env, "client"), balance(self.env, host_who)
            return (c0 - c1, h1 - h0) if c0 - c1 == h1 - h0 else None
        spent, earned = until("balances to agree", settled, 30)
        return out, spent


@check("search finds the host through the bootstrap node only")
def t_search(net):
    offers = until("an offer", lambda: net.env.cmd("client", "search", "--wait", "3", json_out=True).data, 40)
    ad = offers[0]["ad"]
    assert ad["name"] == "rig", ad
    assert len(ad["gpus"]) == 4, ad["gpus"]
    assert all(g["model"].startswith("Simulated ") for g in ad["gpus"])
    return "4 simulated GPUs"


@check("security profile is reported and can be demanded")
def t_security(net):
    status = net.env.cmd("host", "host", "security", "status", json_out=True).data
    assert status["profile"] == "restricted" and status["satisfied"], status
    offers = net.env.cmd("client", "search", "--wait", "3", "--security", "restricted", json_out=True).data
    assert offers and offers[0]["ad"]["security"] == "restricted", offers
    none = net.env.cmd("client", "search", "--wait", "3", "--security", "isolated", json_out=True).data
    assert not none, none
    return "offers below the demanded isolation are left out"


@check("four GPUs configured independently")
def t_gpu_config(net):
    e = net.env
    env = {**e.env, **net.host["sim"]}
    e.cmd("host", "host", "gpu", "1", "disable", env=env)
    e.cmd("host", "host", "gpu", "2", "price", "--hourly", "72", env=env)
    e.cmd("host", "host", "gpu", "3", "max-job-duration", "6h", env=env)
    shown = e.cmd("host", "host", "gpu", "2", "show", env=env, json_out=True).data
    assert shown["pricing"]["hourly"] == "72", shown

    def ad_updated():
        offers = e.cmd("client", "search", "--wait", "2", json_out=True).data
        return offers and len(offers[0]["ad"]["gpus"]) == 3
    until("the advertisement to drop GPU 1", ad_updated, 40)
    e.cmd("host", "host", "gpu", "1", "enable", env=env)
    return "disable, price and duration limit applied to a running host"


@check("Python job: run, return output, settle")
def t_python(net):
    script = net.env.base / "work.py"
    script.write_text(
        "import os, time\n"
        "print('computing', flush=True)\n"
        "time.sleep(3)\n"
        "out = os.environ['FRACT_OUTPUT_DIR']\n"
        "open(os.path.join(out, 'answer.txt'), 'w').write(str(sum(range(1_000_000))))\n"
        "print('done')\n"
    )
    out_dir = net.env.base / "out-python"
    p, spent = net.spent_matches_earned("host", lambda: net.run("python", script, "--out", out_dir))
    o = p.data
    assert state_of(o) == "succeeded", o
    assert o["settlement_verified"], o
    answer = next(Path(f) for f in o["files"] if f.endswith("answer.txt"))
    answer = answer if answer.is_absolute() else net.env.base / answer
    assert answer.read_text() == str(sum(range(1_000_000)))
    assert 0 < spent <= int(o["ceiling"]), (spent, o["ceiling"])
    assert spent == int(o["due"]), (spent, o["due"])
    net.python_job = o["job"]
    return f"billed {o['billable_secs']}s, {spent / 1e6} MOCK moved from client to host"


@check("batch job with input files")
def t_batch(net):
    data = net.env.base / "data"
    data.mkdir(exist_ok=True)
    (data / "a.txt").write_text("alpha\n")
    (data / "b.txt").write_text("beta\n")
    out_dir = net.env.base / "out-batch"
    o = net.run("batch", "--input", data, "--out", out_dir, "--",
                "sh", "-c", "cat data/a.txt data/b.txt > $FRACT_OUTPUT_DIR/joined.txt").data
    assert state_of(o) == "succeeded", o
    joined = next(Path(f) for f in o["files"] if f.endswith("joined.txt"))
    joined = joined if joined.is_absolute() else net.env.base / joined
    assert joined.read_text() == "alpha\nbeta\n"


@check("sandbox hides the host's files and network")
def t_isolation(net):
    secret = net.env.home("host") / "keystore.json"
    assert secret.exists()
    probe = net.env.base / "probe.py"
    probe.write_text(
        "import json, os, socket\n"
        f"seen = {{'keystore': os.path.exists({str(secret)!r}), 'home': os.path.exists({str(Path.home())!r})}}\n"
        "seen['docker'] = os.path.exists('/var/run/docker.sock')\n"
        "try:\n"
        f"    socket.create_connection(('127.0.0.1', {net.chain_port}), 2); seen['net'] = True\n"
        "except OSError:\n"
        "    seen['net'] = False\n"
        "seen['env'] = sorted(k for k in os.environ if 'FRACT_PASS' in k)\n"
        "open(os.environ['FRACT_OUTPUT_DIR'] + '/seen.json', 'w').write(json.dumps(seen))\n"
    )
    o = net.run("python", probe, "--out", net.env.base / "out-probe").data
    assert state_of(o) == "succeeded", o
    f = Path(o["files"][0])
    seen = json.loads((f if f.is_absolute() else net.env.base / f).read_text())
    assert seen == {"keystore": False, "home": False, "docker": False, "net": False, "env": []}, seen
    return "no wallet, home directory, Docker socket, network or passphrase visible"


@check("cancel a running job and pay only for time used")
def t_cancel(net):
    e = net.env
    before = balance(e, "client")
    log = open(e.base / "cancel.json", "w")
    p = subprocess.Popen(
        [e.bin, "--home", str(e.home("client")), "--json", "run", "batch", "--yes", "--wait", "3", "--max-duration", "10m",
         "--out", str(e.base / "out-cancel"), "--", "sleep", "300"],
        env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.DEVNULL)
    PROCS.append(p)
    def running():
        for j in e.cmd("client", "jobs", json_out=True).data:
            st = j.get("status")
            if st and state_of(st) == "running":
                return j["job"]
    job = until("the job to run", running, 60)
    time.sleep(2)
    e.cmd("client", "cancel", job)
    p.wait(90)
    log.close()
    o = json.loads((e.base / "cancel.json").read_text())
    assert state_of(o) == "cancelled", o
    assert p.returncode != 0
    assert o["billable_secs"] < 60, o
    until("the refund of the unused deposit", lambda: before - balance(e, "client") == int(o["due"]), 30)
    return f"stopped after {o['billable_secs']}s of a 600s ceiling"


@check("a budget below the quote is refused before any payment")
def t_budget(net):
    before = balance(net.env, "client")
    p = net.run("batch", "--budget", "0.000001 MOCK", "--", "true", ok=False)
    assert p.returncode != 0, p.stdout
    assert balance(net.env, "client") == before
    q = net.run("batch", "--quote-only", "--", "true").data
    assert q["asset"]["symbol"] == "MOCK" and int(q["ceiling"]) > 0, q
    return "quote shown, nothing spent"


@check("fiat price converted at the host's exchange rate")
def t_fiat(net):
    h = net.make_host("fiat", "aud-rig", hourly="7.20", gpus="RTX 4090:24576x1", denomination="AUD",
                      extra=("--rate", "MOCK/AUD=2"))
    try:
        q = net.run("batch", "--peer", h["dial"], "--quote-only", "--", "true").data
        assert q["fx"]["fiat"] == "AUD", q
        assert int(q["charge"]["per_hour"]) == 3_600_000, q["charge"]
    finally:
        stop(h["proc"])
    return "AUD 7.20/h at 2 AUD per coin quoted as 3.6 MOCK/h"


@check("private host: unlisted, reachable by address")
def t_private(net):
    h = net.make_host("private", "hidden-rig", hourly="1", gpus="RTX 3090:24576x1", extra=("--public", "false", "--allow-client", net.client_id))
    try:
        offers = net.env.cmd("client", "search", "--wait", "3", json_out=True).data
        assert all(o["ad"]["name"] != "hidden-rig" for o in offers), offers
        o = net.run("batch", "--peer", h["dial"], "--", "true").data
        assert state_of(o) == "succeeded" and o["host"] == h["id"], o
    finally:
        stop(h["proc"])


@check("manual approval, approve and reject")
def t_approval(net):
    h = net.make_host("manual", "careful-rig", hourly="1", gpus="RTX 3080:10240x1",
                      extra=("--manual-approval", "true", "--public", "false", "--allow-client", net.client_id))
    e = net.env
    try:
        for verdict, expected in (("approve", "succeeded"), ("reject", None)):
            log = open(e.base / f"{verdict}.json", "w")
            p = subprocess.Popen(
                [e.bin, "--home", str(e.home("client")), "--json", "run", "batch", "--yes", "--wait", "2", "--peer", h["dial"],
                 "--out", str(e.base / f"out-{verdict}"), "--", "true"],
                env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.DEVNULL)
            PROCS.append(p)
            def waiting():
                for j in e.cmd("manual", "host", "jobs", json_out=True).data:
                    if "approv" in j["state"]:
                        return j["job"]
            job = until("a job awaiting approval", waiting, 60)
            before = balance(e, "client")
            e.cmd("manual", "host", verdict, job)
            p.wait(90)
            log.close()
            if expected:
                o = json.loads((e.base / f"{verdict}.json").read_text())
                assert state_of(o) == expected, o
            else:
                assert p.returncode != 0
                assert balance(e, "client") == before, "a rejected job cost money"
    finally:
        stop(h["proc"])


@check("Blender render split across two hosts")
def t_blender(net):
    if not shutil.which("blender"):
        return "skipped: no blender"
    e = net.env
    scene = e.base / "cube.blend"
    subprocess.run(
        ["blender", "--background", "--factory-startup", "--python-expr",
         "import bpy; s=bpy.context.scene; s.render.engine='CYCLES'; s.cycles.samples=4; "
         "s.render.resolution_x=320; s.render.resolution_y=180; "
         f"bpy.ops.wm.save_as_mainfile(filepath={str(scene)!r})"],
        check=True, capture_output=True, timeout=120)
    net.host2 = net.host2 or net.make_host("host2", "rig2", hourly="54", gpus="RTX 5080:16384x1")
    until("both hosts", lambda: len(e.cmd("client", "search", "--wait", "3", json_out=True).data) >= 2, 40)
    out = e.base / "out-blender"
    p = net.run("blender", scene, "--frames", "1-4", "--split", "2", "--cpu", "2", "--engine", "cycles",
                "--samples", "4", "--resolution", "50", "--out", out, timeout=600)
    shares = p.data
    assert len(shares) == 2 and all(state_of(s) == "succeeded" for s in shares), shares
    assert len({s["host"] for s in shares}) == 2
    images = sorted(out.rglob("*.png"))
    assert len(images) == 4, images
    assert all(i.read_bytes()[:8] == b"\x89PNG\r\n\x1a\n" for i in images)
    return "4 frames, 2 hosts"


@check("a private host refuses a client that is not allowed")
def t_refused(net):
    h = net.make_host("closed", "closed-rig", hourly="1", gpus="RTX 3060:12288x1", extra=("--public", "false"))
    try:
        p = net.run("batch", "--peer", h["dial"], "--", "true", ok=False)
        assert p.returncode != 0 and "allow list" in p.stdout, p.stdout
    finally:
        stop(h["proc"])


@check("a host that drops a job is free, and another takes it over")
def t_failover(net):
    e = net.env
    net.host2 = net.host2 or net.make_host("host2", "rig2", hourly="54", gpus="RTX 5080:16384x1")
    until("both hosts", lambda: len(e.cmd("client", "search", "--wait", "3", json_out=True).data) >= 2, 40)
    before = balance(e, "client")
    log = open(e.base / "failover.json", "w")
    err = open(e.base / "failover.err", "w")
    # Cheapest first puts it on `rig`, which then drops it.
    p = subprocess.Popen(
        [e.bin, "--home", str(e.home("client")), "--json", "run", "batch", "--yes", "--wait", "3", "--sort", "cheapest",
         "--out", str(e.base / "out-failover"), "--", "sleep", "8"],
        env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=log, stderr=err)
    PROCS.append(p)
    def on_first():
        return next((j["job"] for j in e.cmd("host", "host", "jobs", json_out=True).data if j["state"] == "running"), None)
    try:
        job = until("the job on rig", on_first, 60)
        e.cmd("host", "host", "cancel", job)
        p.wait(90)
    finally:
        log.close()
        err.close()
    o = json.loads((e.base / "failover.json").read_text())
    assert state_of(o) == "succeeded" and o["host"] == net.host2["id"], (o, (e.base / "failover.err").read_text())
    until("only the second host's bill", lambda: before - balance(e, "client") == int(o["due"]), 30)
    return "moved to rig2; rig's deposit returned"


def start_job(net, tag, seconds, *extra):
    e = net.env
    log = open(e.base / f"{tag}.json", "w")
    p = subprocess.Popen(
        [e.bin, "--home", str(e.home("client")), "--json", "run", "batch", "--yes", "--wait", "3", *extra,
         "--out", str(e.base / f"out-{tag}"), "--", "sh", "-c", f"sleep {seconds}; echo kept > $FRACT_OUTPUT_DIR/out.txt"],
        env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.DEVNULL)
    PROCS.append(p)
    def running():
        return next((j["job"] for j in e.cmd("host", "host", "jobs", json_out=True).data if j["state"] == "running"), None)
    return p, log, until("the job to run", running, 60)


@check("a client that dies mid-job can attach and collect")
def t_attach(net):
    e = net.env
    before = balance(e, "client")
    p, log, job = start_job(net, "attach", 8, "--provider", "rig")
    p.kill()
    p.wait(10)
    log.close()
    o = e.cmd("client", "attach", job, "--out", e.base / "out-attached", json_out=True, timeout=120).data
    assert state_of(o) == "succeeded" and o["settlement_verified"], o
    assert (e.base / "out-attached" / "out.txt").read_text() == "kept\n"
    until("the unused deposit", lambda: before - balance(e, "client") == int(o["due"]), 30)
    return "resumed, paid and downloaded"


@check("a host that restarts mid-job charges nothing")
def t_restart(net):
    e = net.env
    before = balance(e, "client")
    p, log, job = start_job(net, "restart", 30, "--provider", "rig", "--retry", "0")
    net.host["proc"].kill()
    net.host["proc"].wait(10)
    net.start_host(net.host)
    p.wait(150)
    log.close()
    o = json.loads((e.base / "restart.json").read_text())
    assert state_of(o) == "failed" and int(o["due"]) == 0, o
    until("the whole deposit back", lambda: balance(e, "client") == before, 30)
    return "deposit returned after the restart"


@check("auto-adjust freezes a fiat price in a coin and restores it")
def t_auto_adjust(net):
    e = net.env
    env = {**e.env, **net.host["sim"]}
    e.cmd("host", "host", "configure", "--rate", "MOCK/AUD=2", env=env)
    e.cmd("host", "host", "gpu", "0", "price", "--hourly", "10", "--denomination", "AUD", env=env)
    def shown():
        return e.cmd("host", "host", "gpu", "0", "show", env=env, json_out=True).data["pricing"]
    e.cmd("host", "host", "gpu", "0", "auto-adjust", "disable", "--asset", "MOCK", env=env)
    frozen = shown()
    assert frozen["denomination"] == "MOCK" and float(frozen["hourly"]) == 5, frozen
    e.cmd("host", "host", "gpu", "0", "auto-adjust", "enable", "--reference", "AUD", env=env)
    back = shown()
    assert back["denomination"] == "AUD" and float(back["hourly"]) == 10, back


@check("cached peers keep discovery working without the bootstrap node")
def t_bootstrap_loss(net):
    stop(net.boot)
    offers = until("an offer without the bootstrap node",
                   lambda: net.env.cmd("client", "search", "--wait", "4", json_out=True).data, 40)
    assert any(o["ad"]["name"] == "rig" for o in offers), offers
    o = net.run("batch", "--", "true", wait="4").data
    assert state_of(o) == "succeeded", o
    return "search, run and settlement with no bootstrap node"


@check("reading back jobs, logs, history and earnings")
def t_reading(net):
    e = net.env
    jobs = e.cmd("client", "jobs", json_out=True).data
    assert any(j["job"] == net.python_job and j["settled"] for j in jobs), jobs
    assert "computing" in e.cmd("client", "logs", net.python_job).stdout
    history = e.cmd("client", "wallet", "history", json_out=True).data
    assert any(h["direction"] == "sent" for h in history)
    earnings = e.cmd("host", "host", "earnings", json_out=True).data
    assert int(earnings[0]["totals"]["settled"]) > 0, earnings
    env = {**e.env, **net.host["sim"]}
    assert e.cmd("host", "host", "pricing", env=env, json_out=True).data
    assert e.cmd("host", "host", "payments", json_out=True).data
    e.cmd("client", "rate", net.python_job, "good")
    p = e.cmd("client", "refund", net.python_job, ok=False)
    assert p.returncode != 0 and "expires" in p.stderr + p.stdout, (p.stdout, p.stderr)


@check("another client sees the rating")
def t_ratings(net):
    net.make_client("client2")
    def rated():
        offers = net.env.cmd("client2", "search", "--wait", "3", json_out=True).data
        return next((o["others"] for o in offers if o["ad"]["name"] == "rig" and o["others"]["good"]), None)
    others = until("the rating", rated, 40)
    assert others == {"good": 1, "bad": 0}, others


@check("inference session on a host's model")
def t_inference(net):
    a = net.args
    if not a.ollama_url:
        return "skipped: pass --ollama-url and --model"
    h = net.make_host("llm", "llm-rig", hourly="1", gpus="RTX 4080:16384x1",
                      extra=("--model", a.model, "--ollama-url", a.ollama_url, "--public", "false", "--allow-client", net.client_id))
    try:
        o = net.run("ollama", "--model", a.model, "--prompt", "Name one colour.", "--max-tokens", "12",
                    "--peer", h["dial"], "--out", net.env.base / "out-llm").data
        assert state_of(o) == "succeeded", o
        text = next(Path(f) for f in o["files"] if f.endswith("response.txt"))
        text = text if text.is_absolute() else net.env.base / text
        assert text.read_text().strip()

        port = free_port()
        e = net.env
        log = open(e.base / "serve.log", "w")
        srv = subprocess.Popen(
            [e.bin, "--home", str(e.home("client")), "run", "ollama", "--model", a.model, "--serve", f"127.0.0.1:{port}",
             "--yes", "--wait", "2", "--peer", h["dial"], "--out", str(e.base / "out-serve")],
            env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        PROCS.append(srv)
        def ask(headers=None):
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/api/generate",
                json.dumps({"model": a.model, "prompt": "Name one animal."}).encode(), headers or {})
            with urllib.request.urlopen(req, timeout=60) as r:
                return json.load(r)
        answer = until("the local endpoint", ask, 90)
        assert answer["done"] and answer["response"], answer
        try:
            ask({"Origin": "http://evil.example"})
            raise RuntimeError("a browser request was served")
        except (urllib.error.URLError, ConnectionError, http.client.HTTPException):
            pass
        srv.send_signal(signal.SIGINT)
        srv.wait(60)
        log.close()
        assert srv.returncode == 0, (e.base / "serve.log").read_text()[-600:]

        # A fixed price for a session is used as it goes, so all of it is owed.
        e.cmd("llm", "host", "gpu", "0", "price", "--fixed-job", "2", "--denomination", "MOCK", env={**e.env, **h["sim"]})
        before = balance(e, "client")
        log = open(e.base / "fixed.json", "w")
        ses = subprocess.Popen(
            [e.bin, "--home", str(e.home("client")), "--json", "run", "ollama", "--model", a.model,
             "--serve", f"127.0.0.1:{port}", "--yes", "--wait", "2", "--peer", h["dial"], "--out", str(e.base / "out-fixed")],
            env=e.env, cwd=e.base, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.DEVNULL)
        PROCS.append(ses)
        assert until("the fixed-price session", ask, 90)["response"]
        ses.send_signal(signal.SIGINT)
        ses.wait(60)
        log.close()
        until("the whole fixed price", lambda: before - balance(e, "client") == 2_000_000, 30)
        return f"{a.model} answered {text.read_text().strip()[:40]!r}"
    finally:
        stop(h["proc"])


@check("processes stop on request")
def t_shutdown(net):
    e = net.env
    e.cmd("host", "host", "stop")
    net.host["proc"].wait(20)
    e.cmd("host", "host", "start", "--detach", env={**e.env, **net.host["sim"]})
    s = e.cmd("host", "host", "status", json_out=True).data
    assert "peer_id" in s, s
    e.cmd("host", "host", "stop")
    until("the detached host to stop",
          lambda: e.cmd("host", "host", "status", json_out=True).data.get("running") is False, 20)
    slow = [p.args[3:] for p in PROCS if not stop(p, 10)]
    assert not slow, f"needed SIGKILL: {slow}"


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bin", default=str(ROOT / "target/debug/fract"))
    ap.add_argument("--dir", default=None, help="where to create the scratch directory")
    ap.add_argument("--keep", action="store_true", help="keep the scratch directory")
    ap.add_argument("--only", help="run scenarios whose function name contains this")
    ap.add_argument("--ollama-url")
    ap.add_argument("--model", default="smollm:135m")
    args = ap.parse_args()

    env = Env(args)
    atexit.register(cleanup)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    net = Net(env, args)
    scenarios = [t_search, t_security, t_gpu_config, t_python, t_batch, t_isolation, t_cancel, t_budget, t_fiat,
                 t_private, t_refused, t_approval, t_blender, t_failover, t_reading, t_ratings, t_attach, t_restart, t_auto_adjust, t_bootstrap_loss, t_inference, t_shutdown]
    for t, name in zip(scenarios, [n for n in (
            "search", "security", "gpu_config", "python", "batch", "isolation", "cancel", "budget", "fiat", "private",
            "refused", "approval", "blender", "failover", "reading", "ratings", "attach", "restart", "auto_adjust", "bootstrap_loss", "inference", "shutdown")]):
        if args.only and args.only not in name:
            continue
        t(net)
    cleanup()

    failed = [r for r in RESULTS if r[1] == "FAIL"]
    skipped = sum(r[1] == "skip" for r in RESULTS)
    print(f"\n{len(RESULTS) - len(failed) - skipped} passed, {len(failed)} failed, {skipped} skipped")
    if args.keep or failed:
        print(f"state kept in {env.base}")
    else:
        shutil.rmtree(env.base, ignore_errors=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
