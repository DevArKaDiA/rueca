"""`rueca-bench presets` (RFC 0007 §18.8): thread counts, run tags and the
rendered tables, without a binary or cached runs."""

from __future__ import annotations

from rueca_bench import presets


def _cells(file_acc: float, func_acc: float, n: int = 10) -> dict:
    one = {"file_acc@5": file_acc, "func_acc@10": func_acc, "n": n, "n_func": n, "failed": 0}
    return {"n": n, "raw": one, "kw": one}


def test_thread_counts_stay_within_the_usable_cores():
    assert presets.thread_counts(10) == [1, 2, 4, 8, 9]
    assert presets.thread_counts(4) == [1, 2, 3, 4]
    assert presets.thread_counts(1) == [1]
    assert presets.thread_counts(None) == [1]


def test_tags_name_the_preset_and_the_mask():
    assert presets.tag("qwen3-0.6b-q8") == "qwen3-0.6b-q8-a0.5-n100-minmax"
    assert presets.tag("qwen3-0.6b-q8", 0.75) == "qwen3-0.6b-q8-a0.5-n100-minmax-cov75"
    assert presets.MASKS == (0.5, 0.75, 0.9, 0.99)


def test_render_shows_every_preset_and_no_floor():
    rep = {
        "host": {"cpu": "Test CPU", "logical_cores": 8, "usable_cores": 4, "os": "Linux 6"},
        "threads": [1, 2, 3, 4],
        "presets": [
            {
                "preset": "qwen3-0.6b-q8",
                "tier": "default",
                "license": "Apache-2.0",
                "bytes": 639_150_592,
                "dims": 1024,
                "throughput": [{"threads": 1, "tokens_per_s": 190, "texts_per_s": 0.9}, {"threads": 4, "tokens_per_s": 700, "texts_per_s": 3.3}],
            },
            {"preset": "custom:acme", "tier": "unmeasured", "license": "unknown", "bytes": 0, "dims": 0, "throughput": []},
        ],
        "quality": {
            "split": "calibration",
            "instances": 12,
            "bm25": _cells(0.7, 0.5),
            "lexical": _cells(0.72, 0.55),
            "presets": {"qwen3-0.6b-q8": _cells(0.8, 0.65), "custom:acme": None},
            "paired": {},
            "partial": {"50": _cells(0.75, 0.6), "75": None, "90": None, "99": _cells(0.8, 0.65)},
        },
    }
    text = presets.render(rep)
    assert "Test CPU, 4 usable cores (8 logical)" in text
    assert "| `qwen3-0.6b-q8` | default | Apache-2.0 | 639 MB | 1024 | 190 (0.9) | — | — | 700 (3.3) |" in text
    # A custom entry is listed with what is known, and is not refused.
    assert "| `custom:acme` | unmeasured | unknown | ? | ? | — | — | — | — |" in text
    assert "| hybrid `custom:acme` | unmeasured | 0 | — / — | — / — |" in text
    assert "| hybrid `qwen3-0.6b-q8` | default | 10 | 80.0 / 65.0 | 80.0 / 65.0 |" in text
    assert "| 0% (lexical) | 10 | 72.0 / 55.0 | 72.0 / 55.0 |" in text
    assert "| 50% | 10 | 75.0 / 60.0 | 75.0 / 60.0 |" in text and "| 75% | 0 | — / — | — / — |" in text
    assert "| 100% | 10 | 80.0 / 65.0 | 80.0 / 65.0 |" in text
    assert "No floor on a preset that is not the default" in text
