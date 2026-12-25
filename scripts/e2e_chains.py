#!/usr/bin/env python3
"""Pay for a real job through `fract` on each local development chain.

    python3 scripts/e2e_chains.py [--bin target/debug/fract] [--only eth,btc,...]

Each chain runs privately on 127.0.0.1 and is deleted afterwards: anvil (ETH and
an ERC-20), bitcoind and litecoind regtest, solana-test-validator, and Monero
regtest. Binaries are looked up under $FRACT_DEVTOOLS
(default ~/.cache/fract-devtools); a chain without them is skipped.
"""

import argparse
import base64
import json
import os
import secrets
import shutil
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e import PROCS, Env, cleanup, free_port, state_of, stop, until  # noqa: E402

TOOLS = Path(os.environ.get("FRACT_DEVTOOLS", Path.home() / ".cache/fract-devtools"))


def tool(pattern):
    hits = sorted(TOOLS.glob(pattern))
    return str(hits[-1]) if hits else None


def http(url, body, auth=None):
    headers = {"Content-Type": "application/json"}
    if auth:
        headers["Authorization"] = "Basic " + base64.b64encode(auth.encode()).decode()
    req = urllib.request.Request(url, json.dumps(body).encode(), headers)
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.load(r)


def rpc(url, method, params=None, auth=None):
    v = http(url, {"jsonrpc": "2.0", "id": 1, "method": method, "params": [] if params is None else params}, auth)
    if v.get("error"):
        raise AssertionError(f"{method}: {v['error']}")
    return v.get("result")


def daemon(env, name, argv):
    log = open(env.base / f"{name}.log", "a")
    p = subprocess.Popen([str(a) for a in argv], stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, cwd=env.base)
    PROCS.append(p)
    return p


class Miner:
    """Development chains that do not produce blocks on their own."""

    def __init__(self, mine):
        self.stopping = threading.Event()

        def loop():
            while not self.stopping.wait(1.0):
                try:
                    mine()
                except Exception:
                    pass

        self.thread = threading.Thread(target=loop, daemon=True)
        self.thread.start()

    def stop(self):
        self.stopping.set()
        self.thread.join(30)


def pay_for_a_job(env, symbol, network, hourly, client_wallet, host_wallet, received, unit):
    """Start a host, run one paid job, and check the chain shows the money."""
    tag = symbol.lower() + "-" + network
    host, client = f"host-{tag}", f"client-{tag}"
    env.cmd(host, "init", "--name", tag)
    env.cmd(client, "init")
    for who in (host, client):
        cfg = env.home(who) / ("host.toml" if who == host else "client.toml")
        cfg.write_text(cfg.read_text().replace("mdns = true", "mdns = false"))
    for who, (args, key) in ((host, host_wallet), (client, client_wallet)):
        argv = [env.bin, "--home", str(env.home(who)), "wallet", "connect", symbol, "--network", network, *args]
        if key is not None:
            argv.append("--import-key")
        p = subprocess.run(argv, input=(key or "") + "\n", env=env.env, cwd=env.base, capture_output=True, text=True, timeout=120)
        assert p.returncode == 0, f"wallet connect for {who}: {p.stderr}"
    port = free_port()
    env.cmd(host, "host", "configure", "--hourly", hourly, "--denomination", symbol, "--cpu-hourly", hourly,
            "--listen", f"/ip4/127.0.0.1/tcp/{port}", "--mdns", "false")
    proc = env.spawn(host, "host", "start")
    try:
        def ready():
            assert proc.poll() is None, env.log(host)[-800:]
            s = env.cmd(host, "host", "status", json_out=True).data
            return s if "peer_id" in s else None
        peer = until("the host to start", ready, 60)["peer_id"]
        before = received()
        first = subprocess.Popen(
            [env.bin, "--home", str(env.home(client)), "run", "batch", "--yes", "--wait", "1", "--max-duration", "10m",
             "--currency", symbol, "--peer", f"/ip4/127.0.0.1/tcp/{port}/p2p/{peer}", "--out", str(env.base / "unused"),
             "--", "sh", "-c", "sleep 8; echo paid > $FRACT_OUTPUT_DIR/ok.txt"],
            env=env.env, cwd=env.base, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=open(env.base / f"{client}.log", "w"))
        PROCS.append(first)

        def running():
            assert first.poll() is None, env.log(client)[-800:]
            return next((j["job"] for j in env.cmd(host, "host", "jobs", json_out=True).data if j["state"] == "running"), None)
        job = until("the job to run", running, 300)
        # The client vanishes mid-job; a new process picks the job up.
        first.kill()
        first.wait(10)
        o = env.cmd(client, "attach", job, "--out", env.base / f"out-{tag}", json_out=True, timeout=600).data
        assert state_of(o) == "succeeded", o
        assert Path(env.base / o["files"][0]).read_text().strip() == "paid"
        due, paid = int(o["due"]), int(o["paid"])
        assert due > 0
        channel = o["receipt"] is not None and symbol in ("ETH", "USDC", "BTC", "LTC", "MOCK")
        # Escrow pays exactly what is owed; prepaid instalments may run ahead.
        expected = due if channel else paid

        def arrived():
            got = received() - before
            return got if got >= expected else None
        got = until("the money to arrive", arrived, 180)
        assert got == expected, f"host received {got}, expected {expected} (due {due}, paid {paid})"

        def settled():
            rows = env.cmd(host, "host", "payments", json_out=True).data
            return rows[0] if channel is False or rows[0]["settlement"] else None
        row = until("the host's record", settled, 120)
        history = env.cmd(client, "wallet", "history", json_out=True).data
        txids = sorted({h["txid"] for h in history})
        if channel:
            assert row["settlement"]["status"] == "submitted", row
            txids.append(row["settlement"]["txid"])
        mode = "escrow channel" if channel else "prepaid"
        return {
            "asset": f"{symbol}@{network}", "mode": mode, "owed": due / unit, "received_by_host": got / unit,
            "job": o["job"], "transactions": txids,
        }
    finally:
        stop(proc)


def evm(env, token):
    anvil = tool("foundry/anvil")
    if not anvil:
        return None
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    node = daemon(env, "anvil", [anvil, "--port", port, "--chain-id", "31337", "--silent"])
    try:
        until("anvil", lambda: _quiet(lambda: rpc(url, "eth_chainId")), 30)
        deployer, gas = secrets.token_hex(32), secrets.token_hex(32)

        def address(key):
            # `fract` derives the address when the key is imported.
            p = subprocess.run(
                [env.bin, "--home", str(env.home("keys")), "--json", "wallet", "connect", "ETH", "--network", "anvil",
                 "--rpc", url, "--option", "contract=0x" + "11" * 20, "--import-key"],
                input=key + "\n", env=env.env, capture_output=True, text=True, timeout=60)
            assert p.returncode == 0, p.stderr
            shutil.rmtree(env.home("keys"), ignore_errors=True)
            return json.loads(p.stdout)["address"]

        for key in (deployer, gas):
            rpc(url, "anvil_setBalance", [address(key), hex(100 * 10**18)])
        key_file = env.base / "deployer.key"
        key_file.write_text(deployer)
        contract = env.cmd("keys", "dev", "deploy-evm", "--rpc", url, "--key-file", key_file).stdout.strip()
        options = ["--rpc", url, "--option", f"contract={contract}"]
        symbol, unit, hourly = "ETH", 10**18, "3.6"
        payee = "0x" + secrets.token_hex(20)
        if token:
            coin = env.cmd("keys", "dev", "deploy-evm", "--rpc", url, "--key-file", key_file, "--test-token").stdout.strip()
            options += ["--option", f"token={coin}", "--option", "decimals=6"]
            symbol, unit, hourly = "USDC", 10**6, "360"

            def received():
                return int(rpc(url, "eth_call", [{"to": coin, "data": "0x70a08231" + payee[2:].rjust(64, "0")}, "latest"]), 16)
        else:
            def received():
                return int(rpc(url, "eth_getBalance", [payee, "latest"]), 16)
        return pay_for_a_job(env, symbol, "anvil", hourly, (options, deployer),
                             (options + ["--address", payee], gas), received, unit)
    finally:
        stop(node)


def _quiet(fn):
    try:
        return fn() or True
    except Exception:
        return False


def utxo(env, symbol):
    name = {"BTC": "bitcoin", "LTC": "litecoin"}[symbol]
    bitcoind = tool(f"{name}-*/bin/{name}d")
    if not bitcoind:
        return None
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    data = env.base / f"{name}-data"
    data.mkdir()
    node = daemon(env, name, [
        bitcoind, "-regtest", f"-datadir={data}", "-txindex=1", "-listen=0", "-server=1", f"-rpcport={port}",
        "-rpcbind=127.0.0.1", "-rpcallowip=127.0.0.1", "-fallbackfee=0.0002"])
    cookie = data / "regtest" / ".cookie"
    miner = None
    try:
        def call(method, params=None, wallet=None):
            return rpc(url + (f"/wallet/{wallet}" if wallet else "/"), method, params, cookie.read_text())
        until(name, lambda: _quiet(lambda: call("getblockchaininfo")), 90)
        for w in ("client", "host"):
            call("createwallet", [w])
        client_addr = call("getnewaddress", ["", "bech32"], "client")
        host_addr = call("getnewaddress", ["", "bech32"], "host")
        call("generatetoaddress", [101, client_addr])
        miner = Miner(lambda: call("generatetoaddress", [1, client_addr]))
        options = ["--rpc", url, "--option", f"cookie_file={cookie}"]

        def received():
            return round(float(call("getreceivedbyaddress", [host_addr, 1], "host")) * 1e8)
        return pay_for_a_job(env, symbol, "regtest", "0.36",
                             (options + ["--address", client_addr], "node-wallet:client"),
                             (options + ["--address", host_addr], None), received, 10**8)
    finally:
        if miner:
            miner.stop()
        stop(node, 60)


def solana(env):
    validator = tool("agave-*/solana-release/bin/solana-test-validator")
    if not validator:
        return None
    keygen = str(Path(validator).with_name("solana-keygen"))
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    node = daemon(env, "solana", [
        validator, "--ledger", env.base / "ledger", "--rpc-port", port, "--faucet-port", free_port(),
        "--gossip-port", free_port(), "--reset", "--quiet"])
    try:
        until("the validator", lambda: _quiet(lambda: rpc(url, "getHealth") == "ok" or 1 / 0), 180)
        keys = {}
        for who in ("client", "host"):
            path = env.base / f"{who}-sol.json"
            subprocess.run([keygen, "new", "--no-bip39-passphrase", "--silent", "-o", str(path)], check=True, capture_output=True)
            address = subprocess.run([keygen, "pubkey", str(path)], check=True, capture_output=True, text=True).stdout.strip()
            keys[who] = (address, path.read_text().strip())
        rpc(url, "requestAirdrop", [keys["client"][0], 100 * 10**9])

        def balance(address):
            return rpc(url, "getBalance", [address, {"commitment": "confirmed"}])["value"]
        until("the airdrop", lambda: balance(keys["client"][0]) > 0, 60)
        # The host account must exist before it can receive small amounts.
        rpc(url, "requestAirdrop", [keys["host"][0], 10**9])
        until("the host account", lambda: balance(keys["host"][0]) > 0, 60)
        options = ["--rpc", url]
        return pay_for_a_job(env, "SOL", "localnet", "36", (options, keys["client"][1]),
                             (options + ["--address", keys["host"][0]], None),
                             lambda: balance(keys["host"][0]), 10**9)
    finally:
        stop(node, 30)


def monero(env):
    monerod, wallet_rpc = tool("monero-*/monerod"), tool("monero-*/monero-wallet-rpc")
    if not monerod or not wallet_rpc:
        return None
    rpc_port, p2p_port = free_port(), free_port()
    node_url = f"http://127.0.0.1:{rpc_port}"
    (env.base / "monerod-data").mkdir()
    procs = [daemon(env, "monerod", [
        monerod, "--regtest", "--offline", "--fixed-difficulty", "1", "--non-interactive", "--no-igd", "--no-zmq",
        "--disable-dns-checkpoints", "--log-level", "0", f"--data-dir={env.base / 'monerod-data'}",
        "--rpc-bind-ip=127.0.0.1", f"--rpc-bind-port={rpc_port}", "--p2p-bind-ip=127.0.0.1", f"--p2p-bind-port={p2p_port}"])]
    miner = None
    try:
        def node(method, params=None):
            v = http(node_url + "/json_rpc", {"jsonrpc": "2.0", "id": "0", "method": method, "params": params or {}})
            assert "error" not in v, v
            return v["result"]
        until("monerod", lambda: _quiet(lambda: node("get_info")), 90)
        wallets, addresses = {}, {}
        for who in ("client", "host"):
            port = free_port()
            (env.base / f"xmr-{who}").mkdir()
            procs.append(daemon(env, f"wallet-{who}", [
                wallet_rpc, "--allow-mismatched-daemon-version", "--disable-rpc-login", "--trusted-daemon",
                "--non-interactive", "--log-level", "0", f"--daemon-address=127.0.0.1:{rpc_port}",
                f"--wallet-dir={env.base / f'xmr-{who}'}", "--rpc-bind-ip=127.0.0.1", f"--rpc-bind-port={port}"]))
            wallets[who] = f"http://127.0.0.1:{port}"

            def call(method, params=None, url=wallets[who]):
                v = http(url + "/json_rpc", {"jsonrpc": "2.0", "id": "0", "method": method, "params": params or {}})
                assert "error" not in v, v
                return v["result"]
            until(f"the {who} wallet", lambda: _quiet(lambda: call("get_version")), 90)
            call("create_wallet", {"filename": who, "password": "", "language": "English"})
            addresses[who] = call("get_address", {"account_index": 0})["address"]
            wallets[who + "_call"] = call

        def mine(n):
            node("generateblocks", {"amount_of_blocks": n, "wallet_address": addresses["client"]})
        mine(200)
        wallets["client_call"]("refresh")
        miner = Miner(lambda: mine(1))
        options = lambda who: ["--rpc", wallets[who], "--option", f"daemon_url={node_url}"]

        def received():
            wallets["host_call"]("refresh")
            return wallets["host_call"]("get_balance", {"account_index": 0})["balance"]
        return pay_for_a_job(env, "XMR", "regtest", "3.6", (options("client"), "0"),
                             (options("host") + ["--address", addresses["host"]], None), received, 10**12)
    finally:
        if miner:
            miner.stop()
        for p in reversed(procs):
            stop(p, 30)


CHAINS = {
    "eth": lambda e: evm(e, False),
    "usdc": lambda e: evm(e, True),
    "btc": lambda e: utxo(e, "BTC"),
    "ltc": lambda e: utxo(e, "LTC"),
    "sol": solana,
    "xmr": monero,
}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--bin", default=str(Path(__file__).resolve().parent.parent / "target/debug/fract"))
    ap.add_argument("--dir", default=None)
    ap.add_argument("--only", default=",".join(CHAINS))
    ap.add_argument("--report", help="write the results as JSON")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    results, failed = [], 0
    for name in args.only.split(","):
        env = Env(args)
        env.env["FRACT_SIMULATE_GPUS"] = "none:0x0"
        try:
            r = CHAINS[name](env)
            if r is None:
                print(f"skip  {name}  binaries not found")
                continue
            results.append(r)
            print(f"pass  {name}  {r['mode']}: host received {r['received_by_host']} of {r['owed']} owed; "
                  f"{len(r['transactions'])} transaction(s)", flush=True)
            if not args.keep:
                shutil.rmtree(env.base, ignore_errors=True)
        except Exception as e:
            failed += 1
            print(f"FAIL  {name}\n      {e}\n      state kept in {env.base}", flush=True)
        finally:
            cleanup()
    if args.report:
        Path(args.report).write_text(json.dumps(results, indent=2) + "\n")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
