#!/usr/bin/env python3
"""What the reranker stage costs per query (RFC 0007 §7.5, §18.9 row C).

The stage is off by default and the deployer's to turn on; §18.9 asks for
its p95 on a CPU, reported and not gated. This script times `search_symbols`
on a warm `rueca mcp` with the stage off and on, in hybrid and lexical
mode, so the difference is the reranker's.

    python3 -I bench/scripts/rerank_latency.py --bin target/release/rueca \
        --served PATH [--queries 40] [--k 50] [--preset NAME] \
        [--served-vectors DIR] [--server-env K=V ...]

Steps, in a temporary store:

1. `rueca index --embed` of `--served` (`--served-vectors` keeps its vector
   cache between runs, so only the first run embeds it).
2. Two `rueca mcp --root <served>` servers over stdio, one at a time: the
   stage off, then on (`RUECA_RERANK=1`, `RUECA_RERANK_K`, and
   `RUECA_RERANK_PRESET` with `--preset`). A few calls warm each up: the
   query model and the reranker load once per process.
3. `--queries` calls per mode, back to back, timed on the client (request
   written to response read). Every reranked answer is checked to carry
   `retrieval.reranker` with the K asked for.

`--server-env` sets the knobs under test on both servers:
`RUECA_EMBED_QUERY_THREADS=9`, `RUECA_EMBED_QUERY_BACKEND=auto`. Without
them the reranker runs where a question is embedded: on the CPU with
`min(4, usable cores)` threads.

**Throttled calls (macOS).** As in `embed_load.py`: a call during which
macOS held the server in its background band (efficiency cores only) is
counted in `throttled` and left out of the percentiles.

Prints one JSON object: the host, the settings, and per mode p50 / p95 /
max in milliseconds with the stage off and on, and their difference.
Standard library only.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from embed_load import QUERIES, Server, env_with, host, percentile, throttled  # noqa: E402

# Questions an agent asks of a repository, in plain words: the reranker
# reads each with its candidates, so their length is part of the cost.
EXTRA = [
    "where does the indexer decide that a file is unchanged and can be skipped",
    "how is a model switch published without a lexical gap",
    "which code cuts a document to its token budget before embedding it",
    "what happens when the weights of the configured preset are missing",
    "where is the organization generation pointer swapped atomically",
    "how are callers of an overloaded method resolved to one target",
    "code that verifies the sha256 of a downloaded file",
    "where are tool arguments validated against their schema",
    "how does the server stop a call whose deadline has passed",
    "which function merges the results of several snapshots into one ranking",
]


def timed(server, n, mode, pids, expect_k):
    times, clean, seen = [], [], set()
    questions = QUERIES + EXTRA
    before = throttled(pids)
    for i in range(n):
        retrieval, ms = server.search(questions[i % len(questions)], mode)
        after = throttled(pids)
        reranker = retrieval.get("reranker")
        if expect_k and not reranker:
            raise SystemExit(f"a call was not reranked: {retrieval}")
        if reranker:
            seen.add(reranker["model"])
        times.append(ms)
        if not (before or after):
            clean.append(ms)
        before = after
    if not clean:
        return {"n": 0, "throttled": len(times)}
    return {
        "n": len(clean),
        "p50_ms": round(percentile(clean, 0.50), 1),
        "p95_ms": round(percentile(clean, 0.95), 1),
        "max_ms": round(max(clean), 1),
        "throttled": len(times) - len(clean),
        **({"reranker": sorted(seen)} if seen else {}),
    }


def phase(binary, store, served, env, n, expect_k):
    server = Server(binary, store, served, env)
    try:
        for q in QUERIES[:3]:
            server.search(q, None)
        pids = [server.proc.pid]
        return {label: timed(server, n, mode, pids, expect_k) for mode, label in ((None, "hybrid"), ("lexical", "lexical"))}
    finally:
        server.close()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="the rueca binary (a release build)")
    ap.add_argument("--served", required=True, help="repository the queries are asked of")
    ap.add_argument("--queries", type=int, default=40, help="calls per mode and phase")
    ap.add_argument("--k", type=int, default=50, help="candidates the reranker scores")
    ap.add_argument("--preset", default=None, help="reranker preset (default: the first one with weights)")
    ap.add_argument("--server-env", action="append", default=[], metavar="K=V", help="environment of both servers")
    ap.add_argument("--served-vectors", default=None, metavar="DIR", help="vector cache of --served, kept between runs")
    args = ap.parse_args()

    binary, served = os.path.abspath(args.bin), os.path.realpath(args.served)
    base = [f"RUECA_VECTOR_DIR={os.path.abspath(args.served_vectors)}"] if args.served_vectors else []
    rerank = ["RUECA_RERANK=1", f"RUECA_RERANK_K={args.k}"] + ([f"RUECA_RERANK_PRESET={args.preset}"] if args.preset else [])
    with tempfile.TemporaryDirectory(prefix="rueca-rerank-latency-") as tmp:
        store = os.path.join(tmp, "store")
        prep = subprocess.run(
            [binary, "--store", store, "--json", "index", served, "--embed"],
            capture_output=True,
            text=True,
            env=env_with(base),
            check=False,
        )
        if prep.returncode != 0:
            sys.exit(f"indexing {served} failed: {prep.stderr}")
        units = json.loads(prep.stdout)["vectors"]["units"]
        off = phase(binary, store, served, env_with([*base, *args.server_env]), args.queries, None)
        on = phase(binary, store, served, env_with([*base, *args.server_env, *rerank]), args.queries, args.k)

    cost = {
        mode: {q: round(on[mode][q] - off[mode][q], 1) for q in ("p50_ms", "p95_ms") if q in on[mode] and q in off[mode]}
        for mode in on
    }
    out = {
        "host": host(),
        "served_units": units,
        "queries_per_mode": args.queries,
        "k": args.k,
        "server_env": args.server_env,
        "off": off,
        "on": on,
        "reranker_cost": cost,
    }
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
