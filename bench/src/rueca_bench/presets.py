"""`rueca-bench presets`: the per-preset report of RFC 0007 §18.8.

The project ships a catalogue of embedders and gates only its default
(RFC 0004 §6). For every other entry it publishes what it measured, and
sets no floor: a deployer's model below the default is shown as such, not
refused. Per preset this report has:

- **the catalogue row** (`rueca models list --json`): tier, license, size,
  width;
- **CPU throughput**: tokens/s and texts/s of `rueca embed --bench --cpu
  --threads N` at 1, 2, 4, 8 and `usable − 1` threads, with the host's CPU
  and core counts. Inputs are synthetic texts of about 210 tokens, so
  texts/s is symbols/s for symbols of that size. Reported, never gated:
  the hardware is not the project's choice;
- **quality** on the S1 split, from the cached runs of the hybrid arm
  (`rueca-bench run --suite s1 --arm rueca-hybrid` with
  `RUECA_BENCH_VECTOR_PRESET=<preset>`): File Acc@5 and Function Acc@10
  for the issue text (`raw`) and keywords (`kw`), next to BM25 and Rueca's
  lexical ranking;
- **partial coverage**, for the default preset: the same two numbers with
  the vectors masked to 50%, 75%, 90% and 99% (`RUECA_BENCH_VECTOR_MASK`),
  which is what a snapshot answers while it is being embedded, and what
  decides whether a model may be published before it is complete
  (`RUECA_EMBED_SWITCH_COVERAGE`).

Nothing is embedded here: a preset without cached runs has no quality
row, one without weights no throughput row.
"""

from __future__ import annotations

import json
import os
import platform
from pathlib import Path

from .arms.rueca import DEFAULT_ALPHA, DEFAULT_FUSION_N, DEFAULT_NORM, RuecaConfig, rueca_model_dir
from .common import run
from .compare import POOLED, VARIANTS, Comparison, pct
from .embed import DEFAULT_PRESET

MASKS = (0.5, 0.75, 0.9, 0.99)
THREADS = (1, 2, 4, 8)
# Synthetic inputs per throughput run: enough for a stable rate, few
# enough that a 0.6B decoder on one thread ends in minutes.
BENCH_INPUTS = 300


def rueca_bin() -> str:
    return os.environ.get("RUECA_BIN") or "rueca"


def catalogue(binary: str) -> list[dict]:
    """The catalogue of `binary`, custom entries of the environment included."""
    res = run([binary, "models", "list", "--json"], timeout=60, env={"RUECA_MODEL_DIR": str(rueca_model_dir())})
    if res.rc != 0:
        raise RuntimeError(f"`{binary} models list` failed: {res.stderr[-300:]}")
    return json.loads(res.stdout)["presets"]


def host(binary: str) -> dict:
    """The machine the throughput rows were measured on."""
    cpu = platform.processor() or platform.machine()
    if platform.system() == "Darwin":
        res = run(["sysctl", "-n", "machdep.cpu.brand_string"], timeout=10)
        cpu = res.stdout.strip() or cpu
    elif Path("/proc/cpuinfo").exists():
        names = [line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines() if line.startswith("model name")]
        cpu = names[0] if names else cpu
    # What Rueca counts as usable: `rueca embed --info` uses every usable core.
    res = run([binary, "embed", "--info"], timeout=60)
    usable = json.loads(res.stdout).get("threads") if res.rc == 0 else None
    return {"cpu": cpu, "logical_cores": os.cpu_count(), "usable_cores": usable, "os": f"{platform.system()} {platform.release()}"}


def thread_counts(usable: int | None) -> list[int]:
    """1, 2, 4, 8 within the usable cores, and `usable − 1`: the default of
    `rueca index --embed`, which leaves one core free."""
    top = max(1, (usable or 1) - 1)
    return sorted({t for t in THREADS if t <= (usable or 1)} | {top})


def throughput(binary: str, preset: str, threads: list[int], inputs: int = BENCH_INPUTS) -> list[dict]:
    """CPU tokens/s and texts/s of `preset` per thread count; empty when its
    weights are not in the cache."""
    env = {"RUECA_MODEL_DIR": str(rueca_model_dir())}
    rows = []
    for t in threads:
        cmd = [binary, "embed", "--bench", "--cpu", "--threads", str(t), "--preset", preset, "--n", str(inputs)]
        res = run(cmd, timeout=3600, env=env)
        if res.rc != 0:
            return rows
        rec = json.loads(res.stdout)
        rows.append({"threads": t, "tokens_per_s": round(rec["tokens_per_sec"]), "texts_per_s": round(rec["texts_per_sec"], 1), "tokens_mean": rec["tokens_mean"]})
    return rows


def tag(preset: str, mask: float | None = None) -> str:
    return RuecaConfig("hybrid", preset, DEFAULT_ALPHA, DEFAULT_FUSION_N, DEFAULT_NORM, mask).tag()


def _cells(col: dict | None) -> dict | None:
    """File Acc@5 and Function Acc@10 per variant of one compare column."""
    if not col or not col.get("n"):
        return None
    out = {"n": col["n"]}
    for v in VARIANTS:
        t = col["table"][v][POOLED]
        out[v] = {"file_acc@5": t["file_acc@5"], "func_acc@10": t["func_acc@10"], "n": t["n"], "n_func": t["n_func"], "failed": t["n_failed"]}
    return out


def quality(cache: Path, split: str, presets: list[str]) -> dict:
    """Cached S1 quality: the baselines, every preset's hybrid run, and the
    default preset's masked runs; paired against BM25 (`grep`)."""
    arms = ["rueca"] + [f"rueca-hybrid:{tag(p)}" for p in presets] + [f"rueca-hybrid:{tag(DEFAULT_PRESET, m)}" for m in MASKS]
    res = Comparison(cache, split, "grep", arms).run()
    cols = res["columns"]
    return {
        "split": split,
        "instances": res["instances"],
        "bm25": _cells(cols.get("grep")),
        "lexical": _cells(cols.get("rueca")),
        "presets": {p: _cells(cols.get(f"rueca-hybrid:{tag(p)}")) for p in presets},
        "paired": {p: res["paired"].get(f"rueca-hybrid:{tag(p)}") for p in presets},
        "partial": {f"{m * 100:g}": _cells(cols.get(f"rueca-hybrid:{tag(DEFAULT_PRESET, m)}")) for m in MASKS},
    }


def report(cache: Path, split: str, presets: list[str] | None, with_throughput: bool, inputs: int = BENCH_INPUTS) -> dict:
    binary = rueca_bin()
    cat = [p for p in catalogue(binary) if p["role"] == "embedder" and (not presets or p["preset"] in presets)]
    machine = host(binary)
    threads = thread_counts(machine["usable_cores"])
    rows = []
    for p in cat:
        row = {k: p.get(k) for k in ("preset", "tier", "license", "bytes", "dims", "quantization", "model", "status", "cache")}
        row["throughput"] = throughput(binary, p["preset"], threads, inputs) if with_throughput and p["cache"] != "missing" else []
        rows.append(row)
    return {"host": machine, "threads": threads, "presets": rows, "quality": quality(cache, split, [p["preset"] for p in cat])}


# --- markdown ---------------------------------------------------------------------------


def _size(n: int | None) -> str:
    return "?" if not n else f"{n / 1e6:.0f} MB" if n < 1e9 else f"{n / 1e9:.1f} GB"


def _acc(cells: dict | None, variant: str) -> str:
    if not cells:
        return "— / —"
    c = cells[variant]
    return f"{pct(c['file_acc@5'])} / {pct(c['func_acc@10'])}"


def render(rep: dict) -> str:
    h, q = rep["host"], rep["quality"]
    threads = rep["threads"]
    L = ["## Presets", "", f"Host: {h['cpu']}, {h['usable_cores']} usable cores ({h['logical_cores']} logical), {h['os']}.", ""]
    L += ["### Catalogue and CPU throughput", "", "tokens/s (texts/s of about 210 tokens) per thread count, CPU only.", ""]
    L += ["| Preset | Tier | License | Size | Dims | " + " | ".join(f"{t} thr" for t in threads) + " |", "|---|---|---|---:|---:|" + "---:|" * len(threads)]
    for p in rep["presets"]:
        by = {r["threads"]: r for r in p["throughput"]}
        cells = [f"{by[t]['tokens_per_s']:,} ({by[t]['texts_per_s']:g})" if t in by else "—" for t in threads]
        L.append(f"| `{p['preset']}` | {p['tier']} | {p['license']} | {_size(p['bytes'])} | {p['dims'] or '?'} | " + " | ".join(cells) + " |")
    n = (q["bm25"] or {}).get("n", 0)
    L += ["", f"### Quality (S1 {q['split']} split, {n} of {q['instances']} instances scored)", ""]
    L += ["File Acc@5 / Function Acc@10; hybrid at the default fusion. No floor on a preset that is not the default.", ""]
    L += ["| Ranking | Tier | n | issue text (`raw`) | keywords (`kw`) |", "|---|---|---:|---:|---:|"]
    L.append(f"| BM25 (`grep`) | baseline | {n} | {_acc(q['bm25'], 'raw')} | {_acc(q['bm25'], 'kw')} |")
    L.append(f"| Rueca lexical | baseline | {(q['lexical'] or {}).get('n', 0)} | {_acc(q['lexical'], 'raw')} | {_acc(q['lexical'], 'kw')} |")
    tiers = {p["preset"]: p["tier"] for p in rep["presets"]}
    for name, cells in q["presets"].items():
        L.append(f"| hybrid `{name}` | {tiers.get(name, '?')} | {(cells or {}).get('n', 0)} | {_acc(cells, 'raw')} | {_acc(cells, 'kw')} |")
    L += ["", f"### Partial coverage (`{DEFAULT_PRESET}`, hybrid)", ""]
    L += ["Vectors masked to a share, the others ranked by the lexical-only rule (RFC 0007 §18.4).", ""]
    L += ["| Coverage | n | issue text (`raw`) | keywords (`kw`) |", "|---:|---:|---:|---:|"]
    L.append(f"| 0% (lexical) | {(q['lexical'] or {}).get('n', 0)} | {_acc(q['lexical'], 'raw')} | {_acc(q['lexical'], 'kw')} |")
    for share, cells in q["partial"].items():
        L.append(f"| {share}% | {(cells or {}).get('n', 0)} | {_acc(cells, 'raw')} | {_acc(cells, 'kw')} |")
    full = q["presets"].get(DEFAULT_PRESET)
    L.append(f"| 100% | {(full or {}).get('n', 0)} | {_acc(full, 'raw')} | {_acc(full, 'kw')} |")
    return "\n".join(L) + "\n"
