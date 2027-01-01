//! The reranker stage of `search_symbols` (RFC 0007 §7.5) with test
//! rerankers: off by default and then byte-equal to the first stage, the
//! final order and the envelope in every mode, paging, the candidate text,
//! and what happens when no reranker can be loaded.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rueca_embed::hashing::HashingEmbedder;
use rueca_embed::{Embedder, ModelMeta, RerankSettings, Reranker};
use rueca_index::vectors::TEXT_BUILDER_VERSION;
use rueca_index::{EmbedConfig, EmbedderLoader, IndexOptions, index_worktree_with_embedder};
use rueca_query::{Engine, QueryEmbedderLoader, RerankerLoader};
use rueca_segment::VectorsMeta;
use serde_json::{Value, json};

const DIMS: usize = 256;
const QUESTION: &str = "where is the settings file parsed";

struct IndexLoader;

impl EmbedderLoader for IndexLoader {
    fn describe(&self, cfg: &EmbedConfig) -> anyhow::Result<ModelMeta> {
        Ok(HashingEmbedder::new(DIMS, TEXT_BUILDER_VERSION, cfg.max_tokens).meta().clone())
    }
    fn check(&self, _: &EmbedConfig) -> anyhow::Result<()> {
        Ok(())
    }
    fn load(&self, cfg: &EmbedConfig) -> anyhow::Result<Box<dyn Embedder>> {
        Ok(Box::new(HashingEmbedder::new(DIMS, TEXT_BUILDER_VERSION, cfg.max_tokens)))
    }
}

struct QueryLoader;

impl QueryEmbedderLoader for QueryLoader {
    fn load(&self, meta: &VectorsMeta) -> anyhow::Result<Arc<dyn Embedder>> {
        Ok(Arc::new(HashingEmbedder::new(DIMS, meta.text_builder_version, meta.token_budget)))
    }
}

/// Scores 1 for a document that holds `word`, else 0, and keeps what it
/// was asked.
struct KeywordReranker {
    word: &'static str,
    seen: Mutex<Vec<(String, Vec<String>)>>,
}

impl Reranker for KeywordReranker {
    fn rerank(&self, query: &str, docs: &[&str]) -> rueca_embed::Result<Vec<f32>> {
        self.seen.lock().unwrap().push((query.to_string(), docs.iter().map(|d| (*d).to_string()).collect()));
        Ok(docs.iter().map(|d| if d.contains(self.word) { 1.0 } else { 0.0 }).collect())
    }
    fn preset(&self) -> &str {
        "keyword"
    }
    fn model_key(&self) -> &str {
        "0123456789abcdef"
    }
}

/// Hands out one reranker, or fails; counts its calls.
struct Loader {
    reranker: Option<Arc<KeywordReranker>>,
    loads: AtomicUsize,
}

impl Loader {
    fn keyword(word: &'static str) -> Arc<Loader> {
        let reranker = Arc::new(KeywordReranker { word, seen: Mutex::new(Vec::new()) });
        Arc::new(Loader { reranker: Some(reranker), loads: AtomicUsize::new(0) })
    }
}

impl RerankerLoader for Loader {
    fn load(&self, settings: &RerankSettings) -> anyhow::Result<Arc<dyn Reranker>> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        match &self.reranker {
            Some(r) => Ok(r.clone()),
            None => anyhow::bail!(
                "weights for preset `{}` are missing; run `rueca models import`",
                settings.preset.as_deref().unwrap_or("qwen3-reranker-0.6b-q8")
            ),
        }
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn app(root: &Path) {
    write(root, "app/loader.py", "import toml\n\n\ndef load_config(path):\n    return toml.loads(open(path).read())\n");
    write(
        root,
        "app/ui.py",
        "def settings_panel(widget):\n    \"\"\"Draw a settings panel; read its layout.\"\"\"\n    return widget.layout\n\n\ndef read_settings_button(widget):\n    return widget.button\n\n\ndef settings_icon():\n    return 'gear'\n",
    );
    write(root, "app/math.py", "def add(a, b):\n    return a + b\n");
}

fn indexed(embed: bool) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("app"), base.join("store"));
    app(&root);
    let cfg = embed.then(|| EmbedConfig { preset: "hashing".into(), ..EmbedConfig::default() });
    let opts = IndexOptions { root: root.clone(), store: store.clone(), embed: cfg, ..IndexOptions::default() };
    index_worktree_with_embedder(&opts, &[], &IndexLoader).unwrap();
    (dir, root, store)
}

fn engine(store: &Path, root: &Path) -> Engine {
    Engine::new(store.to_path_buf(), Some(root.to_path_buf())).unwrap().with_query_embedder(Arc::new(QueryLoader))
}

fn on(k: usize) -> RerankSettings {
    RerankSettings { on: true, k, ..RerankSettings::default() }
}

/// Result names in rank order.
fn names(r: &Value) -> Vec<String> {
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

/// The queries the byte comparison runs: every mode, a page, a filter.
fn queries() -> Vec<Value> {
    vec![
        json!({"query": QUESTION}),
        json!({"query": QUESTION, "scores": true, "limit": 5}),
        json!({"query": QUESTION, "mode": "lexical", "scores": true}),
        json!({"query": QUESTION, "mode": "hybrid", "scores": true}),
        json!({"query": QUESTION, "mode": "semantic", "scores": true}),
        json!({"query": "settings", "limit": 2, "offset": 1, "scores": true}),
        json!({"query": "settings read", "path_glob": "app/ui.py", "format": "verbose"}),
    ]
}

/// With the stage off, which is the default, the answers are the first
/// stage's byte for byte and no reranker is ever loaded.
#[test]
fn off_by_default_and_byte_equal() {
    let (_dir, root, store) = indexed(true);
    let loader = Loader::keyword("gear");
    let plain = engine(&store, &root);
    let off = engine(&store, &root)
        .with_rerank(RerankSettings { on: false, k: 3, preset: Some("keyword".into()), endpoint: None })
        .with_reranker(loader.clone());
    for q in queries() {
        let a = serde_json::to_vec(&plain.call("search_symbols", q.clone()).unwrap()).unwrap();
        let b = serde_json::to_vec(&off.call("search_symbols", q.clone()).unwrap()).unwrap();
        assert_eq!(a, b, "{q}");
        assert!(!String::from_utf8(a).unwrap().contains("reranker"), "{q}");
    }
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
}

/// The reranker's order for the first K, the first stage's below, in
/// every mode; the envelope names the model; paging reads one ranking.
#[test]
fn reorders_the_first_k_in_every_mode() {
    let (_dir, root, store) = indexed(true);
    let first = engine(&store, &root);
    for mode in ["lexical", "hybrid", "semantic"] {
        let loader = Loader::keyword("gear");
        let e = engine(&store, &root).with_rerank(on(50)).with_reranker(loader.clone());
        let args = json!({"query": QUESTION, "mode": mode, "scores": true, "limit": 10});
        let before = first.call("search_symbols", args.clone()).unwrap();
        let after = e.call("search_symbols", args).unwrap();
        let (b, a) = (names(&before), names(&after));
        assert!(b.contains(&"settings_icon".to_string()), "{mode}: {b:?}");
        assert_eq!(a[0], "settings_icon", "{mode}: {a:?}");
        // The others tie at 0 and keep their first-stage order.
        let rest: Vec<String> = b.iter().filter(|n| *n != "settings_icon").cloned().collect();
        assert_eq!(a[1..], rest[..], "{mode}");
        assert_eq!(after["retrieval"]["mode"], mode);
        assert_eq!(after["retrieval"]["reranker"], json!({"model": "keyword:01234567", "k": b.len()}), "{mode}");
        assert!(after["retrieval"].get("remote").is_none(), "a local reranker sends nothing out");
        assert_eq!(after["retrieval"].get("warnings"), None);
        // The reranker read the question and each candidate's canonical
        // text, once.
        let seen = loader.reranker.as_ref().unwrap().seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, QUESTION);
        assert_eq!(seen[0].1.len(), b.len());
        let icon = seen[0].1.iter().find(|d| d.contains("settings_icon")).unwrap();
        assert!(icon.starts_with("python Function ") && icon.contains("\npath: app/ui.py\n"), "{icon}");
        assert!(icon.contains("return 'gear'"), "{icon}");
        // Paging over the reranked ranking is exact.
        let page =
            e.call("search_symbols", json!({"query": QUESTION, "mode": mode, "scores": true, "limit": 2, "offset": 1}));
        assert_eq!(names(&page.unwrap()), a[1..3].to_vec(), "{mode}");
        assert_eq!(loader.loads.load(Ordering::SeqCst), 1, "loaded once per process");
    }
}

/// Only the first K candidates are reranked; scores stay monotone.
#[test]
fn k_bounds_what_is_reranked() {
    let (_dir, root, store) = indexed(false);
    let args = json!({"query": "settings", "scores": true, "limit": 10});
    let before = names(&engine(&store, &root).call("search_symbols", args.clone()).unwrap());
    let pos = before.iter().position(|n| n == "settings_icon").unwrap();
    assert!(pos >= 1 && before.len() >= 3, "{before:?}");
    // K covers it: it moves to the top.
    let covered = engine(&store, &root).with_rerank(on(pos + 1)).with_reranker(Loader::keyword("gear"));
    let r = covered.call("search_symbols", args.clone()).unwrap();
    assert_eq!(names(&r)[0], "settings_icon");
    assert_eq!(r["retrieval"], json!({"mode": "lexical", "reranker": {"model": "keyword:01234567", "k": pos + 1}}));
    let scores: Vec<f64> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["symbols"].as_array().unwrap().iter())
        .map(|s| s["score"].as_f64().unwrap())
        .collect();
    assert!(scores.iter().all(|s| (0.0..=1.0).contains(s)), "{scores:?}");
    // K stops above it: the order is the first stage's.
    let short = engine(&store, &root).with_rerank(on(pos)).with_reranker(Loader::keyword("gear"));
    assert_eq!(names(&short.call("search_symbols", args).unwrap()), before);
}

/// No reranker: the first-stage order with a warning, and one load
/// attempt for the process.
#[test]
fn a_reranker_that_cannot_load_keeps_the_first_stage_order() {
    let (_dir, root, store) = indexed(true);
    let loader = Arc::new(Loader { reranker: None, loads: AtomicUsize::new(0) });
    let e = engine(&store, &root).with_rerank(on(50)).with_reranker(loader.clone());
    let first = engine(&store, &root);
    for mode in ["lexical", "hybrid"] {
        let args = json!({"query": QUESTION, "mode": mode, "scores": true});
        let before = first.call("search_symbols", args.clone()).unwrap();
        let after = e.call("search_symbols", args).unwrap();
        assert_eq!(after["results"], before["results"], "{mode}");
        let w = after["retrieval"]["warnings"][0].as_str().unwrap();
        assert!(w.starts_with("reranking unavailable, first-stage order kept: "), "{w}");
        assert!(w.contains("rueca models import"), "{w}");
        assert!(after["retrieval"].get("reranker").is_none());
    }
    assert_eq!(loader.loads.load(Ordering::SeqCst), 1);
}

/// A reranker endpoint sends the query and the candidates out of the
/// process: the built-in loader refuses it without `allow_remote`, before
/// any request, and the answer keeps the first-stage order and says why.
/// (`crates/rueca-cli/tests/remote.rs` reranks through a served endpoint.)
#[test]
fn a_reranker_endpoint_without_allow_remote_is_refused() {
    let (_dir, root, store) = indexed(false);
    // Nothing listens here: a request would fail in another way.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let settings = RerankSettings {
        on: true,
        endpoint: Some(rueca_embed::EndpointConfig {
            url: url.clone(),
            model: "served-reranker".into(),
            key: Some("token".into()),
            backoff: Default::default(),
        }),
        ..RerankSettings::default()
    };
    let args = json!({"query": "settings", "scores": true});
    let before = engine(&store, &root).call("search_symbols", args.clone()).unwrap();
    for file in [None, Some("[retrieval]\nallow_remote = false\n")] {
        if let Some(text) = file {
            fs::write(store.join("rueca.toml"), text).unwrap();
        }
        let r = engine(&store, &root).with_rerank(settings.clone()).call("search_symbols", args.clone()).unwrap();
        assert_eq!(r["results"], before["results"]);
        let w = r["retrieval"]["warnings"][0].as_str().unwrap();
        let sends =
            format!("RUECA_RERANK_ENDPOINT would send each query and the text of its first candidates to {url}");
        assert!(w.contains(&sends), "{w}");
        assert!(w.contains("`[retrieval] allow_remote = true` in") && w.contains("rueca.toml"), "{w}");
        assert!(!w.contains("token"), "{w}");
        assert!(r["retrieval"].get("remote").is_none() && r["retrieval"].get("reranker").is_none());
    }
    listener.set_nonblocking(true).unwrap();
    assert!(listener.accept().is_err(), "no connection was made");
}
