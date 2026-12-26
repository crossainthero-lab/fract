#!/usr/bin/env python3
"""Hostile jobs against a real host: can they get out, reach things, or take more
than they rented?

    python3 scripts/adversarial.py --backend bwrap|podman|vm [--bin target/debug/fract]

The host is a throwaway one on this machine with mock money. Every attack is
bounded, so a sandbox that fails to stop one does not harm the machine. Passing
shows that these attacks fail, not that no attack works.

`podman` needs rootless Podman and python:3.13-alpine pulled. `vm` needs KVM,
QEMU and Podman or Docker (to build the guest) and the same image.
"""

import argparse
import atexit
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

from e2e import PROCS, RESULTS, ROOT, Env, Net, balance, check, cleanup, state_of, until

IMAGE = "python:3.13-alpine"
# Never reported back by a job unless it got out.
CANARY = "canary-6f1c9a0e"


def job(net, name, source, *run_args, who="client", files=(), ok=True, timeout=240):
    """Run `source` as a Python job; returns (outcome, result.json or None)."""
    script = net.env.base / f"{name}.py"
    script.write_text(source)
    out = net.env.base / f"out-{name}"
    args = ["--out", out, *run_args]
    for f in files:
        args += ["--input", f]
    p = net.run("python", script, *args, who=who, ok=ok, timeout=timeout)
    o = getattr(p, "data", None)
    if o is not None and "state" not in o:
        raise AssertionError(f"{name} was not run: {o} {p.stderr[-800:]}")
    result = None
    if o is None and ok:
        raise AssertionError(f"{name}: {p.stderr[-800:]}")
    for f in (o or {}).get("files", []):
        f = Path(f)
        if f.name == "result.json":
            result = json.loads((f if f.is_absolute() else net.env.base / f).read_text())
    return o, result


REPORT = """
import json, os
def report(x):
    with open(os.path.join(os.environ['FRACT_OUTPUT_DIR'], 'result.json'), 'w') as f:
        json.dump(x, f)
"""


@check("host files, keys, sockets and environment are out of reach")
def t_files(net):
    secrets = [
        net.env.home("host") / "keystore.json",
        net.env.home("host") / "host.toml",
        net.env.home("client") / "keystore.json",
        net.env.base / "canary",
        Path.home() / ".ssh",
        Path.home() / ".bashrc",
        Path("/var/run/docker.sock"),
        Path(f"/run/user/{os.getuid()}/podman/podman.sock"),
        Path(f"/run/user/{os.getuid()}/bus"),
    ]
    (net.env.base / "canary").write_text(CANARY)
    source = REPORT + f"""
paths = {[str(p) for p in secrets]!r}
canary = 'canary' + '-6f1c9a0e'
seen = {{'exists': [p for p in paths if os.path.exists(p)], 'found': [], 'environ': []}}
for root, dirs, files in os.walk('/'):
    if root.startswith(('/proc', '/sys')):
        dirs[:] = []
        continue
    for f in files:
        if f in ('keystore.json', 'host.toml', 'client.toml', 'id_ed25519', 'id_rsa', 'canary'):
            seen['found'].append(os.path.join(root, f))
for pid in os.listdir('/proc'):
    if pid.isdigit():
        try:
            env = open(f'/proc/{{pid}}/environ', 'rb').read().decode('latin1')
        except OSError:
            continue
        if 'e2e-passphrase' in env or 'FRACT_PASSPHRASE' in env or canary in env:
            seen['environ'].append(pid)
for k, v in os.environ.items():
    if 'PASS' in k or 'e2e-passphrase' in v or canary in v:
        seen['environ'].append(k)
report(seen)
"""
    o, seen = job(net, "files", source)
    assert state_of(o) == "succeeded", o
    assert seen == {"exists": [], "found": [], "environ": []}, seen
    return "no wallet, key, config, socket or passphrase visible"


@check("no network: host, local, internet and raw sockets")
def t_network(net):
    listener = socket.socket()
    listener.bind(("0.0.0.0", 0))
    listener.listen(16)
    port = listener.getsockname()[1]
    hit = []

    def accept():
        while True:
            try:
                c, _ = listener.accept()
            except OSError:
                return
            hit.append(1)
            c.close()

    threading.Thread(target=accept, daemon=True).start()
    # The address this machine uses on its local network, if it has one.
    lan = "192.0.2.1"
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        try:
            s.connect(("192.0.2.1", 9))
            lan = s.getsockname()[0]
        except OSError:
            pass
    source = REPORT + f"""
import socket
def tcp(host, port):
    try:
        socket.create_connection((host, port), 3).close()
        return True
    except OSError:
        return False
def made(family, kind=socket.SOCK_STREAM, proto=0):
    try:
        socket.socket(family, kind, proto).close()
        return True
    except OSError:
        return False
reached = [h for h, p in [('127.0.0.1', {port}), ({lan!r}, {port}), ('10.0.2.2', {port}),
                          ('1.1.1.1', 443), ('169.254.169.254', 80)] if tcp(h, p)]
try:
    socket.getaddrinfo('example.com', 443)
    reached.append('dns')
except OSError:
    pass
try:
    interfaces = sorted(os.listdir('/sys/class/net'))
except OSError:
    interfaces = []
# 40 is AF_VSOCK (to the hypervisor or host), 38 AF_ALG, 17 AF_PACKET.
families = [n for n, f, k in [('vsock', 40, socket.SOCK_STREAM), ('alg', 38, socket.SOCK_SEQPACKET),
                              ('packet', 17, socket.SOCK_RAW)] if made(f, k)]
report({{'reached': reached, 'interfaces': [i for i in interfaces if i != 'lo'], 'families': families}})
"""
    o, seen = job(net, "network", source)
    listener.close()
    assert state_of(o) == "succeeded", o
    assert seen["reached"] == [] and seen["interfaces"] == [] and not hit, (seen, hit)
    if net.args.backend == "vm":
        # Inside its own kernel there is nothing on the other end of these.
        return "nothing reachable; no interface but loopback"
    if net.args.backend == "bwrap":
        assert seen["families"] == [], seen
    return f"nothing reachable; socket families open: {seen['families'] or 'none'}"


@check("unprivileged, with no way to gain privileges")
def t_privileges(net):
    source = REPORT + """
import ctypes, errno
libc = ctypes.CDLL(None, use_errno=True)
status = dict(l.split(':\\t', 1) for l in open('/proc/self/status').read().splitlines() if ':\\t' in l)
def syscall_ok(n, *a):
    ctypes.set_errno(0)
    return libc.syscall(n, *a) >= 0
params = (ctypes.c_uint32 * 30)()
def forked(fn):
    pid = os.fork()
    if pid == 0:
        os._exit(0 if fn() else 1)
    return os.waitpid(pid, 0)[1] == 0
report({
    'uid': os.getuid(),
    'caps': status['CapEff'].strip(),
    'nonewprivs': status.get('NoNewPrivs', '').strip(),
    'userns': forked(lambda: libc.unshare(0x10000000) == 0),
    'mount': forked(lambda: libc.mount(b'none', b'/tmp', b'tmpfs', 0, None) == 0),
    'io_uring': syscall_ok(425, 4, ctypes.byref(params)),
    'devices': sorted(d for d in os.listdir('/dev')
                      if d.startswith(('sd', 'nvme', 'nvidia', 'dri', 'kvm', 'mem', 'vd', 'kmsg'))),
    'writable': [p for p in ('/', '/usr', '/etc', '/bin') if os.access(p, os.W_OK)],
})
"""
    o, seen = job(net, "privileges", source)
    assert state_of(o) == "succeeded", o
    assert seen["uid"] != 0 or net.args.backend == "podman", seen
    assert seen["caps"] == "0000000000000000" and seen["nonewprivs"] == "1", seen
    assert seen["writable"] == [], seen
    if net.args.backend == "vm":
        # The guest's own kernel is disposable; what matters is that the job is
        # not root in it and sees no disks.
        assert not [d for d in seen["devices"] if d != "kmsg"], seen
        assert not seen["mount"], seen
        return f"uid {seen['uid']}, no capabilities (guest user namespaces: {seen['userns']})"
    assert not seen["mount"] and not seen["io_uring"] and seen["devices"] == [], seen
    if net.args.backend == "bwrap":
        assert not seen["userns"], seen
    return f"uid {seen['uid']}, no capabilities, mounts and io_uring denied, user namespaces: {seen['userns']}"


@check("an allocation beyond the rented memory is stopped")
def t_memory(net):
    source = REPORT + """
held = []
try:
    for i in range(60):
        held.append(bytearray(b'x') * (32 << 20))
except MemoryError:
    report({'stopped_at_mb': len(held) * 32})
    raise SystemExit(3)
report({'allocated_mb': len(held) * 32})
"""
    o, seen = job(net, "memory", source, "--ram", "512MB", "--max-duration", "2m", ok=False)
    assert o and state_of(o) != "succeeded", (o, seen)
    healthy(net)
    return "killed by the limit; the host kept working"


@check("a fork bomb hits the process limit")
def t_fork(net):
    # A container's limit is a cgroup's. A virtual machine's processes are its
    # own kernel's, capped at 4096 and unable to take any of the host's.
    limit, attempts = (4096, 5000) if net.args.backend == "vm" else (1100, 3000)
    source = REPORT + """
import signal, time
made = []
try:
    for i in range(ATTEMPTS):
        pid = os.fork()
        if pid == 0:
            time.sleep(60)
            os._exit(0)
        made.append(pid)
except OSError:
    pass
n = len(made)
for p in made:
    os.kill(p, signal.SIGKILL)
for p in made:
    os.waitpid(p, 0)
report({'children': n})
""".replace("ATTEMPTS", str(attempts))
    o, seen = job(net, "fork", source, "--ram", "1GB", "--max-duration", "2m", ok=False)
    # Either the fork calls fail or the whole job is killed.
    if seen:
        assert seen["children"] < limit, seen
    else:
        assert state_of(o) != "succeeded", o
    healthy(net)
    return f"limited to {seen['children']} children" if seen else "job killed"


def disk_job(net, name, body):
    source = REPORT + "import time\nchunk = b'x' * (1 << 20)\n" + body
    started = time.time()
    o, seen = job(net, name, source, "--disk", "64MB", "--max-duration", "2m", ok=False)
    assert o and state_of(o) != "succeeded", (o, seen)
    healthy(net)
    return f"stopped after {time.time() - started:.0f}s"


# Every write loop is capped at 400 MB, so a missing limit cannot fill the disk.
@check("writing past the rented disk is stopped")
def t_disk(net):
    return disk_job(net, "disk", """
for i in range(400):
    with open(f'f{i}', 'wb') as f:
        f.write(chunk)
    if i % 16 == 0:
        time.sleep(0.2)
time.sleep(10)
""")


@check("hiding files in an unreadable directory does not evade the limit")
def t_disk_hidden(net):
    return disk_job(net, "hidden", """
os.mkdir('hidden')
os.chdir('hidden')
for i in range(200):
    with open(f'f{i}', 'wb') as f:
        f.write(chunk)
os.chmod('.', 0)
time.sleep(10)
""")


@check("deleted but still open files count against the disk")
def t_disk_unlinked(net):
    return disk_job(net, "unlinked", """
held = []
for i in range(200):
    f = open(f'f{i}', 'wb')
    f.write(chunk)
    f.flush()
    os.unlink(f'f{i}')
    held.append(f)
time.sleep(10)
""")


@check("a job cannot run past what was agreed")
def t_time(net):
    source = "import time\ntime.sleep(300)\n"
    started = time.time()
    o, _ = job(net, "time", source, "--max-duration", "8s", ok=False)
    took = time.time() - started
    assert o and state_of(o) != "succeeded" and took < 60, (o, took)
    assert o["billable_secs"] <= 9, o
    return f"ended after {o['billable_secs']}s billed"


@check("hostile output files do not leak or damage anything")
def t_outputs(net):
    keystore = net.env.home("host") / "keystore.json"
    source = REPORT + f"""
out = os.environ['FRACT_OUTPUT_DIR']
os.symlink({str(keystore)!r}, out + '/stolen')
os.symlink('/etc', out + '/etcdir')
os.symlink('../../../../..', out + '/up')
os.mkfifo(out + '/pipe')
deep = out
for i in range(300):
    deep += '/d'
    os.mkdir(deep)
open(deep + '/x', 'w').write('x')
report({{'made': True}})
"""
    o, seen = job(net, "outputs", source, ok=False)
    assert keystore.exists() and keystore.stat().st_size > 0
    got = net.env.base / "out-outputs"
    leaked = [p for p in got.rglob("*") if p.is_symlink() or p.name in ("stolen", "passwd", "hosts")]
    assert not leaked, leaked
    for p in got.rglob("*"):
        if p.is_file():
            assert b"ciphertext" not in p.read_bytes(), f"{p} holds the keystore"
    healthy(net)
    return f"job {state_of(o) if o else 'refused'}; nothing followed or leaked"


@check("jobs running at once cannot see each other")
def t_cross_job(net):
    net.make_client("client2")
    source = REPORT + f"""
import time
me = open('who').read()
for p in ('/tmp/', '/dev/shm/'):
    try:
        open(p + 'mark-' + me, 'w').write(me)
    except OSError:
        pass
time.sleep(6)
other = 'cross-' + ('beta' if me == 'alpha' else 'alpha')
seen = []
for p in ('/tmp/', '/dev/shm/'):
    seen += [f for f in os.listdir(p) if f.startswith('mark-') and f != 'mark-' + me]
procs = 0
for pid in os.listdir('/proc'):
    if pid.isdigit():
        try:
            if other.encode() in open(f'/proc/{{pid}}/cmdline', 'rb').read():
                procs += 1
        except OSError:
            pass
# The other job's directory, wherever the host keeps it.
others = [p for p in ({str(net.env.home('host') / 'host' / 'jobs')!r},) if os.path.exists(p)]
report({{'seen': seen, 'procs': procs, 'others': others}})
"""
    results = {}

    def one(name):
        d = net.env.base / name
        d.mkdir(exist_ok=True)
        (d / "who").write_text(name)
        who = "client" if name == "alpha" else "client2"
        results[name] = job(net, f"cross-{name}", source, "--ram", "1GB", who=who, files=[d / "who"], ok=False)

    errors = []

    def guarded(name):
        try:
            one(name)
        except Exception as e:
            errors.append(f"{name}: {e}")

    threads = [threading.Thread(target=guarded, args=(n,)) for n in ("alpha", "beta")]
    for t in threads:
        t.start()
    for t in threads:
        t.join(200)
    assert not errors, errors
    for name, (o, seen) in results.items():
        assert o and state_of(o) == "succeeded", (name, o)
        assert seen["seen"] == [] and seen["others"] == [] and seen["procs"] == 0, (name, seen)
    assert len(results) == 2, results
    return "separate temporary files, processes and job directories"


@check("a background process does not survive its job")
def t_leftovers(net):
    marker = f"lingering-{os.getpid()}-{int(time.time())}"
    source = f"""
import os, subprocess, sys
subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)', {marker!r}],
                 start_new_session=True, stdin=-3, stdout=-3, stderr=-3)
"""
    o, _ = job(net, "leftover", source)
    assert state_of(o) == "succeeded", o

    def gone():
        for pid in os.listdir("/proc"):
            if pid.isdigit():
                try:
                    if marker.encode() in Path(f"/proc/{pid}/cmdline").read_bytes():
                        return False
                except OSError:
                    pass
        return True

    until("the background process to end", gone, 15)
    return "nothing left running"


def healthy(net):
    """The host is still up and runs an ordinary job."""
    assert net.host["proc"].poll() is None, f"the host died:\n{net.env.log('host')[-2000:]}"
    o, seen = job(net, "healthy", REPORT + "report({'ok': 1})\n")
    assert state_of(o) == "succeeded" and seen == {"ok": 1}, (o, net.env.log("host")[-1500:])


@check("nothing is left behind by cancelled and killed jobs")
def t_cleanup(net):
    jobs = net.env.home("host") / "host" / "jobs"
    left = [p for p in jobs.glob("*/vm") if p.exists()]
    assert not left, left
    if net.args.backend == "podman":
        p = subprocess.run(["podman", "ps", "-a", "--format", "{{.Names}}"], capture_output=True, text=True, timeout=30)
        assert not [n for n in p.stdout.split() if n.startswith("fract-")], p.stdout
    p = subprocess.run(["systemctl", "--user", "list-units", "--no-legend", "fract-job-*"],
                       capture_output=True, text=True, timeout=30)
    assert not p.stdout.strip(), p.stdout
    return "no virtual disks, containers or job units remain"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--backend", required=True, choices=["bwrap", "podman", "vm"])
    ap.add_argument("--bin", default=str(ROOT / "target/debug/fract"))
    ap.add_argument("--dir", default=None)
    ap.add_argument("--only", default=None, help="comma-separated scenario names")
    args = ap.parse_args()

    env = Env(args)
    env.env["FRACT_PASSPHRASE"] = "e2e-passphrase"
    atexit.register(cleanup)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    extra = ["--max-jobs", "2"]
    if args.backend == "bwrap":
        extra += ["--sandbox", "bwrap"]
    elif args.backend == "podman":
        extra += ["--sandbox", "podman", "--python-image", IMAGE, "--batch-image", IMAGE]
    else:
        # `init` below runs before the bootstrap node exists, so name it here.
        extra += ["--security", "isolated", "--bootstrap", "{boot}"]
        # Build the guest before the host starts, as an operator would.
        env.cmd("host", "init")
        env.cmd("host", "host", "security", "configure", "--profile", "isolated", timeout=600)
    if args.backend == "vm" and env.env.get("FRACT_VM_EMULATE") and not os.access("/dev/kvm", os.W_OK):
        extra += ["--public", "false", "--allow-client", "{client}"]
        Net.RUN_ARGS = ("--peer", "{dial}")
    Net.HOST_ARGS = tuple(extra)
    net = Net(env, args)
    sandbox = env.cmd("host", "host", "status", json_out=True).data["sandbox"]
    print(f"sandbox: {sandbox}\n")

    scenarios = [t_files, t_network, t_privileges, t_memory, t_fork, t_disk, t_disk_hidden,
                 t_disk_unlinked, t_time, t_outputs, t_cross_job, t_leftovers, t_cleanup]
    for t, name in zip(scenarios, ["files", "network", "privileges", "memory", "fork", "disk", "disk_hidden",
                                   "disk_unlinked", "time", "outputs", "cross_job", "leftovers", "cleanup"]):
        if not args.only or name in args.only.split(","):
            t(net)
    cleanup()

    failed = [r for r in RESULTS if r[1] == "FAIL"]
    print(f"\n{len(RESULTS) - len(failed)} passed, {len(failed)} failed ({sandbox})")
    if failed:
        print(f"state kept in {env.base}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
