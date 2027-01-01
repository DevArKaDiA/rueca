//! Rerankers, endpoints and provider presets through the command line
//! (RFC 0007 §18.6, §18.9 row C), against local fakes: no real endpoint or
//! provider is called.
//!
//! - Always runs: the reranker stage is off by default and then changes
//!   nothing; an endpoint or a provider preset without `allow_remote` is
//!   refused before anything is indexed or sent; a reranker endpoint and a
//!   provider preset work end to end against a fake, and the answer says
//!   what left the machine.
//! - With real weights (`RUECA_EMBED_TESTS=1` and the `minilm-l6-22m` and
//!   `granite-small-47m` files in the cache; otherwise it passes without
//!   running): an accelerator endpoint that serves the preset's weights
//!   passes the probe and embeds the repository, and one that serves
//!   another model of the same width is refused.

mod common;

use std::path::{Path, PathBuf};

use common::{Seen, python_project, rueca, serve, stdout_json, write};
use rueca_embed::hashing::HashingEmbedder;
use rueca_embed::{EmbedInput, Embedder};
use serde_json::{Value, json};

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn allow_remote(store: &Path, allowed: bool) {
    std::fs::create_dir_all(store).unwrap();
    std::fs::write(store.join("rueca.toml"), format!("[retrieval]\nallow_remote = {allowed}\n")).unwrap();
}

fn roots(store: &Path) -> Vec<Value> {
    let out = rueca(store).args(["--json", "status"]).output().unwrap();
    let st: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    st["roots"].as_array().cloned().unwrap_or_default()
}

fn search(store: &Path, root: &Path, env: &[(&str, &str)], args: &Value) -> std::process::Output {
    let mut c = rueca(store);
    c.envs(env.iter().copied());
    c.arg("--root").arg(root).args(["query", "search_symbols", &args.to_string()]).output().unwrap()
}

/// Symbol names in rank order (results are grouped by file).
fn ranked(r: &Value) -> Vec<String> {
    let mut v: Vec<(f64, String)> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["symbols"].as_array().unwrap().iter())
        .map(|s| (s["score"].as_f64().unwrap_or(0.0), s["name"].as_str().unwrap().to_string()))
        .collect();
    v.sort_by(|a, b| b.0.total_cmp(&a.0));
    v.into_iter().map(|(_, n)| n).collect()
}

/// The reranker is off unless the deployer turns it on: naming a preset
/// or a candidate count does not, and the answers are the same bytes.
#[test]
fn the_reranker_is_off_by_default_and_changes_nothing() {
    let p = python_project();
    common::index(&p);
    for args in [
        json!({"query": "invoice service", "scores": true}),
        json!({"query": "validate", "mode": "lexical", "limit": 3}),
        json!({"query": "save", "format": "verbose"}),
    ] {
        let plain = search(&p.store, &p.root, &[], &args);
        assert!(plain.status.success(), "{}", stderr(&plain));
        assert!(!String::from_utf8_lossy(&plain.stdout).contains("reranker"));
        for env in [
            &[("RUECA_RERANK", "0")][..],
            &[("RUECA_RERANK_PRESET", "qwen3-reranker-0.6b-q8"), ("RUECA_RERANK_K", "20")],
            &[("RUECA_RERANK", "off"), ("RUECA_RERANK_PRESET", "nope")],
            // Off, nothing of the stage is read: a wrong value is not even
            // an error.
            &[("RUECA_RERANK_K", "0")],
            &[("RUECA_RERANK_ENDPOINT", "http://127.0.0.1:9")],
        ] {
            let out = search(&p.store, &p.root, env, &args);
            assert!(out.status.success(), "{}", stderr(&out));
            assert_eq!(out.stdout, plain.stdout, "{env:?} {args}");
        }
    }
    // Turned on without weights: the first-stage order, and why.
    let args = json!({"query": "invoice service", "scores": true});
    let plain = stdout_json(&search(&p.store, &p.root, &[], &args));
    let on = stdout_json(&search(&p.store, &p.root, &[("RUECA_RERANK", "1")], &args));
    assert_eq!(on["results"], plain["results"]);
    let w = on["retrieval"]["warnings"][0].as_str().unwrap();
    assert!(w.starts_with("reranking unavailable, first-stage order kept"), "{w}");
    assert!(w.contains("qwen3-reranker-0.6b-q8") && w.contains("RUECA_MODEL_DIR"), "{w}");
    // A bad setting is reported the same way, with the variable's name.
    let bad = stdout_json(&search(&p.store, &p.root, &[("RUECA_RERANK", "1"), ("RUECA_RERANK_K", "0")], &args));
    assert!(bad["retrieval"]["warnings"][0].as_str().unwrap().contains("RUECA_RERANK_K"), "{bad}");
    let embedder = stdout_json(&search(&p.store, &p.root, &[("RUECA_RERANK", "qwen3-0.6b-q8")], &args));
    assert!(embedder["retrieval"]["warnings"][0].as_str().unwrap().contains("is an embedder, not a reranker"));
}

/// Nothing leaves the process without `allow_remote`: an accelerator
/// endpoint and a provider preset are refused before anything is indexed,
/// with the variable and the key by name.
#[test]
fn an_endpoint_or_a_provider_without_allow_remote_is_refused() {
    let p = python_project();
    let (url, seen) = serve(|_| json!({}));
    let index = |env: &[(&str, &str)], embed: &str| {
        let mut c = rueca(&p.store);
        c.envs(env.iter().copied());
        c.arg("index").arg(&p.root).arg(embed).output().unwrap()
    };
    let endpoint = [("RUECA_EMBED_ENDPOINT", url.as_str()), ("RUECA_EMBED_ENDPOINT_MODEL", "served")];
    let file = p.store.join("rueca.toml");
    for setup in [None, Some(false)] {
        if let Some(allowed) = setup {
            allow_remote(&p.store, allowed);
        }
        let out = index(&endpoint, "--embed");
        assert!(!out.status.success());
        let err = stderr(&out);
        assert!(
            err.contains(&format!("RUECA_EMBED_ENDPOINT would send the text of every embedded symbol to {url}")),
            "{err}"
        );
        assert!(err.contains(&format!("`[retrieval] allow_remote = true` in {}", file.display())), "{err}");
        let out = index(&[], "--embed=remote:voyage/voyage-code-3");
        assert!(!out.status.success());
        let err = stderr(&out);
        assert!(err.contains("the preset `remote:voyage/voyage-code-3` would send"), "{err}");
        assert!(err.contains("and then every query, to the voyage API") && err.contains("allow_remote"), "{err}");
    }
    assert!(roots(&p.store).is_empty(), "nothing was indexed");
    assert!(seen.lock().unwrap().is_empty(), "nothing was sent");

    // An endpoint that is half declared names the missing variable.
    let err = stderr(&index(&[("RUECA_EMBED_ENDPOINT", url.as_str())], "--embed"));
    assert!(err.contains("RUECA_EMBED_ENDPOINT is set without RUECA_EMBED_ENDPOINT_MODEL"), "{err}");
    // Allowed, a provider still needs its key, by name; an unknown
    // provider and an endpoint next to a provider preset are errors.
    allow_remote(&p.store, true);
    let err = stderr(&index(&[], "--embed=remote:voyage/voyage-code-3"));
    assert!(err.contains("VOYAGE_API_KEY"), "{err}");
    let err = stderr(&index(&[], "--embed=remote:acme/model"));
    assert!(err.contains("unknown provider `acme`"), "{err}");
    let err = stderr(&index(&[], "--embed=remote:bedrock/titan-embed-text-v2"));
    assert!(err.contains("Bedrock is not implemented"), "{err}");
    let mut both = endpoint.to_vec();
    both.push(("VOYAGE_API_KEY", "k"));
    let err = stderr(&index(&both, "--embed=remote:voyage/voyage-code-3"));
    assert!(err.contains("RUECA_EMBED_ENDPOINT is set with the provider preset"), "{err}");
    assert!(roots(&p.store).is_empty());
    assert!(seen.lock().unwrap().is_empty());
}

/// A reranker endpoint end to end: refused without `allow_remote`; with
/// it, the first candidates take the server's order and the answer says
/// that the query and the candidates left the machine.
#[test]
fn a_reranker_endpoint_reranks_and_the_answer_says_so() {
    let p = python_project();
    common::index(&p);
    // Prefers the candidate whose text raises a `ValueError`.
    let (url, seen) = serve(|req| {
        let docs = req.body["documents"].as_array().unwrap();
        let rows: Vec<Value> = docs
            .iter()
            .enumerate()
            .map(|(i, d)| json!({"index": i, "relevance_score": if d.as_str().unwrap().contains("ValueError") { 0.97 } else { 0.02 }}))
            .collect();
        json!({"results": rows})
    });
    let env = [("RUECA_RERANK", "1"), ("RUECA_RERANK_ENDPOINT", url.as_str()), ("RUECA_RERANK_ENDPOINT_MODEL", "bge")];
    let args = json!({"query": "validate save base", "scores": true, "limit": 10});
    let first = stdout_json(&search(&p.store, &p.root, &[], &args));
    assert_ne!(ranked(&first)[0], "issue", "{first}");

    let refused = stdout_json(&search(&p.store, &p.root, &env, &args));
    assert_eq!(refused["results"], first["results"]);
    let w = refused["retrieval"]["warnings"][0].as_str().unwrap();
    assert!(w.contains("RUECA_RERANK_ENDPOINT would send each query and the text of its first candidates"), "{w}");
    assert!(seen.lock().unwrap().is_empty());

    allow_remote(&p.store, true);
    let r = stdout_json(&search(&p.store, &p.root, &env, &args));
    assert_eq!(ranked(&r)[0], "issue", "{r}");
    assert_eq!(r["retrieval"]["remote"], json!(["rerank"]));
    assert!(r["retrieval"]["reranker"]["model"].as_str().unwrap().starts_with("endpoint:bge:"), "{r}");
    assert_eq!(r["retrieval"]["reranker"]["k"].as_u64(), Some(ranked(&first).len() as u64));
    let seen = seen.lock().unwrap();
    assert_eq!((seen.len(), seen[0].path.as_str()), (1, "/v1/rerank"));
    assert_eq!((&seen[0].body["model"], &seen[0].body["query"]), (&json!("bge"), &json!("validate save base")));
    assert!(seen[0].body["documents"][0].as_str().unwrap().starts_with("python "), "canonical text");
}

/// A fake Voyage embeddings API: the hashing embedder at 1024 dimensions.
fn voyage(req: &Seen) -> Value {
    let model = HashingEmbedder::new(1024, 1, 512);
    let inputs: Vec<EmbedInput> =
        req.body["input"].as_array().unwrap().iter().map(|t| EmbedInput::document(t.as_str().unwrap())).collect();
    let data: Vec<Value> = model
        .embed(&inputs)
        .unwrap()
        .into_iter()
        .enumerate()
        .map(|(i, v)| json!({"index": i, "embedding": v}))
        .collect();
    json!({"data": data})
}

/// A provider preset end to end: the documents and, at query time, the
/// query go to the provider (the documented exception), only with
/// `allow_remote`, and the answer says so.
#[test]
fn a_provider_preset_embeds_and_answers_through_the_provider() {
    let p = python_project();
    let (url, seen) = serve(voyage);
    allow_remote(&p.store, true);
    let provider = [("RUECA_VOYAGE_BASE_URL", url.as_str()), ("VOYAGE_API_KEY", "test-key")];
    let mut index = rueca(&p.store);
    index.envs(provider);
    let out = index.args(["--json", "index"]).arg(&p.root).arg("--embed=remote:voyage/voyage-code-3").output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let v = stdout_json(&out)["vectors"].clone();
    assert_eq!(v["preset"], "remote:voyage/voyage-code-3", "{v}");
    assert!(v["embedded"].as_u64().unwrap() >= 5 && v["dims"] == 1024, "{v}");
    let documents = seen.lock().unwrap().len();
    assert!(documents >= 1);
    assert!(seen.lock().unwrap().iter().all(|r| r.body["input_type"] == "document"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("symbol text leaves this machine"), "{}", stderr(&out));

    let args = json!({"query": "issue an invoice", "scores": true});
    let r = stdout_json(&search(&p.store, &p.root, &provider, &args));
    assert_eq!(r["retrieval"]["mode"], "hybrid", "{r}");
    assert!(r["retrieval"]["model"].as_str().unwrap().starts_with("remote:voyage/voyage-code-3:"), "{r}");
    assert_eq!(r["retrieval"]["remote"], json!(["query"]), "{r}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), documents + 1);
        let last = seen.last().unwrap();
        assert_eq!((&last.body["input_type"], &last.body["input"]), (&json!("query"), &json!(["issue an invoice"])));
    }
    // `mode: lexical` sends nothing.
    let lexical = stdout_json(&search(&p.store, &p.root, &provider, &json!({"query": "issue", "mode": "lexical"})));
    assert!(lexical["retrieval"].get("remote").is_none());
    // The store no longer allows it: the query stays here, the answer is
    // lexical and says why.
    allow_remote(&p.store, false);
    let r = stdout_json(&search(&p.store, &p.root, &provider, &args));
    assert_eq!(r["retrieval"]["mode"], "lexical", "{r}");
    let w = r["retrieval"]["warnings"][0].as_str().unwrap();
    assert!(w.contains("would send each query to the voyage API") && w.contains("allow_remote"), "{w}");
    assert!(r["retrieval"].get("remote").is_none());
    assert_eq!(seen.lock().unwrap().len(), documents + 1, "nothing more was sent");
}

/// The weights cache, when the real-weights test may run.
fn models_dir() -> Option<PathBuf> {
    if std::env::var("RUECA_EMBED_TESTS").ok().as_deref() != Some("1") {
        eprintln!("skipped: set RUECA_EMBED_TESTS=1 with minilm-l6-22m and granite-small-47m in the cache");
        return None;
    }
    let dir = std::env::var_os("RUECA_MODEL_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/rueca/models")))?;
    let both = dir.join("minilm-l6-22m/all-MiniLM-L6-v2-F16.gguf").is_file()
        && dir.join("granite-small-47m/granite-embedding-small-english-r2-F16.gguf").is_file();
    if !both {
        eprintln!("skipped: the two encoders are not in {}", dir.display());
    }
    both.then_some(dir)
}

/// An OpenAI-compatible embeddings server that holds the weights of
/// `preset`: each request is embedded by `rueca embed` on the CPU.
fn embeddings_server(models: PathBuf, preset: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
    serve(move |req| {
        let dir = tempfile::tempdir().unwrap();
        let lines: String = req.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{}\n", json!({"id": i, "text": t})))
            .collect();
        let input = dir.path().join("in.jsonl");
        std::fs::write(&input, lines).unwrap();
        let out = rueca(dir.path())
            .env("RUECA_MODEL_DIR", &models)
            .args(["embed", "--cpu", "--preset", preset, "--input"])
            .arg(&input)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let data: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|row| json!({"index": row["id"], "embedding": row["vector"]}))
            .collect();
        json!({"object": "list", "data": data})
    })
}

/// The acceptance of RFC 0007 §18.9, row C, with real models: the probe
/// lets a server with the preset's weights embed the repository, and
/// refuses one with other weights of the same width.
#[test]
fn the_probe_tells_the_presets_weights_from_another_models() {
    let Some(models) = models_dir() else { return };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("proj");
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
    let index = |store: &Path, url: &str| {
        allow_remote(store, true);
        rueca(store)
            .env("RUECA_MODEL_DIR", &models)
            .env("RUECA_EMBED_BACKEND", "cpu")
            .env("RUECA_EMBED_ENDPOINT", url)
            .env("RUECA_EMBED_ENDPOINT_MODEL", "served")
            .args(["--json", "index"])
            .arg(&root)
            .arg("--embed=minilm-l6-22m")
            .output()
            .unwrap()
    };
    // The same weights: the probe passes and the endpoint embeds.
    let same_store = dir.path().join("same");
    let (same, seen) = embeddings_server(models.clone(), "minilm-l6-22m");
    let out = index(&same_store, &same);
    assert!(out.status.success(), "{}", stderr(&out));
    let v = stdout_json(&out)["vectors"].clone();
    assert_eq!((v["preset"].as_str(), v["embedded"].as_u64()), (Some("minilm-l6-22m"), Some(3)), "{v}");
    assert_eq!(seen.lock().unwrap().len(), 2, "the probe, then the repository's three texts");
    assert_eq!(seen.lock().unwrap()[1].body["input"].as_array().map(Vec::len), Some(3));
    // The vectors are the preset's: a query embedded here finds its
    // function, and nothing leaves the machine to answer.
    let requests = seen.lock().unwrap().len();
    let args = json!({"query": "read the configuration file", "limit": 3, "labels": ["Function"]});
    let r = stdout_json(&search(&same_store, &root, &[("RUECA_MODEL_DIR", models.to_str().unwrap())], &args));
    assert_eq!(r["retrieval"]["mode"], "hybrid", "{r}");
    assert_eq!(r["results"][0]["symbols"][0]["name"], "load_settings", "{r}");
    assert!(r["retrieval"].get("remote").is_none(), "{r}");
    assert_eq!(seen.lock().unwrap().len(), requests, "the query was embedded locally");

    // Another model of the same width (384): refused, nothing embedded.
    let other_store = dir.path().join("other");
    let (other, seen) = embeddings_server(models.clone(), "granite-small-47m");
    let out = index(&other_store, &other);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("does not serve the weights of `minilm-l6-22m`") && err.contains("mean cosine"), "{err}");
    assert_eq!(seen.lock().unwrap().len(), 1, "only the probe");
    // The snapshot stays lexical, and `rueca status` says why.
    let published = roots(&other_store);
    let embedding = &published[0]["vectors"]["embedding"];
    assert_eq!((&embedding["state"], &embedding["units"]["embedded"]), (&json!("failed"), &json!(0)), "{published:?}");
    assert_eq!(embedding["backend"], "endpoint");
    assert!(embedding["error"].as_str().unwrap().contains("does not serve the weights"), "{embedding}");
}
