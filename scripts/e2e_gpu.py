#!/usr/bin/env python3
"""Paid jobs on this machine's real NVIDIA GPU, measured with nvidia-smi.

    python3 scripts/e2e_gpu.py --blender-path ~/blender/blender \
        --ollama-url http://127.0.0.1:11555 --model qwen2.5:1.5b

The host always runs here. The client runs here too, or on another machine:

Containers have no Blender image here, so run them with
    --sandbox podman --only cuda,cancel,timeout,host_stop

    ... --listen-ip <this machine's LAN address> \
        --client-ssh "ssh my-other-box" --client-bin <fract built for it>

A remote client reaches the host over the network and the mock chain through an
SSH tunnel. Mock money only. Everything started here is stopped at the end.
Nothing uses a simulated GPU, and a check fails if a job does not show up on
the physical card as a process of its own.
"""

import argparse
import atexit
import json
import os
import shlex
import signal
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

from e2e import PROCS, RESULTS, ROOT, Env, balance, check, cleanup, free_port, state_of, stop, until

CUDA_JOB = ROOT / "scripts/gpu/cuda_job.py"


def smi(*args):
    return subprocess.run(["nvidia-smi", *args], capture_output=True, text=True, timeout=30).stdout


def gpu_memory():
    return int(smi("--query-gpu=memory.used", "--format=csv,noheader,nounits").split()[0])


def descendants(root):
    parents = {}
    for stat in Path("/proc").glob("[0-9]*/stat"):
        try:
            parents[int(stat.parent.name)] = int(stat.read_text().rsplit(")", 1)[1].split()[1])
        except (OSError, IndexError, ValueError):
            continue
    found, frontier = set(), {root}
    while frontier:
        frontier = {pid for pid, parent in parents.items() if parent in frontier} - found
        found |= frontier
    return found


def in_container(pid):
    try:
        return "libpod" in Path(f"/proc/{pid}/cgroup").read_text()
    except OSError:
        return False


class Sampler(threading.Thread):
    """Records the card, and which processes hold memory on it, several times a second."""

    def __init__(self, ours):
        super().__init__(daemon=True)
        self.ours, self.samples, self.done = ours, [], threading.Event()

    def run(self):
        while not self.done.is_set():
            util, mem = smi("--query-gpu=utilization.gpu,memory.used", "--format=csv,noheader,nounits").split(",")
            procs = {}
            header = None
            for line in smi("pmon", "-c", "1", "-s", "um").splitlines():
                cells = line.split()
                if line.startswith("# gpu"):
                    header = cells[1:]
                elif header and not line.startswith("#") and len(cells) >= len(header):
                    row = dict(zip(header, cells))
                    if row["pid"].isdigit() and self.ours(int(row["pid"])):
                        number = lambda v: int(v) if v.isdigit() else 0
                        procs[int(row["pid"])] = (number(row["fb"]), number(row["sm"]))
            self.samples.append((time.time(), int(util), int(mem), procs))
            self.done.wait(0.2)

    def window(self, start, end):
        """What the job's own processes did between two times."""
        during = [s for s in self.samples if start <= s[0] <= end]
        on_gpu = [s for s in during if s[3]]
        if not on_gpu:
            return {"on_gpu_samples": 0}
        return {
            "on_gpu_samples": len(on_gpu),
            "on_gpu_secs": round(on_gpu[-1][0] - on_gpu[0][0], 1),
            "util_mean": round(statistics.mean(s[1] for s in on_gpu)),
            "util_peak": max(s[1] for s in on_gpu),
            "job_sm_peak": max(p[1] for s in on_gpu for p in s[3].values()),
            "job_vram_peak_mib": max(sum(p[0] for p in s[3].values()) for s in on_gpu),
            "card_vram_peak_mib": max(s[2] for s in during),
        }


class Client:
    """The renting side, on this machine or over SSH."""

    def __init__(self, env, args):
        self.env = env
        self.ssh = shlex.split(args.client_ssh) if args.client_ssh else None
        if self.ssh:
            self.dir = self.remote("mktemp -d -p \"$HOME\" fract-gpu-XXXXXX").stdout.strip()
            assert "/fract-gpu-" in self.dir, self.dir
            self.scp(args.client_bin, "fract")
            self.remote(f"chmod +x {self.dir}/fract")

    def remote(self, command, timeout=120, ok=True):
        p = subprocess.run([*self.ssh, command], capture_output=True, text=True, timeout=timeout)
        if ok and p.returncode != 0:
            raise AssertionError(f"ssh failed ({p.returncode}): {command}\n{p.stderr}")
        return p

    def scp(self, local, name):
        *options, host = self.ssh[1:]
        subprocess.run(["scp", "-q", *options, str(local), f"{host}:{self.dir}/{name}"], check=True, timeout=300)

    def argv(self, args):
        args = [str(a) for a in args]
        if not self.ssh:
            return [self.env.bin, "--home", str(self.env.home("client")), *args]
        # Capped, so a busy machine is not disturbed.
        run = "systemd-run --user --scope -q -p MemoryMax=512M -p CPUQuota=200% ./fract --home home "
        return [*self.ssh, f"cd {self.dir} && FRACT_PASSPHRASE=e2e-passphrase NO_COLOR=1 FRACT_LOG=warn "
                           f"exec {run}{shlex.join(args)}"]

    def cmd(self, *args, ok=True, timeout=240, json_out=True):
        p = subprocess.run(self.argv((["--json"] if json_out else []) + list(args)), env=self.env.env,
                           cwd=self.env.base, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout)
        if ok and p.returncode != 0:
            raise AssertionError(f"client {args} failed ({p.returncode})\n{p.stdout}\n{p.stderr}")
        p.data = json.loads(p.stdout) if json_out and p.stdout.strip() else None
        return p

    def popen(self, *args, log):
        p = subprocess.Popen(self.argv(["--json", *args]), env=self.env.env, cwd=self.env.base,
                             stdin=subprocess.DEVNULL, stdout=open(log, "w"), stderr=subprocess.STDOUT)
        PROCS.append(p)
        return p

    def push(self, path):
        if not self.ssh:
            return str(path)
        self.scp(path, path.name)
        return path.name

    def read(self, path):
        if not self.ssh:
            path = Path(path)
            return (path if path.is_absolute() else self.env.base / path).read_bytes()
        p = subprocess.run([*self.ssh, f"cd {self.dir} && cat {shlex.quote(path)}"], capture_output=True, timeout=120)
        assert p.returncode == 0, p.stderr
        return p.stdout

    def balance(self):
        return int(self.cmd("wallet", "balance").data[0]["balance"])

    def close(self):
        if self.ssh and "/fract-gpu-" in getattr(self, "dir", ""):
            self.remote(f"rm -rf {shlex.quote(self.dir)}", ok=False)


class Rig:
    def __init__(self, env, args):
        self.env, self.args = env, args
        self.report = {}
        chain_port, port = free_port(), free_port()
        url = f"tcp://127.0.0.1:{chain_port}"
        env.spawn("chain", "dev", "mockchain", "--listen", f"127.0.0.1:{chain_port}")
        until("mock chain", lambda: "Mock chain on" in env.log("chain"))

        self.client = Client(env, args)
        if self.client.ssh:
            tunnel = subprocess.Popen([*self.client.ssh[:-1], "-N", "-o", "ExitOnForwardFailure=yes",
                                       "-R", f"{chain_port}:127.0.0.1:{chain_port}", self.client.ssh[-1]])
            PROCS.append(tunnel)
            time.sleep(3)
            assert tunnel.poll() is None, "could not tunnel the mock chain to the client"

        env.cmd("host", "init", "--name", "gpu-rig")
        env.cmd("host", "dev", "mock-wallet", "--rpc", url, "--fund", "1")
        configure = ["host", "configure", "--name", "gpu-rig", "--hourly", "3.6", "--cpu-hourly", "3.6",
                     "--denomination", "MOCK", "--listen", f"/ip4/{args.listen_ip}/tcp/{port}",
                     "--mdns", str(bool(self.client.ssh)).lower(),
                     # Anyone on the network can see the host, so nobody runs without approval.
                     "--manual-approval", str(bool(self.client.ssh)).lower()]
        if args.blender_path:
            configure += ["--blender-path", args.blender_path]
        if args.ollama_url:
            configure += ["--model", args.model, "--ollama-url", args.ollama_url]
        # The test client is not known in advance. A remote run is still protected
        # by manual approval.
        configure += ["--sandbox", args.sandbox, "--public-gpu", "true"]
        if args.sandbox != "bwrap":
            configure += ["--python-image", args.image]
        env.cmd("host", *configure)
        config = env.home("host") / "host.toml"
        # Lower than what the big jobs allocate: a job counted as "the owner" would pause itself.
        config.write_text(config.read_text().replace("[safety]\n", "[safety]\nmax_foreign_gpu_memory_mb = 2000\n"))
        self.config = config
        self.dial = f"/ip4/{args.listen_ip}/tcp/{port}"
        self.start_host()
        self.dial += f"/p2p/{self.host_id}"

        self.client_id = self.client.cmd("init").data["client_id"]
        self.client.cmd("dev", "mock-wallet", "--rpc", url, "--fund", "100", json_out=False)
        self.peer = []
        if self.client.ssh:
            threading.Thread(target=self.approve, daemon=True).start()

        self.sampler = Sampler(self.is_job_process)
        self.sampler.start()

    def is_job_process(self, pid):
        """Belongs to a job of ours: under the host or the inference server, or in a container."""
        if self.args.sandbox == "podman" and in_container(pid):
            return True
        return any(pid in descendants(root) for root in [self.host.pid, *self.args.gpu_server_pid])

    def start_host(self):
        self.host = self.env.spawn("host", "host", "start")

        def ready():
            assert self.host.poll() is None, f"host exited: {self.env.log('host')[-800:]}"
            return self.env.cmd("host", "host", "status", json_out=True).data.get("peer_id")

        self.host_id = until("the host", ready)

    def approve(self):
        """Approve jobs from our own client only."""
        seen = set()
        while self.host.poll() is None or not self.sampler.done.is_set():
            time.sleep(0.5)
            try:
                for job in self.env.cmd("host", "host", "jobs", json_out=True).data:
                    if job["state"] == "pending approval" and job["client"] == self.client_id and job["job"] not in seen:
                        seen.add(job["job"])
                        self.env.cmd("host", "host", "approve", job["job"])
            except (AssertionError, json.JSONDecodeError, subprocess.TimeoutExpired, TypeError):
                continue

    def run(self, verb, *rest, ok=True, timeout=600):
        return self.client.cmd("run", verb, "--yes", "--wait", "4", "--gpus", "1", *self.peer, *rest,
                               ok=ok, timeout=timeout)

    def measured(self, name, fn):
        """Run one job and attribute what the card did during it."""
        earned = balance(self.env, "host")
        paid = self.client.balance()
        started = time.time()
        outcome = fn()
        ended = time.time()
        stats = self.sampler.window(started, ended)
        stats.update(wall_secs=round(ended - started, 1), billed_secs=outcome.get("billable_secs"))
        until("the payment to arrive", lambda: paid - self.client.balance() == balance(self.env, "host") - earned, 60)
        stats["paid_micro_mock"] = paid - self.client.balance()
        self.report[name] = stats
        print(f"      {name}: {json.dumps(stats)}", flush=True)
        return stats

    def log_of(self, job):
        return self.client.cmd("logs", job, json_out=False).stdout

    def card_is_free(self):
        """No process of the host's jobs still holds memory."""
        last = self.sampler.samples[-1]
        jobs = [p for p in last[3] if self.args.sandbox == "podman" or p in descendants(self.host.pid)]
        if self.args.sandbox == "podman":
            left = subprocess.run(["podman", "ps", "-aq", "--filter", "name=fract"], capture_output=True,
                                  text=True, timeout=30).stdout.split()
            jobs += left
        return time.time() - last[0] < 5 and not jobs


@check("the real card is advertised and found over the network")
def t_search(rig):
    def offer():
        for o in rig.client.cmd("search", "--wait", "4", *rig.peer).data or []:
            if o["ad"]["name"] == "gpu-rig":
                return o
    try:
        found = until("discovery", offer, 45 if rig.client.ssh else 1)
        how = "found by local network discovery"
    except AssertionError:
        rig.peer = ["--peer", rig.dial]
        found = until("the host by address", offer, 60)
        how = "found by address" if rig.client.ssh else "asked by address"
    models = [g["model"] for g in found["ad"]["gpus"]]
    name = smi("--query-gpu=name", "--format=csv,noheader").strip()
    assert models == [name], (models, name)
    return f"{models[0]}, {how}"


@check("CUDA job on the GPU: output verified, paid for")
def t_cuda(rig):
    script = rig.client.push(CUDA_JOB)

    def job():
        o = rig.run("python", script, "--out", "out-cuda", "--max-duration", "5m",
                    "--", "--seconds", "20", "--vram-mib", "3000").data
        assert state_of(o) == "succeeded", o
        result = json.loads(rig.client.read(next(f for f in o["files"] if f.endswith("cuda_result.json"))))
        assert result["verified"] and "NVIDIA" in result["device"], result
        assert o["settlement_verified"] and int(o["due"]) <= int(o["ceiling"]), o
        rig.report["cuda_result"] = result
        return o

    s = rig.measured("cuda", job)
    assert s["on_gpu_samples"] and s["job_vram_peak_mib"] >= 3000 and s["util_peak"] >= 90, s
    assert 19 <= s["billed_secs"] <= 40, s
    return f"{s['job_vram_peak_mib']} MiB, {s['util_mean']}% mean, billed {s['billed_secs']}s"


@check("verify: the card computes correctly and matches what was advertised")
def t_verify(rig):
    p = rig.client.cmd("verify", "--yes", "--wait", "5", "--alloc-mib", "2048", *rig.peer)
    r = p.data
    assert r["passed"] and r["computation_correct"], r
    rig.report["verify"] = r
    return f"{r['reported_model']}, {r['giga_iterations_per_second']} G iterations/s"


SCENE = """
import bpy, math, sys
out, engine = sys.argv[-2], sys.argv[-1]
bpy.ops.wm.read_factory_settings(use_empty=True)
scene = bpy.context.scene
def material(name, color, rough, metal=0.0, glass=0.0):
    m = bpy.data.materials.new(name); m.use_nodes = True
    b = next(n for n in m.node_tree.nodes if n.type == "BSDF_PRINCIPLED")
    b.inputs["Base Color"].default_value = (*color, 1); b.inputs["Roughness"].default_value = rough
    b.inputs["Metallic"].default_value = metal; b.inputs["Transmission Weight"].default_value = glass
    return m
def add(mat):
    bpy.context.object.data.materials.append(mat)
    for p in bpy.context.object.data.polygons: p.use_smooth = True
bpy.ops.mesh.primitive_plane_add(size=30); add(material("floor", (0.5, 0.5, 0.5), 0.4))
bpy.ops.mesh.primitive_monkey_add(location=(0, 0, 1.2)); o = bpy.context.object
o.modifiers.new("s", "SUBSURF").render_levels = 3; add(material("red", (0.8, 0.2, 0.05), 0.25))
bpy.ops.mesh.primitive_uv_sphere_add(location=(-2.3, 0, 1), segments=64); add(material("glass", (1, 1, 1), 0.02, glass=1.0))
bpy.ops.mesh.primitive_uv_sphere_add(location=(2.3, 0, 1), segments=64); add(material("metal", (0.7, 0.7, 0.75), 0.08, 1.0))
cam = bpy.data.objects.new("c", bpy.data.cameras.new("c")); scene.collection.objects.link(cam)
cam.location = (0, -8, 3.2); cam.rotation_euler = (math.radians(76), 0, 0); scene.camera = cam
light = bpy.data.lights.new("a", "AREA"); light.energy = 500; light.size = 3
lo = bpy.data.objects.new("a", light); scene.collection.objects.link(lo); lo.location = (2, -2, 5)
scene.world = bpy.data.worlds.new("w"); scene.world.color = (0.05, 0.06, 0.08)
if engine == "cycles":
    scene.render.engine = "CYCLES"; scene.render.resolution_x, scene.render.resolution_y = 960, 540
    c = scene.cycles; c.samples = 1024; c.use_adaptive_sampling = False; c.use_denoising = False
else:
    scene.render.engine = "BLENDER_EEVEE"; scene.render.resolution_x, scene.render.resolution_y = 1920, 1080
    scene.eevee.taa_render_samples = 512
bpy.ops.wm.save_as_mainfile(filepath=out)
"""


def make_scene(rig, engine):
    script = rig.env.base / "scene.py"
    script.write_text(SCENE)
    blend = rig.env.base / f"{engine}.blend"
    subprocess.run([rig.args.blender_path or "blender", "-b", "--factory-startup", "--python-exit-code", "1",
                    "--python", str(script), "--", str(blend), engine], check=True, capture_output=True, timeout=200)
    return blend


def render(rig, engine, frames, expect):
    scene = rig.client.push(make_scene(rig, engine))

    def job():
        o = rig.run("blender", scene, "--frames", frames, "--engine", engine, "--out", f"out-{engine}",
                    "--max-duration", "8m").data
        o = o[0] if isinstance(o, list) else o
        assert state_of(o) == "succeeded", o
        images = [f for f in o["files"] if f.endswith(".png")]
        assert images and all(rig.client.read(f)[:8] == b"\x89PNG\r\n\x1a\n" for f in images), o["files"]
        log = rig.log_of(o["job"])
        line = next((l for l in log.splitlines() if l.startswith("FRACT: rendering on")), "")
        assert expect in line, log[-1500:]
        rig.report[f"{engine}_device"] = line
        (rig.env.base / f"{engine}.png").write_bytes(rig.client.read(images[0]))
        return o

    s = rig.measured(engine, job)
    assert s["on_gpu_samples"] and s["job_vram_peak_mib"] > 100, s
    return s


@check("Cycles render on the GPU")
def t_cycles(rig):
    s = render(rig, "cycles", "1", "OPTIX ['NVIDIA")
    assert s["util_peak"] >= 90, s
    return f"{s['job_vram_peak_mib']} MiB, {s['util_mean']}% mean, billed {s['billed_secs']}s"


@check("EEVEE render on the GPU")
def t_eevee(rig):
    s = render(rig, "eevee", "1-4", "NVIDIA GeForce")
    return f"{s['job_vram_peak_mib']} MiB, {s['util_peak']}% peak, billed {s['billed_secs']}s"


@check("inference on the GPU, model unloaded afterwards")
def t_inference(rig):
    if not rig.args.ollama_url:
        return "skipped: pass --ollama-url and --model"

    def job():
        o = rig.run("ollama", "--model", rig.args.model, "--prompt", "Write 300 words about how rivers form.",
                    "--max-tokens", "500", "--out", "out-llm", "--max-duration", "5m").data
        assert state_of(o) == "succeeded", o
        reply = rig.client.read(next(f for f in o["files"] if f.endswith("response.txt"))).decode()
        assert len(reply.split()) > 50, reply
        rig.report["inference_words"] = len(reply.split())
        return o

    s = rig.measured("inference", job)
    assert s["on_gpu_samples"] and s["job_vram_peak_mib"] > 500, s

    def unloaded():
        import urllib.request
        with urllib.request.urlopen(f"{rig.args.ollama_url}/api/ps", timeout=10) as r:
            return not json.load(r)["models"]

    until("the model to leave the GPU", unloaded, 10)
    return f"{s['job_vram_peak_mib']} MiB, {s['util_peak']}% peak"


def long_job(rig, log, *extra):
    script = rig.client.push(CUDA_JOB)
    before = gpu_memory()
    p = rig.client.popen("run", "python", script, "--yes", "--wait", "4", "--gpus", "1", *rig.peer,
                         "--out", "out-long", *extra, "--", "--seconds", "300", "--vram-mib", "4000", log=log)

    def on_gpu():
        assert p.poll() is None, Path(log).read_text()[-1500:]
        s = rig.sampler.samples[-1]
        return any(fb >= 4000 for fb, _ in s[3].values())

    until("the job to be on the GPU", on_gpu, 90)
    return p, before


def released(rig, before):
    started = time.time()
    until("the GPU memory to be released", lambda: rig.card_is_free() and gpu_memory() < before + 400, 30)
    return round(time.time() - started, 1)


def running_job(rig):
    return next(j["job"] for j in rig.env.cmd("host", "host", "jobs", json_out=True).data
                if j["state"] == "running")


@check("cancel frees the GPU and charges only for time used")
def t_cancel(rig):
    paid = rig.client.balance()
    p, before = long_job(rig, rig.env.base / "cancel.log", "--max-duration", "10m")
    time.sleep(5)
    job = running_job(rig)
    at = time.time()
    rig.client.cmd("cancel", job)
    freed = released(rig, before)
    p.wait(90)
    record = next(j for j in rig.env.cmd("host", "host", "jobs", json_out=True).data if j["job"] == job)
    assert record["state"].startswith("cancelled"), record
    until("the unused deposit", lambda: paid - rig.client.balance() == int(record["due"]), 60)
    work = rig.env.home("host") / "host"
    rig.report["cancel"] = {"gpu_free_secs": round(time.time() - at, 1), "release_wait_secs": freed,
                            "due_micro_mock": int(record["due"])}
    assert int(record["due"]) < 60 * 1000, record
    return f"memory back in {freed}s, charged {int(record['due']) / 1e6} MOCK of a 0.6 ceiling"


@check("the time limit stops a GPU job and frees the card")
def t_timeout(rig):
    p, before = long_job(rig, rig.env.base / "limit.log", "--max-duration", "25s")
    p.wait(150)
    released(rig, before)
    record = rig.env.cmd("host", "host", "jobs", json_out=True).data
    last = [j for j in record if "maximum duration" in j["state"]]
    assert p.returncode != 0 and last, (Path(rig.env.base / "limit.log").read_text()[-800:], record)
    return last[-1]["state"]


@check("a render that cannot use the GPU is refused and free")
def t_no_fallback(rig):
    cpu_only = "/usr/bin/blender"
    if not rig.args.blender_path or not Path(cpu_only).exists():
        return "skipped: needs --blender-path and a CPU-only system Blender"
    scene = rig.client.push(make_scene(rig, "cycles"))
    stop(rig.host)
    good = rig.config.read_text()
    rig.config.write_text("\n".join(l for l in good.splitlines() if not l.startswith("blender_path")))
    try:
        rig.start_host()
        paid = rig.client.balance()
        p = rig.run("blender", scene, "--frames", "1", "--engine", "cycles", "--out", "out-refused",
                    "--retry", "0", "--max-duration", "5m", ok=False)
        assert p.returncode != 0 and "could not use the rented GPU" in p.stdout + p.stderr, (p.stdout, p.stderr)
        until("the deposit back", lambda: rig.client.balance() == paid, 60)
    finally:
        stop(rig.host)
        rig.config.write_text(good)
        rig.start_host()
    return "host error, nothing charged"


@check("stopping the host kills the job and frees the card")
def t_host_stop(rig):
    paid = rig.client.balance()
    p, before = long_job(rig, rig.env.base / "stop.log", "--max-duration", "10m", "--retry", "0")
    started = time.time()
    stopping = subprocess.Popen([rig.env.bin, "--home", str(rig.env.home("host")), "host", "stop"],
                                env=rig.env.env, stdout=subprocess.DEVNULL)
    PROCS.append(stopping)
    released(rig, before)
    p.wait(60)
    told = round(time.time() - started, 1)
    stopping.wait(30)
    output = Path(rig.env.base / "stop.log").read_text()
    assert p.returncode != 0 and "cancelled" in output, output[-800:]
    rig.host.wait(30)
    rig.start_host()
    until("the deposit back", lambda: rig.client.balance() == paid, 90)
    rig.report["host_stop_client_told_secs"] = told
    return f"memory released, client finished {told}s after the stop, nothing charged"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", default=str(ROOT / "target/release/fract"))
    ap.add_argument("--dir", default=None, help="where to create the scratch directory")
    ap.add_argument("--sandbox", default="bwrap", choices=["bwrap", "podman"])
    ap.add_argument("--image", default="docker.io/library/python:3.13-slim",
                    help="image for Python jobs in containers (already pulled)")
    ap.add_argument("--blender-path", help="a Blender whose Cycles can use the GPU")
    ap.add_argument("--ollama-url")
    ap.add_argument("--model", default="qwen2.5:1.5b")
    ap.add_argument("--gpu-server-pid", type=int, action="append", default=[],
                    help="the inference server's process id, to attribute its GPU memory")
    ap.add_argument("--listen-ip", default="127.0.0.1")
    ap.add_argument("--client-ssh", help='e.g. "ssh my-other-box"')
    ap.add_argument("--client-bin", help="fract built for the client machine")
    ap.add_argument("--only", help="run checks whose function name contains one of these, comma separated")
    ap.add_argument("--report", help="write measurements here as JSON")
    args = ap.parse_args()

    env = Env(args)
    atexit.register(cleanup)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    baseline = gpu_memory()
    rig = Rig(env, args)
    try:
        checks = dict(search=t_search, verify=t_verify, cuda=t_cuda, cycles=t_cycles, eevee=t_eevee, inference=t_inference,
                      cancel=t_cancel, timeout=t_timeout, no_fallback=t_no_fallback, host_stop=t_host_stop)
        # The search always runs: it settles how the client reaches the host.
        wanted = set(args.only.split(",")) | {"search"} if args.only else set(checks)
        for name, run_check in checks.items():
            if name in wanted:
                run_check(rig)
    finally:
        rig.sampler.done.set()
        cleanup()
        rig.client.close()
    rig.report.update(baseline_vram_mib=baseline, vram_after_mib=gpu_memory(),
                      results=[{"check": n, "status": s, "note": note} for n, s, note, _ in RESULTS])
    if args.report:
        Path(args.report).write_text(json.dumps(rig.report, indent=2))

    failed = [r for r in RESULTS if r[1] == "FAIL"]
    skipped = sum(r[1] == "skip" for r in RESULTS)
    print(f"\n{len(RESULTS) - len(failed) - skipped} passed, {len(failed)} failed, {skipped} skipped")
    print(f"card memory: {baseline} MiB before, {rig.report['vram_after_mib']} MiB after")
    if failed:
        print(f"state kept in {env.base}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
