#!/usr/bin/env python3
"""Query latency while a bulk embed runs on the same machine (RFC 0007 §18.8).

Measures the floor PR A of RFC 0007 §18.9 must hold: with the default preset
and the default reserve, hybrid p95 <= 300 ms and lexical p95 <= 100 ms on a
warm server while `rueca index --embed` embeds another repository.

    python3 -I bench/scripts/embed_load.py --bin target/release/rueca \
        --served PATH --bulk PATH [--queries 200] [--bulk-env K=V ...] \
        [--bulk-prefix "taskpolicy -c utility"] [--server-env K=V ...] \
        [--served-vectors DIR] [--interval SECONDS]

Steps, all in a temporary store:

1. `rueca index --embed` of `--served` (the repository queries are asked
   of). `--served-vectors` names a vector cache kept between runs, so only
   the first run embeds it.
2. `rueca mcp --root <served>` over stdio; a few calls warm it up (the
   query model loads once per process).
3. **idle**: `--queries` hybrid and as many lexical `search_symbols` calls,
   one at a time, timed on the client (request written to response read).
   `--interval` sleeps between calls: 0 (the default) asks back to back,
   which keeps the query threads busy all the time, the harshest pattern;
   an agent asks a few times a minute.
4. **loaded**: `rueca index --embed` of `--bulk` starts (a cold vector
   cache of its own, so every symbol is embedded); once its first batch is
   durable the same calls are timed again. The bulk run is then interrupted
   (SIGINT: it finishes its batch and exits 130).

**Throttled calls (macOS).** macOS can move a whole process tree to its
background band (an App Nap of the application that started it, `taskpolicy
-b`): its threads then run on the efficiency cores only, at scheduling
priority 4. That is the operating system's doing, not the bulk run's, so
the priority of the server and of the bulk run is read around every call
(`ps`, outside the timed span) and a call during which either was in that
band is counted in `throttled` and left out of the percentiles; `all` keeps
the percentiles over every call.

Prints one JSON object: the host, the settings, p50 / p95 / p99 / max per
mode and phase in milliseconds (with the calls over the floor, 300 ms
hybrid and 100 ms lexical), and the bulk run's rate from its progress
record.
Standard library only.
"""

import argparse
import glob
import json
import os
import platform
import shlex
import signal
import subprocess
import sys
import tempfile
import time

QUERIES = [
    "where is the vector cache appended",
    "how are segments published and registered",
    "parse the retrieval configuration file",
    "which function resolves a symbol by qualified name",
    "embed a batch of documents",
    "convex fusion of bm25 and dense scores",
    "walk the working tree and skip ignored files",
    "git blob sha of a file",
    "open a segment and verify its checksums",
    "how is the token budget applied to a text",
    "organization index generation",
    "trace callers of a function",
    "json rpc request dispatch over stdio",
    "tantivy index writer threads",
    "deadline exceeded while searching",
    "extract functions from python source",
    "canonical text of a symbol",
    "lease a job and renew it",
    "webhook signature verification",
    "matryoshka truncate and normalize",
]


def host():
    def sysctl(name):
        try:
            return subprocess.run(["sysctl", "-n", name], capture_output=True, text=True, check=True).stdout.strip()
        except (OSError, subprocess.CalledProcessError):
            return None

    info = {"platform": platform.platform(), "machine": platform.machine(), "logical_cpus": os.cpu_count()}
    if sys.platform == "darwin":
        info["cpu"] = sysctl("machdep.cpu.brand_string")
        info["performance_cores"] = sysctl("hw.perflevel0.physicalcpu")
        info["efficiency_cores"] = sysctl("hw.perflevel1.physicalcpu")
        mem = sysctl("hw.memsize")
        info["memory_gb"] = round(int(mem) / 2**30) if mem else None
    else:
        try:
            with open("/proc/cpuinfo", encoding="utf-8") as f:
                models = [line.split(":", 1)[1].strip() for line in f if line.startswith("model name")]
            info["cpu"] = models[0] if models else None
        except OSError:
            pass
    return info


class Server:
    """`rueca mcp` over stdio, one request at a time."""

    def __init__(self, binary, store, root, env):
        self.proc = subprocess.Popen(
            [binary, "--store", store, "--root", root, "mcp", "--no-auto-index"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
            text=True,
            bufsize=1,
        )
        self.next_id = 0
        self.request(
            "initialize",
            {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "embed-load", "version": "0"}},
        )
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.proc.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        line = json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        started = time.perf_counter()
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()
        while True:
            out = self.proc.stdout.readline()
            if not out:
                raise RuntimeError("rueca mcp closed its output")
            msg = json.loads(out)
            if msg.get("id") == self.next_id:
                return msg, (time.perf_counter() - started) * 1e3

    def search(self, query, mode):
        args = {"query": query, "limit": 10}
        if mode:
            args["mode"] = mode
        msg, ms = self.request("tools/call", {"name": "search_symbols", "arguments": args})
        if "error" in msg or msg["result"].get("isError"):
            raise RuntimeError(f"search_symbols failed: {msg}")
        body = msg["result"].get("structuredContent") or json.loads(msg["result"]["content"][0]["text"])
        return body.get("retrieval", {}), ms

    def close(self):
        self.proc.stdin.close()
        self.proc.wait(timeout=30)


def percentile(values, q):
    s = sorted(values)
    return s[min(len(s) - 1, max(0, round(q * (len(s) - 1))))]


def throttled(pids):
    """Whether macOS holds any of `pids` in its background band (priority <= 4)."""
    if sys.platform != "darwin":
        return False
    ps = ["ps", "-o", "pri=", "-p", ",".join(map(str, pids))]
    out = subprocess.run(ps, capture_output=True, text=True, check=False).stdout
    return any(int(p) <= 4 for p in out.split() if p.strip().lstrip("-").isdigit())


def stats(times, floor):
    if not times:
        return {"n": 0}
    return {
        "n": len(times),
        "p50_ms": round(percentile(times, 0.50), 1),
        "p95_ms": round(percentile(times, 0.95), 1),
        "p99_ms": round(percentile(times, 0.99), 1),
        "max_ms": round(max(times), 1),
        "over_floor": sum(t > floor for t in times),
    }


def measure(server, n, interval, pids):
    out = {}
    for mode, label, floor in ((None, "hybrid", 300.0), ("lexical", "lexical", 100.0)):
        times, clean, modes = [], [], set()
        before = throttled(pids)
        for i in range(n):
            retrieval, ms = server.search(QUERIES[i % len(QUERIES)], mode)
            after = throttled(pids)
            times.append(ms)
            if not (before or after):
                clean.append(ms)
            before = after
            modes.add(retrieval.get("mode"))
            if interval > 0:
                time.sleep(interval)
                before = throttled(pids)
        out[label] = {
            "answered_as": sorted(m for m in modes if m),
            **stats(clean, floor),
            "throttled": len(times) - len(clean),
            "all": stats(times, floor),
        }
    return out


def progress_records(store):
    out = []
    for path in glob.glob(os.path.join(store, "progress", "embed-*.json")):
        try:
            with open(path, encoding="utf-8") as f:
                out.append(json.load(f))
        except (OSError, ValueError):
            pass
    return out


def env_with(pairs):
    env = {k: v for k, v in os.environ.items() if not k.startswith("RUECA_") or k == "RUECA_MODEL_DIR"}
    for pair in pairs:
        k, _, v = pair.partition("=")
        env[k] = v
    return env


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="the rueca binary (a release build)")
    ap.add_argument("--served", required=True, help="repository the queries are asked of")
    ap.add_argument("--bulk", required=True, help="another repository, embedded while the queries run")
    ap.add_argument("--queries", type=int, default=200, help="calls per mode and phase")
    ap.add_argument("--bulk-env", action="append", default=[], metavar="K=V", help="environment of the bulk run")
    ap.add_argument("--server-env", action="append", default=[], metavar="K=V", help="environment of rueca mcp")
    ap.add_argument("--bulk-prefix", default="", help="command put before the bulk run (e.g. `taskpolicy -b`)")
    ap.add_argument("--preset", default=None, help="embedding preset (default: the binary's)")
    ap.add_argument("--interval", type=float, default=0.0, metavar="SECONDS", help="pause between calls (0: back to back)")
    ap.add_argument("--served-vectors", default=None, metavar="DIR", help="vector cache of --served, kept between runs")
    args = ap.parse_args()

    binary = os.path.abspath(args.bin)
    served, bulk = os.path.realpath(args.served), os.path.realpath(args.bulk)
    embed = "--embed" if not args.preset else f"--embed={args.preset}"
    served_env = [f"RUECA_VECTOR_DIR={os.path.abspath(args.served_vectors)}"] if args.served_vectors else []
    with tempfile.TemporaryDirectory(prefix="rueca-embed-load-") as tmp:
        store, cold = os.path.join(tmp, "store"), os.path.join(tmp, "bulk-vectors")
        prep = subprocess.run(
            [binary, "--store", store, "--json", "index", served, embed],
            capture_output=True,
            text=True,
            env=env_with(served_env),
            check=False,
        )
        if prep.returncode != 0:
            sys.exit(f"indexing {served} failed: {prep.stderr}")
        served_report = json.loads(prep.stdout)["vectors"]

        server = Server(binary, store, served, env_with([*served_env, *args.server_env]))
        for q in QUERIES[:5]:
            server.search(q, None)
        idle = measure(server, args.queries, args.interval, [server.proc.pid])

        bulk_env = env_with([f"RUECA_VECTOR_DIR={cold}", *args.bulk_env])
        command = [*shlex.split(args.bulk_prefix), binary, "--store", store, "index", bulk, embed]
        job = subprocess.Popen(command, env=bulk_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            deadline = time.time() + 600
            while not any(p["root"] == bulk and p["units"]["embedded"] > 0 for p in progress_records(store)):
                if job.poll() is not None:
                    sys.exit(f"the bulk run ended early with status {job.returncode}")
                if time.time() > deadline:
                    sys.exit("the bulk run embedded nothing in 10 minutes")
                time.sleep(0.2)
            loaded = measure(server, args.queries, args.interval, [server.proc.pid, job.pid])
            still_running = job.poll() is None
            record = next(p for p in progress_records(store) if p["root"] == bulk)
        finally:
            if job.poll() is None:
                job.send_signal(signal.SIGINT)
                try:
                    job.wait(timeout=300)
                except subprocess.TimeoutExpired:
                    job.kill()
            server.close()

    print(
        json.dumps(
            {
                "host": host(),
                "queries_per_mode": args.queries,
                "interval_s": args.interval,
                "served": {"units": served_report["units"], "preset": served_report["preset"]},
                "server_env": args.server_env,
                "bulk": {
                    "env": args.bulk_env,
                    "prefix": args.bulk_prefix,
                    "ran_throughout": still_running,
                    "exit": job.returncode,
                    "backend": record["backend"],
                    "threads": record["threads"],
                    "units_total": record["units"]["total"],
                    "units_embedded": record["units"]["embedded"],
                    "tokens_per_s": record["rate"]["tokens_per_s"],
                    "eta_s": record["eta_s"],
                },
                "idle": idle,
                "loaded": loaded,
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
