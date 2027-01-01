//! The model registry through the command line (RFC 0007 §18.5): custom
//! models by environment, validation, named backends, `rueca vectors gc`.
//!
//! - Without weights: every validation error names the variable, before
//!   anything is published; a lexical run ignores the variables. Always
//!   runs.
//! - End to end with a real small model, used as a custom one: `rueca
//!   index --embed` with `RUECA_EMBED_MODEL`, hybrid answers, and what a
//!   process without the variable says. Runs only with
//!   `RUECA_EMBED_TESTS=1` and a GGUF embedder at `$RUECA_TEST_GGUF` or,
//!   by default, the `minilm-l6-22m` weights in the cache (46 MB;
//!   `$RUECA_MODEL_DIR`, else `~/.cache/rueca/models`); otherwise it
//!   passes without running.

mod common;

use std::path::{Path, PathBuf};

use common::{python_project, rueca, stdout_json, write};
use rueca_embed::gguf::synthetic;
use serde_json::{Value, json};

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn gguf(dir: &Path, name: &str, bytes: &[u8]) -> String {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p.to_string_lossy().into_owned()
}

/// The environment of a failing run and what its error must say.
type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);

/// Every bad model spec fails `rueca index --embed` with an error that
/// names the variable, and nothing is published.
#[test]
fn a_bad_model_spec_fails_with_a_clear_error_before_anything_is_published() {
    let p = python_project();
    let models = p.dir.path().join("models");
    std::fs::create_dir_all(&models).unwrap();
    let good = gguf(&models, "good.gguf", &synthetic("bert", 384, 512, Some(1)));
    let unpooled = gguf(&models, "unpooled.gguf", &synthetic("bert", 384, 512, None));
    let short = gguf(&models, "short.gguf", &synthetic("bert", 384, 256, Some(1)));
    let junk = gguf(&models, "junk.gguf", b"these are not weights");
    let missing = models.join("missing.gguf").to_string_lossy().into_owned();
    let file = models.join("models.toml");
    std::fs::write(
        &file,
        format!(
            "[[model]]\nname = \"wide\"\npath = {good:?}\ndims = 768\n\n\
             [[model]]\nname = \"judge\"\nrole = \"reranker\"\npath = {good:?}\n"
        ),
    )
    .unwrap();
    let file = file.to_string_lossy().into_owned();
    let cases: &[Case] = &[
        (&[("RUECA_EMBED_MODEL", &missing)], &["RUECA_EMBED_MODEL", "is not a file"]),
        (&[("RUECA_EMBED_MODEL", &junk)], &["RUECA_EMBED_MODEL", "not a GGUF file"]),
        (&[("RUECA_EMBED_MODEL", &unpooled)], &["declares no pooling", "RUECA_EMBED_POOLING"]),
        (&[("RUECA_EMBED_MODEL", &good), ("RUECA_EMBED_POOLING", "cls")], &["pooling = `cls`", "declares `mean`"]),
        (
            &[("RUECA_EMBED_MODEL", &good), ("RUECA_EMBED_MODEL_SHA256", &"0".repeat(64))],
            &["RUECA_EMBED_MODEL", "sha256 mismatch"],
        ),
        (
            &[("RUECA_EMBED_MODEL", &good), ("RUECA_EMBED_PRESET", "qwen3-0.6b-q8")],
            &["RUECA_EMBED_PRESET and RUECA_EMBED_MODEL are both set"],
        ),
        (&[("RUECA_EMBED_MODEL", &short)], &["token budget", "512", "256 tokens"]),
        (&[("RUECA_EMBED_INSTRUCTION", "Find code")], &["RUECA_EMBED_INSTRUCTION", "without RUECA_EMBED_MODEL"]),
        (&[("RUECA_EMBED_MODEL", "https://example.org/m.gguf")], &["RUECA_EMBED_MODEL", "needs its `sha256`"]),
        (&[("RUECA_EMBED_PRESET", "nope")], &["unknown preset `nope`", "qwen3-0.6b-q8", "minilm-l6-22m"]),
        (
            &[("RUECA_MODELS_FILE", &file), ("RUECA_EMBED_PRESET", "custom:wide")],
            &["RUECA_MODELS_FILE", "model `wide`", "dims = 768", "width is 384"],
        ),
        (
            &[("RUECA_MODELS_FILE", &file), ("RUECA_EMBED_PRESET", "custom:judge")],
            &["`custom:judge` is a reranker, not an embedder"],
        ),
        (&[("RUECA_MODELS_FILE", &missing)], &["RUECA_MODELS_FILE", "cannot read it"]),
        (&[("RUECA_EMBED_SWITCH_COVERAGE", "1.5")], &["RUECA_EMBED_SWITCH_COVERAGE", "within 0..=1"]),
        (&[("RUECA_EMBED_BACKEND", "opencl")], &["RUECA_EMBED_BACKEND", "`metal`, `cuda` or `vulkan`"]),
        (&[("RUECA_EMBED_BACKEND", "vulkan")], &["RUECA_EMBED_BACKEND", "no vulkan backend", "Cargo feature `vulkan`"]),
    ];
    for (env, needles) in cases {
        let out = rueca(&p.store).envs(env.iter().copied()).arg("index").arg(&p.root).arg("--embed").output().unwrap();
        let err = stderr(&out);
        assert!(!out.status.success(), "{env:?} must fail");
        for n in *needles {
            assert!(err.contains(n), "{env:?}: expected `{n}` in: {err}");
        }
    }
    let status = stdout_json(&rueca(&p.store).args(["--json", "status"]).output().unwrap());
    assert!(status["roots"].as_array().unwrap().is_empty(), "nothing was published: {status}");
    // `rueca serve` checks the catalogue when it starts.
    #[cfg(feature = "service")]
    {
        let out =
            rueca(&p.store).env("RUECA_EMBED_MODEL", &missing).args(["serve", "--check-config"]).output().unwrap();
        let err = stderr(&out);
        assert!(!out.status.success() && err.contains("RUECA_EMBED_MODEL") && err.contains("is not a file"), "{err}");
    }
    // Embedding off: a lexical index does not look at any of it.
    let out = rueca(&p.store)
        .env("RUECA_EMBED_MODEL", &missing)
        .env("RUECA_EMBED_BACKEND", "vulkan")
        .arg("index")
        .arg(&p.root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

/// A named GPU backend is accepted when the build has it; on a build with
/// another one (or none) the error says how to get it.
#[test]
fn a_named_backend_the_build_has_is_accepted() {
    let p = python_project();
    let info =
        |backend: &str| rueca(&p.store).env("RUECA_EMBED_BACKEND", backend).args(["embed", "--info"]).output().unwrap();
    for name in ["auto", "cpu"] {
        assert!(info(name).status.success(), "{name}");
    }
    let built = rueca_embed::budget::built_gpu();
    for (name, backend) in [("metal", rueca_embed::Backend::Metal), ("cuda", rueca_embed::Backend::Cuda)] {
        let out = info(name);
        if built == Some(backend) {
            assert!(out.status.success(), "{name}: {}", stderr(&out));
            assert_eq!(stdout_json(&out)["backend"], name);
        } else {
            let err = stderr(&out);
            assert!(!out.status.success() && err.contains(&format!("no {name} backend")), "{name}: {err}");
        }
    }
}

/// A custom model is a catalogue entry like any other: listed as
/// `unmeasured`, described from its GGUF metadata, its weights used in
/// place.
#[test]
fn a_custom_model_is_listed_and_described() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let path = gguf(dir.path(), "acme-embed.gguf", &synthetic("bert", 384, 512, Some(2)));
    let custom = |args: &[&str]| {
        rueca(&store)
            .env("RUECA_EMBED_MODEL", &path)
            .env("RUECA_EMBED_QUERY_PREFIX", "query: ")
            .env("RUECA_EMBED_DOCUMENT_PREFIX", "passage: ")
            .args(args)
            .output()
            .unwrap()
    };
    let list = stdout_json(&custom(&["--json", "models", "list"]));
    let row = list["presets"].as_array().unwrap().iter().find(|p| p["preset"] == "custom:acme-embed").expect("listed");
    assert_eq!((&row["tier"], &row["role"], &row["dims"]), (&json!("unmeasured"), &json!("embedder"), &json!(384)));
    assert_eq!(
        (&row["cache"], &row["pooling"], &row["cpu_tokens_per_s"]),
        (&json!("verified"), &json!("cls"), &Value::Null)
    );
    // It is the model in use: `rueca embed --info` describes it.
    let info = stdout_json(&custom(&["embed", "--info"]));
    assert_eq!(
        (&info["preset"], &info["dims"], &info["pooling"]),
        (&json!("custom:acme-embed"), &json!(384), &json!("cls"))
    );
    assert_eq!((&info["query_prefix"], &info["document_prefix"]), (&json!("query: "), &json!("passage: ")));
    assert_eq!(info["model_sha256"].as_str().map(str::len), Some(64));
    // The document prefix is keyed: another prefix is another vector space.
    let other = rueca(&store).env("RUECA_EMBED_MODEL", &path).args(["embed", "--info"]).output().unwrap();
    assert_ne!(stdout_json(&other)["embed_key"], info["embed_key"]);
    // Its file is where it was, and Rueca does not delete it.
    let out = custom(&["models", "path", "custom:acme-embed"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), std::fs::canonicalize(&path).unwrap().to_string_lossy());
    let out = custom(&["models", "rm", "custom:acme-embed"]);
    assert!(!out.status.success() && stderr(&out).contains("used in place"), "{}", stderr(&out));
    assert!(Path::new(&path).exists());
    // A file that is not a model fails when it is loaded, naming it.
    write(dir.path(), "proj/a.py", "def a():\n    return 1\n");
    let out = custom(&["index", &dir.path().join("proj").to_string_lossy(), "--embed"]);
    assert!(!out.status.success() && stderr(&out).contains("custom:acme-embed"), "{}", stderr(&out));
}

/// `rueca models import` registers a local copy of a preset's file (a
/// conversion made offline, or one whose download is not published), and
/// refuses any other file. The encoder conversions are published: `rueca
/// models list` says they are available.
#[test]
fn models_import_refuses_a_file_that_is_not_the_pinned_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let file = gguf(dir.path(), "mine.gguf", &synthetic("bert", 384, 512, Some(1)));
    let out = rueca(&store).args(["models", "import", "minilm-l6-22m", &file]).output().unwrap();
    assert!(!out.status.success() && stderr(&out).contains("pins 46226848 bytes"), "{}", stderr(&out));
    assert!(!store.join("models").exists(), "nothing was copied");
    let list = rueca(&store).env_remove("RUECA_MODEL_DIR").args(["--json", "models", "list"]).output().unwrap();
    let list = stdout_json(&list);
    for name in ["coderank-137m", "coderank-137m-q8", "granite-small-47m", "minilm-l6-22m"] {
        let row = list["presets"].as_array().unwrap().iter().find(|r| r["preset"] == name).unwrap();
        assert_eq!((&row["status"], &row["cache"]), (&json!("available"), &json!("missing")), "{row}");
    }
}

/// `rueca vectors gc` on a store with nothing to collect, and under a
/// shared `RUECA_VECTOR_DIR`, where only a named directory is deleted.
#[test]
fn vectors_gc_deletes_only_what_is_named_in_a_shared_directory() {
    let p = python_project();
    assert!(rueca(&p.store).arg("index").arg(&p.root).output().unwrap().status.success());
    let empty = stdout_json(&rueca(&p.store).args(["--json", "vectors", "gc"]).output().unwrap());
    assert_eq!((&empty["dirs"], &empty["shared"], &empty["freed_bytes"]), (&json!([]), &json!(false), &json!(0)));

    // An unreferenced cache directory, as a model switch leaves one.
    let shared = p.dir.path().join("shared-vectors");
    let key = "ab".repeat(32);
    rueca_segment::vcache::VectorCache::create(&shared, &key, 8).unwrap();
    let gc = |args: &[&str]| {
        let out =
            rueca(&p.store).env("RUECA_VECTOR_DIR", &shared).args(["--json", "vectors", "gc"]).args(args).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        stdout_json(&out)
    };
    let r = gc(&["--grace", "0"]);
    assert_eq!((&r["shared"], &r["dirs"][0]["action"]), (&json!(true), &json!("not_named")), "{r}");
    assert!(shared.join(&key).exists());
    let r = gc(&["--key", "abab"]);
    assert_eq!(r["dirs"][0]["action"], "within_grace", "{r}");
    let r = gc(&["--key", "abab", "--grace", "0", "--dry-run"]);
    assert_eq!((&r["dirs"][0]["action"], &r["dry_run"]), (&json!("removed"), &json!(true)), "{r}");
    assert!(shared.join(&key).exists());
    let r = gc(&["--key", "abab", "--grace", "0"]);
    assert_eq!(r["dirs"][0]["action"], "removed", "{r}");
    assert!(r["freed_bytes"].as_u64().unwrap() > 0 && !shared.join(&key).exists());
    let out = rueca(&p.store).env("RUECA_VECTOR_DIR", &shared).args(["vectors", "gc", "--key", "ff"]).output().unwrap();
    assert!(!out.status.success() && stderr(&out).contains("no vector cache directory starts with `ff`"));
    let out = rueca(&p.store).args(["vectors", "gc", "--grace", "soon"]).output().unwrap();
    assert!(!out.status.success() && stderr(&out).contains("expected a duration"), "{}", stderr(&out));
}

/// A real GGUF embedder for the end-to-end test, or `None` to skip.
fn test_gguf() -> Option<PathBuf> {
    if std::env::var("RUECA_EMBED_TESTS").ok().as_deref() != Some("1") {
        eprintln!("skipped: set RUECA_EMBED_TESTS=1 with a small GGUF embedder at $RUECA_TEST_GGUF");
        return None;
    }
    let path = std::env::var_os("RUECA_TEST_GGUF").map(PathBuf::from).or_else(|| {
        let models = std::env::var_os("RUECA_MODEL_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/rueca/models")))?;
        Some(models.join("minilm-l6-22m").join("all-MiniLM-L6-v2-F16.gguf"))
    })?;
    if !path.is_file() {
        eprintln!("skipped: no GGUF embedder at {}", path.display());
        return None;
    }
    Some(path)
}

/// A custom model by environment, end to end with real weights: indexed,
/// queried in hybrid mode, and switched to without a lexical gap.
#[test]
fn a_custom_model_embeds_and_answers_end_to_end() {
    let Some(model) = test_gguf() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("proj"), dir.path().join("store"));
    write(
        &root,
        "app/settings.py",
        "import tomllib\n\n\ndef load_settings(path):\n    with open(path, \"rb\") as fh:\n        return tomllib.load(fh)\n",
    );
    write(
        &root,
        "app/draw.py",
        "def draw_widget(canvas):\n    canvas.paint()\n\n\ndef mean(xs):\n    return sum(xs) / len(xs)\n",
    );
    // The model is copied: the test owns the file and its sha256 record.
    let own = dir.path().join("tiny-embedder.gguf");
    std::fs::copy(&model, &own).unwrap();
    let with_model = |c: &mut assert_cmd::Command| {
        c.env("RUECA_EMBED_MODEL", &own).env_remove("RUECA_MODEL_DIR");
    };
    let mut index = rueca(&store);
    with_model(&mut index);
    let out = index.env("RUECA_EMBED", "1").args(["--json", "index"]).arg(&root).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let v = stdout_json(&out)["vectors"].clone();
    assert_eq!((v["preset"].as_str(), v["publications"].as_u64()), (Some("custom:tiny-embedder"), Some(2)), "{v}");
    assert_eq!((v["units"].as_u64(), v["embedded"].as_u64()), (Some(3), Some(3)), "{v}");
    assert!(own.with_extension("gguf.rueca-sha256").exists(), "the sha256 is recorded next to the file");

    let search = |custom: bool| -> Value {
        let mut c = rueca(&store);
        if custom {
            with_model(&mut c);
        }
        let args = json!({"query": "read the configuration file", "limit": 3, "labels": ["Function"]});
        let out = c.arg("--root").arg(&root).args(["query", "search_symbols", &args.to_string()]).output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        stdout_json(&out)
    };
    let hybrid = search(true);
    assert_eq!(hybrid["retrieval"]["mode"], "hybrid", "{hybrid}");
    assert!(hybrid["retrieval"]["model"].as_str().unwrap().starts_with("custom:tiny-embedder:"), "{hybrid}");
    assert_eq!(hybrid["results"][0]["symbols"][0]["name"], "load_settings", "{hybrid}");
    // A process that was not told about the model answers lexically and
    // says which variables declare it.
    let lexical = search(false);
    assert_eq!(lexical["retrieval"]["mode"], "lexical", "{lexical}");
    let warning = lexical["retrieval"]["warnings"][0].as_str().unwrap();
    assert!(warning.contains("custom:tiny-embedder") && warning.contains("RUECA_EMBED_MODEL"), "{warning}");

    // `rueca status` names the custom model; nothing is unreferenced yet.
    let st = stdout_json(&rueca(&store).args(["--json", "status"]).output().unwrap());
    assert_eq!(st["roots"][0]["vectors"]["preset"], "custom:tiny-embedder", "{st}");
    let gc = stdout_json(&rueca(&store).args(["--json", "vectors", "gc", "--grace", "0"]).output().unwrap());
    assert_eq!(gc["dirs"].as_array().map(Vec::len), Some(1), "{gc}");
    assert_eq!(gc["dirs"][0]["action"], "referenced", "{gc}");

    // The same weights with a document prefix are another vector space: a
    // model switch. It ends on the new one, and the old directory can go.
    let mut switch = rueca(&store);
    with_model(&mut switch);
    let out = switch
        .env("RUECA_EMBED_DOCUMENT_PREFIX", "passage: ")
        .args(["--json", "index"])
        .arg(&root)
        .arg("--embed")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let v = stdout_json(&out)["vectors"].clone();
    assert_eq!(
        (v["serving"].as_str(), v["kept"].as_u64(), v["embedded"].as_u64()),
        (Some("custom:tiny-embedder"), Some(3), Some(3)),
        "{v}"
    );
    let gc = stdout_json(&rueca(&store).args(["--json", "vectors", "gc", "--grace", "0"]).output().unwrap());
    let actions: Vec<&str> = gc["dirs"].as_array().unwrap().iter().map(|d| d["action"].as_str().unwrap()).collect();
    assert_eq!(actions.iter().filter(|a| **a == "removed").count(), 1, "{gc}");
    assert_eq!(actions.iter().filter(|a| **a == "referenced").count(), 1, "{gc}");
}
