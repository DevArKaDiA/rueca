from rueca_bench.common import load_manifest
from rueca_bench.corpus import clone_url


def test_a_moved_repository_keeps_its_id_and_is_fetched_from_its_new_place():
    assert clone_url("calogica/dbt-date") == "https://github.com/godatadriven/dbt-date.git"
    assert clone_url("dbt-labs/dbt-utils") == "https://github.com/dbt-labs/dbt-utils.git"


def test_every_moved_repository_is_still_pinned_under_its_old_id():
    manifest = load_manifest()
    pinned = {r["repo"] for r in manifest["s1"]["repos"] if "repo" in r}
    for old, new in manifest["corpus"]["moved"].items():
        assert old in pinned and new not in pinned, (old, new)
